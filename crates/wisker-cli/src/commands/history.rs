//! Versioning commands: sessions, log, show, diff, branch, checkout, restore, verify.

use anyhow::{Result, bail};
use serde_json::json;

use wisker_core::text::{head_tail, tail_utf8};
use wisker_core::time::{format_ago, format_utc, now_ms};
use wisker_store::diff::{DiffOp, diff_lines, transcript_lines};
use wisker_store::{Branch, Entry, Event, ObjectKind, SessionMode, Store};

use super::print_kv;
use crate::app::App;
use crate::style::{self, bold, cyan, gray, green, red, yellow};

fn mode_of(s: &str) -> Result<SessionMode> {
    Ok(match s {
        "agent" | "s" => SessionMode::Agent,
        "manual" | "m" => SessionMode::Manual,
        "replay" | "r" => SessionMode::Replay,
        other => bail!("unknown mode {other:?} (agent, manual or replay)"),
    })
}

pub fn print_sessions(store: &Store, limit: usize, mode: Option<SessionMode>) -> Result<usize> {
    let refs = store.refs()?;
    let mut rows: Vec<(&String, &Branch)> = refs.branches.iter().filter(|(_, b)| mode.is_none_or(|m| b.mode == Some(m))).collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.1.updated));
    let now = now_ms();
    let name_w = rows.iter().take(limit).map(|(n, _)| n.len()).max().unwrap_or(0);
    for (name, b) in rows.iter().take(limit) {
        let head = if refs.head.as_deref() == Some(name.as_str()) { cyan("*") } else { " ".into() };
        let status = b.status.map(style::status).unwrap_or_default();
        let pad = 12usize.saturating_sub(b.status.map_or(0, |s| s.as_str().len()));
        println!(
            "{head} {}  {status}{}{}  {}  {}",
            bold(format!("{name:<name_w$}")),
            " ".repeat(pad),
            gray(format!("{:>4} steps", b.steps)),
            gray(format!("{:>8}", format_ago(b.updated, now))),
            wisker_core::text::one_line(&b.title, 80)
        );
    }
    Ok(rows.len())
}

pub fn sessions(app: &mut App, limit: usize, mode: Option<&str>, json: bool) -> Result<i32> {
    let mode = mode.map(mode_of).transpose()?;
    let store = app.store()?;
    if json {
        let refs = store.refs()?;
        let mut v: Vec<_> = refs.branches.iter().filter(|(_, b)| mode.is_none_or(|m| b.mode == Some(m))).collect();
        v.sort_by_key(|r| std::cmp::Reverse(r.1.updated));
        let out: Vec<_> = v
            .into_iter()
            .take(limit)
            .map(|(name, b)| {
                json!({"branch": name, "head": refs.head.as_deref() == Some(name.as_str()), "tip": b.tip, "title": b.title, "mode": b.mode,
                       "status": b.status, "steps": b.steps, "cwd": b.cwd, "session": b.session, "created": b.created, "updated": b.updated})
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(0);
    }
    let total = print_sessions(store, limit, mode)?;
    if total == 0 {
        println!("{}", gray("no sessions yet: try `wisker do \"<goal>\"` or the interactive terminal (`wisker`)"));
    } else if total > limit {
        println!("{}", gray(format!("... {} more (use -n)", total - limit)));
    }
    Ok(0)
}

fn colored_summary(e: &Event) -> String {
    let s = e.summary();
    match e {
        Event::Command { exit_code, timed_out, interrupted, .. } => {
            if *exit_code == Some(0) && !timed_out && !interrupted {
                s
            } else {
                red(s)
            }
        }
        Event::Verification { passed, .. } => {
            if *passed {
                green(s)
            } else {
                red(s)
            }
        }
        Event::SessionStart { .. } => bold(s),
        Event::SessionEnd { status, .. } => format!("{} {}", style::status(*status), gray(s)),
        Event::Approval { .. } => yellow(s),
        Event::LlmExchange { .. } | Event::Thought { .. } | Event::Note { .. } | Event::Checkpoint { .. } => gray(s),
        Event::Refinement { .. } | Event::Plan { .. } => cyan(s),
    }
}

fn entry_json(e: &Entry) -> serde_json::Value {
    json!({"id": e.id, "parents": e.commit.parents, "session": e.commit.session, "seq": e.commit.seq, "ts": e.commit.ts, "author": e.commit.author, "event": e.event})
}

pub fn log(app: &mut App, rev: &str, limit: usize, json: bool) -> Result<i32> {
    let store = app.store()?;
    let tip = store.resolve(rev)?;
    let entries = store.log(tip, limit)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&entries.iter().map(entry_json).collect::<Vec<_>>())?);
        return Ok(0);
    }
    let now = now_ms();
    for e in &entries {
        println!(
            "{} {} {} {}",
            yellow(e.id.short()),
            gray(format!("{:>8}", format_ago(e.commit.ts, now))),
            gray(format!("{:<12}", wisker_core::text::one_line(&e.commit.author, 12))),
            colored_summary(&e.event)
        );
    }
    Ok(0)
}

