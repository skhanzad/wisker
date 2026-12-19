//! The agent pane (right side of the split): a prompt with provider, effort and approval
//! settings, and the live transcript of the agent working.
//!
//! The agent runs on its own thread with its own store handle, so the shell pane stays
//! usable while it works. Everything it reports (events, streamed command output,
//! approval requests, questions) arrives on the UI's channel; approvals and answers go
//! back on a one-shot channel the agent thread waits on.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Wrap};

use wisker_agent::{Agent, AgentOptions, AgentUi, Answer, UiEvent, create_backend};
use wisker_core::shell::Shell;
use wisker_core::{Config, Effort, Paths};
use wisker_exec::{ApprovalMode, Assessment, Risk, Sink};
use wisker_store::{SessionStatus, Store};

use super::input::InputView;
use super::scroll::{DEFAULT_CAP, Scrollback};
use super::{Msg, spinner, theme};
use crate::app::App;
use crate::cli::AgentFlags;
use crate::editor::{LineState, NoAssist, Step, add_history};
use crate::style;

/// Lines of a command's output kept in the transcript once it finishes.
const FOLD_KEEP: usize = 6;

/// One thing the agent reported, owned so it can cross threads.
pub enum Item {
    Started { branch: String, backend: String, model: String, effort: Effort, resumed: bool },
    Thinking { step: usize, backend: String },
    Thought(String),
    Plan(Vec<String>),
    Running { command: String, risk: Risk, by: String },
    Finished { exit: Option<i32>, ms: u64, timed_out: bool, interrupted: bool, verification: bool },
    Hint(String),
    Checkpoint(String),
    Warning(String),
    Ended { status: SessionStatus, summary: String, branch: String },
}

pub enum AgentMsg {
    /// The session (branch) this run records into.
    Session(String),
    Item(Item),
    /// Live output of the running command.
    Output(String),
    Approve {
        command: String,
        assessment: Assessment,
        reply: Sender<Answer>,
    },
    Ask {
        question: String,
        reply: Sender<Option<String>>,
    },
    Done {
        result: Result<SessionStatus, String>,
        executed: Vec<(String, Option<i32>, u64)>,
        cwd: PathBuf,
    },
}

pub enum Job {
    Start { goal: String, cwd: PathBuf, verify: Option<String> },
    Resume { rev: String, refine: Option<String>, fork: Option<String> },
}

/// Everything the agent thread needs, owned.
pub struct Launch {
    pub cfg: Config,
    pub paths: Paths,
    pub shell: Shell,
    pub opts: AgentOptions,
    pub spec: String,
    pub model: Option<String>,
    pub effort: Effort,
    pub job: Job,
}

/// The agent's window onto the pane: forwards everything to the UI thread.
struct PaneUi {
    tx: Sender<Msg>,
    interrupt: Arc<AtomicBool>,
    executed: Vec<(String, Option<i32>, u64)>,
}

fn send(tx: &Sender<Msg>, m: AgentMsg) -> bool {
    tx.send(Msg::Agent(m)).is_ok()
}

/// Wait for the user's reply, giving up when the run is interrupted or the UI is gone.
fn wait<T>(rx: Receiver<T>, interrupt: &AtomicBool) -> Option<T> {
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(v) => return Some(v),
            Err(RecvTimeoutError::Timeout) if !interrupt.load(Ordering::Relaxed) => {}
            Err(_) => return None,
        }
    }
}

impl AgentUi for PaneUi {
    fn on(&mut self, ev: UiEvent<'_>) {
        let item = match ev {
            UiEvent::Started { branch, backend, model, effort, resumed, .. } => {
                Item::Started { branch: branch.into(), backend: backend.into(), model: model.into(), effort, resumed }
            }
            UiEvent::Thinking { step, backend } => Item::Thinking { step, backend: backend.into() },
            UiEvent::Thought(t) => Item::Thought(t.into()),
            UiEvent::Plan(p) => Item::Plan(p.to_vec()),
            UiEvent::Running { command, risk, approved_by } => Item::Running { command: command.into(), risk, by: approved_by.into() },
            UiEvent::Finished { command, result, verification } => {
                let ms = result.duration.as_millis() as u64;
                self.executed.push((command.to_string(), result.exit_code, ms));
                Item::Finished { exit: result.exit_code, ms, timed_out: result.timed_out, interrupted: result.interrupted, verification }
            }
            UiEvent::Hint(h) => Item::Hint(h.into()),
            UiEvent::Checkpoint(c) => Item::Checkpoint(c.into()),
            UiEvent::Warning(w) => Item::Warning(w.into()),
            UiEvent::Ended { status, summary, branch } => Item::Ended { status, summary: summary.into(), branch: branch.into() },
        };
        send(&self.tx, AgentMsg::Item(item));
    }

    fn approve(&mut self, command: &str, assessment: &Assessment) -> Answer {
        let (reply, rx) = mpsc::channel();
        if !send(&self.tx, AgentMsg::Approve { command: command.into(), assessment: assessment.clone(), reply }) {
            return Answer::Abort;
        }
        wait(rx, &self.interrupt).unwrap_or(Answer::Abort)
    }

