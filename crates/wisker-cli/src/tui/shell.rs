//! The shell pane (left side of the split): the predictive command line and the output of
//! what it runs.
//!
//! Commands run on a worker thread with their output streamed into the pane, so the
//! agent pane keeps working (and can be talked to) while a build runs. Programs that need
//! the terminal (editors, pagers, `ssh`, anything run with `!`) suspend the split layout
//! and get the real terminal until they exit.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use clap::Parser;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use wisker_agent::state::parse_cd;
use wisker_core::shell::{Flavor, is_interactive, split_words};
use wisker_core::time::format_duration_ms;
use wisker_exec::{ExecResult, ExecSpec, Io, Sink};
use wisker_predict::slm::{SlmContext, SlmWorker};

use super::input::InputView;
use super::scroll::{DEFAULT_CAP, Scrollback};
use super::{Msg, spinner, theme};
use crate::app::App;
use crate::cli::{AgentFlags, Cli, Command};
use crate::editor::{Assist, LineState, NoAssist, Step, add_history, column_rows};
use crate::session::{self, Outcome, ShellAssist, State};
use crate::style;

pub enum ShellMsg {
    /// Live output of the running command.
    Output(String),
    Done(ExecResult),
}

/// Something that needs the real terminal: the split layout steps aside while it runs.
pub enum Attach {
    Shell { cmd: String, private: bool },
    Wisker(Box<Command>),
}

/// What the main loop has to do after a key in the shell pane.
pub enum Action {
    Quit,
    Attach(Attach),
    /// Give a goal to the agent pane.
    Agent {
        goal: String,
        verify: Option<String>,
        cwd: PathBuf,
        flags: Option<AgentFlags>,
    },
    /// Continue a workflow in the agent pane (`@@`, `:resume`). `rev: None` = the agent
    /// pane's current session, else HEAD.
    Resume {
        rev: Option<String>,
        refine: Option<String>,
        fork: Option<String>,
        flags: Option<AgentFlags>,
    },
    Help,
}

enum JobKind {
    Shell,
    /// A wisker subcommand run as a child process; `relearn`: it rewrote the prediction
    /// files, so the in-process model must be reloaded.
    Wisker {
        relearn: bool,
    },
}

struct Job {
    label: String,
    kind: JobKind,
    private: bool,
    interrupt: Arc<AtomicBool>,
    started: Instant,
    handle: Option<JoinHandle<()>>,
}

pub struct ShellPane {
    pub scroll: Scrollback,
    pub offset: usize,
    pub line: LineState,
    pub st: State,
    pub history: Vec<String>,
    kill: String,
    branch: Option<String>,
    slm: Option<SlmWorker>,
    slm_ctx: Option<SlmContext>,
    slm_pending: Option<u64>,
    top: f32,
    debounce: Duration,
    last_edit: Instant,
    idle_fired: bool,
    job: Option<Job>,
    /// Inner width at the last draw (for listing completions).
    width: u16,
}

impl ShellPane {
    pub fn new(app: &mut App) -> anyhow::Result<Self> {
        let st = State::new(std::env::current_dir()?);
        let history = wisker_predict::history::recent_commands(&app.paths.history_file(), 2000);
        let slm = if app.cfg.predict.enabled { wisker_predict::slm::from_config(&app.cfg.predict).map(SlmWorker::spawn) } else { None };
        let mut pane = Self {
            scroll: Scrollback::new(DEFAULT_CAP),
            offset: 0,
            line: LineState::default(),
            st,
            history,
            kill: String::new(),
            branch: None,
            slm,
            slm_ctx: None,
            slm_pending: None,
            top: 0.0,
            debounce: Duration::from_millis(app.cfg.predict.debounce_ms.max(10)),
            last_edit: Instant::now(),
            idle_fired: false,
            job: None,
            width: 80,
        };
        pane.scroll.colors = theme::colors();
        pane.banner(app);
        pane.settle(app);
        Ok(pane)
    }

