//! The split layout: the terminal divided vertically into a shell pane (left) and an agent
//! pane (right) with its own prompt and provider / effort / approval selectors.
//!
//! Threads: one reads the keyboard and mouse, one runs the shell's current command, one
//! runs the agent, short-lived ones probe providers. All of them report on a single
//! channel; this thread owns the state and draws, only when something changed and at
//! most once per frame, however fast output arrives.

mod agent;
mod input;
mod scroll;
mod shell;
mod theme;

use std::collections::HashSet;
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::{Frame, Terminal};

use wisker_core::Effort;
use wisker_exec::{ExecSpec, Io};

use crate::app::App;
use crate::style;
use agent::{AgentMsg, AgentPane, Chip};
use shell::{Attach, ShellMsg, ShellPane};

/// Everything the UI thread reacts to.
pub enum Msg {
    Input(Event),
    Shell(ShellMsg),
    Agent(AgentMsg),
    /// Provider spec, available.
    Probe(String, bool),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Focus {
    Shell,
    Agent,
}

/// Shell pane widths (percent) cycled by F5.
const SPLITS: [u16; 4] = [35, 45, 55, 65];
const FRAME: Duration = Duration::from_millis(16);
const MIN_W: u16 = 50;
const MIN_H: u16 = 10;

pub const HELP: &str = "\
Split layout: shell on the left, agent on the right.

