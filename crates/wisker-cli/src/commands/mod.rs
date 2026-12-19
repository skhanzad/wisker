//! Subcommand implementations.

mod history;
mod learn;
mod recipes;
mod system;

use anyhow::{Context, Result, anyhow, bail};
use std::path::{Path, PathBuf};

use wisker_agent::Agent;
use wisker_store::SessionStatus;

use crate::app::App;
use crate::cli::{AgentFlags, Command};
use crate::style;
use crate::ui::ConsoleUi;

/// Process exit code for a finished workflow.
pub fn exit_code(status: SessionStatus) -> i32 {
    match status {
        SessionStatus::Verified | SessionStatus::Completed => 0,
        SessionStatus::NeedsInput => 2,
        SessionStatus::Interrupted | SessionStatus::Aborted => 130,
        SessionStatus::Failed | SessionStatus::Exhausted | SessionStatus::Running => 1,
    }
}

pub fn run(app: &mut App, cmd: Command) -> Result<i32> {
    match cmd {
        Command::Do { goal, verify, dir, agent } => {
            let cwd = resolve_cwd(dir.as_deref())?;
            let status = run_agent(app, &goal.join(" "), &cwd, verify, &agent)?;
            Ok(exit_code(status))
        }
        Command::Resume { rev, refine, fork, agent } => resume(app, rev.as_deref().unwrap_or("HEAD"), refine, fork, &agent),
        Command::Sessions { limit, mode, json } => history::sessions(app, limit, mode.as_deref(), json),
        Command::Log { rev, limit, json } => history::log(app, rev.as_deref().unwrap_or("HEAD"), limit, json),
        Command::Show { rev, json, full } => history::show(app, &rev, json, full),
        Command::Diff { a, b } => history::diff(app, &a, &b),
        Command::Branch { name, rev, delete } => history::branch(app, name.as_deref(), rev.as_deref(), delete),
        Command::Checkout { rev } => history::checkout(app, &rev),
        Command::Restore { rev, yes } => history::restore(app, rev.as_deref().unwrap_or("HEAD"), yes),
        Command::Verify => history::verify(app),
        Command::Replay { target, params, adapt, dry_run, dir, agent } => {
            let cwd = resolve_cwd(dir.as_deref())?;
            recipes::replay(app, &target, &params, adapt, dry_run, &cwd, &agent)
        }
        Command::Recipe { action } => recipes::recipe(app, action),
        Command::Predict { prefix, limit, json, plain, cwd, buffer_env } => {
            let prefix = if buffer_env { std::env::var("WISKER_BUFFER").unwrap_or_default() } else { prefix.unwrap_or_default() };
            learn::predict(app, &prefix, limit, json, plain, cwd.as_deref())
        }
        Command::Record { cmd, exit, cwd, duration, shell } => learn::record(app, cmd, exit, cwd, duration, shell),
        Command::ImportHistory { shell, file } => learn::import_history(app, shell.as_deref(), file.as_deref()),
        Command::Forget { cmd } => learn::forget(app, &cmd),
        Command::Relearn => learn::relearn(app),
        Command::Stats => learn::stats(app),
        Command::Init { shell } => system::init(&shell),
        Command::Doctor => system::doctor(app),
        Command::Config { path, init } => system::config(app, path, init),
        Command::Bench { n } => crate::bench::run(app, n),
    }
}

pub fn resolve_cwd(dir: Option<&Path>) -> Result<PathBuf> {
    let cur = std::env::current_dir().context("current directory is not accessible")?;
    match dir {
        None => Ok(cur),
        Some(d) => {
            let p = if d.is_absolute() { d.to_path_buf() } else { cur.join(d) };
            if !p.is_dir() {
                bail!("{} is not a directory", p.display());
            }
            Ok(p)
        }
    }
}

/// Parse repeated `NAME=VALUE` arguments.
pub fn parse_kv(items: &[String]) -> Result<Vec<(String, String)>> {
    items
        .iter()
        .map(|s| {
            let (k, v) = s.split_once('=').ok_or_else(|| anyhow!("expected NAME=VALUE, got {s:?}"))?;
            let k = k.trim();
            if k.is_empty() {
                bail!("empty parameter name in {s:?}");
            }
            Ok((k.to_string(), v.to_string()))
        })
        .collect()
}

/// Start a new agent session and run it to the end.
pub fn run_agent(app: &mut App, goal: &str, cwd: &Path, verify: Option<String>, flags: &AgentFlags) -> Result<SessionStatus> {
    let opts = app.agent_options(flags)?;
    let backend = app.backend(flags)?;
    let mut ui = ConsoleUi::new(opts.interactive);
    let shell = app.shell.clone();
    let interrupt = app.arm_interrupt();
    let status = {
        let store = app.store()?;
        let mut agent = Agent::start(store, backend, &mut ui, opts, shell, interrupt, goal, cwd, verify)?;
        agent.run()?
    };
    app.reset_interrupt();
    app.learn(&ui.executed, cwd, "agent");
    Ok(status)
}

/// Continue a workflow: replays resume at the failed step; agent sessions continue
/// with full history (and an optional refinement), on the same or a forked branch.
pub fn resume(app: &mut App, rev: &str, refine: Option<String>, fork: Option<String>, flags: &AgentFlags) -> Result<i32> {
    let opts = app.agent_options(flags)?;
    let shell = app.shell.clone();
    let mut ui = ConsoleUi::new(opts.interactive);
    let (branch, plain_replay) = {
        let store = app.store()?;
        let refs = store.refs()?;
        let branch = if rev == "HEAD" || rev == "@" { refs.head.clone() } else { store.find_branch(rev)? };
        let plain = match &branch {
            Some(b) if fork.is_none() && refine.is_none() => wisker_replay::engine::is_plain_replay(store, b)?,
            _ => false,
        };
        (branch, plain)
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    if plain_replay {
        let branch = branch.expect("plain replay has a branch");
        let ropts = wisker_replay::ReplayOptions { agent: opts, adapt: false };
        let effort = app.effort(flags);
        let (cfg, paths, spec, model) = (
            app.cfg.clone(),
            app.paths.clone(),
            flags.backend.clone().unwrap_or_else(|| app.cfg.agent.backend.clone()),
            flags.model.clone(),
        );
        let mut factory = move || wisker_agent::create_backend(&spec, &cfg, &paths, model.as_deref(), effort);
        let interrupt = app.arm_interrupt();
        let report = wisker_replay::engine::resume(app.store()?, &branch, &mut ui, shell, &ropts, interrupt, &mut factory)?;
        app.reset_interrupt();
        app.learn(&ui.executed, &cwd, "replay");
        return Ok(recipes::outcome_code(&report.outcome));
    }
    let backend = app.backend(flags)?;
    let interrupt = app.arm_interrupt();
    let status = {
        let store = app.store()?;
        let mut agent = Agent::resume(store, backend, &mut ui, opts, shell, interrupt, rev, refine, fork)?;
        agent.run()?
    };
    app.reset_interrupt();
    app.learn(&ui.executed, &cwd, "agent");
    Ok(exit_code(status))
}

pub fn print_kv(key: &str, value: impl std::fmt::Display) {
    println!("{} {}", style::gray(format!("{key:>10}")), value);
}
