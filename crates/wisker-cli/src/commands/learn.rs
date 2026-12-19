//! Prediction commands: predict, record, import-history, forget, relearn, stats.

use anyhow::{Context, Result, anyhow, bail};
use std::io::Write;
use std::path::Path;
use std::time::Instant;

use wisker_core::context::detect_project;
use wisker_core::time::now_ms;
use wisker_predict::history::{self, HistoryRecord, ShellHistory};
use wisker_predict::{Query, should_learn};

use crate::app::App;
use crate::style::{self, bold, cyan, gray, green};

pub fn predict(app: &mut App, prefix: &str, limit: usize, json: bool, plain: bool, cwd: Option<&Path>) -> Result<i32> {
    let cwd = match cwd {
        Some(c) => c.to_path_buf(),
        None => std::env::current_dir()?,
    };
    let project = detect_project(&cwd);
    let cwd_s = cwd.to_string_lossy().into_owned();
    let p = app.predictor()?;
    let q = Query {
        buffer: prefix,
        cwd: Some(&cwd_s),
        last_cmd: None,
        last_exit: None,
        last_output: None,
        project: Some(&project),
        now: now_ms(),
        limit: limit.max(1),
    };
    let t = Instant::now();
    let out = p.predict(&q);
    let took = t.elapsed();
    if json {
        let v: Vec<_> = out.iter().map(|s| serde_json::json!({"text": s.text, "score": s.score, "source": s.source.name()})).collect();
        println!("{}", serde_json::to_string(&v)?);
    } else if plain {
        let mut so = std::io::stdout().lock();
        for s in &out {
            writeln!(so, "{}", s.text)?;
        }
    } else {
        for s in &out {
            println!("{}  {}  {}", gray(format!("{:>5.2}", s.score)), bold(&s.text), gray(s.source.name()));
        }
        if out.is_empty() {
            println!("{}", gray("no prediction yet (wisker learns as you work; try `wisker import-history`)"));
        }
        println!("{}", gray(format!("computed in {:.1} µs", took.as_secs_f64() * 1e6)));
    }
    Ok(0)
}

/// Append one externally executed command to the history log. Deliberately does not load
/// the model, so shell hooks stay cheap; the model catches up on its next load.
pub fn record(
    app: &mut App,
    cmd: Option<String>,
    exit: Option<i32>,
    cwd: Option<String>,
    duration: Option<u64>,
    shell: Option<String>,
) -> Result<i32> {
    let cmd = cmd.or_else(|| std::env::var("WISKER_CMD").ok()).ok_or_else(|| anyhow!("no command given (--cmd or $WISKER_CMD)"))?;
    let cmd = cmd.trim_end_matches(['\r', '\n']).to_string();
    if !should_learn(&cmd, &app.cfg.record) || cmd.trim().starts_with("wisker ") {
        return Ok(0);
    }
    let cwd =
        cwd.or_else(|| std::env::var("WISKER_CWD").ok()).or_else(|| std::env::current_dir().ok().map(|p| p.to_string_lossy().into_owned()));
    let src = format!("hook:{}", shell.as_deref().unwrap_or("shell"));
    history::append(&app.paths.history_file(), &[HistoryRecord { ts: now_ms(), cmd, cwd, exit, dur: duration, src: Some(src) }])?;
    Ok(0)
}

