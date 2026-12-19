//! Replay engine: run a recipe step by step as a new versioned session, through the same
//! approval gate as the agent. When a step fails in a new environment, `--adapt` hands
//! the session (with full history) to the agent, which repairs and completes the
//! workflow; the adapted session can then be saved as an improved recipe.

use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use wisker_agent::{Agent, AgentOptions, AgentUi, Backend, UiEvent, decide};
use wisker_core::context::EnvSnapshot;
use wisker_core::shell::Shell;
use wisker_exec::{ExecSpec, Risk};
use wisker_store::{Decision, Event, Origin, Recorder, SessionMode, SessionStatus, Store};

use crate::recipe::{Recipe, builtins};

#[derive(Debug, Clone)]
pub struct RenderedStep {
    pub index: usize,
    pub run: String,
    pub cwd: PathBuf,
    pub allow_failure: bool,
    pub timeout: Option<Duration>,
    pub risk: Risk,
}

/// Resolve params and render every step against `cwd` (used for dry runs and replays).
pub fn plan(recipe: &Recipe, params: &[(String, String)], cwd: &Path, shell: &Shell) -> Result<(Recipe, Vec<RenderedStep>)> {
    let vals = recipe.resolve_params(params, &builtins(cwd, &shell.name()))?;
    let rendered = recipe.rendered(&vals);
    let steps = rendered
        .steps
        .iter()
        .enumerate()
        .map(|(i, s)| RenderedStep {
            index: i,
            run: s.run.clone(),
            cwd: match &s.cwd {
                Some(c) if c != "." => {
                    let p = Path::new(c);
                    if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) }
                }
                _ => cwd.to_path_buf(),
            },
            allow_failure: s.allow_failure,
            timeout: s.timeout_secs.map(Duration::from_secs),
            risk: wisker_exec::assess(&s.run).risk,
        })
        .collect();
    Ok((rendered, steps))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Verified,
    Completed,
    Failed {
        step: usize,
        exit_code: Option<i32>,
    },
    VerificationFailed,
    Aborted,
    Interrupted,
    /// A step failed and the agent took over; this is the agent's final status.
    Adapted(SessionStatus),
}

pub struct Report {
    pub branch: String,
    pub session: String,
    pub outcome: Outcome,
    pub steps_run: usize,
}

pub struct ReplayOptions {
    pub agent: AgentOptions,
    pub adapt: bool,
}

pub type BackendFactory<'f> = &'f mut dyn FnMut() -> Result<Box<dyn Backend>>;

struct Runner<'a> {
    store: &'a mut Store,
    ui: &'a mut dyn AgentUi,
    rec: Recorder,
    shell: Shell,
    opts: &'a ReplayOptions,
    interrupt: Arc<AtomicBool>,
    always: Vec<String>,
}

enum StepResult {
    Ok,
    Failed(Option<i32>),
    Skipped,
    Abort,
}

impl Runner<'_> {
    fn run_cmd(
        &mut self,
        step: Option<&RenderedStep>,
        command: &str,
        cwd: &Path,
        timeout: Option<Duration>,
        verification: bool,
    ) -> Result<StepResult> {
        let v = decide(self.ui, self.opts.agent.approval, self.opts.agent.interactive, &mut self.always, command);
        self.rec.record(self.store, &v.event(command), v.author())?;
        if v.abort {
            return Ok(StepResult::Abort);
        }
        if v.decision == Decision::Denied {
            return Ok(StepResult::Skipped);
        }
        self.ui.on(UiEvent::Running { command: &v.command, risk: v.risk, approved_by: &v.by });
        let sink = self.ui.sink();
        let spec = ExecSpec {
            command: &v.command,
            cwd,
            shell: &self.shell,
            env: &self.opts.agent.env,
            io: self.ui.io(),
            stdin_null: true,
            timeout: Some(timeout.unwrap_or(self.opts.agent.command_timeout)),
            tail_bytes: self.opts.agent.tail_bytes,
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
        self.ui.on(UiEvent::Finished { command: &v.command, result: &r, verification });
        let output =
            if r.output.is_empty() { None } else { Some(self.store.put_blob(wisker_core::privacy::redact(&r.output).as_bytes())?) };
        let ev = if verification {
            Event::Verification {
                command: v.command.clone(),
                passed: r.success(),
                exit_code: r.exit_code,
                duration_ms: r.duration.as_millis() as u64,
                output,
            }
        } else {
            Event::Command {
                command: v.command.clone(),
                cwd: cwd.to_string_lossy().into_owned(),
                origin: Origin::Replay,
                exit_code: r.exit_code,
                duration_ms: r.duration.as_millis() as u64,
                output,
                output_bytes: r.output_bytes,
                timed_out: r.timed_out,
                interrupted: r.interrupted,
                step: step.map(|s| s.index as u32),
            }
        };
        self.rec.record(self.store, &ev, "replay")?;
        Ok(if r.success() { StepResult::Ok } else { StepResult::Failed(r.exit_code) })
    }

    fn end(&mut self, status: SessionStatus, summary: &str) -> Result<()> {
        self.rec.record(self.store, &Event::SessionEnd { status, summary: summary.to_string() }, "replay")?;
        let _ = self.store.sync();
        let branch = self.rec.branch.clone();
        self.ui.on(UiEvent::Ended { status, summary, branch: &branch });
        Ok(())
    }
}