    fn banner(&mut self, app: &mut App) {
        let learned = if app.cfg.predict.enabled { app.predictor().map(|p| p.model.stats().commands).unwrap_or(0) } else { 0 };
        let slm =
            if app.cfg.predict.slm != "off" { format!(" + {} {}", app.cfg.predict.slm, app.cfg.predict.slm_model) } else { String::new() };
        let d = style::sym_dot();
        self.scroll.push(Line::from(vec![
            Span::styled("wisker ", theme::bold()),
            Span::styled(env!("CARGO_PKG_VERSION"), theme::dim()),
            Span::styled(format!(" {d} {} {d} {learned} commands learned{slm}", app.shell.name()), theme::dim()),
        ]));
        self.scroll.push_str(&format!("Tab accept {d} Esc dismiss {d} @ goal or Ctrl+G: agent {d} :help"), theme::dim());
        self.scroll.push(Line::default());
    }

    pub fn busy(&self) -> bool {
        self.job.is_some()
    }

    pub fn note(&mut self, text: &str, style_: Style) {
        self.scroll.push_str(text, style_);
        self.offset = 0;
    }

    /// Run `f` with the line, its history, the kill ring and the prediction assist.
    fn with_assist<R>(&mut self, app: &mut App, f: impl FnOnce(&mut LineState, &[String], &mut String, &mut dyn Assist) -> R) -> R {
        let Self { line, history, kill, st, slm, slm_ctx, slm_pending, top, debounce, .. } = self;
        if !app.cfg.predict.enabled {
            return f(line, history, kill, &mut NoAssist);
        }
        let slm_score = app.cfg.predict.slm_override_below;
        let cwd = st.cwd.to_string_lossy().into_owned();
        let Ok(predictor) = app.predictor() else { return f(line, history, kill, &mut NoAssist) };
        let mut assist = ShellAssist {
            predictor,
            cwd: &cwd,
            last: st.last.as_ref(),
            project: &st.project,
            slm: slm.as_mut(),
            slm_ctx: slm_ctx.as_ref(),
            debounce: *debounce,
            slm_score,
            pending: *slm_pending,
            top: *top,
        };
        let r = f(line, history, kill, &mut assist);
        *slm_pending = assist.pending;
        *top = assist.top;
        r
    }

    /// After the directory or the last command changed: refresh the prompt and predictions.
    fn settle(&mut self, app: &mut App) {
        self.branch = session::git_branch(&self.st.cwd);
        if self.slm.is_some() {
            self.slm_ctx = Some(session::slm_context(app, &self.st));
        }
        self.with_assist(app, |l, _, _, a| l.refresh(a));
        self.last_edit = Instant::now();
        self.idle_fired = false;
    }

    /// The agent changed things (files, branches): look again.
    pub fn after_agent(&mut self, app: &mut App) {
        self.st.project = wisker_core::context::detect_project(&self.st.cwd);
        self.settle(app);
    }