    fn ask(&mut self, question: &str) -> Option<String> {
        let (reply, rx) = mpsc::channel();
        if !send(&self.tx, AgentMsg::Ask { question: question.into(), reply }) {
            return None;
        }
        wait(rx, &self.interrupt).flatten()
    }

    fn sink(&self) -> Option<Sink> {
        let tx = self.tx.clone();
        Some(Arc::new(move |text: &str| {
            let _ = tx.send(Msg::Agent(AgentMsg::Output(text.to_string())));
        }))
    }
}

fn drive(l: &Launch, ui: &mut PaneUi, interrupt: Arc<AtomicBool>) -> Result<(SessionStatus, PathBuf)> {
    let tx = ui.tx.clone();
    let mut store = Store::open(&l.paths.store_dir())?;
    let backend = create_backend(&l.spec, &l.cfg, &l.paths, l.model.as_deref(), l.effort)?;
    let (opts, shell) = (l.opts.clone(), l.shell.clone());
    let mut agent = match &l.job {
        Job::Start { goal, cwd, verify } => Agent::start(&mut store, backend, ui, opts, shell, interrupt, goal, cwd, verify.clone())?,
        Job::Resume { rev, refine, fork } => {
            Agent::resume(&mut store, backend, ui, opts, shell, interrupt, rev, refine.clone(), fork.clone())?
        }
    };
    send(&tx, AgentMsg::Session(agent.branch().to_string()));
    let status = agent.run()?;
    Ok((status, PathBuf::from(&agent.state.cwd)))
}

/// Run an agent job on its own thread; it reports on `tx` and ends with [`AgentMsg::Done`].
pub fn spawn(launch: Launch, tx: Sender<Msg>, interrupt: Arc<AtomicBool>) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new().name("wisker-agent".into()).spawn(move || {
        let mut ui = PaneUi { tx: tx.clone(), interrupt: interrupt.clone(), executed: Vec::new() };
        let fallback_cwd = match &launch.job {
            Job::Start { cwd, .. } => cwd.clone(),
            Job::Resume { .. } => std::env::current_dir().unwrap_or_default(),
        };
        let (result, cwd) = match drive(&launch, &mut ui, interrupt) {
            Ok((status, cwd)) => (Ok(status), cwd),
            Err(e) => (Err(format!("{e:#}")), fallback_cwd),
        };
        send(&tx, AgentMsg::Done { result, executed: std::mem::take(&mut ui.executed), cwd });
    })
}

pub struct Running {
    pub interrupt: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stage {
    /// Waiting for y / n / e / a / q.
    Choose,
    Edit,
    Reason,
    /// Critical command: type `yes`.
    Confirm,
}

pub enum Pending {
    Approve { command: String, assessment: Assessment, reply: Sender<Answer>, stage: Stage },
    Ask { reply: Sender<Option<String>> },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Chip {
    Provider,
    Effort,
    Approval,
}

/// What the main loop has to do after a key in the agent pane.
pub enum Action {
    Quit,
}

/// Commands the agent ran, to feed the prediction model.
pub struct Finished {
    pub executed: Vec<(String, Option<i32>, u64)>,
    pub cwd: PathBuf,
}

pub struct AgentPane {
    pub scroll: Scrollback,
    pub offset: usize,
    pub line: LineState,
    kill: String,
    goals: Vec<String>,
    pub providers: Vec<String>,
    pub provider: String,
    /// Provider spec -> available (filled in by a background probe).
    pub probes: HashMap<String, bool>,
    pub model: Option<String>,
    pub effort: Effort,
    pub approval: ApprovalMode,
    /// Definition of done for the next new task (`/verify`).
    pub verify: Option<String>,
    /// The conversation follow-ups continue (a session branch).
    pub session: Option<String>,
    pub run: Option<Running>,
    pub pending: Option<Pending>,
    /// Absolute scrollback index where the running command's output starts.
    out_start: Option<usize>,
    /// What the agent is doing right now (for the spinner row) and since when.
    status: Option<(String, Instant)>,
    /// Hit areas of the settings chips, from the last draw.
    pub chips: Vec<(Rect, Chip)>,
}

pub fn provider_kind(spec: &str) -> &str {
    spec.split(':').next().unwrap_or(spec)
}

impl AgentPane {
    pub fn new(cfg: &Config) -> Self {
        let configured = cfg.agent.backend.clone();
        let mut providers: Vec<String> = ["claude", "codex", "ollama", "openai"].iter().map(|s| s.to_string()).collect();
        match providers.iter().position(|p| p == provider_kind(&configured)) {
            Some(i) => providers[i] = configured.clone(),
            None => providers.push(configured.clone()),
        }
        let mut pane = Self {
            scroll: Scrollback::new(DEFAULT_CAP),
            offset: 0,
            line: LineState::default(),
            kill: String::new(),
            goals: Vec::new(),
            providers,
            provider: configured,
            probes: HashMap::new(),
            model: None,
            effort: cfg.agent.effort,
            approval: ApprovalMode::parse(&cfg.agent.approval).unwrap_or(ApprovalMode::Safe),
            verify: None,
            session: None,
            run: None,
            pending: None,
            out_start: None,
            status: None,
            chips: Vec::new(),
        };
        pane.scroll.colors = theme::colors();
        pane.scroll.word_wrap = true;
        pane.scroll.push_str(
            "Describe a goal and press Enter. The agent plans with the provider below, runs commands, repairs what fails \
             and only reports success once a check passes.\n\
             Follow-ups continue the same session; Ctrl+N starts a new task.",
            theme::dim(),
        );
        pane.scroll.push(Line::default());
        pane
    }