fn blob_text(store: &mut Store, id: &wisker_store::ObjectId, full: bool, max: usize) -> String {
    match store.get_blob_text(id) {
        Ok(t) if full || t.len() <= max => t,
        Ok(t) => format!("{}\n{}", gray(format!("... ({} bytes, showing the last {max}; --full for all)", t.len())), tail_utf8(&t, max)),
        Err(e) => red(format!("<unreadable blob {}: {e}>", id.short())),
    }
}

pub fn show(app: &mut App, rev: &str, json: bool, full: bool) -> Result<i32> {
    let store = app.store()?;
    let id = store.resolve_object(rev)?;
    let Some((kind, data)) = store.get_any(&id)? else { bail!("object {} vanished", id.short()) };
    match kind {
        ObjectKind::Blob => {
            print!("{}", String::from_utf8_lossy(&data));
            return Ok(0);
        }
        ObjectKind::Event => {
            let ev: Event = serde_json::from_slice(&data)?;
            println!("{}", serde_json::to_string_pretty(&ev)?);
            return Ok(0);
        }
        ObjectKind::Commit => {}
    }
    let e = store.entry(&id)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&entry_json(&e))?);
        return Ok(0);
    }
    println!("{} {}", yellow("commit"), yellow(e.id.to_hex()));
    print_kv("session", &e.commit.session);
    print_kv("step", e.commit.seq);
    print_kv("author", &e.commit.author);
    print_kv("date", format_utc(e.commit.ts));
    if !e.commit.parents.is_empty() {
        print_kv("parent", e.commit.parents.iter().map(|p| p.short()).collect::<Vec<_>>().join(" "));
    }
    println!();
    println!("    {}", colored_summary(&e.event));
    println!();
    match &e.event {
        Event::SessionStart { goal, cwd, os, shell, backend, model, effort, verify, recipe, env, forked_from, .. } => {
            print_kv("goal", goal);
            print_kv("cwd", cwd);
            print_kv("platform", format!("{os} / {shell}"));
            if let Some(b) = backend {
                print_kv("backend", format!("{b} ({})", model.clone().unwrap_or_default()));
            }
            if let Some(e) = effort {
                print_kv("effort", e);
            }
            if let Some(v) = verify {
                print_kv("verify", v);
            }
            if let Some(f) = forked_from {
                print_kv("forked", f);
            }
            if let Some(env) = env {
                println!("\n{}\n{}", cyan("environment"), blob_text(store, env, full, 8000));
            }
            if let Some(r) = recipe {
                println!("{}\n{}", cyan("recipe"), blob_text(store, r, full, 16000));
            }
        }
        Event::Command { command, cwd, origin, output, output_bytes, .. } => {
            print_kv("command", command);
            print_kv("cwd", cwd);
            print_kv("origin", format!("{origin:?}").to_lowercase());
            if let Some(o) = output {
                println!("\n{} {}\n{}", cyan("output"), gray(format!("({output_bytes} bytes produced)")), blob_text(store, o, full, 8000));
            }
        }
        Event::Verification { command, output, .. } => {
            print_kv("command", command);
            if let Some(o) = output {
                println!("\n{}\n{}", cyan("output"), blob_text(store, o, full, 8000));
            }
        }
        Event::LlmExchange { request, response, model, cost_usd, error, .. } => {
            print_kv("model", model);
            if let Some(c) = cost_usd {
                print_kv("cost", format!("${c:.4}"));
            }
            if let Some(err) = error {
                print_kv("error", red(err));
            }
            let req = store.get_blob_text(request).unwrap_or_default();
            let req = if full { req } else { head_tail(&req, 1500, 2500) };
            println!("\n{}\n{}\n\n{}\n{}", cyan("request"), req, cyan("response"), blob_text(store, response, true, 0));
        }
        other => println!("{}", serde_json::to_string_pretty(other)?),
    }
    Ok(0)
}

