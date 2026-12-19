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
mod ui;

use clap::Parser;

fn run(cli: cli::Cli) -> anyhow::Result<i32> {
    let mut app = app::App::new(cli.home)?;
    match cli.command {
        None => repl::run(&mut app),
        Some(c) => commands::run(&mut app, c),
    }
    // `app` drops here: the prediction model is saved and the store synced.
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