    pub fn busy(&self) -> bool {
        self.run.is_some()
    }

    fn note(&mut self, text: &str, style: Style) {
        self.scroll.push(Line::from(Span::styled(format!("  {text}"), style)));
        self.offset = 0;
    }

    // ---- settings --------------------------------------------------------------------

    fn changed(&mut self, what: &str) {
        if self.busy() {
            self.note(&format!("{what} applies from the next run"), theme::dim());
        }
    }

    pub fn cycle(&mut self, chip: Chip) {
        match chip {
            Chip::Provider => {
                let i = self.providers.iter().position(|p| *p == self.provider).map_or(0, |i| (i + 1) % self.providers.len());
                self.provider = self.providers[i].clone();
                self.model = None;
                self.changed("provider");
            }
            Chip::Effort => {
                self.effort = self.effort.next();
                self.changed("effort");
            }
            Chip::Approval => {
                // Cycling never lands on yolo: that takes an explicit `/approve yolo`.
                self.approval = match self.approval {
                    ApprovalMode::Paranoid => ApprovalMode::Safe,
                    ApprovalMode::Safe => ApprovalMode::Auto,
                    _ => ApprovalMode::Paranoid,
                };
                self.changed("approvals");
            }
        }
    }

    fn flags(&self) -> AgentFlags {
        AgentFlags {
            backend: Some(self.provider.clone()),
            model: self.model.clone(),
            effort: Some(self.effort),
            approve: Some(self.approval.as_str().into()),
            ..AgentFlags::default()
        }
    }

    // ---- running -----------------------------------------------------------------------

    /// Start (or continue) a run on the agent thread.
    pub fn launch(&mut self, app: &App, tx: &Sender<Msg>, job: Job) -> Result<()> {
        let flags = self.flags();
        let mut opts = app.agent_options(&flags)?;
        opts.interactive = true;
        let launch = Launch {
            cfg: app.cfg.clone(),
            paths: app.paths.clone(),
            shell: app.shell.clone(),
            opts,
            spec: self.provider.clone(),
            model: self.model.clone(),
            effort: self.effort,
            job,
        };
        let interrupt = Arc::new(AtomicBool::new(false));
        let handle = spawn(launch, tx.clone(), interrupt.clone())?;
        self.run = Some(Running { interrupt, handle: Some(handle) });
        self.status = Some(("starting".into(), Instant::now()));
        self.offset = 0;
        Ok(())
    }

    /// Apply flags given with `:do` / `:resume` (they stay selected, as the chips show).
    pub fn apply_flags(&mut self, f: &AgentFlags) {
        if let Some(b) = &f.backend {
            self.provider = b.clone();
            if !self.providers.contains(b) {
                self.providers.push(b.clone());
            }
            self.model = None;
        }
        if f.model.is_some() {
            self.model = f.model.clone();
        }
        if let Some(e) = f.effort {
            self.effort = e;
        }
        match (&f.approve, f.yes) {
            (Some(m), _) => match ApprovalMode::parse(m) {
                Some(m) => self.approval = m,
                None => self.note(&format!("unknown approval mode {m:?}"), theme::warn()),
            },
            (None, true) => self.approval = ApprovalMode::Auto,
            (None, false) => {}
        }
    }

    fn echo_goal(&mut self, text: &str) {
        self.scroll.push(Line::default());
        let mut lines = text.lines();
        self.scroll.push(Line::from(vec![
            Span::styled(format!("{} ", style::sym_arrow()), theme::agent().add_modifier(Modifier::BOLD)),
            Span::styled(lines.next().unwrap_or("").to_string(), theme::bold()),
        ]));
        let rest: Vec<&str> = lines.collect();
        for l in rest.iter().take(3) {
            self.scroll.push(Line::from(Span::styled(format!("  {l}"), theme::bold())));
        }
        if rest.len() > 3 {
            self.note(&format!("⋯ {} more lines of context", rest.len() - 3), theme::dim());
        }
    }

    fn refuse_if_busy(&mut self) -> bool {
        if self.busy() {
            self.note("the agent is still working: wait for it, or Ctrl+C to stop it", theme::warn());
        }
        self.busy()
    }