  Ctrl+O / F6        switch pane (or click it)
  F2 / F3 / F4       agent provider / effort / approvals (or click the chips)
  F5                 resize the split
  PgUp / PgDn        scroll the focused pane (Shift+Up/Down: one line, mouse wheel)
  Ctrl+D             quit (on an empty line)

Shell pane
  Tab / Right / End  accept the suggestion       Alt+F / Ctrl+Right  accept one word
  Shift+Tab          next suggestion             Esc / Ctrl+K        dismiss (wisker learns)
  Up / Down          history matching the typed prefix; Ctrl+R searches it
  Ctrl+G             the agent fixes the last failed command (or takes the typed goal)
  @ <goal>, @@       hand a goal to the agent, continue its workflow
  !<command>         run with the real terminal (editors, ssh, prompts)
  :<subcommand>      any wisker subcommand, e.g. :sessions, :log, :replay <recipe>
  Ctrl+C             stop the running command

Agent pane
  Enter              start a task; later lines follow up in the same session
  Ctrl+N             new task        Ctrl+C  stop the agent
  y / n / e / a / q  approve, deny, edit, always allow, quit (when it asks)
  /provider /model /effort /approve /verify /new /clear   settings and actions";

/// Run the split layout until the user quits.
pub fn run(app: &mut App) -> Result<i32> {
    theme::set_colors(style::enabled());
    let mouse = app.cfg.ui.mouse;
    let (tx, rx) = mpsc::channel();
    let mut ui = Tui::new(app, tx.clone())?;
    install_panic_hook();
    let screen = Screen::enter(mouse)?;
    let mut term = Terminal::new(CrosstermBackend::new(io::stdout()))?;
    term.clear()?;
    let input = InputThread::spawn(tx.clone());
    ui.probe_providers();

    let mut dirty = true;
    let mut last_draw = Instant::now() - FRAME;
    loop {
        if dirty && last_draw.elapsed() >= FRAME {
            term.draw(|f| ui.draw(f))?;
            dirty = false;
            last_draw = Instant::now();
        }
        let mut timeout = ui.timeout();
        if dirty {
            timeout = timeout.min(FRAME.saturating_sub(last_draw.elapsed()));
        }
        match rx.recv_timeout(timeout) {
            Ok(m) => {
                dirty |= ui.on_msg(m);
                // Take whatever else is queued (a burst of output) before drawing once.
                for _ in 0..4096 {
                    if ui.quit || ui.attach.is_some() {
                        break;
                    }
                    match rx.try_recv() {
                        Ok(m) => dirty |= ui.on_msg(m),
                        Err(_) => break,
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        dirty |= ui.tick();
        if ui.quit {
            break;
        }
        if let Some(a) = ui.attach.take() {
            input.pause();
            screen.leave();
            ui.run_attached(a);
            screen.resume()?;
            term.clear()?;
            input.resume();
            dirty = true;
        }
    }
    ui.shutdown();
    input.stop();
    drop(screen);
    let _ = term.show_cursor();
    Ok(0)
}

// ---- terminal --------------------------------------------------------------------------

/// Raw mode, the alternate screen, mouse capture and bracketed paste, undone on drop.
struct Screen {
    mouse: bool,
}

impl Screen {
    fn enter(mouse: bool) -> io::Result<Self> {
        let s = Self { mouse };
        s.resume()?;
        Ok(s)
    }

    fn resume(&self) -> io::Result<()> {
        terminal::enable_raw_mode()?;
        let mut out = io::stdout();
        execute!(out, EnterAlternateScreen)?;
        if self.mouse {
            let _ = execute!(out, EnableMouseCapture);
        }
        let _ = execute!(out, EnableBracketedPaste);
        Ok(())
    }

    fn leave(&self) {
        restore_terminal(self.mouse);
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.leave();
    }
}

fn restore_terminal(mouse: bool) {
    let mut out = io::stdout();
    let _ = execute!(out, DisableBracketedPaste);
    if mouse {
        let _ = execute!(out, DisableMouseCapture);
    }
    let _ = execute!(out, LeaveAlternateScreen, crossterm::cursor::Show);
    let _ = terminal::disable_raw_mode();
    let _ = out.flush();
}

/// A panic must not leave the terminal in raw mode on the alternate screen.
fn install_panic_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal(true);
        prev(info);
    }));
}

/// Reads terminal events on its own thread. It can be parked so an attached program gets
/// the keyboard to itself.
struct InputThread {
    paused: Arc<AtomicBool>,
    parked: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl InputThread {
    fn spawn(tx: Sender<Msg>) -> Self {
        let paused = Arc::new(AtomicBool::new(false));
        let parked = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let (p, k, s) = (paused.clone(), parked.clone(), stop.clone());
        let handle = std::thread::Builder::new()
            .name("wisker-input".into())
            .spawn(move || {
                while !s.load(Ordering::Relaxed) {
                    if p.load(Ordering::SeqCst) {
                        k.store(true, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    match event::poll(Duration::from_millis(50)) {
                        Ok(true) => match event::read() {
                            Ok(ev) => {
                                if tx.send(Msg::Input(ev)).is_err() {
                                    break;
                                }
                            }
                            Err(_) => std::thread::sleep(Duration::from_millis(50)),
                        },
                        Ok(false) => {}
                        Err(_) => std::thread::sleep(Duration::from_millis(50)),
                    }
                }
            })
            .ok();
        Self { paused, parked, stop, handle }
    }

    /// Stop reading and wait until the thread is out of `poll`/`read`.
    fn pause(&self) {
        self.parked.store(false, Ordering::SeqCst);
        self.paused.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_millis(500);
        while !self.parked.load(Ordering::SeqCst) && Instant::now() < deadline && self.handle.is_some() {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn resume(&self) {
        self.paused.store(false, Ordering::SeqCst);
    }

    fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let deadline = Instant::now() + Duration::from_millis(200);
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

// ---- shared drawing helpers ----------------------------------------------------------------

pub(crate) fn spinner(elapsed: Duration) -> &'static str {
    const FANCY: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    const PLAIN: [&str; 4] = ["|", "/", "-", "\\"];
    let i = (elapsed.as_millis() / 100) as usize;
    if style::fancy() { FANCY[i % FANCY.len()] } else { PLAIN[i % PLAIN.len()] }
}

/// "There is more below" marker for a pane scrolled up by `offset` rows.
pub(crate) fn more_below(f: &mut Frame, area: Rect, offset: usize) {
    let text = format!(" {} {offset} ", if style::fancy() { "↓" } else { "v" });
    let w = style::width(&text) as u16;
    if w >= area.width || area.height == 0 {
        return;
    }
    let r = Rect::new(area.right() - w, area.bottom() - 1, w, 1);
    f.render_widget(Paragraph::new(Span::styled(text, theme::accent().add_modifier(Modifier::REVERSED))), r);
}

// ---- the application -------------------------------------------------------------------------

struct Tui<'a> {
    app: &'a mut App,
    tx: Sender<Msg>,
    shell: ShellPane,
    agent: AgentPane,
    focus: Focus,
    split: u16,
    /// Pane areas at the last draw (mouse hit-testing, page size).
    areas: [Rect; 2],
    quit: bool,
    /// Ctrl+D while work is running asks for a second press.
    quit_armed: Option<Instant>,
    attach: Option<Attach>,
    probing: HashSet<String>,
    /// Last animation frame (spinners).
    animated: Instant,
}

impl<'a> Tui<'a> {
    fn new(app: &'a mut App, tx: Sender<Msg>) -> Result<Self> {
        let shell = ShellPane::new(app)?;
        let agent = AgentPane::new(&app.cfg);
        let split = app.cfg.ui.split_percent.clamp(20, 80);
        Ok(Self {
            app,
            tx,
            shell,
            agent,
            focus: Focus::Shell,
            split,
            areas: [Rect::default(); 2],
            quit: false,
            quit_armed: None,
            attach: None,
            probing: HashSet::new(),
            animated: Instant::now(),
        })
    }

    /// Check (in the background) which providers are installed / reachable.
    fn probe_providers(&mut self) {
        for spec in self.agent.providers.clone() {
            self.probe(spec);
        }
    }

    fn probe(&mut self, spec: String) {
        if self.agent.probes.contains_key(&spec) || !self.probing.insert(spec.clone()) {
            return;
        }
        let (cfg, paths, tx) = (self.app.cfg.clone(), self.app.paths.clone(), self.tx.clone());
        let _ = std::thread::Builder::new().name("wisker-probe".into()).spawn(move || {
            let ok = wisker_agent::create_backend(&spec, &cfg, &paths, None, Effort::Auto).and_then(|b| b.check()).is_ok();
            let _ = tx.send(Msg::Probe(spec, ok));
        });
    }

    fn busy(&self) -> bool {
        self.shell.busy() || self.agent.busy()
    }

    fn timeout(&self) -> Duration {
        let mut t = self.shell.timeout();
        if self.busy() {
            t = t.min(Duration::from_millis(100));
        }
        if self.quit_armed.is_some() {
            t = t.min(Duration::from_millis(500));
        }
        t
    }

    /// Periodic work; returns whether to redraw.
    fn tick(&mut self) -> bool {
        let mut dirty = self.shell.tick(self.app);
        if self.busy() && self.animated.elapsed() >= Duration::from_millis(100) {
            self.animated = Instant::now();
            dirty = true;
        }
        if self.quit_armed.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
            self.quit_armed = None;
            dirty = true;
        }
        dirty
    }

    fn on_msg(&mut self, m: Msg) -> bool {
        match m {
            Msg::Input(ev) => return self.on_event(ev),
            Msg::Shell(ShellMsg::Output(text)) => self.shell.output(&text),
            Msg::Shell(ShellMsg::Done(r)) => self.shell.finished(self.app, r),
            Msg::Agent(m) => {
                if let Some(done) = self.agent.on_msg(m) {
                    self.app.learn(&done.executed, &done.cwd, "agent");
                    self.shell.after_agent(self.app);
                }
            }
            Msg::Probe(spec, ok) => {
                self.probing.remove(&spec);
                self.agent.probes.insert(spec, ok);
            }
        }
        true
    }

    fn on_event(&mut self, ev: Event) -> bool {
        match ev {
            Event::Key(k) if k.kind != KeyEventKind::Release => self.on_key(k),
            Event::Paste(text) => match self.focus {
                Focus::Shell => self.shell.paste(self.app, &text),
                Focus::Agent => self.agent.line.paste(&text, &mut crate::editor::NoAssist),
            },
            Event::Mouse(m) => return self.on_mouse(m),
            Event::Resize(..) => {}
            _ => return false,
        }
        true
    }

    fn page(&self) -> usize {
        let i = usize::from(self.focus == Focus::Agent);
        (self.areas[i].height.saturating_sub(4) / 2).max(1) as usize
    }

    fn scroll_focused(&mut self, up: bool, rows: usize) {
        let offset = match self.focus {
            Focus::Shell => &mut self.shell.offset,
            Focus::Agent => &mut self.agent.offset,
        };
        *offset = if up { offset.saturating_add(rows) } else { offset.saturating_sub(rows) };
    }

    fn on_key(&mut self, k: KeyEvent) {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let shift = k.modifiers.contains(KeyModifiers::SHIFT);
        match k.code {
            KeyCode::Char('o') if ctrl => self.toggle_focus(),
            KeyCode::F(6) => self.toggle_focus(),
            KeyCode::F(1) => self.help(),
            KeyCode::F(2) => self.cycle(Chip::Provider),
            KeyCode::F(3) => self.cycle(Chip::Effort),
            KeyCode::F(4) => self.cycle(Chip::Approval),
            KeyCode::F(5) => {
                let i = SPLITS.iter().position(|s| *s >= self.split).map_or(0, |i| (i + 1) % SPLITS.len());
                self.split = SPLITS[i];
            }
            KeyCode::PageUp => self.scroll_focused(true, self.page()),
            KeyCode::PageDown => self.scroll_focused(false, self.page()),
            KeyCode::Up if shift => self.scroll_focused(true, 1),
            KeyCode::Down if shift => self.scroll_focused(false, 1),
            _ => match self.focus {
                Focus::Shell => {
                    if let Some(a) = self.shell.key(k, self.app, &self.tx) {
                        self.shell_action(a);
                    }
                }
                Focus::Agent => {
                    let cwd = self.shell.st.cwd.clone();
                    if let Some(agent::Action::Quit) = self.agent.key(k, self.app, &self.tx, cwd) {
                        self.request_quit();
                    }
                    if !self.agent.probes.contains_key(&self.agent.provider) {
                        self.probe(self.agent.provider.clone());
                    }
                }
            },
        }
    }

    fn toggle_focus(&mut self) {
        self.focus = if self.focus == Focus::Shell { Focus::Agent } else { Focus::Shell };
    }

    fn cycle(&mut self, chip: Chip) {
        self.agent.cycle(chip);
        if chip == Chip::Provider {
            self.probe(self.agent.provider.clone());
        }
    }

    fn help(&mut self) {
        let pane = match self.focus {
            Focus::Shell => &mut self.shell.scroll,
            Focus::Agent => &mut self.agent.scroll,
        };
        pane.push_str(HELP, theme::dim());
        self.shell.offset = 0;
        self.agent.offset = 0;
    }

    fn shell_action(&mut self, a: shell::Action) {
        match a {
            shell::Action::Quit => self.request_quit(),
            shell::Action::Attach(a) => self.attach = Some(a),
            shell::Action::Help => self.help(),
            shell::Action::Agent { goal, verify, cwd, flags } => {
                if let Some(f) = &flags {
                    self.agent.apply_flags(f);
                }
                self.agent.ask_agent(self.app, &self.tx, &goal, cwd, verify, true);
                self.focus = Focus::Agent;
            }
            shell::Action::Resume { rev, refine, fork, flags } => {
                if let Some(f) = &flags {
                    self.agent.apply_flags(f);
                }
                self.agent.resume(self.app, &self.tx, rev, refine, fork);
                self.focus = Focus::Agent;
            }
        }
    }

    fn request_quit(&mut self) {
        if self.busy() && self.quit_armed.is_none() {
            self.quit_armed = Some(Instant::now());
            return;
        }
        self.quit = true;
    }

    fn on_mouse(&mut self, m: MouseEvent) -> bool {
        let at = Position::new(m.column, m.row);
        let pane = self.areas.iter().position(|r| r.contains(at));
        match m.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = m.kind == MouseEventKind::ScrollUp;
                let offset = match pane {
                    Some(0) => &mut self.shell.offset,
                    Some(_) => &mut self.agent.offset,
                    None => return false,
                };
                *offset = if up { offset.saturating_add(3) } else { offset.saturating_sub(3) };
                true
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(chip) = self.agent.chips.iter().find(|(r, _)| r.contains(at)).map(|(_, c)| *c) {
                    self.cycle(chip);
                    return true;
                }
                match pane {
                    Some(0) => self.focus = Focus::Shell,
                    Some(_) => self.focus = Focus::Agent,
                    None => return false,
                }
                true
            }
            _ => false,
        }
    }

    /// Run something with the real terminal (the caller has already stepped aside).
    fn run_attached(&mut self, a: Attach) {
        let mut out = io::stdout();
        match a {
            Attach::Shell { cmd, private } => {
                let _ =
                    writeln!(out, "{} {}", style::gray(format!("{} {}", session_dir(&self.shell), style::sym_arrow())), style::bold(&cmd));
                let env = self.app.env.clone();
                let mut spec = ExecSpec::new(&cmd, &self.shell.st.cwd, &self.app.shell);
                spec.env = &env;
                spec.io = Io::Inherit;
                spec.tail_bytes = self.app.cfg.record.output_tail_bytes;
                self.app.reset_interrupt();
                let r = wisker_exec::run(&spec);
                let ctrl_c = self.app.interrupted();
                self.app.reset_interrupt();
                self.shell.attached_done(self.app, &cmd, private, &r, ctrl_c);
            }
            Attach::Wisker(c) => {
                let code = match crate::commands::run(self.app, *c) {
                    Ok(code) => code,
                    Err(e) => {
                        eprintln!("{} {e:#}", style::red("error:"));
                        1
                    }
                };
                self.app.reset_interrupt();
                let _ = write!(out, "\n{}", style::gray(format!("exit {code} {} press any key to return to wisker", style::sym_dot())));
                let _ = out.flush();
                wait_for_key();
                let msg = format!("{} exit {code}", style::sym_dot());
                self.shell.note(&msg, if code == 0 { theme::dim() } else { theme::bad() });
                self.shell.after_agent(self.app);
            }
        }
    }

    fn shutdown(&mut self) {
        self.agent.shutdown();
        self.shell.shutdown();
        crate::session::finish(self.app, &mut self.shell.st);
    }

    // ---- drawing -------------------------------------------------------------------------

    fn draw(&mut self, f: &mut Frame) {
        let area = f.area();
        if area.width < MIN_W || area.height < MIN_H {
            let msg = format!("wisker needs at least {MIN_W}x{MIN_H} (now {}x{})", area.width, area.height);
            f.render_widget(Paragraph::new(msg), area);
            return;
        }
        let [main, footer] = Layout::vertical([Constraint::Min(MIN_H - 1), Constraint::Length(1)]).areas(area);
        // The vertical split: shell | agent, side by side.
        let [left, right] = Layout::horizontal([Constraint::Percentage(self.split), Constraint::Percentage(100 - self.split)]).areas(main);
        self.areas = [left, right];
        let shell_name = self.app.shell.name();
        let c1 = self.shell.draw(f, left, self.focus == Focus::Shell, &shell_name);
        let c2 = self.agent.draw(f, right, self.focus == Focus::Agent);
        if let Some(p) = if self.focus == Focus::Shell { c1 } else { c2 } {
            f.set_cursor_position(p);
        }
        f.render_widget(Paragraph::new(self.footer()), footer);
    }

    fn footer(&self) -> Line<'static> {
        let d = style::sym_dot();
        if self.quit_armed.is_some() {
            let what = match (self.shell.busy(), self.agent.busy()) {
                (true, true) => "a command and the agent are",
                (true, false) => "a command is",
                _ => "the agent is",
            };
            return Line::from(Span::styled(format!(" {what} still running: Ctrl+D again stops everything and quits"), theme::warn()));
        }
        if self.agent.pending.is_some() && self.focus == Focus::Shell {
            return Line::from(vec![
                Span::styled(" the agent is waiting for you ", theme::warn().add_modifier(Modifier::BOLD)),
                Span::styled(format!("{d} Ctrl+O to answer"), theme::warn()),
            ]);
        }
        let other = if self.focus == Focus::Shell { "agent" } else { "shell" };
        Line::from(Span::styled(
            format!(
                " Ctrl+O {other} {d} F2 provider {d} F3 effort {d} F4 approvals {d} F5 split {d} PgUp/PgDn scroll {d} F1 help {d} Ctrl+D quit"
            ),
            theme::dim(),
        ))
    }
}

fn session_dir(shell: &ShellPane) -> String {
    crate::session::short_dir(&shell.st.cwd)
}

/// Wait for one key press on the (already restored) terminal.
fn wait_for_key() {
    if terminal::enable_raw_mode().is_err() {
        return;
    }
    loop {
        match event::read() {
            Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = terminal::disable_raw_mode();
}

/// Draw a frame headlessly (tests).
#[cfg(test)]
fn render<B: ratatui::backend::Backend>(ui: &mut Tui<'_>, term: &mut Terminal<B>) {
    term.draw(|f| ui.draw(f)).expect("draw");
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;
    use std::path::PathBuf;

    fn temp_home(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wisker-tui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn rows(term: &Terminal<TestBackend>) -> Vec<String> {
        let buf = term.backend().buffer();
        (0..buf.area.height).map(|y| (0..buf.area.width).map(|x| buf[(x, y)].symbol().to_string()).collect()).collect()
    }

    #[test]
    fn panes_sit_side_by_side_with_provider_and_effort() {
        theme::set_colors(false);
        let home = temp_home("layout");
        let mut app = App::new(Some(home.clone())).unwrap();
        app.cfg.agent.backend = "codex".into();
        app.cfg.agent.effort = Effort::High;
        let (tx, _rx) = mpsc::channel();
        let mut ui = Tui::new(&mut app, tx).unwrap();
        let mut term = Terminal::new(TestBackend::new(120, 30)).unwrap();
        render(&mut ui, &mut term);
        let screen = rows(&term);
        let text = screen.join("\n");

        // Two bordered panes next to each other: on every body row, the shell pane's right
        // border is immediately followed by the agent pane's left border.
        let [left, right] = ui.areas;
        assert_eq!(left.y, right.y, "same rows");
        assert_eq!(left.right(), right.x, "adjacent columns");
        assert!(left.width >= 50 && right.width >= 50, "{left:?} {right:?}");
        for y in left.y + 1..left.bottom() - 1 {
            let row: Vec<char> = screen[y as usize].chars().collect();
            assert_eq!(row[(left.right() - 1) as usize], '│', "row {y}: {}", screen[y as usize]);
            assert_eq!(row[right.x as usize], '│', "row {y}: {}", screen[y as usize]);
        }
        assert!(screen[left.y as usize].contains(" shell ") && screen[left.y as usize].contains(" agent "), "{}", screen[0]);

        // The agent's prompt section: provider and effort selectors above its input.
        let chips = screen.iter().position(|r| r.contains("provider codex")).unwrap_or_else(|| panic!("{text}"));
        assert!(screen[chips].contains("effort high"), "{}", screen[chips]);
        assert!(screen[chips].contains("approvals safe"), "{}", screen[chips]);
        let col = screen[chips].find("provider").unwrap();
        assert!(col > screen[chips].find('│').unwrap(), "chips are inside the right pane");
        assert!(text.contains("describe a goal"), "{text}");

        // F3 cycles the effort; F5 resizes; Ctrl+O moves the focus.
        ui.on_key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE));
        ui.on_key(KeyEvent::new(KeyCode::F(5), KeyModifiers::NONE));
        ui.on_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        render(&mut ui, &mut term);
        let screen = rows(&term);
        assert!(screen.iter().any(|r| r.contains("effort xhigh")), "{}", screen.join("\n"));
        assert_eq!(ui.focus, Focus::Agent);
        assert_eq!(ui.split, 65);

        // Too small: a message instead of a broken layout.
        let mut small = Terminal::new(TestBackend::new(30, 8)).unwrap();
        render(&mut ui, &mut small);
        assert!(rows(&small).join("").contains("needs at least"));
        drop(ui);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn agent_runs_in_the_background_and_asks_inline() {
        theme::set_colors(false);
        let home = temp_home("agent");
        let work = home.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let script = home.join("plan.jsonl");
        std::fs::write(
            &script,
            concat!(
                r#"{"thought":"Write a marker file.","plan":["write","verify"],"action":"run","command":"echo made > marker.txt","verify":null,"summary":null,"question":null}"#,
                "\n",
                r#"{"thought":"Done.","plan":[],"action":"done","command":null,"verify":"echo ok","summary":"Wrote the marker.","question":null}"#,
                "\n"
            ),
        )
        .unwrap();
        let mut app = App::new(Some(home.clone())).unwrap();
        app.cfg.agent.backend = format!("script:{}", script.display());
        app.cfg.agent.approval = "paranoid".into();
        app.cfg.agent.checkpoints = false;
        let (tx, rx) = mpsc::channel();
        let mut ui = Tui::new(&mut app, tx).unwrap();
        ui.focus = Focus::Agent;
        let provider = ui.agent.provider.clone();
        assert!(provider.starts_with("script:"));
        ui.agent.ask_agent(ui.app, &ui.tx, "write a marker", work.clone(), None, true);
        assert!(ui.agent.busy());

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut approvals = 0;
        while ui.agent.busy() {
            assert!(Instant::now() < deadline, "agent did not finish");
            let Ok(m) = rx.recv_timeout(Duration::from_secs(5)) else { continue };
            ui.on_msg(m);
            if ui.agent.pending.is_some() {
                approvals += 1;
                if approvals == 1 {
                    // The question is in the agent's prompt section; with the focus in the
                    // shell, the footer says so.
                    ui.focus = Focus::Shell;
                    let mut term = Terminal::new(TestBackend::new(110, 24)).unwrap();
                    render(&mut ui, &mut term);
                    let text = rows(&term).join("\n");
                    assert!(text.contains("? echo made > marker.txt [modifies]"), "{text}");
                    assert!(text.contains("[Y]es  [n]o  [e]dit  [a]lways  [q]uit"), "{text}");
                    assert!(text.contains("the agent is waiting for you"), "{text}");
                    ui.focus = Focus::Agent;
                }
                // Paranoid: every command asks, in the pane. `y` approves.
                ui.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
            }
        }
        assert!(approvals >= 1, "paranoid mode asked in the pane");
        assert!(work.join("marker.txt").exists(), "the approved command ran");
        let mut term = Terminal::new(TestBackend::new(140, 40)).unwrap();
        render(&mut ui, &mut term);
        let text = rows(&term).join("\n");
        assert!(text.contains("echo made > marker.txt"), "{text}");
        assert!(text.contains("verified") || text.contains("completed"), "{text}");
        let session = ui.agent.session.clone().expect("the pane remembers the session");
        assert!(session.starts_with("s/"), "{session}");
        drop(ui);
        let _ = std::fs::remove_dir_all(home);
    }
}