pub fn diff(app: &mut App, a: &str, b: &str) -> Result<i32> {
    let store = app.store()?;
    let (ia, ib) = (store.resolve(a)?, store.resolve(b)?);
    let base = store.merge_base(ia, ib)?;
    let (ra, rb) = (store.range(base, ia)?, store.range(base, ib)?);
    match base {
        Some(id) => {
            let e = store.entry(&id)?;
            println!("{} {} {}", gray("common ancestor"), yellow(id.short()), gray(e.event.summary()));
        }
        None => println!("{}", gray("no common history: comparing complete transcripts")),
    }
    println!("{} {}  {} {}", red("---"), red(a), green("+++"), green(b));
    let la: Vec<String> = ra.iter().flat_map(|e| transcript_lines(&e.event)).collect();
    let lb: Vec<String> = rb.iter().flat_map(|e| transcript_lines(&e.event)).collect();
    let (va, vb): (Vec<&str>, Vec<&str>) = (la.iter().map(String::as_str).collect(), lb.iter().map(String::as_str).collect());
    let ops = diff_lines(&va, &vb);
    // Unified-style context: unchanged runs are collapsed to 2 lines around changes.
    let changed: Vec<bool> = ops.iter().map(|o| !matches!(o, DiffOp::Same(_))).collect();
    let near = |i: usize| changed[i.saturating_sub(2)..(i + 3).min(changed.len())].iter().any(|c| *c);
    let mut skipped = 0;
    let mut differences = 0;
    for (i, op) in ops.iter().enumerate() {
        match op {
            DiffOp::Same(l) if near(i) => {
                if skipped > 0 {
                    println!("{}", gray(format!("  ... {skipped} unchanged")));
                    skipped = 0;
                }
                println!("  {}", gray(l));
            }
            DiffOp::Same(_) => skipped += 1,
            DiffOp::Del(l) => {
                differences += 1;
                if skipped > 0 {
                    println!("{}", gray(format!("  ... {skipped} unchanged")));
                    skipped = 0;
                }
                println!("{}", red(format!("- {l}")));
            }
            DiffOp::Add(l) => {
                differences += 1;
                if skipped > 0 {
                    println!("{}", gray(format!("  ... {skipped} unchanged")));
                    skipped = 0;
                }
                println!("{}", green(format!("+ {l}")));
            }
        }
    }
    if skipped > 0 {
        println!("{}", gray(format!("  ... {skipped} unchanged")));
    }
    if differences == 0 {
        println!("{}", gray("(no differences)"));
    }
    Ok(0)
}