    pub fn prompt(&self) -> Vec<Span<'static>> {
        let ok = self.st.last.as_ref().is_none_or(|l| l.exit == Some(0) || l.interrupted);
        let mut v = vec![Span::styled(session::short_dir(&self.st.cwd), theme::accent().add_modifier(Modifier::BOLD))];
        if let Some(b) = &self.branch {
            v.push(Span::styled(format!(" {b}"), theme::agent()));
        }
        v.push(Span::styled(format!(" {} ", style::sym_arrow()), if ok { theme::ok() } else { theme::bad() }));
        v
    }

    fn echo(&mut self, text: &str, suffix: Option<Span<'static>>) {
        let mut spans = self.prompt();
        spans.push(Span::styled(text.to_string(), theme::bold()));
        spans.extend(suffix);
        self.scroll.push(Line::from(spans));
        self.offset = 0;
    }

    // ---- predictions while idle ----------------------------------------------------

    /// SLM debounce and polling; returns whether a suggestion appeared.
    pub fn tick(&mut self, app: &mut App) -> bool {
        if self.slm.is_none() || !app.cfg.predict.enabled {
            return false;
        }
        if !self.idle_fired && self.last_edit.elapsed() >= self.debounce {
            self.idle_fired = true;
            if self.line.idle_ready() {
                let buf = self.line.buf.clone();
                self.with_assist(app, |_, _, _, a| a.idle(&buf));
            }
        }
        if self.slm_pending.is_some() {
            let buf = self.line.buf.clone();
            if let Some(c) = self.with_assist(app, |_, _, _, a| a.poll(&buf)) {
                return self.line.offer(c);
            }
        }
        false
    }

    /// How long the main loop may sleep before [`ShellPane::tick`] has work.
    pub fn timeout(&self) -> Duration {
        if self.slm.is_none() {
            Duration::from_secs(1)
        } else if !self.idle_fired {
            self.debounce.saturating_sub(self.last_edit.elapsed())
        } else if self.slm_pending.is_some() {
            Duration::from_millis(15)
        } else {
            Duration::from_secs(1)
        }
    }

    // ---- input ---------------------------------------------------------------------------

    pub fn paste(&mut self, app: &mut App, text: &str) {
        self.with_assist(app, |l, _, _, a| l.paste(text, a));
        self.last_edit = Instant::now();
        self.idle_fired = false;
    }

    pub fn key(&mut self, key: KeyEvent, app: &mut App, tx: &Sender<Msg>) -> Option<Action> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) && self.busy() {
            if let Some(j) = &self.job {
                j.interrupt.store(true, Ordering::Relaxed);
            }
            return None;
        }
        let step = self.with_assist(app, |l, h, k, a| l.key(key, h, k, a));
        match step {
            Step::Continue { edited } => {
                if edited {
                    self.last_edit = Instant::now();
                    self.idle_fired = false;
                }
                None
            }
            Step::Submit(text) => self.submit(text, app, tx),
            Step::Agent(buf) => {
                let goal = buf.trim().trim_start_matches('@').trim().to_string();
                let cwd = self.st.cwd.clone();
                if !goal.is_empty() {
                    self.line.set("");
                    return Some(Action::Agent { goal, verify: None, cwd, flags: None });
                }
                match self.st.fix_last_failure_goal() {
                    Some((goal, verify)) => Some(Action::Agent { goal, verify: Some(verify), cwd, flags: None }),
                    None => {
                        self.note(
                            "Ctrl+G hands a goal to the agent: type the goal first, or press it right after a failed command",
                            theme::dim(),
                        );
                        None
                    }
                }
            }
            Step::Interrupt => {
                let text = self.line.buf.clone();
                self.echo(&text, Some(Span::styled("^C", theme::dim())));
                self.line.set("");
                self.with_assist(app, |l, _, _, a| l.refresh(a));
                None
            }
            Step::Eof => Some(Action::Quit),
            Step::ClearScreen => {
                self.scroll.clear();
                self.offset = 0;
                None
            }
            Step::Completions(names) => {
                for row in column_rows(&names, self.width.max(10) as usize) {
                    self.scroll.push(Line::from(Span::styled(row, theme::dim())));
                }
                self.offset = 0;
                None
            }
        }
    }

    fn submit(&mut self, text: String, app: &mut App, tx: &Sender<Msg>) -> Option<Action> {
        let trimmed = text.trim().to_string();
        let to_agent = trimmed.starts_with('@');
        if self.busy() && !trimmed.is_empty() && !to_agent {
            // Keep the line: it runs once the current command is done.
            self.note(
                &format!("{} is still running: Ctrl+C stops it", self.job.as_ref().map_or("a command", |j| j.label.as_str())),
                theme::warn(),
            );
            return None;
        }
        self.echo(&text, None);
        add_history(&mut self.history, &text);
        self.line.set("");
        let action = self.handle_line(&text, app, tx);
        if !self.busy() {
            self.settle(app);
        }
        action
    }

    fn handle_line(&mut self, line: &str, app: &mut App, tx: &Sender<Msg>) -> Option<Action> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return None;
        }
        let private = line.starts_with(' ') && app.cfg.record.ignore_space_prefixed;
        if let Some(rest) = trimmed.strip_prefix("@@") {
            let refine = Some(rest.trim().to_string()).filter(|r| !r.is_empty());
            return Some(Action::Resume { rev: None, refine, fork: None, flags: None });
        }
        if let Some(goal) = trimmed.strip_prefix('@') {
            if goal.trim().is_empty() {
                self.note("usage: @ <goal>   e.g. @ make the tests pass", theme::dim());
                return None;
            }
            return Some(Action::Agent { goal: goal.trim().to_string(), verify: None, cwd: self.st.cwd.clone(), flags: None });
        }
        if let Some(rest) = trimmed.strip_prefix(':') {
            return self.wisker_command(rest.trim(), app, tx);
        }
        match trimmed {
            "exit" | "quit" | "logout" => return Some(Action::Quit),
            "clear" | "cls" | "Clear-Host" => {
                self.scroll.clear();
                self.offset = 0;
                return None;
            }
            "history" | "h" => {
                let n = self.history.len();
                let rows: Vec<Line<'static>> = self
                    .history
                    .iter()
                    .enumerate()
                    .skip(n.saturating_sub(30))
                    .map(|(i, h)| Line::from(vec![Span::styled(format!("{:>5} ", i + 1), theme::dim()), Span::raw(h.clone())]))
                    .collect();
                rows.into_iter().for_each(|l| self.scroll.push(l));
                return None;
            }
            _ => {}
        }
        if session::env_builtin(app, trimmed) {
            return None;
        }
        let cd_line = match trimmed.get(..6) {
            Some(p) if p.eq_ignore_ascii_case("cd /d ") => format!("cd {}", &trimmed[6..]),
            _ => trimmed.to_string(),
        };
        if let Some(target) = parse_cd(&cd_line) {
            match session::change_dir(app, &mut self.st, &target, trimmed, private) {
                Ok(Some(dir)) => self.note(&dir, Style::default()),
                Ok(None) => {}
                Err(msg) => self.note(&msg, theme::bad()),
            }
            return None;
        }
        if let Some(rest) = trimmed.strip_prefix('!')
            && !rest.trim().is_empty()
        {
            return Some(Action::Attach(Attach::Shell { cmd: rest.trim().to_string(), private }));
        }
        if needs_terminal(trimmed, &app.cfg.shell.interactive) {
            return Some(Action::Attach(Attach::Shell { cmd: trimmed.to_string(), private }));
        }
        self.spawn(app, tx, trimmed.to_string(), None, JobKind::Shell, private);
        None
    }

    fn wisker_command(&mut self, rest: &str, app: &mut App, tx: &Sender<Msg>) -> Option<Action> {
        if rest.is_empty() || rest == "help" || rest == "?" {
            return Some(Action::Help);
        }
        let Some(words) = split_words(rest, app.shell.flavor == Flavor::Posix) else {
            self.note("unbalanced quotes", theme::bad());
            return None;
        };
        let cli = match Cli::try_parse_from(std::iter::once("wisker".to_string()).chain(words.iter().cloned())) {
            Ok(cli) => cli,
            Err(e) => {
                self.note(e.render().to_string().trim_end(), Style::default());
                return None;
            }
        };
        let cwd = self.st.cwd.clone();
        let relearn = matches!(cli.command, Some(Command::Forget { .. } | Command::Relearn | Command::ImportHistory { .. }));
        match cli.command {
            None => {
                self.note("already in the interactive terminal", theme::dim());
                None
            }
            Some(Command::Do { goal, verify, dir, agent }) => {
                let cwd = dir.map(|d| if d.is_absolute() { d } else { cwd.join(d) }).unwrap_or(cwd);
                Some(Action::Agent { goal: goal.join(" "), verify, cwd, flags: Some(agent) })
            }
            Some(c @ Command::Resume { .. }) if plain_replay(app, &c) => Some(Action::Attach(Attach::Wisker(Box::new(c)))),
            Some(Command::Resume { rev, refine, fork, agent }) => {
                Some(Action::Resume { rev: Some(rev.unwrap_or_else(|| "HEAD".into())), refine, fork, flags: Some(agent) })
            }
            // These may ask before they act: give them the terminal.
            Some(c @ (Command::Replay { dry_run: false, .. } | Command::Restore { yes: false, .. })) => {
                Some(Action::Attach(Attach::Wisker(Box::new(c))))
            }
            Some(_) => {
                let program = match std::env::current_exe() {
                    Ok(exe) => exe,
                    Err(e) => {
                        self.note(&format!("wisker: cannot find its own executable: {e}"), theme::bad());
                        return None;
                    }
                };
                let mut args = Vec::new();
                if cli.home.is_none() {
                    args.push("--home".to_string());
                    args.push(app.paths.home().to_string_lossy().into_owned());
                }
                if !theme::colors() && !cli.no_color {
                    args.push("--no-color".into());
                }
                args.extend(words);
                self.spawn(app, tx, format!(":{rest}"), Some((program, args)), JobKind::Wisker { relearn }, true);
                None
            }
        }
    }

    // ---- running -------------------------------------------------------------------------

    fn spawn(&mut self, app: &App, tx: &Sender<Msg>, label: String, program: Option<(PathBuf, Vec<String>)>, kind: JobKind, private: bool) {
        let interrupt = Arc::new(AtomicBool::new(false));
        let (flag, tx) = (interrupt.clone(), tx.clone());
        let (cwd, shell, env, tail) = (self.st.cwd.clone(), app.shell.clone(), app.env.clone(), app.cfg.record.output_tail_bytes);
        let command = label.clone();
        let spawned = std::thread::Builder::new().name("wisker-shell".into()).spawn(move || {
            let out = tx.clone();
            let sink: Sink = Arc::new(move |s: &str| {
                let _ = out.send(Msg::Shell(ShellMsg::Output(s.to_string())));
            });
            let mut spec = ExecSpec::new(&command, &cwd, &shell);
            spec.env = &env;
            spec.io = Io::Tee;
            // The pane owns the keyboard: commands get no stdin, their own process group
            // (Ctrl+C here kills the tree) and, on Windows, no console to draw on.
            spec.stdin_null = true;
            spec.isolate = true;
            spec.no_console = true;
            spec.sink = Some(sink);
            spec.tail_bytes = tail;
            spec.interrupt = Some(&flag);
            if let Some((exe, args)) = &program {
                spec.program = Some((exe.as_path(), args.as_slice()));
            }
            let r = wisker_exec::run(&spec);
            let _ = tx.send(Msg::Shell(ShellMsg::Done(r)));
        });
        match spawned {
            Ok(handle) => self.job = Some(Job { label, kind, private, interrupt, started: Instant::now(), handle: Some(handle) }),
            Err(e) => self.note(&format!("wisker: cannot start a worker thread: {e}"), theme::bad()),
        }
    }

    pub fn output(&mut self, text: &str) {
        self.scroll.feed(text);
    }

    pub fn finished(&mut self, app: &mut App, r: ExecResult) {
        self.scroll.end_stream();
        let Some(mut job) = self.job.take() else { return };
        if let Some(h) = job.handle.take() {
            let _ = h.join();
        }
        if let Some(e) = &r.spawn_error {
            self.note(&format!("wisker: {e}"), theme::bad());
        }
        match job.kind {
            JobKind::Wisker { relearn } => {
                if relearn
                    && r.success()
                    && let Err(e) = app.rebuild_predictor()
                {
                    self.note(&format!("wisker: reloading predictions: {e:#}"), theme::warn());
                }
                if !r.success() && r.spawn_error.is_none() {
                    self.status_line(&r, r.exit_code.is_some_and(|c| c != 0));
                }
            }
            JobKind::Shell => {
                let ctrl_c = job.interrupt.load(Ordering::Relaxed);
                let out = session::after_command(app, &mut self.st, &job.label, &r, ctrl_c, job.private);
                self.report(&r, &out);
            }
        }
        self.settle(app);
    }

    /// A command that ran with the terminal attached.
    pub fn attached_done(&mut self, app: &mut App, cmd: &str, private: bool, r: &ExecResult, ctrl_c: bool) {
        if let Some(e) = &r.spawn_error {
            self.note(&format!("wisker: {e}"), theme::bad());
        }
        let out = session::after_command(app, &mut self.st, cmd, r, ctrl_c, private);
        if !out.failed && !out.interrupted {
            self.status_line(r, false);
        }
        self.report(r, &out);
        self.settle(app);
    }

    fn status_line(&mut self, r: &ExecResult, failed: bool) {
        let took = format_duration_ms(r.duration.as_millis() as u64);
        let code = r.exit_code.map_or("?".into(), |c| c.to_string());
        let d = style::sym_dot();
        if failed {
            self.note(&format!("{} exit {code} {d} {took}", style::sym_fail()), theme::bad());
        } else {
            self.note(&format!("{} exit {code} {d} {took}", style::sym_ok()), theme::dim());
        }
    }

    fn report(&mut self, r: &ExecResult, out: &Outcome) {
        let ms = r.duration.as_millis() as u64;
        if out.interrupted {
            self.note(&format!("^C {} {}", style::sym_dot(), format_duration_ms(ms)), theme::dim());
        } else if out.failed || ms >= 5_000 {
            self.status_line(r, out.failed);
        }
        if let Some(w) = &out.warning {
            self.note(&format!("wisker: {w}"), theme::warn());
        }
        if out.failed {
            let d = style::sym_dot();
            let hint = Span::styled(format!("  {} ", style::sym_hint()), theme::warn());
            let line = match &out.fix {
                Some((fix, rule)) => Line::from(vec![
                    hint,
                    Span::styled(fix.clone(), theme::bold()),
                    Span::styled(format!(" ({rule}) {d} Tab accepts {d} Ctrl+G lets the agent fix it"), theme::dim()),
                ]),
                None => Line::from(vec![hint, Span::styled("Ctrl+G lets the agent diagnose and fix this", theme::dim())]),
            };
            self.scroll.push(line);
        }
    }

    /// Stop the running command and wait (bounded) for it.
    pub fn shutdown(&mut self) {
        if let Some(mut j) = self.job.take() {
            j.interrupt.store(true, Ordering::Relaxed);
            if let Some(h) = j.handle.take() {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !h.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    // ---- drawing -------------------------------------------------------------------------

    pub fn draw(&mut self, f: &mut Frame, area: Rect, focused: bool, shell_name: &str) -> Option<Position> {
        let mut title = vec![
            Span::styled(" shell ", theme::accent().add_modifier(Modifier::BOLD)),
            Span::styled(format!("{shell_name} "), theme::dim()),
        ];
        if let Some(b) = self.st.manual_branch() {
            title.push(Span::styled(format!("{} {b} ", style::sym_dot()), theme::dim()));
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(theme::border(focused))
            .title(Line::from(title));
        let inner = block.inner(area);
        f.render_widget(block, area);
        if inner.height < 2 || inner.width < 4 {
            return None;
        }
        self.width = inner.width;
        let view = InputView { prompt: self.prompt(), line: &self.line, placeholder: None, ghost: true };
        let input_rows = view.height(inner.width).clamp(1, 6).min(inner.height.saturating_sub(1).max(1));
        let status_rows = u16::from(self.busy() && inner.height > input_rows + 2);
        let [out, status, input] =
            Layout::vertical([Constraint::Min(1), Constraint::Length(status_rows), Constraint::Length(input_rows)]).areas(inner);
        self.scroll.render(out, f.buffer_mut(), &mut self.offset);
        if self.offset > 0 {
            super::more_below(f, out, self.offset);
        }
        if let Some(j) = &self.job
            && status_rows > 0
        {
            let since = j.started.elapsed();
            let line = Line::from(vec![
                Span::styled(format!("{} ", spinner(since)), theme::accent()),
                Span::raw(wisker_core::text::one_line(&j.label, inner.width.saturating_sub(24) as usize)),
                Span::styled(format!(" {:.1}s {} Ctrl+C stops it", since.as_secs_f32(), style::sym_dot()), theme::dim()),
            ]);
            f.render_widget(Paragraph::new(line), status);
        }
        let view = InputView { prompt: self.prompt(), line: &self.line, placeholder: None, ghost: true };
        view.render(input, f.buffer_mut()).filter(|_| focused)
    }
}

/// Programs that need the real terminal (configured interactive commands, privilege
/// prompts).
fn needs_terminal(cmd: &str, configured: &[String]) -> bool {
    if is_interactive(cmd, configured) {
        return true;
    }
    let head = wisker_predict::heads::head_of(cmd);
    let program = head.split_whitespace().next().unwrap_or("");
    matches!(program, "sudo" | "su" | "doas" | "passwd" | "runas" | "gsudo" | "gpg" | "login")
}

/// `:resume` of a replay with nothing to change continues the replay engine, which
/// prompts on the terminal.
fn plain_replay(app: &mut App, c: &Command) -> bool {
    let Command::Resume { rev, refine: None, fork: None, .. } = c else { return false };
    let rev = rev.as_deref().unwrap_or("HEAD");
    let Ok(store) = app.store() else { return false };
    let branch = match rev {
        "HEAD" | "@" => store.refs().ok().and_then(|r| r.head),
        _ => store.find_branch(rev).ok().flatten(),
    };
    branch.is_some_and(|b| wisker_replay::engine::is_plain_replay(store, &b).unwrap_or(false))
}