    /// Follow up on the current conversation, or start a new task when there is none.
    pub fn ask_agent(&mut self, app: &App, tx: &Sender<Msg>, text: &str, cwd: PathBuf, verify: Option<String>, fresh: bool) {
        if self.refuse_if_busy() {
            return;
        }
        self.echo_goal(text);
        let job = match (&self.session, fresh) {
            (Some(branch), false) => Job::Resume { rev: branch.clone(), refine: Some(text.to_string()), fork: None },
            _ => Job::Start { goal: text.to_string(), cwd, verify: verify.or_else(|| self.verify.take()) },
        };
        if let Err(e) = self.launch(app, tx, job) {
            self.note(&format!("agent: {e:#}"), theme::bad());
        }
    }

    /// Continue a recorded workflow (`@@`, `:resume`). `rev: None` continues this pane's
    /// conversation, or HEAD when there is none.
    pub fn resume(&mut self, app: &App, tx: &Sender<Msg>, rev: Option<String>, refine: Option<String>, fork: Option<String>) {
        if self.refuse_if_busy() {
            return;
        }
        let rev = rev.or_else(|| self.session.clone()).unwrap_or_else(|| "HEAD".into());
        self.scroll.push(Line::default());
        let what = match (&refine, &fork) {
            (Some(r), _) => r.clone(),
            (None, Some(f)) => format!("continue {rev} on a new branch {f}"),
            (None, None) => format!("continue {rev}"),
        };
        self.echo_goal(&what);
        if let Err(e) = self.launch(app, tx, Job::Resume { rev, refine, fork }) {
            self.note(&format!("agent: {e:#}"), theme::bad());
        }
    }

    /// Ctrl+C: stop the run (answering any open question so the thread can finish).
    pub fn stop(&mut self) {
        if let Some(r) = &self.run {
            r.interrupt.store(true, Ordering::Relaxed);
            self.status = Some(("stopping".into(), Instant::now()));
        }
        match self.pending.take() {
            Some(Pending::Approve { reply, .. }) => {
                let _ = reply.send(Answer::Abort);
            }
            Some(Pending::Ask { reply, .. }) => {
                let _ = reply.send(None);
            }
            None => {}
        }
    }

