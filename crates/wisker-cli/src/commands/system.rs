//! Setup and diagnostics: init, doctor, config.

use anyhow::{Result, bail};
use std::time::{Duration, Instant};

use wisker_core::Config;

use super::print_kv;
use crate::app::App;
use crate::style::{self, bold, cyan, gray, green, red, yellow};

pub fn init(shell: &str) -> Result<i32> {
    match crate::hooks::script(shell) {
        Some(s) => {
            print!("{s}");
            Ok(0)
        }
        None => bail!("unsupported shell {shell:?} (bash, zsh, fish or pwsh)"),
    }
}

fn line(ok: bool, what: &str, detail: impl std::fmt::Display) {
    let mark = if ok { green(style::sym_ok()) } else { yellow("!") };
    println!("  {mark} {:<22} {detail}", what);
}

pub fn doctor(app: &mut App) -> Result<i32> {
    println!("{} {}", bold("wisker"), gray(env!("CARGO_PKG_VERSION")));
    println!("{}", cyan("environment"));
    line(true, "data dir", app.paths.home().display());
    match &app.cfg_error {
        None => line(true, "config", app.paths.config_file().display()),
        Some(e) => line(false, "config", red(e)),
    }
    line(true, "shell", format!("{} ({})", app.shell.name(), app.shell.program.display()));
    let git = wisker_core::shell::resolve_program("git");
    line(git.is_some(), "git", git.map_or_else(|| yellow("not found: checkpoints and restores are disabled"), |p| p.display().to_string()));

    println!("{}", cyan("agent backends"));
    let configured = app.cfg.agent.backend.clone();
    for (spec, label) in [("claude", "Claude Code"), ("codex", "Codex CLI"), ("ollama", "Ollama"), ("openai", "OpenAI-compatible")] {
        let t = Instant::now();
        let res = wisker_agent::create_backend(spec, &app.cfg, &app.paths, None, app.cfg.agent.effort).and_then(|b| b.check());
        let star = if configured.split(':').next() == Some(spec) { " (default)" } else { "" };
        match res {
            Ok(d) => line(true, &format!("{label}{star}"), format!("{} {}", d, gray(format!("{} ms", t.elapsed().as_millis())))),
            Err(e) => line(false, &format!("{label}{star}"), gray(wisker_core::text::one_line(&format!("{e:#}"), 110))),
        }
    }

    println!("{}", cyan("prediction"));
    let t = Instant::now();
    let p = app.predictor()?;
    let s = p.model.stats();
    line(
        true,
        "model",
        format!("{} commands, {} observations, loaded in {:.1} ms", s.commands, s.observations, t.elapsed().as_secs_f64() * 1000.0),
    );
    match app.cfg.predict.slm.as_str() {
        "off" | "" => line(true, "local SLM", gray("off (set predict.slm = \"ollama\" or \"openai\" to enable)")),
        kind => {
            let url = app.cfg.predict.slm_url.trim_end_matches('/').to_string();
            let probe = if kind == "ollama" { format!("{url}/api/tags") } else { format!("{url}/v1/models") };
            match wisker_core::http::get(&probe, Duration::from_secs(2)) {
                Ok(r) if r.status < 400 => line(true, "local SLM", format!("{kind} {} at {url}", app.cfg.predict.slm_model)),
                Ok(r) => line(false, "local SLM", format!("{url} answered HTTP {}", r.status)),
                Err(e) => line(false, "local SLM", format!("{kind} at {url} unreachable: {e}")),
            }
        }
    }

    println!("{}", cyan("workflow store"));
    let store = app.store()?;
    let refs = store.refs()?;
    line(
        true,
        "store",
        format!("{} objects, {} branches (run `wisker verify` for a full integrity check)", store.object_count(), refs.branches.len()),
    );
    Ok(0)
}

pub fn config(app: &mut App, path: bool, init: bool) -> Result<i32> {
    let file = app.paths.config_file();
    if path {
        println!("{}", file.display());
        return Ok(0);
    }
    if init {
        if file.exists() {
            println!("{} already exists", file.display());
        } else {
            Config::default().save(&file)?;
            println!("wrote {}", file.display());
        }
        return Ok(0);
    }
    print_kv("file", file.display());
    println!("{}", toml::to_string_pretty(&app.cfg)?);
    Ok(0)
}