pub fn import_history(app: &mut App, shell: Option<&str>, file: Option<&Path>) -> Result<i32> {
    let kinds: Vec<ShellHistory> = match shell {
        None | Some("all") => {
            if file.is_some() {
                bail!("--file needs --shell to know the file format");
            }
            ShellHistory::ALL.to_vec()
        }
        Some(s) => vec![ShellHistory::parse_name(s).ok_or_else(|| anyhow!("unknown shell {s:?} (bash, zsh, fish, pwsh)"))?],
    };
    let record_cfg = app.cfg.record.clone();
    let mut total = 0usize;
    for k in kinds {
        let Some(path) = file.map(Path::to_path_buf).or_else(|| k.default_path()) else { continue };
        let Ok(bytes) = std::fs::read(&path) else {
            if file.is_some() {
                bail!("cannot read {}", path.display());
            }
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let cmds = history::parse_shell_history(k, &text);
        let recs: Vec<HistoryRecord> =
            history::import_records(k, cmds, now_ms()).into_iter().filter(|r| should_learn(&r.cmd, &record_cfg)).collect();
        history::append(&app.paths.history_file(), &recs).with_context(|| format!("importing {}", path.display()))?;
        println!("{} {:<5} {} commands from {}", green(style::sym_ok()), k.name(), recs.len(), path.display());
        total += recs.len();
    }
    let t = Instant::now();
    let p = app.predictor()?;
    p.catch_up()?;
    p.save()?;
    println!("{}", gray(format!("learned {total} commands in {} ms", t.elapsed().as_millis())));
    Ok(0)
}

pub fn forget(app: &mut App, cmd: &str) -> Result<i32> {
    let path = app.paths.history_file();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let target = cmd.trim();
    let mut kept = String::with_capacity(text.len());
    let mut removed = 0usize;
    for line in text.lines() {
        match serde_json::from_str::<HistoryRecord>(line) {
            Ok(r) if r.cmd.trim() == target => removed += 1,
            _ => {
                kept.push_str(line);
                kept.push('\n');
            }
        }
    }
    if removed > 0 {
        let tmp = path.with_extension("jsonl.tmp");
        std::fs::write(&tmp, kept)?;
        std::fs::rename(&tmp, &path)?;
    }
    app.rebuild_predictor()?;
    println!("forgot {removed} occurrence(s) of {}", bold(target));
    println!("{}", gray("recorded workflow sessions are immutable and keep their own copy (they are the audit log)"));
    Ok(0)
}

pub fn relearn(app: &mut App) -> Result<i32> {
    let t = Instant::now();
    let s = app.rebuild_predictor()?.model.stats();
    println!("relearned {} observations ({} commands) in {} ms", s.observations, s.commands, t.elapsed().as_millis());
    Ok(0)
}

pub fn stats(app: &mut App) -> Result<i32> {
    let hist_bytes = std::fs::metadata(app.paths.history_file()).map(|m| m.len()).unwrap_or(0);
    let model_bytes = std::fs::metadata(app.paths.model_file()).map(|m| m.len()).unwrap_or(0);
    let t = Instant::now();
    let p = app.predictor()?;
    let load = t.elapsed();
    let s = p.model.stats();
    println!("{}", cyan("prediction model"));
    println!("  {} commands, {} observations, {} directories, {} trie nodes", s.commands, s.observations, s.directories, s.trie_nodes);
    println!(
        "  history {:.1} KiB, snapshot {:.1} KiB, loaded in {:.1} ms",
        hist_bytes as f64 / 1024.0,
        model_bytes as f64 / 1024.0,
        load.as_secs_f64() * 1000.0
    );
    println!(
        "  {} {}",
        gray("signal weights (learned):"),
        s.weights.iter().map(|(src, w)| format!("{} {:.2}", src.name(), w)).collect::<Vec<_>>().join(", ")
    );
    println!(
        "  {} {} rules{}",
        gray("fix rules:"),
        p.rules.len(),
        if p.rule_errors.is_empty() { String::new() } else { format!(" ({} invalid)", p.rule_errors.len()) }
    );
    let top = p.model.top(10);
    if !top.is_empty() {
        println!("  {}", gray("most used:"));
        for (cmd, n) in top {
            println!("    {:>5}  {}", n, cmd);
        }
    }
    let store = app.store()?;
    let refs = store.refs()?;
    println!("{}", cyan("workflow store"));
    println!("  {} objects, {} branches, HEAD {}", store.object_count(), refs.branches.len(), refs.head.as_deref().unwrap_or("-"));
    Ok(0)
}
