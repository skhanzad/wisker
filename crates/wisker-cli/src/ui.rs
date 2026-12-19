//! Terminal front-end for the agent and the replay engine: live step output, a spinner
//! while the model thinks, and single-key approvals.

use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};
use wisker_agent::{AgentUi, Answer, UiEvent};
use wisker_exec::{Assessment, Risk};
use wisker_store::SessionStatus;

use crate::editor;
use crate::style::{self, bold, cyan, gray, green, magenta, red, yellow};

/// Is there a human at a terminal who can answer prompts?
pub fn can_prompt() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

struct Spinner {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Spinner {
    fn start(msg: String) -> Option<Self> {
        if !style::enabled() || !std::io::stderr().is_terminal() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let handle = std::thread::Builder::new()
            .name("wisker-spinner".into())
            .spawn(move || {
                let frames: &[&str] = if style::fancy() {
                    &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]
                } else {
                    &["|", "/", "-", "\\"]
                };
                let start = Instant::now();
                let mut i = 0;
                while !flag.load(Ordering::Relaxed) {
                    let line = format!(
                        "\r\x1b[2K  {} {} {}",
                        cyan(frames[i % frames.len()]),
                        msg,
                        gray(format!("{:.1}s", start.elapsed().as_secs_f32()))
                    );
                    let _ = std::io::stderr().write_all(line.as_bytes());
                    i += 1;
                    for _ in 0..8 {
                        if flag.load(Ordering::Relaxed) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
                let _ = std::io::stderr().write_all(b"\r\x1b[2K");
            })
            .ok()?;
        Some(Self { stop, handle: Some(handle) })
    }
}

impl Drop for Spinner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

pub struct ConsoleUi {
    interactive: bool,
    spinner: Option<Spinner>,
    /// (command, exit code, duration ms) of every command that ran, for learning.
    pub executed: Vec<(String, Option<i32>, u64)>,
    pub ended: Option<(SessionStatus, String, String)>,
}

impl ConsoleUi {
    pub fn new(interactive: bool) -> Self {
        Self { interactive, spinner: None, executed: Vec::new(), ended: None }
    }
}

fn risk_tag(r: Risk) -> String {
    format!("[{}]", style::risk(r))
}

impl AgentUi for ConsoleUi {
    fn on(&mut self, ev: UiEvent<'_>) {
        self.spinner = None;
        match ev {
            UiEvent::Started { session, branch, backend, model, effort, goal, resumed } => {
                let verb = if resumed { "resuming" } else { "starting" };
                let d = style::sym_dot();
                let effort = if effort == wisker_core::Effort::Auto { String::new() } else { format!(" {d} effort {effort}") };
                eprintln!(
                    "{} {} {}",
                    magenta(style::sym_arrow()),
                    bold(format!("{verb} {branch}")),
                    gray(format!("{d} {backend} ({model}){effort} {d} session {session}")),
                );
                eprintln!("  {} {}", gray("goal:"), wisker_core::text::one_line(goal, 300));
            }
            UiEvent::Thinking { step, backend } => {
                let msg = format!("thinking ({backend}, step {step})");
                self.spinner = Spinner::start(msg.clone());
                if self.spinner.is_none() {
                    eprintln!("  {}", gray(format!("{msg}...")));
                }
            }
            UiEvent::Thought(t) => {
                for line in t.lines().filter(|l| !l.trim().is_empty()) {
                    eprintln!("  {}", gray(line));
                }
            }
            UiEvent::Plan(steps) => {
                eprintln!("  {}", cyan("plan"));
                for (i, s) in steps.iter().enumerate() {
                    eprintln!("    {} {}", gray(format!("{}.", i + 1)), s);
                }
            }
            UiEvent::Running { command, risk, approved_by } => {
                let by = if approved_by == "user" { String::new() } else { gray(format!(" ({approved_by})")) };
                eprintln!("  {} {} {}{}", cyan("$"), bold(command), risk_tag(risk), by);
            }
            UiEvent::Finished { command, result, verification } => {
                self.executed.push((command.to_string(), result.exit_code, result.duration.as_millis() as u64));
                let took = wisker_core::time::format_duration_ms(result.duration.as_millis() as u64);
                let what = if verification { "verification " } else { "" };
                if result.success() {
                    eprintln!("  {} {}{}", green(style::sym_ok()), gray(format!("{what}exit 0 {} ", style::sym_dot())), gray(took));
                } else {
                    let why = if result.timed_out {
                        "timed out".to_string()
                    } else if result.interrupted {
                        "interrupted".to_string()
                    } else {
                        format!("exit {}", result.exit_code.map_or("?".into(), |c| c.to_string()))
                    };
                    eprintln!(
                        "  {} {}{} {}",
                        red(style::sym_fail()),
                        red(format!("{what}{why}")),
                        gray(format!(" {} ", style::sym_dot())),
                        gray(took)
                    );
                }
            }
            UiEvent::Hint(h) => eprintln!("  {} {}", yellow(style::sym_hint()), gray(h)),
            UiEvent::Checkpoint(sha) => eprintln!("  {}", gray(format!("checkpoint {sha} (wisker restore)"))),
            UiEvent::Warning(w) => eprintln!("  {} {}", yellow("!"), yellow(w)),
            UiEvent::Ended { status, summary, branch } => {
                eprintln!("{} {} {}", magenta(style::sym_arrow()), style::status(status), summary);
                if status.is_resumable() {
                    eprintln!("  {}", gray(format!("continue with: wisker resume {branch} [--refine \"...\"]")));
                } else {
                    eprintln!("  {}", gray(format!("review with: wisker log {branch}")));
                }
                self.ended = Some((status, summary.to_string(), branch.to_string()));
            }
        }
    }