/// Execute `steps` (from `from`), then verification; hand over to the agent on failure
/// when adapting.
#[allow(clippy::too_many_arguments)]
fn drive(
    mut runner: Runner<'_>,
    recipe: &Recipe,
    steps: &[RenderedStep],
    from: usize,
    base_cwd: &Path,
    make_backend: BackendFactory<'_>,
) -> Result<Report> {
    let total = steps.len();
    let mut ran = 0;
    for s in steps.iter().skip(from) {
        if runner.interrupt.load(Ordering::Relaxed) {
            runner.end(SessionStatus::Interrupted, "interrupted; resume with `wisker resume`")?;
            return Ok(report(&runner, Outcome::Interrupted, ran));
        }
        runner.ui.on(UiEvent::Hint(&format!("step {}/{}", s.index + 1, total)));
        match runner.run_cmd(Some(s), &s.run, &s.cwd, s.timeout, false)? {
            StepResult::Ok => ran += 1,
            StepResult::Failed(_) if s.allow_failure => ran += 1,
            StepResult::Abort => {
                runner.end(SessionStatus::Aborted, "aborted by the user")?;
                return Ok(report(&runner, Outcome::Aborted, ran));
            }
            StepResult::Skipped | StepResult::Failed(_) if runner.interrupt.load(Ordering::Relaxed) => {
                runner.end(SessionStatus::Interrupted, "interrupted; resume with `wisker resume`")?;
                return Ok(report(&runner, Outcome::Interrupted, ran));
            }
            res @ (StepResult::Failed(_) | StepResult::Skipped) => {
                let exit_code = if let StepResult::Failed(c) = res { c } else { None };
                ran += 1;
                if runner.opts.adapt {
                    return adapt(runner, recipe, steps, s.index, exit_code, make_backend, ran);
                }
                let what =
                    if exit_code.is_some() { format!("failed (exit {})", exit_code.unwrap_or(-1)) } else { "was not approved".into() };
                runner.end(
                    SessionStatus::Failed,
                    &format!("step {} `{}` {what}; rerun with --adapt to let the agent repair it", s.index + 1, s.run),
                )?;
                return Ok(report(&runner, Outcome::Failed { step: s.index, exit_code }, ran));
            }
        }
    }
    match &recipe.verify {
        Some(v) => match runner.run_cmd(None, &v.run, base_cwd, None, true)? {
            StepResult::Ok => {
                runner.end(SessionStatus::Verified, &format!("replayed {} step(s); verification passed", total))?;
                Ok(report(&runner, Outcome::Verified, ran))
            }
            _ if runner.opts.adapt => adapt(runner, recipe, steps, total, None, make_backend, ran),
            _ => {
                runner.end(SessionStatus::Failed, &format!("all steps ran but verification `{}` failed", v.run))?;
                Ok(report(&runner, Outcome::VerificationFailed, ran))
            }
        },
        None => {
            runner.end(SessionStatus::Completed, &format!("replayed {total} step(s) (recipe has no verification)"))?;
            Ok(report(&runner, Outcome::Completed, ran))
        }
    }
}

fn report(r: &Runner<'_>, outcome: Outcome, steps_run: usize) -> Report {
    Report { branch: r.rec.branch.clone(), session: r.rec.session.clone(), outcome, steps_run }
}

fn adapt(
    runner: Runner<'_>,
    recipe: &Recipe,
    steps: &[RenderedStep],
    failed: usize,
    exit_code: Option<i32>,
    make_backend: BackendFactory<'_>,
    ran: usize,
) -> Result<Report> {
    let Runner { store, ui, mut rec, shell, opts, interrupt, .. } = runner;
    let remaining: Vec<String> = steps.iter().skip(failed + 1).map(|s| format!("- `{}`", s.run)).collect();
    let what = match (steps.get(failed), exit_code) {
        (Some(s), Some(c)) => format!("Replaying recipe `{}`, step {} `{}` failed with exit {c}.", recipe.recipe.name, failed + 1, s.run),
        (Some(s), None) => format!("Replaying recipe `{}`, step {} `{}` was not allowed to run.", recipe.recipe.name, failed + 1, s.run),
        (None, _) => format!("Replaying recipe `{}`, all steps ran but verification failed.", recipe.recipe.name),
    };
    let text = format!(
        "{what} Adapt the workflow to this environment and complete it: diagnose the failure, fix it (install or change what is needed), then carry out the remaining steps, adjusting them where needed.\nRecipe purpose: {}\nRemaining steps:\n{}",
        recipe.recipe.description,
        if remaining.is_empty() { "(none)".to_string() } else { remaining.join("\n") }
    );
    rec.record(store, &Event::Refinement { text }, "replay")?;
    let backend = make_backend().context("--adapt needs a working agent backend")?;
    let branch = rec.branch.clone();
    let session = rec.session.clone();
    let mut agent = Agent::resume(store, backend, ui, opts.agent.clone(), shell, interrupt, &branch, None, None)?;
    let status = agent.run()?;
    Ok(Report { branch, session, outcome: Outcome::Adapted(status), steps_run: ran })
}

