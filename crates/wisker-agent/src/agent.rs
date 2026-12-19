//! The autonomous loop: plan -> propose -> approve -> checkpoint -> execute -> observe ->
//! diagnose -> ... -> verify. Every prompt, reply, approval, command, output and
//! verification is recorded as a commit before the loop moves on, so a crash or Ctrl-C
//! at any point leaves a resumable, auditable workflow.

use anyhow::{Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use wisker_core::Effort;
use wisker_core::context::EnvSnapshot;
use wisker_core::shell::Shell;
use wisker_exec::{ApprovalMode, Assessment, ExecResult, ExecSpec, Io, Risk, Sink, assess};
use wisker_predict::Rules;
use wisker_store::{Decision, Event, ObjectId, Origin, Recorder, SessionMode, SessionStatus, Store};

use crate::backend::{Backend, LlmRequest};
use crate::checkpoint;
use crate::prompt::{self, PromptOptions};
use crate::protocol::{ACTION_SCHEMA, ActionKind, SYSTEM_PROMPT, parse_action};
use crate::state::{SessionState, parse_cd, resolve_dir};

pub enum Answer {
    Approve,
    /// Approve and stop asking for this command head for the rest of the session.
    ApproveAlways,
    Deny(Option<String>),
    Edit(String),
    Abort,
}

pub enum UiEvent<'a> {
    Started { session: &'a str, branch: &'a str, backend: &'a str, model: &'a str, effort: Effort, goal: &'a str, resumed: bool },
    Thinking { step: usize, backend: &'a str },
    Thought(&'a str),
    Plan(&'a [String]),
    Running { command: &'a str, risk: Risk, approved_by: &'a str },
    Finished { command: &'a str, result: &'a ExecResult, verification: bool },
    Hint(&'a str),
    Checkpoint(&'a str),
    Warning(&'a str),
    Ended { status: SessionStatus, summary: &'a str, branch: &'a str },
}

/// The agent's window to the user. Implemented by the terminal UI, and by tests.
pub trait AgentUi {
    fn on(&mut self, ev: UiEvent<'_>);
    fn approve(&mut self, command: &str, assessment: &Assessment) -> Answer;
    fn ask(&mut self, question: &str) -> Option<String>;
    fn io(&self) -> Io {
        Io::Tee
    }
    /// Where command output goes instead of the terminal (a full-screen UI's pane).
    fn sink(&self) -> Option<Sink> {
        None
    }
}

#[derive(Debug, Clone)]
pub struct AgentOptions {
    pub max_steps: u32,
    pub approval: ApprovalMode,
    pub command_timeout: Duration,
    pub checkpoints: bool,
    pub output_context_bytes: usize,
    pub tail_bytes: usize,
    /// Can we ask the user things? (false in CI / piped runs)
    pub interactive: bool,
    pub redact: bool,
    /// Extra environment for commands (e.g. REPL `export`s).
    pub env: Vec<(String, Option<String>)>,
}

impl Default for AgentOptions {
    fn default() -> Self {
        Self {
            max_steps: 30,
            approval: ApprovalMode::Safe,
            command_timeout: Duration::from_secs(900),
            checkpoints: true,
            output_context_bytes: 6000,
            tail_bytes: 64 * 1024,
            interactive: true,
            redact: true,
            env: Vec::new(),
        }
    }
}

pub struct Agent<'a> {
    store: &'a mut Store,
    backend: Box<dyn Backend>,
    ui: &'a mut dyn AgentUi,
    opts: AgentOptions,
    shell: Shell,
    rec: Recorder,
    pub state: SessionState,
    interrupt: Arc<AtomicBool>,
    always: Vec<String>,
    rules: Rules,
    resumed: bool,
}

enum Gate {
    Run(String),
    Skip,
    Abort,
}

/// Outcome of the approval gate for one command.
#[derive(Debug, Clone)]
pub struct Verdict {
    pub decision: Decision,
    /// `user`, `policy:<mode>`, `session-rule`.
    pub by: String,
    /// The command to run (differs from the proposal when the user edited it).
    pub command: String,
    pub reason: Option<String>,
    /// Risk of the command that will actually run.
    pub risk: Risk,
    /// Risk of the original proposal (what the approval event records).
    pub proposed_risk: Risk,
    pub abort: bool,
}

impl Verdict {
    pub fn event(&self, proposed: &str) -> Event {
        Event::Approval {
            command: proposed.to_string(),
            risk: self.proposed_risk.as_str().into(),
            decision: self.decision,
            by: self.by.clone(),
            reason: if self.abort { Some("aborted the session".into()) } else { self.reason.clone() },
            edited: (self.decision == Decision::Edited).then(|| self.command.clone()),
        }
    }
    pub fn author(&self) -> &'static str {
        if self.by == "user" { "user" } else { "policy" }
    }
}

/// The approval gate shared by the agent and the replay engine: session rules, then the
/// risk policy, then the user (if interactive). Critical commands always reach the user.
pub fn decide(ui: &mut dyn AgentUi, mode: ApprovalMode, interactive: bool, always: &mut Vec<String>, command: &str) -> Verdict {
    let a = assess(command);
    let head = wisker_predict::heads::head_of(command);
    let v = |decision, by: String, cmd: &str, reason: Option<String>| Verdict {
        decision,
        by,
        command: cmd.to_string(),
        reason,
        risk: a.risk,
        proposed_risk: a.risk,
        abort: false,
    };
    if a.risk != Risk::Critical && always.contains(&head) {
        return v(Decision::Approved, "session-rule".into(), command, None);
    }
    if mode.auto_approves(a.risk) {
        return v(Decision::Approved, format!("policy:{}", mode.as_str()), command, None);
    }
    if !interactive {
        return v(
            Decision::Denied,
            format!("policy:{}", mode.as_str()),
            command,
            Some(format!("{} risk requires approval and no user is available", a.risk.as_str())),
        );
    }
    match ui.approve(command, &a) {
        Answer::Approve => v(Decision::Approved, "user".into(), command, None),
        Answer::ApproveAlways => {
            always.push(head.clone());
            v(Decision::Approved, "user".into(), command, Some(format!("always allow `{head}` this session")))
        }
        Answer::Deny(why) => v(Decision::Denied, "user".into(), command, why),
        Answer::Edit(new) => {
            let mut out = v(Decision::Edited, "user".into(), &new, None);
            out.risk = assess(&new).risk;
            out
        }
        Answer::Abort => {
            let mut out = v(Decision::Denied, "user".into(), command, None);
            out.abort = true;
            out
        }
    }
}

impl<'a> Agent<'a> {
    /// Begin a new agent session for `goal` in `cwd`.
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        store: &'a mut Store,
        backend: Box<dyn Backend>,
        ui: &'a mut dyn AgentUi,
        opts: AgentOptions,
        shell: Shell,
        interrupt: Arc<AtomicBool>,
        goal: &str,
        cwd: &Path,
        verify: Option<String>,
    ) -> Result<Self> {
        let env = EnvSnapshot::capture(cwd, &shell.name());
        let env_blob = store.put_blob(env.describe().as_bytes())?;
        let start = Event::SessionStart {
            mode: SessionMode::Agent,
            goal: goal.to_string(),
            cwd: cwd.to_string_lossy().into_owned(),
            os: std::env::consts::OS.into(),
            shell: shell.name(),
            backend: Some(backend.id()),
            model: Some(backend.model()),
            effort: Some(backend.effort()).filter(|e| *e != Effort::Auto).map(|e| e.to_string()),
            verify,
            recipe: None,
            env: Some(env_blob),
            forked_from: None,
        };
        let rec = Recorder::begin(store, &start, "user")?;
        let mut state = SessionState::default();
        let desc = env.describe();
        state.apply(&start, &mut |_| Some(desc.clone()));
        Ok(Self { store, backend, ui, opts, shell, rec, state, interrupt, always: Vec::new(), rules: Rules::builtin(), resumed: false })
    }

    /// Continue an existing workflow. `rev` may be a branch/session (continue it) or any
    /// commit (fork a new branch there, named `fork_name` or derived). An optional
    /// refinement is recorded before the loop resumes.
    #[allow(clippy::too_many_arguments)]
    pub fn resume(
        store: &'a mut Store,
        backend: Box<dyn Backend>,
        ui: &'a mut dyn AgentUi,
        opts: AgentOptions,
        shell: Shell,
        interrupt: Arc<AtomicBool>,
        rev: &str,
        refinement: Option<String>,
        fork_name: Option<String>,
    ) -> Result<Self> {
        let tip = store.resolve(rev)?;
        let refs = store.refs()?;
        let branch_for_rev = if rev == "HEAD" || rev == "@" { refs.head.clone() } else { store.find_branch(rev)? };
        let is_tip = branch_for_rev.as_ref().is_some_and(|b| refs.branches.get(b).is_some_and(|br| br.tip == tip));
        let mut rec = match (fork_name, is_tip) {
            (None, true) => Recorder::attach(store, branch_for_rev.as_deref().unwrap())?,
            (name, _) => {
                let base = match branch_for_rev.clone() {
                    Some(b) => b,
                    None => format!("s/{}", store.get_commit(&tip)?.session),
                };
                let name = match name {
                    Some(n) => n,
                    None => (2..1000)
                        .map(|i| format!("{base}.{i}"))
                        .find(|n| !refs.branches.contains_key(n))
                        .unwrap_or_else(|| format!("{base}.{}", wisker_core::ids::random_u64() % 100_000)),
                };
                Recorder::fork(store, tip, &name)?
            }
        };
        let (mut state, _) = SessionState::from_store(store, tip)?;
        let effort = match backend.effort() {
            Effort::Auto => String::new(),
            e => format!(", effort {e}"),
        };
        let note = Event::Note { text: format!("resumed with {} ({}){effort}", backend.id(), backend.model()) };
        rec.record(store, &note, "user")?;
        state.apply(&note, &mut |_| None);
        if let Some(text) = refinement.filter(|t| !t.trim().is_empty()) {
            let ev = Event::Refinement { text };
            rec.record(store, &ev, "user")?;
            state.apply(&ev, &mut |_| None);
        }
        state.status = SessionStatus::Running;
        Ok(Self { store, backend, ui, opts, shell, rec, state, interrupt, always: Vec::new(), rules: Rules::builtin(), resumed: true })
    }

    pub fn branch(&self) -> &str {
        &self.rec.branch
    }

    pub fn session(&self) -> &str {
        &self.rec.session
    }

    fn record(&mut self, ev: Event, author: &str) -> Result<ObjectId> {
        let id = self.rec.record(self.store, &ev, author)?;
        let store = &mut *self.store;
        self.state.apply(&ev, &mut |b| store.get_blob_text(b).ok());
        Ok(id)
    }

    fn author(&self) -> String {
        format!("agent:{}", self.backend.id())
    }

    fn end(&mut self, status: SessionStatus, summary: &str) -> Result<SessionStatus> {
        self.record(Event::SessionEnd { status, summary: summary.to_string() }, "wisker")?;
        let _ = self.store.sync();
        let branch = self.rec.branch.clone();
        self.ui.on(UiEvent::Ended { status, summary, branch: &branch });
        Ok(status)
    }

    fn interrupted(&self) -> bool {
        self.interrupt.load(Ordering::Relaxed)
    }

    fn hints(&self) -> Vec<String> {
        let mut h = Vec::new();
        if let Some(last) = self.state.steps.iter().rev().find(|s| s.kind != crate::state::StepKind::Note) {
            if last.exit_code.is_some_and(|c| c != 0) || last.timed_out {
                for fix in self.rules.fixes(&last.command, last.exit_code, &last.output).into_iter().take(3) {
                    h.push(format!("output analysis suggests `{}` ({})", fix.command, fix.rule));
                }
                let fails = self.state.failures_of(&last.command);
                if fails >= 2 {
                    h.push(format!(
                        "`{}` has now failed {fails} times. Find the root cause and change approach instead of retrying.",
                        last.command
                    ));
                }
                if last.timed_out {
                    h.push("The last command timed out: avoid commands that wait for input or never exit.".into());
                }
            }
            if last.kind == crate::state::StepKind::Verification && last.exit_code != Some(0) {
                h.push("Verification failed: fix the remaining problem, then declare done again.".into());
            }
        }
        let used = self.state.command_count() as u32;
        if used + 3 >= self.opts.max_steps {
            h.push("You are about to run out of steps: converge, or fail with a clear summary of what remains.".into());
        }
        h
    }

    /// Decide whether a command may run; records the approval decision.
    fn gate(&mut self, command: &str) -> Result<Gate> {
        let v = decide(self.ui, self.opts.approval, self.opts.interactive, &mut self.always, command);
        self.record(v.event(command), v.author())?;
        if v.abort {
            return Ok(Gate::Abort);
        }
        if v.decision == Decision::Denied {
            return Ok(Gate::Skip);
        }
        if self.opts.checkpoints && v.risk >= Risk::Mutating {
            self.checkpoint(&v.command);
        }
        self.ui.on(UiEvent::Running { command: &v.command, risk: v.risk, approved_by: &v.by });
        Ok(Gate::Run(v.command))
    }

    fn checkpoint(&mut self, before: &str) {
        let Some(git) = wisker_core::context::git_info(Path::new(&self.state.cwd)) else { return };
        match checkpoint::create(&git.root, before) {
            Ok(Some(sha)) => {
                let short = sha[..sha.len().min(10)].to_string();
                let ev = Event::Checkpoint {
                    repo: git.root.to_string_lossy().into_owned(),
                    sha,
                    reason: format!("before `{}`", wisker_core::text::one_line(before, 80)),
                };
                if self.record(ev, "wisker").is_ok() {
                    self.ui.on(UiEvent::Checkpoint(&short));
                }
            }
            Ok(None) => {}
            Err(e) => self.ui.on(UiEvent::Warning(&format!("checkpoint failed: {e}"))),
        }
    }

    fn exec(&mut self, command: &str) -> ExecResult {
        let cwd = PathBuf::from(&self.state.cwd);
        let sink = self.ui.sink();
        let spec = ExecSpec {
            command,
            cwd: &cwd,
            shell: &self.shell,
            env: &self.opts.env,
            io: self.ui.io(),
            stdin_null: true,
            timeout: Some(self.opts.command_timeout),
            tail_bytes: self.opts.tail_bytes,
            interrupt: Some(&self.interrupt),
            isolate: true,
            no_console: sink.is_some(),
            sink,
            program: None,
        };
        let mut r = wisker_exec::run(&spec);
        if let Some(e) = &r.spawn_error {
            r.output = format!("wisker could not start the command: {e}");
            r.exit_code = Some(127);
        }
        r
    }

    fn output_blob(&mut self, r: &ExecResult) -> Result<Option<ObjectId>> {
        if r.output.is_empty() {
            return Ok(None);
        }
        let text = if self.opts.redact { wisker_core::privacy::redact(&r.output).into_owned() } else { r.output.clone() };
        Ok(Some(self.store.put_blob(text.as_bytes())?))
    }

    /// Run one approved command step (handles `cd` internally).
    fn run_step(&mut self, command: &str) -> Result<bool> {
        if let Some(target) = parse_cd(command) {
            let new = resolve_dir(&self.state.cwd, &target);
            let ok = new.is_dir();
            let ev = Event::Command {
                command: command.to_string(),
                cwd: self.state.cwd.clone(),
                origin: Origin::Agent,
                exit_code: Some(if ok { 0 } else { 1 }),
                duration_ms: 0,
                output: if ok { None } else { Some(self.store.put_blob(format!("no such directory: {}", new.display()).as_bytes())?) },
                output_bytes: 0,
                timed_out: false,
                interrupted: false,
                step: None,
            };
            let author = self.author();
            self.record(ev, &author)?;
            return Ok(true);
        }
        let cmd = match self.gate(command)? {
            Gate::Run(c) => c,
            Gate::Skip => return Ok(true),
            Gate::Abort => return Ok(false),
        };
        let r = self.exec(&cmd);
        self.ui.on(UiEvent::Finished { command: &cmd, result: &r, verification: false });
        let output = self.output_blob(&r)?;
        let ev = Event::Command {
            command: cmd.clone(),
            cwd: self.state.cwd.clone(),
            origin: Origin::Agent,
            exit_code: r.exit_code,
            duration_ms: r.duration.as_millis() as u64,
            output,
            output_bytes: r.output_bytes,
            timed_out: r.timed_out,
            interrupted: r.interrupted,
            step: None,
        };
        let author = self.author();
        self.record(ev, &author)?;
        for fix in self.rules.fixes(&cmd, r.exit_code, &r.output).into_iter().take(1) {
            self.ui.on(UiEvent::Hint(&format!("output suggests `{}`", fix.command)));
        }
        Ok(true)
    }

    /// Run a verification command (through the same approval gate). Returns pass/fail,
    /// or `None` if it did not run.
    fn verify(&mut self, command: &str) -> Result<Option<bool>> {
        let cmd = match self.gate(command)? {
            Gate::Run(c) => c,
            Gate::Skip => return Ok(None),
            Gate::Abort => return Ok(None),
        };
        let r = self.exec(&cmd);
        self.ui.on(UiEvent::Finished { command: &cmd, result: &r, verification: true });
        let passed = r.success();
        let output = self.output_blob(&r)?;
        self.record(
            Event::Verification { command: cmd, passed, exit_code: r.exit_code, duration_ms: r.duration.as_millis() as u64, output },
            "wisker",
        )?;
        Ok(Some(passed))
    }

    pub fn run(&mut self) -> Result<SessionStatus> {
        let backend_id = self.backend.id();
        let model = self.backend.model();
        let (session, branch, goal) = (self.rec.session.clone(), self.rec.branch.clone(), self.state.goal.clone());
        self.ui.on(UiEvent::Started {
            session: &session,
            branch: &branch,
            backend: &backend_id,
            model: &model,
            effort: self.backend.effort(),
            goal: &goal,
            resumed: self.resumed,
        });
        let mut steps_this_run = 0u32;
        let mut invalid = 0u32;
        let mut failures = 0u32;
        let mut asked_for_verify = false;
        loop {
            if self.interrupted() {
                return self.end(SessionStatus::Interrupted, "interrupted by the user; resume with `wisker resume`");
            }
            if steps_this_run >= self.opts.max_steps {
                return self
                    .end(SessionStatus::Exhausted, &format!("stopped after {} commands without verified success", self.opts.max_steps));
            }
            let hints = self.hints();
            let prompt_text = prompt::build(
                &self.state,
                &PromptOptions {
                    output_context_bytes: self.opts.output_context_bytes,
                    max_steps: self.opts.max_steps,
                    steps_used: steps_this_run,
                },
                &hints,
            );
            self.ui.on(UiEvent::Thinking { step: self.state.command_count() + 1, backend: &backend_id });
            let cwd = PathBuf::from(&self.state.cwd);
            let started = Instant::now();
            let req = LlmRequest { system: SYSTEM_PROMPT, prompt: &prompt_text, cwd: &cwd, schema: Some(ACTION_SCHEMA) };
            let result = self.backend.complete(&req, &self.interrupt);
            let latency_ms = started.elapsed().as_millis() as u64;
            let request = self.store.put_blob(format!("{SYSTEM_PROMPT}\n\n{prompt_text}").as_bytes())?;
            let reply = match result {
                Ok(r) => r,
                Err(e) => {
                    let response = self.store.put_blob(b"")?;
                    let msg = e.to_string();
                    self.record(
                        Event::LlmExchange {
                            backend: backend_id.clone(),
                            model: model.clone(),
                            request,
                            response,
                            latency_ms,
                            ok: false,
                            error: Some(msg.clone()),
                            cost_usd: None,
                        },
                        "wisker",
                    )?;
                    if self.interrupted() {
                        return self.end(SessionStatus::Interrupted, "interrupted by the user; resume with `wisker resume`");
                    }
                    failures += 1;
                    self.ui.on(UiEvent::Warning(&format!("{backend_id} failed: {msg}")));
                    if failures >= 3 {
                        return self.end(
                            SessionStatus::Interrupted,
                            &format!("{backend_id} is unavailable ({msg}); resume later, possibly with another backend"),
                        );
                    }
                    std::thread::sleep(Duration::from_millis(500 * u64::from(failures)));
                    continue;
                }
            };
            failures = 0;
            let response = self.store.put_blob(reply.text.as_bytes())?;
            self.record(
                Event::LlmExchange {
                    backend: backend_id.clone(),
                    model: reply.model.clone(),
                    request,
                    response,
                    latency_ms,
                    ok: true,
                    error: None,
                    cost_usd: reply.cost_usd,
                },
                &format!("agent:{backend_id}"),
            )?;
            let action = match parse_action(&reply.text) {
                Ok(a) => a,
                Err(e) => {
                    invalid += 1;
                    self.record(
                        Event::Note {
                            text: format!("Your previous reply was not a valid action ({e}). Reply with exactly one JSON object."),
                        },
                        "wisker",
                    )?;
                    if invalid >= 3 {
                        return self.end(SessionStatus::Failed, "the model repeatedly returned invalid replies");
                    }
                    continue;
                }
            };
            invalid = 0;
            let author = self.author();
            if !action.thought.trim().is_empty() {
                self.record(Event::Thought { text: action.thought.clone() }, &author)?;
                self.ui.on(UiEvent::Thought(&action.thought));
            }
            if !action.plan.is_empty() && action.plan != self.state.plan {
                self.record(Event::Plan { steps: action.plan.clone() }, &author)?;
                self.ui.on(UiEvent::Plan(&action.plan));
            }
            match action.action {
                ActionKind::Run => {
                    let Some(cmd) = action.command.as_deref().map(str::trim).filter(|c| !c.is_empty()).map(str::to_string) else {
                        self.record(Event::Note { text: "A \"run\" action needs a non-empty `command`.".into() }, "wisker")?;
                        continue;
                    };
                    steps_this_run += 1;
                    if !self.run_step(&cmd)? {
                        return self.end(SessionStatus::Aborted, "aborted by the user");
                    }
                }
                ActionKind::Done => {
                    let summary = action.summary.clone().unwrap_or_else(|| "goal reported as achieved".into());
                    // The user's definition of done always wins over the model's.
                    let verify = self.state.verify.clone().or(action.verify.clone()).filter(|v| !v.trim().is_empty());
                    match verify {
                        Some(v) => {
                            steps_this_run += 1;
                            match self.verify(&v)? {
                                Some(true) => return self.end(SessionStatus::Verified, &summary),
                                Some(false) => continue,
                                None => {
                                    self.record(
                                        Event::Note {
                                            text: format!(
                                                "verification `{v}` was not allowed to run; propose a different verification command"
                                            ),
                                        },
                                        "wisker",
                                    )?;
                                }
                            }
                        }
                        None if !asked_for_verify => {
                            asked_for_verify = true;
                            self.record(
                                Event::Note {
                                    text:
                                        "Before declaring done, provide `verify`: a command whose exit code 0 proves the goal is achieved."
                                            .into(),
                                },
                                "wisker",
                            )?;
                        }
                        None => return self.end(SessionStatus::Completed, &format!("{summary} (unverified)")),
                    }
                }
                ActionKind::Ask => {
                    let q =
                        action.question.clone().or(action.summary.clone()).unwrap_or_else(|| "The agent needs more information.".into());
                    if self.opts.interactive
                        && let Some(answer) = self.ui.ask(&q).filter(|a| !a.trim().is_empty())
                    {
                        self.record(Event::Refinement { text: format!("Q: {q}\nA: {answer}") }, "user")?;
                        continue;
                    }
                    return self.end(SessionStatus::NeedsInput, &q);
                }
                ActionKind::Fail => {
                    let summary = action.summary.clone().unwrap_or_else(|| "the agent gave up".into());
                    return self.end(SessionStatus::Failed, &summary);
                }
            }
        }
    }
}

/// Restore a workflow's git checkpoint: the latest checkpoint at or before `rev`.
pub fn restore_checkpoint(store: &mut Store, rev: &str) -> Result<(String, String, Option<String>)> {
    let tip = store.resolve(rev)?;
    let chain = store.session_chain(tip)?;
    let Some((repo, sha)) = chain.iter().rev().find_map(|e| match &e.event {
        Event::Checkpoint { repo, sha, .. } => Some((repo.clone(), sha.clone())),
        _ => None,
    }) else {
        bail!("no git checkpoint recorded at or before {rev}");
    };
    let safety = checkpoint::restore(Path::new(&repo), &sha)?;
    Ok((repo, sha, safety))
}