    /// Stop and wait (bounded) for the agent thread to finish.
    pub fn shutdown(&mut self) {
        self.stop();
        if let Some(mut r) = self.run.take()
            && let Some(h) = r.handle.take()
        {
            let deadline = Instant::now() + Duration::from_secs(3);
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    pub fn new_task(&mut self) {
        if self.session.take().is_some() {
            self.scroll.push(Line::default());
            self.note("new task: the next goal starts a fresh session", theme::dim());
        }
    }

    // ---- messages from the agent thread -------------------------------------------------

    fn set_status(&mut self, s: String) {
        self.status = Some((s, Instant::now()));
    }

    fn fold_output(&mut self) {
        self.scroll.end_stream();
        if let Some(start) = self.out_start.take() {
            let end = self.scroll.end();
            let n = end.saturating_sub(start);
            if n > FOLD_KEEP + 2 {
                let hidden = n - FOLD_KEEP;
                let fold = Line::from(Span::styled(format!("    ⋯ {hidden} earlier lines"), theme::dim()));
                self.scroll.replace_range(start, end - FOLD_KEEP, fold);
            }
        }
    }

    pub fn on_msg(&mut self, msg: AgentMsg) -> Option<Finished> {
        match msg {
            AgentMsg::Session(branch) => self.session = Some(branch),
            AgentMsg::Output(text) => {
                if self.out_start.is_none() {
                    self.out_start = Some(self.scroll.end());
                    self.scroll.set_prefix(Some(Span::styled("    ", theme::dim())));
                }
                self.scroll.feed(&text);
            }
            AgentMsg::Item(item) => self.on_item(item),
            AgentMsg::Approve { command, assessment, reply } => {
                self.set_status("waiting for your approval".into());
                self.pending = Some(Pending::Approve { command, assessment, reply, stage: Stage::Choose });
                self.offset = 0;
            }
            AgentMsg::Ask { question, reply } => {
                self.set_status("waiting for your answer".into());
                self.scroll.push(Line::from(vec![
                    Span::styled("  ? ", theme::agent().add_modifier(Modifier::BOLD)),
                    Span::styled(question, theme::bold()),
                ]));
                self.line.set("");
                self.pending = Some(Pending::Ask { reply });
                self.offset = 0;
            }
            AgentMsg::Done { result, executed, cwd } => {
                self.fold_output();
                self.run = None;
                self.status = None;
                self.pending = None;
                if let Err(e) = result {
                    self.note(&format!("agent: {e}"), theme::bad());
                }
                return Some(Finished { executed, cwd });
            }
        }
        None
    }

    fn on_item(&mut self, item: Item) {
        let d = style::sym_dot();
        match item {
            Item::Started { branch, backend, model, effort, resumed } => {
                let effort = if effort == Effort::Auto { String::new() } else { format!(" {d} effort {effort}") };
                let verb = if resumed { "continuing" } else { "session" };
                self.scroll.push(Line::from(vec![
                    Span::styled(format!("  {verb} "), theme::dim()),
                    Span::styled(branch, theme::agent()),
                    Span::styled(format!(" {d} {backend} ({model}){effort}"), theme::dim()),
                ]));
            }
            Item::Thinking { step, backend } => self.set_status(format!("thinking ({backend}, step {step})")),
            Item::Thought(t) => {
                for l in t.lines().filter(|l| !l.trim().is_empty()) {
                    self.scroll.push(Line::from(Span::raw(format!("  {l}"))));
                }
            }
            Item::Plan(steps) => {
                self.scroll.push(Line::from(Span::styled("  plan", theme::accent())));
                for (i, s) in steps.iter().enumerate() {
                    self.scroll.push(Line::from(vec![Span::styled(format!("    {}. ", i + 1), theme::dim()), Span::raw(s.clone())]));
                }
            }
            Item::Running { command, risk, by } => {
                self.fold_output();
                let mut spans = vec![
                    Span::styled("  $ ", theme::accent()),
                    Span::styled(command.clone(), theme::bold()),
                    Span::styled(format!(" [{}]", risk.as_str()), theme::risk(risk)),
                ];
                if by != "user" {
                    spans.push(Span::styled(format!(" ({by})"), theme::dim()));
                }
                self.scroll.push(Line::from(spans));
                self.set_status(format!("running {}", wisker_core::text::one_line(&command, 60)));
            }
            Item::Finished { exit, ms, timed_out, interrupted, verification } => {
                self.fold_output();
                let took = wisker_core::time::format_duration_ms(ms);
                let what = if verification { "verification " } else { "" };
                let line = if exit == Some(0) && !timed_out && !interrupted {
                    Line::from(vec![
                        Span::styled(format!("  {} ", style::sym_ok()), theme::ok()),
                        Span::styled(format!("{what}exit 0 {d} {took}"), theme::dim()),
                    ])
                } else {
                    let why = if timed_out {
                        "timed out".to_string()
                    } else if interrupted {
                        "interrupted".to_string()
                    } else {
                        format!("exit {}", exit.map_or("?".into(), |c| c.to_string()))
                    };
                    Line::from(vec![
                        Span::styled(format!("  {} ", style::sym_fail()), theme::bad()),
                        Span::styled(format!("{what}{why}"), theme::bad()),
                        Span::styled(format!(" {d} {took}"), theme::dim()),
                    ])
                };
                self.scroll.push(line);
            }
            Item::Hint(h) => self.note(&format!("{} {h}", style::sym_hint()), theme::warn()),
            Item::Checkpoint(sha) => self.note(&format!("checkpoint {sha} (:restore undoes the agent's changes)"), theme::dim()),
            Item::Warning(w) => self.note(&format!("! {w}"), theme::warn()),
            Item::Ended { status, summary, branch } => {
                self.fold_output();
                self.scroll.push(Line::from(vec![
                    Span::styled(format!("{} ", style::sym_arrow()), theme::agent().add_modifier(Modifier::BOLD)),
                    Span::styled(status.as_str().to_string(), theme::status(status)),
                    Span::raw(format!(" {summary}")),
                ]));
                let next = if status.is_resumable() {
                    format!("type a follow-up to continue {branch} {d} Ctrl+N new task")
                } else {
                    format!("follow-ups continue {branch} {d} Ctrl+N new task {d} :log {branch}")
                };
                self.note(&next, theme::dim());
            }
        }
        self.offset = 0;
    }

    // ---- keys ----------------------------------------------------------------------------

    fn reply_approval(&mut self, answer: Answer, echo: &str, style_: Style) {
        if let Some(Pending::Approve { reply, .. }) = self.pending.take() {
            if !echo.is_empty() {
                self.note(echo, style_);
            }
            let _ = reply.send(answer);
            self.set_status("continuing".into());
        }
        self.line.set("");
    }

    fn set_stage(&mut self, stage: Stage) {
        if let Some(Pending::Approve { stage: s, command, .. }) = &mut self.pending {
            *s = stage;
            let text = if stage == Stage::Edit { command.clone() } else { String::new() };
            self.line.set(&text);
        }
    }

    fn stage(&self) -> Option<Stage> {
        match &self.pending {
            Some(Pending::Approve { stage, .. }) => Some(*stage),
            _ => None,
        }
    }

    /// Handle a key; returns an action for the main loop, if any.
    pub fn key(&mut self, key: KeyEvent, app: &App, tx: &Sender<Msg>, cwd: PathBuf) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('n') && self.pending.is_none() {
            self.new_task();
            return None;
        }
        // Single-key approval.
        if let Some(Pending::Approve { assessment, .. }) = &self.pending
            && self.stage() == Some(Stage::Choose)
        {
            let (risk, critical) = (assessment.risk, assessment.risk == Risk::Critical);
            let choice = match key.code {
                KeyCode::Char('c') if ctrl => 'q',
                KeyCode::Char(c) if !ctrl => c.to_ascii_lowercase(),
                KeyCode::Enter => {
                    if risk < Risk::High {
                        'y'
                    } else {
                        'n'
                    }
                }
                KeyCode::Esc => 'x',
                _ => return None,
            };
            match choice {
                'y' if critical => self.set_stage(Stage::Confirm),
                'y' => self.reply_approval(Answer::Approve, "", Style::default()),
                'a' if critical => self.note("critical commands cannot be always-allowed", theme::bad()),
                'a' => self.reply_approval(Answer::ApproveAlways, "allowed for the rest of this session", theme::dim()),
                'n' => self.set_stage(Stage::Reason),
                'x' => self.reply_approval(Answer::Deny(None), "denied", theme::warn()),
                'e' => self.set_stage(Stage::Edit),
                'q' => {
                    self.reply_approval(Answer::Abort, "stopped by you", theme::warn());
                }
                _ => {}
            }
            return None;
        }
        // Esc backs out of the text stages.
        if key.code == KeyCode::Esc {
            match (self.stage(), &self.pending) {
                (Some(Stage::Reason), _) => {
                    self.reply_approval(Answer::Deny(None), "denied", theme::warn());
                    return None;
                }
                (Some(_), _) => {
                    self.set_stage(Stage::Choose);
                    return None;
                }
                (None, Some(Pending::Ask { .. })) => {
                    if let Some(Pending::Ask { reply, .. }) = self.pending.take() {
                        let _ = reply.send(None);
                    }
                    self.line.set("");
                    return None;
                }
                _ => {}
            }
        }
        let step = self.line.key(key, &self.goals, &mut self.kill, &mut NoAssist);
        match step {
            Step::Continue { .. } => None,
            Step::Interrupt => {
                if self.busy() {
                    self.stop();
                    self.note("stopping the agent…", theme::warn());
                } else {
                    self.line.set("");
                }
                None
            }
            Step::Eof => Some(Action::Quit),
            Step::ClearScreen => {
                self.scroll.clear();
                self.offset = 0;
                None
            }
            Step::Completions(names) => {
                for row in crate::editor::column_rows(&names, 60) {
                    self.note(&row, theme::dim());
                }
                None
            }
            Step::Submit(text) | Step::Agent(text) => self.submit(text, app, tx, cwd),
        }
    }

    fn submit(&mut self, text: String, app: &App, tx: &Sender<Msg>, cwd: PathBuf) -> Option<Action> {
        let trimmed = text.trim().to_string();
        match self.pending.take() {
            Some(Pending::Ask { reply }) => {
                self.note(&format!("answer: {trimmed}"), theme::dim());
                let _ = reply.send(Some(trimmed).filter(|t| !t.is_empty()));
                self.line.set("");
                return None;
            }
            Some(p @ Pending::Approve { .. }) => {
                let stage = match &p {
                    Pending::Approve { stage, .. } => *stage,
                    Pending::Ask { .. } => unreachable!(),
                };
                self.pending = Some(p);
                match stage {
                    Stage::Edit if trimmed.is_empty() => self.set_stage(Stage::Choose),
                    Stage::Edit => self.reply_approval(Answer::Edit(trimmed.clone()), &format!("edited to: {trimmed}"), theme::dim()),
                    Stage::Reason => {
                        let echo = if trimmed.is_empty() { "denied".to_string() } else { format!("denied: {trimmed}") };
                        self.reply_approval(Answer::Deny(Some(trimmed).filter(|t| !t.is_empty())), &echo, theme::warn());
                    }
                    Stage::Confirm if trimmed == "yes" => self.reply_approval(Answer::Approve, "confirmed", theme::warn()),
                    Stage::Confirm => self.reply_approval(
                        Answer::Deny(Some("critical command not confirmed".into())),
                        "not confirmed: denied",
                        theme::warn(),
                    ),
                    Stage::Choose => {}
                }
                return None;
            }
            None => {}
        }
        if trimmed.is_empty() {
            return None;
        }
        if let Some(cmd) = trimmed.strip_prefix('/') {
            return self.slash(cmd);
        }
        if self.busy() {
            self.note("the agent is still working: wait for it, or Ctrl+C to stop it", theme::warn());
            return None;
        }
        add_history(&mut self.goals, &trimmed);
        self.line.set("");
        self.ask_agent(app, tx, &trimmed, cwd, None, false);
        None
    }

    fn slash(&mut self, cmd: &str) -> Option<Action> {
        self.line.set("");
        let (name, arg) = cmd.split_once(char::is_whitespace).map_or((cmd, ""), |(n, a)| (n, a.trim()));
        match name {
            "provider" | "p" | "backend" if !arg.is_empty() => {
                self.provider = arg.to_string();
                if !self.providers.iter().any(|p| p == arg) {
                    self.providers.push(arg.to_string());
                }
                self.model = None;
                self.changed("provider");
            }
            "model" | "m" => {
                self.model = Some(arg.to_string()).filter(|a| !a.is_empty());
                self.note(&format!("model: {}", self.model.as_deref().unwrap_or("provider default")), theme::dim());
            }
            "effort" | "e" => match Effort::parse(arg) {
                Some(e) => {
                    self.effort = e;
                    self.changed("effort");
                }
                None => self.note("effort: auto, low, medium, high, xhigh or max", theme::warn()),
            },
            "approve" | "approvals" | "a" => match ApprovalMode::parse(arg) {
                Some(m) => {
                    self.approval = m;
                    if m == ApprovalMode::Yolo {
                        self.note("yolo: high-risk commands run without asking (critical ones still ask)", theme::warn());
                    }
                }
                None => self.note("approvals: paranoid, safe, auto or yolo", theme::warn()),
            },
            "verify" => {
                self.verify = Some(arg.to_string()).filter(|a| !a.is_empty());
                let msg = match &self.verify {
                    Some(v) => format!("the next new task is done when `{v}` succeeds"),
                    None => "no definition of done set".into(),
                };
                self.note(&msg, theme::dim());
            }
            "new" => self.new_task(),
            "stop" => self.stop(),
            "clear" => {
                self.scroll.clear();
                self.offset = 0;
            }
            "quit" | "exit" | "q" => return Some(Action::Quit),
            _ => {
                for l in SLASH_HELP.lines() {
                    self.note(l, theme::dim());
                }
            }
        }
        None
    }

    // ---- drawing -------------------------------------------------------------------------

    /// The provider as its chip shows it: a script backend by its file name.
    fn provider_label(&self) -> String {
        let spec = match self.provider.split_once(':') {
            Some(("script", path)) => {
                let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().into_owned());
                format!("script:{}", name.as_deref().unwrap_or(path))
            }
            _ => self.provider.clone(),
        };
        match &self.model {
            Some(m) => format!("{spec} ({m})"),
            None => spec,
        }
    }