/// Replay a recipe as a new session in `cwd`.
#[allow(clippy::too_many_arguments)]
pub fn replay(
    store: &mut Store,
    recipe: &Recipe,
    params: &[(String, String)],
    cwd: &Path,
    shell: Shell,
    ui: &mut dyn AgentUi,
    opts: &ReplayOptions,
    interrupt: Arc<AtomicBool>,
    make_backend: BackendFactory<'_>,
) -> Result<Report> {
    let (rendered, steps) = plan(recipe, params, cwd, &shell)?;
    let recipe_blob = store.put_blob(rendered.to_toml()?.as_bytes())?;
    let env_blob = store.put_blob(EnvSnapshot::capture(cwd, &shell.name()).describe().as_bytes())?;
    let start = Event::SessionStart {
        mode: SessionMode::Replay,
        goal: format!("replay `{}`: {}", recipe.recipe.name, recipe.recipe.description),
        cwd: cwd.to_string_lossy().into_owned(),
        os: std::env::consts::OS.into(),
        shell: shell.name(),
        backend: None,
        model: None,
        effort: None,
        verify: rendered.verify.as_ref().map(|v| v.run.clone()),
        recipe: Some(recipe_blob),
        env: Some(env_blob),
        forked_from: None,
    };
    let rec = Recorder::begin(store, &start, "user")?;
    let (session, branch) = (rec.session.clone(), rec.branch.clone());
    ui.on(UiEvent::Started {
        session: &session,
        branch: &branch,
        backend: "replay",
        model: &recipe.recipe.name,
        effort: wisker_core::Effort::Auto,
        goal: &recipe.recipe.description,
        resumed: false,
    });
    let runner = Runner { store, ui, rec, shell, opts, interrupt, always: Vec::new() };
    drive(runner, &rendered, &steps, 0, cwd, make_backend)
}

/// Is this workflow a replay that has not been handed to the agent yet?
pub fn is_plain_replay(store: &mut Store, branch: &str) -> Result<bool> {
    let tip = store.resolve(branch)?;
    let chain = store.session_chain(tip)?;
    let replay = matches!(chain.first().map(|e| &e.event), Some(Event::SessionStart { mode: SessionMode::Replay, .. }));
    let agent_took_over = chain.iter().any(|e| matches!(e.event, Event::LlmExchange { .. }));
    Ok(replay && !agent_took_over)
}

/// Resume an interrupted replay from the first step that has not succeeded.
pub fn resume(
    store: &mut Store,
    branch: &str,
    ui: &mut dyn AgentUi,
    shell: Shell,
    opts: &ReplayOptions,
    interrupt: Arc<AtomicBool>,
    make_backend: BackendFactory<'_>,
) -> Result<Report> {
    let tip = store.resolve(branch)?;
    let chain = store.session_chain(tip)?;
    let Some(Event::SessionStart { recipe: Some(recipe_id), cwd, .. }) = chain.first().map(|e| e.event.clone()) else {
        bail!("{branch} is not a replay session");
    };
    let recipe = Recipe::parse(&store.get_blob_text(&recipe_id)?)?;
    let mut next = 0usize;
    for e in &chain {
        if let Event::Command { step: Some(i), exit_code, .. } = &e.event {
            let i = *i as usize;
            let allowed = recipe.steps.get(i).is_some_and(|s| s.allow_failure);
            if *exit_code == Some(0) || allowed {
                next = next.max(i + 1);
            }
        }
    }
    let cwd = PathBuf::from(cwd);
    let (rendered, steps) = plan(&recipe, &[], &cwd, &shell)?;
    let branch_name = store.find_branch(branch)?.unwrap_or_else(|| branch.to_string());
    let mut rec = Recorder::attach(store, &branch_name)?;
    rec.record(store, &Event::Note { text: format!("resuming replay at step {}", next + 1) }, "user")?;
    let (session, br) = (rec.session.clone(), rec.branch.clone());
    ui.on(UiEvent::Started {
        session: &session,
        branch: &br,
        backend: "replay",
        model: &recipe.recipe.name,
        effort: wisker_core::Effort::Auto,
        goal: &recipe.recipe.description,
        resumed: true,
    });
    let runner = Runner { store, ui, rec, shell, opts, interrupt, always: Vec::new() };
    drive(runner, &rendered, &steps, next, &cwd, make_backend)
}