pub fn branch(app: &mut App, name: Option<&str>, rev: Option<&str>, delete: bool) -> Result<i32> {
    let store = app.store()?;
    let Some(name) = name else {
        let refs = store.refs()?;
        for (n, b) in &refs.branches {
            let head = if refs.head.as_deref() == Some(n.as_str()) { cyan("*") } else { " ".into() };
            println!("{head} {} {} {}", bold(n), yellow(b.tip.short()), gray(wisker_core::text::one_line(&b.title, 70)));
        }
        return Ok(0);
    };
    if delete {
        let full = store.find_branch(name)?.ok_or_else(|| anyhow::anyhow!("no branch {name:?}"))?;
        store.update_refs(&format!("delete {full}"), |r| {
            if r.head.as_deref() == Some(full.as_str()) {
                r.head = None;
            }
            r.branches.remove(&full);
            Ok(())
        })?;
        println!("deleted branch {full} {}", gray("(its commits stay in the store; the reflog records the old tip)"));
        return Ok(0);
    }
    if store.refs()?.branches.contains_key(name) {
        bail!("branch {name} already exists");
    }
    let at = store.resolve(rev.unwrap_or("HEAD"))?;
    let chain = store.session_chain(at)?;
    let commit = store.get_commit(&at)?;
    let (title, mode, cwd) = match chain.first().map(|e| &e.event) {
        Some(Event::SessionStart { goal, mode, cwd, .. }) => (wisker_core::text::one_line(goal, 120), Some(*mode), Some(cwd.clone())),
        _ => (String::new(), None, None),
    };
    let status = chain.last().and_then(|e| match &e.event {
        Event::SessionEnd { status, .. } => Some(*status),
        _ => None,
    });
    let now = now_ms();
    let b = Branch {
        tip: at,
        created: now,
        updated: now,
        title,
        mode,
        status,
        cwd,
        session: Some(commit.session.clone()),
        steps: chain.len() as u32,
    };
    let name_owned = name.to_string();
    store.update_refs(&format!("branch {name} at {}", at.short()), move |r| {
        r.branches.insert(name_owned, b);
        Ok(())
    })?;
    println!("created branch {} at {}", bold(name), yellow(at.short()));
    println!("{}", gray(format!("continue it with: wisker resume {name} --refine \"...\"")));
    Ok(0)
}

pub fn checkout(app: &mut App, rev: &str) -> Result<i32> {
    let store = app.store()?;
    let Some(b) = store.find_branch(rev)? else {
        bail!("{rev:?} is not a branch or session; create one with `wisker branch <name> {rev}`");
    };
    let name = b.clone();
    store.update_refs(&format!("checkout {b}"), move |r| {
        r.head = Some(name);
        Ok(())
    })?;
    println!("HEAD is now {}", bold(b));
    Ok(0)
}

pub fn restore(app: &mut App, rev: &str, yes: bool) -> Result<i32> {
    let store = app.store()?;
    let tip = store.resolve(rev)?;
    let chain = store.session_chain(tip)?;
    let Some((repo, sha, reason)) = chain.iter().rev().find_map(|e| match &e.event {
        Event::Checkpoint { repo, sha, reason } => Some((repo.clone(), sha.clone(), reason.clone())),
        _ => None,
    }) else {
        bail!("no git checkpoint recorded at or before {rev}");
    };
    println!("{} {}", cyan("checkpoint"), yellow(&sha[..sha.len().min(12)]));
    print_kv("repo", &repo);
    print_kv("taken", &reason);
    if !yes && !crate::ui::confirm(&format!("Restore the working tree of {repo} to this checkpoint?")) {
        println!("{}", gray("not restored (pass --yes to skip this question)"));
        return Ok(1);
    }
    let (repo, sha, safety) = wisker_agent::restore_checkpoint(store, rev)?;
    println!("{} restored {} to {}", green(style::sym_ok()), repo, yellow(&sha[..sha.len().min(12)]));
    if let Some(s) = safety {
        println!(
            "{}",
            gray(format!(
                "the previous state was saved first; undo with: git -C \"{repo}\" restore --source={s} --staged --worktree -- :/"
            ))
        );
    }
    Ok(0)
}

pub fn verify(app: &mut App) -> Result<i32> {
    let store = app.store()?;
    let t = std::time::Instant::now();
    let r = store.verify()?;
    let secs = t.elapsed().as_secs_f64().max(1e-9);
    println!(
        "{} objects ({} commits, {} events, {} blobs), {} branches, {:.1} MiB verified in {:.0} ms ({:.0} MiB/s)",
        r.objects,
        r.commits,
        r.events,
        r.blobs,
        r.branches,
        r.bytes as f64 / 1048576.0,
        secs * 1000.0,
        r.bytes as f64 / 1048576.0 / secs
    );
    if r.errors.is_empty() {
        println!("{} every object hash, reference and parent link is intact", green(style::sym_ok()));
        Ok(0)
    } else {
        for e in &r.errors {
            println!("{} {e}", red(style::sym_fail()));
        }
        Ok(1)
    }
}