    fn approve(&mut self, command: &str, a: &Assessment) -> Answer {
        self.spinner = None;
        eprintln!("  {} {} {}", yellow("?"), bold(command), risk_tag(a.risk));
        for r in &a.reasons {
            eprintln!("    {}", gray(r));
        }
        if !self.interactive {
            return Answer::Deny(Some("no user available to approve".into()));
        }
        let enter_ok = a.risk < Risk::High;
        loop {
            let hint = if enter_ok { "[Y]es  [n]o  [e]dit  [a]lways  [q]uit" } else { "[y]es  [N]o  [e]dit  [a]lways  [q]uit" };
            eprint!("    {} ", gray(format!("{hint} {}", style::sym_arrow())));
            let _ = std::io::stderr().flush();
            let Ok(k) = editor::read_key() else { return Answer::Deny(None) };
            let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
            let choice = match k.code {
                KeyCode::Char('c') if ctrl => 'q',
                KeyCode::Char(c) => c.to_ascii_lowercase(),
                KeyCode::Enter => {
                    if enter_ok {
                        'y'
                    } else {
                        'n'
                    }
                }
                KeyCode::Esc => 'q',
                _ => continue,
            };
            eprintln!("{choice}");
            match choice {
                'y' if a.risk == Risk::Critical => {
                    let typed = editor::read_text(&format!("    {} ", red("critical: type yes to run it ›")), "");
                    if typed.as_deref().map(str::trim) == Some("yes") {
                        return Answer::Approve;
                    }
                    return Answer::Deny(Some("critical command not confirmed".into()));
                }
                'y' => return Answer::Approve,
                'a' if a.risk == Risk::Critical => eprintln!("    {}", red("critical commands cannot be always-allowed")),
                'a' => return Answer::ApproveAlways,
                'n' => {
                    let why = editor::read_text(&format!("    {} ", gray("why not? (optional, tells the agent) ›")), "");
                    return Answer::Deny(why.map(|w| w.trim().to_string()).filter(|w| !w.is_empty()));
                }
                'e' => {
                    if let Some(edited) = editor::read_text(&format!("    {} ", cyan("edit ›")), command)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                    {
                        return Answer::Edit(edited);
                    }
                }
                'q' => return Answer::Abort,
                _ => {}
            }
        }
    }

    fn ask(&mut self, question: &str) -> Option<String> {
        self.spinner = None;
        eprintln!("  {} {}", magenta("?"), bold(question));
        if !self.interactive {
            return None;
        }
        editor::read_text(&format!("    {} ", magenta("answer ›")), "")
    }
}

/// Ask a yes/no question on the terminal (default: no).
pub fn confirm(question: &str) -> bool {
    if !can_prompt() {
        return false;
    }
    eprint!("{} {} ", question, gray("[y/N]"));
    let _ = std::io::stderr().flush();
    let ok = matches!(editor::read_key().map(|k| k.code), Ok(KeyCode::Char('y' | 'Y')));
    eprintln!("{}", if ok { "y" } else { "n" });
    ok
}
