//! Styles for the split layout. Uses the terminal's own palette (named ANSI colors), and
//! falls back to modifiers only under `NO_COLOR` / `--no-color`.

use std::sync::atomic::{AtomicBool, Ordering};

use ratatui::style::{Color, Modifier, Style};

static COLORS: AtomicBool = AtomicBool::new(true);

pub fn set_colors(on: bool) {
    COLORS.store(on, Ordering::Relaxed);
}

pub fn colors() -> bool {
    COLORS.load(Ordering::Relaxed)
}

pub fn fg(c: Color) -> Style {
    if colors() { Style::default().fg(c) } else { Style::default() }
}

pub fn dim() -> Style {
    if colors() { Style::default().fg(Color::DarkGray) } else { Style::default().add_modifier(Modifier::DIM) }
}

pub fn bold() -> Style {
    Style::default().add_modifier(Modifier::BOLD)
}

/// Focus, prompts, chips.
pub fn accent() -> Style {
    fg(Color::Cyan)
}

pub fn agent() -> Style {
    fg(Color::Magenta)
}

pub fn ok() -> Style {
    fg(Color::Green)
}

pub fn bad() -> Style {
    fg(Color::Red)
}

pub fn warn() -> Style {
    fg(Color::Yellow)
}

pub fn border(focused: bool) -> Style {
    if focused { if colors() { Style::default().fg(Color::Cyan) } else { Style::default().add_modifier(Modifier::BOLD) } } else { dim() }
}

pub fn risk(r: wisker_exec::Risk) -> Style {
    use wisker_exec::Risk;
    match r {
        Risk::ReadOnly | Risk::Build => dim(),
        Risk::Mutating => warn(),
        Risk::High | Risk::Critical => bad().add_modifier(Modifier::BOLD),
    }
}

pub fn status(s: wisker_store::SessionStatus) -> Style {
    use wisker_store::SessionStatus as S;
    match s {
        S::Verified => ok().add_modifier(Modifier::BOLD),
        S::Completed => accent(),
        S::Failed | S::Exhausted => bad(),
        S::Running | S::Interrupted => warn(),
        S::NeedsInput => agent(),
        S::Aborted => dim(),
    }
}
