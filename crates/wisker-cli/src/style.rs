//! Minimal ANSI styling. Colors are off for non-terminals, `NO_COLOR` and `--no-color`;
//! Unicode symbols fall back to ASCII on legacy Windows consoles.

use std::fmt::Display;
use std::io::IsTerminal;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use wisker_exec::Risk;
use wisker_store::SessionStatus;

static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn init(force_off: bool) {
    // CLICOLOR_FORCE: the output is piped into something that renders colors (e.g. the
    // split layout's shell pane running `:log`).
    let forced = std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| v != "0");
    let on = !force_off && std::env::var_os("NO_COLOR").is_none() && (forced || std::io::stdout().is_terminal() && ansi_ok());
    ENABLED.store(on, Ordering::Relaxed);
}

#[cfg(windows)]
fn ansi_ok() -> bool {
    crossterm::ansi_support::supports_ansi()
}

#[cfg(not(windows))]
fn ansi_ok() -> bool {
    std::env::var("TERM").map_or(true, |t| t != "dumb")
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Can the terminal be trusted with non-ASCII symbols?
pub fn fancy() -> bool {
    static F: OnceLock<bool> = OnceLock::new();
    *F.get_or_init(|| {
        if !cfg!(windows) {
            return std::env::var("TERM").map_or(true, |t| t != "linux" && t != "dumb");
        }
        ["WT_SESSION", "TERM_PROGRAM", "ConEmuANSI", "WEZTERM_PANE", "TERM"].iter().any(|v| std::env::var_os(v).is_some())
    })
}

pub fn paint(code: &str, s: impl Display) -> String {
    if enabled() { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
}

pub fn bold(s: impl Display) -> String {
    paint("1", s)
}
pub fn gray(s: impl Display) -> String {
    paint("90", s)
}
pub fn red(s: impl Display) -> String {
    paint("31", s)
}
pub fn green(s: impl Display) -> String {
    paint("32", s)
}
pub fn yellow(s: impl Display) -> String {
    paint("33", s)
}

pub fn magenta(s: impl Display) -> String {
    paint("35", s)
}
pub fn cyan(s: impl Display) -> String {
    paint("36", s)
}

pub fn sym_ok() -> &'static str {
    if fancy() { "✓" } else { "+" }
}
pub fn sym_fail() -> &'static str {
    if fancy() { "✗" } else { "x" }
}
pub fn sym_arrow() -> &'static str {
    if fancy() { "❯" } else { ">" }
}
pub fn sym_hint() -> &'static str {
    if fancy() { "↳" } else { "->" }
}
pub fn sym_dot() -> &'static str {
    if fancy() { "·" } else { "-" }
}

pub fn status(s: SessionStatus) -> String {
    let t = s.as_str();
    match s {
        SessionStatus::Verified => green(t),
        SessionStatus::Completed => cyan(t),
        SessionStatus::Failed | SessionStatus::Exhausted => red(t),
        SessionStatus::Running | SessionStatus::Interrupted => yellow(t),
        SessionStatus::NeedsInput => magenta(t),
        SessionStatus::Aborted => gray(t),
    }
}

pub fn risk(r: Risk) -> String {
    let t = r.as_str();
    match r {
        Risk::ReadOnly | Risk::Build => gray(t),
        Risk::Mutating => yellow(t),
        Risk::High | Risk::Critical => red(bold(t)),
    }
}

/// Display width of text that may contain ANSI escapes.
pub fn width(s: &str) -> usize {
    let mut w = 0;
    let mut in_esc = false;
    for ch in s.chars() {
        if in_esc {
            if ch.is_ascii_alphabetic() {
                in_esc = false;
            }
            continue;
        }
        if ch == '\x1b' {
            in_esc = true;
            continue;
        }
        w += unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
    }
    w
}
