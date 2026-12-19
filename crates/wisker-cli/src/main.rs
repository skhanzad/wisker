//! wisker: a local-first, predictive, self-healing, auditable agentic terminal.

mod app;
mod bench;
mod cli;
mod commands;
mod console;
mod editor;
mod hooks;
mod repl;
mod session;
mod style;
mod tui;
mod ui;

use clap::Parser;
use std::io::IsTerminal;

fn run(cli: cli::Cli) -> anyhow::Result<i32> {
    let mut app = app::App::new(cli.home)?;
    match cli.command {
        None if split_layout(&app, cli.inline) => tui::run(&mut app),
        None => repl::run(&mut app),
        Some(c) => commands::run(&mut app, c),
    }
    // `app` drops here: the prediction model is saved and the store synced.
}

/// The split (shell | agent) layout needs a real terminal on both ends; `--inline` or
/// `[ui] layout = "inline"` keeps the single-column terminal.
fn split_layout(app: &app::App, inline: bool) -> bool {
    !inline
        && !app.cfg.ui.layout.eq_ignore_ascii_case("inline")
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::env::var_os("WISKER_INLINE").is_none_or(|v| v.is_empty() || v == "0")
}

fn main() {
    let cli = cli::Cli::parse();
    style::init(cli.no_color);
    let console = console::Console::setup();
    let code = match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("{} {e:#}", style::red("error:"));
            1
        }
    };
    drop(console);
    std::process::exit(code);
}