    /// The selectors: one row when they fit in `width`, else provider on a row of its own
    /// and effort + approvals below it.
    fn chip_rows(&self, width: u16) -> Vec<Vec<(Span<'static>, Option<Chip>)>> {
        let strong = |s: Style| s.add_modifier(Modifier::BOLD);
        let probe = match self.probes.get(&self.provider) {
            Some(true) => Span::styled(if style::fancy() { " ●" } else { " *" }, theme::ok()),
            Some(false) => Span::styled(if style::fancy() { " ○ not found" } else { " (not found)" }, theme::bad()),
            None => Span::raw(""),
        };
        let approval = if self.approval == ApprovalMode::Yolo { theme::bad() } else { theme::accent() };
        let provider = vec![
            (Span::styled("provider ", theme::dim()), None),
            (Span::styled(self.provider_label(), strong(theme::accent())), Some(Chip::Provider)),
            (probe, Some(Chip::Provider)),
        ];
        let rest = vec![
            (Span::styled("effort ", theme::dim()), None),
            (Span::styled(self.effort.as_str(), strong(theme::accent())), Some(Chip::Effort)),
            (Span::styled("   approvals ", theme::dim()), None),
            (Span::styled(self.approval.as_str(), strong(approval)), Some(Chip::Approval)),
        ];
        let w = |row: &[(Span<'static>, Option<Chip>)]| row.iter().map(|(s, _)| s.width()).sum::<usize>();
        if w(&provider) + 3 + w(&rest) <= width as usize {
            let mut one = provider;
            one.push((Span::raw("   "), None));
            one.extend(rest);
            vec![one]
        } else {
            vec![provider, rest]
        }
    }

    /// Draw the selector rows and remember where each chip is, for mouse clicks.
    fn draw_chips(&mut self, f: &mut Frame, area: Rect, rows: Vec<Vec<(Span<'static>, Option<Chip>)>>) {
        self.chips.clear();
        for (i, row) in rows.into_iter().enumerate() {
            let y = area.y + i as u16;
            if y >= area.bottom() {
                break;
            }
            let mut x = area.x;
            let mut spans = Vec::with_capacity(row.len());
            for (s, chip) in row {
                let w = (s.width() as u16).min(area.right().saturating_sub(x));
                if let Some(c) = chip
                    && w > 0
                {
                    self.chips.push((Rect::new(x, y, w, 1), c));
                }
                x = x.saturating_add(w);
                spans.push(s);
            }
            f.render_widget(Paragraph::new(Line::from(spans)), Rect::new(area.x, y, area.width, 1));
        }
    }

    fn prompt_rows(&self, width: u16) -> u16 {
        match &self.pending {
            Some(Pending::Approve { stage: Stage::Choose, .. }) => 3,
            Some(Pending::Approve { .. }) => 2,
            Some(Pending::Ask { .. }) => self.input_view().height(width).clamp(1, 6),
            None => self.input_view().height(width).clamp(1, 6),
        }
    }

    fn input_view(&self) -> InputView<'_> {
        let (prompt, placeholder): (Vec<Span<'_>>, Option<&str>) = match &self.pending {
            Some(Pending::Approve { stage: Stage::Edit, .. }) => (vec![Span::styled("edit › ", theme::accent())], None),
            Some(Pending::Approve { stage: Stage::Reason, .. }) => {
                (vec![Span::styled("why not? › ", theme::warn())], Some("optional, tells the agent; Enter to deny"))
            }
            Some(Pending::Approve { stage: Stage::Confirm, .. }) => {
                (vec![Span::styled("critical: type yes to run it › ", theme::bad())], None)
            }
            Some(Pending::Approve { stage: Stage::Choose, .. }) => (vec![], None),
            Some(Pending::Ask { .. }) => (vec![Span::styled("answer › ", theme::agent())], Some("Esc skips the question")),
            None => {
                let arrow = Span::styled(format!("{} ", style::sym_arrow()), theme::agent().add_modifier(Modifier::BOLD));
                let placeholder = if self.busy() {
                    "the agent is working (Ctrl+C stops it)"
                } else if self.session.is_some() {
                    "follow up, or Ctrl+N for a new task"
                } else {
                    "describe a goal, then Enter"
                };
                (vec![arrow], Some(placeholder))
            }
        };
        InputView { prompt, line: &self.line, placeholder, ghost: false }
    }

    pub fn draw(&mut self, f: &mut Frame, area: Rect, focused: bool) -> Option<Position> {
        let mut title = vec![Span::styled(" agent ", theme::agent().add_modifier(Modifier::BOLD))];
        if let Some(s) = &self.session {
            title.push(Span::styled(format!("{s} "), theme::dim()));
        }
        // Waiting on the user while they type in the shell: make it impossible to miss.
        let border = if self.pending.is_some() && !focused { theme::warn().add_modifier(Modifier::BOLD) } else { theme::border(focused) };
        let block = Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).border_style(border).title(Line::from(title));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.height < 4 || inner.width < 8 {
            return None;
        }
        let status_rows = u16::from(self.status.is_some() && self.busy());
        let chip_rows = self.chip_rows(inner.width);
        let chip_height = chip_rows.len() as u16;
        let prompt_rows = self.prompt_rows(inner.width).min(inner.height.saturating_sub(2 + chip_height).max(1));
        let [transcript, status, rule, chips, prompt] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(status_rows),
            Constraint::Length(1),
            Constraint::Length(chip_height),
            Constraint::Length(prompt_rows),
        ])
        .areas(inner);

