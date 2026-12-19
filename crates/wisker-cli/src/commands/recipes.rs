//! Replays and the recipe library.

use anyhow::{Result, bail};
use std::path::Path;

use wisker_replay::{ExtractOptions, Outcome, Recipe, ReplayOptions};

use super::parse_kv;
use crate::app::App;
use crate::cli::{AgentFlags, RecipeCmd};
use crate::style::{self, bold, cyan, gray, green, yellow};
use crate::ui::ConsoleUi;

pub fn outcome_code(o: &Outcome) -> i32 {
    match o {
        Outcome::Verified | Outcome::Completed => 0,
        Outcome::Failed { .. } | Outcome::VerificationFailed => 1,
        Outcome::Aborted | Outcome::Interrupted => 130,
        Outcome::Adapted(s) => super::exit_code(*s),
    }
}

/// Load a recipe by name/path, or extract one from a recorded session.
fn load_target(app: &mut App, target: &str) -> Result<Recipe> {
    let dir = app.paths.recipes_dir();
    match wisker_replay::load(&dir, target) {
        Ok((r, _)) => Ok(r),
        Err(load_err) => {
            let store = app.store()?;
            let Ok(tip) = store.resolve(target) else { return Err(load_err) };
            let name = target.replace(['/', '\\', '~', '^'], "-");
            let opts = ExtractOptions { name, description: None, params: Vec::new(), keep_readonly: true };
            let r = wisker_replay::extract(store, tip, &opts)?;
            eprintln!("{}", gray(format!("reproducing session {target} ({} steps)", r.steps.len())));
            Ok(r)
        }
    }
}

pub fn replay(app: &mut App, target: &str, params: &[String], adapt: bool, dry_run: bool, cwd: &Path, flags: &AgentFlags) -> Result<i32> {
    let recipe = load_target(app, target)?;
    let params = parse_kv(params)?;
    if dry_run {
        let (rendered, steps) = wisker_replay::plan(&recipe, &params, cwd, &app.shell)?;
        println!("{} {}", bold(&rendered.recipe.name), gray(&rendered.recipe.description));
        for s in &steps {
            let dir = if s.cwd != cwd { gray(format!("  (in {})", s.cwd.display())) } else { String::new() };
            println!("  {} {} [{}]{}", gray(format!("{:>2}.", s.index + 1)), s.run, style::risk(s.risk), dir);
        }
        if let Some(v) = &rendered.verify {
            println!("  {} {}", cyan("verify"), v.run);
        }
        return Ok(0);
    }
    let opts = ReplayOptions { agent: app.agent_options(flags)?, adapt };
    let mut ui = ConsoleUi::new(opts.agent.interactive);
    let shell = app.shell.clone();
    let (cfg, paths, model) = (app.cfg.clone(), app.paths.clone(), flags.model.clone());
    let spec = flags.backend.clone().unwrap_or_else(|| cfg.agent.backend.clone());
    let effort = app.effort(flags);
    let mut factory = move || wisker_agent::create_backend(&spec, &cfg, &paths, model.as_deref(), effort);
    let interrupt = app.arm_interrupt();
    let report = wisker_replay::replay(app.store()?, &recipe, &params, cwd, shell, &mut ui, &opts, interrupt, &mut factory)?;
    app.reset_interrupt();
    app.learn(&ui.executed, cwd, "replay");
    if let Outcome::Adapted(s) = &report.outcome
        && s.is_terminal_success()
    {
        eprintln!(
            "  {}",
            gray(format!("save the adapted workflow: wisker recipe save {} --name {}-adapted", report.branch, recipe.recipe.name))
        );
    }
    Ok(outcome_code(&report.outcome))
}

pub fn recipe(app: &mut App, action: RecipeCmd) -> Result<i32> {
    let dir = app.paths.recipes_dir();
    match action {
        RecipeCmd::List => {
            let all = wisker_replay::list(&dir);
            if all.is_empty() {
                println!("{}", gray(format!("no recipes in {} yet: `wisker recipe save <session> --name <name>`", dir.display())));
            }
            let w = all.iter().map(|(n, _, _)| n.len()).max().unwrap_or(0);
            for (name, path, desc) in all {
                println!("{}  {}  {}", bold(format!("{name:<w$}")), desc, gray(path.display()));
            }
            Ok(0)
        }
        RecipeCmd::Show { name } => {
            let (_, text) = wisker_replay::load(&dir, &name)?;
            print!("{text}");
            Ok(0)
        }
        RecipeCmd::Save { rev, name, description, params, keep_readonly, force } => {
            let params = parse_kv(&params)?;
            let store = app.store()?;
            let tip = store.resolve(&rev)?;
            let r = wisker_replay::extract(store, tip, &ExtractOptions { name, description, params, keep_readonly })?;
            if r.steps.is_empty() {
                bail!("{rev} has no successful commands to turn into steps");
            }
            let path = wisker_replay::save(&dir, &r, force)?;
            println!("{} saved {} ({} steps) to {}", green(style::sym_ok()), bold(&r.recipe.name), r.steps.len(), path.display());
            for (i, s) in r.steps.iter().enumerate() {
                println!("  {} {}", gray(format!("{:>2}.", i + 1)), s.run);
            }
            if let Some(v) = &r.verify {
                println!("  {} {}", cyan("verify"), v.run);
            }
            if !r.params.is_empty() {
                println!("  {} {}", cyan("params"), r.params.keys().cloned().collect::<Vec<_>>().join(", "));
            }
            println!("{}", gray(format!("replay it anywhere with: wisker replay {}", r.recipe.name)));
            Ok(0)
        }
        RecipeCmd::Rm { name } => {
            let path = match wisker_replay::list(&dir)
                .into_iter()
                .find(|(n, p, _)| *n == name || p.file_stem().is_some_and(|s| s == name.as_str()))
            {
                Some((_, p, _)) => p,
                None => bail!("no recipe named {name:?}"),
            };
            std::fs::remove_file(&path)?;
            println!("removed {}", path.display());
            Ok(0)
        }
        RecipeCmd::Import { file, force } => {
            let text = std::fs::read_to_string(&file)?;
            let r = Recipe::parse(&text)?;
            let undeclared = r.undeclared();
            if !undeclared.is_empty() {
                println!("{} placeholders without a declared param: {}", yellow("note:"), undeclared.join(", "));
            }
            let path = wisker_replay::save(&dir, &r, force)?;
            println!("{} imported {} to {}", green(style::sym_ok()), bold(&r.recipe.name), path.display());
            Ok(0)
        }
        RecipeCmd::Export { name, out } => {
            let (_, text) = wisker_replay::load(&dir, &name)?;
            match out {
                Some(p) => {
                    std::fs::write(&p, text)?;
                    println!("wrote {}", p.display());
                }
                None => print!("{text}"),
            }
            Ok(0)
        }
    }
}