        self.scroll.render(transcript, f.buffer_mut(), &mut self.offset);
        if self.offset > 0 {
            super::more_below(f, transcript, self.offset);
        }
        if let Some((what, since)) = &self.status
            && status_rows > 0
        {
            let line = Line::from(vec![
                Span::styled(format!("  {} ", spinner(since.elapsed())), theme::agent()),
                Span::raw(what.clone()),
                Span::styled(format!(" {:.1}s", since.elapsed().as_secs_f32()), theme::dim()),
            ]);
            f.render_widget(Paragraph::new(line), status);
        }
        let rule_char = if style::fancy() { "─" } else { "-" };
        f.render_widget(Paragraph::new(Span::styled(rule_char.repeat(rule.width as usize), theme::dim())), rule);
        self.draw_chips(f, chips, chip_rows);

        match &self.pending {
            Some(Pending::Approve { command, assessment, stage, .. }) => {
                let header = Line::from(vec![
                    Span::styled("? ", theme::warn().add_modifier(Modifier::BOLD)),
                    Span::styled(command.clone(), theme::bold()),
                    Span::styled(format!(" [{}]", assessment.risk.as_str()), theme::risk(assessment.risk)),
                ]);
                let [head, rest] = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(prompt);
                f.render_widget(Paragraph::new(header), head);
                if *stage == Stage::Choose {
                    let reason = assessment.reasons.first().cloned().unwrap_or_default();
                    let enter_ok = assessment.risk < Risk::High;
                    let keys = if enter_ok { "[Y]es  [n]o  [e]dit  [a]lways  [q]uit" } else { "[y]es  [N]o  [e]dit  [a]lways  [q]uit" };
                    let body = vec![
                        Line::from(Span::styled(format!("  {reason}"), theme::dim())),
                        Line::from(Span::styled(format!("  {keys}"), theme::warn())),
                    ];
                    f.render_widget(Paragraph::new(body).wrap(Wrap { trim: false }), rest);
                    None
                } else {
                    self.input_view().render(rest, f.buffer_mut()).filter(|_| focused)
                }
            }
            _ => self.input_view().render(prompt, f.buffer_mut()).filter(|_| focused),
        }
    }
}

pub const SLASH_HELP: &str = "\
/provider <claude|codex|ollama[:model]|openai[:model]|script:file>
/model <name>      model for the provider (empty: its default)
/effort <level>    auto, low, medium, high, xhigh, max
/approve <mode>    paranoid, safe, auto, yolo
/verify <cmd>      definition of done for the next new task
/new               start a fresh session (also Ctrl+N)
/stop              stop the agent (also Ctrl+C)
/clear             clear this pane
F2 provider · F3 effort · F4 approvals";
