//! The shell session behind both terminal front-ends (the inline REPL and the split
//! layout): working directory and environment builtins, predictions, learning, and the
//! versioned `m/<id>` manual session. Nothing here prints; callers decide how to show
//! results.

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::Duration;

use wisker_agent::state::resolve_dir;
use wisker_core::context::{EnvSnapshot, ProjectInfo, detect_project, git_info};
use wisker_core::shell::{Flavor, split_words};
use wisker_core::text::tail_utf8;
use wisker_core::time::now_ms;
use wisker_exec::ExecResult;
use wisker_predict::slm::{SlmContext, SlmWorker, build_prompt};
use wisker_predict::{HistoryRecord, Predictor, Query};
use wisker_store::{Event, Origin, Recorder, SessionMode, SessionStatus};

use crate::app::App;
use crate::editor::{Assist, Candidate};
use crate::style;

pub struct Last {
    pub cmd: String,
    pub exit: Option<i32>,
    pub output: String,
    pub interrupted: bool,
}

impl Last {
    pub fn failed(&self) -> bool {
        self.exit.is_some_and(|c| c != 0) && !self.interrupted
    }
}

pub struct State {
    pub cwd: PathBuf,
    pub prev_dir: Option<PathBuf>,
    pub last: Option<Last>,
    pub recent: Vec<(String, Option<i32>)>,
    pub project: ProjectInfo,
    manual: Option<Recorder>,
    manual_commands: u32,
    manual_broken: bool,
    pub last_exit: i32,
}

impl State {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            project: detect_project(&cwd),
            cwd,
            prev_dir: None,
            last: None,
            recent: Vec::new(),
            manual: None,
            manual_commands: 0,
            manual_broken: false,
            last_exit: 0,
        }
    }

    /// Branch of the manual session, once one has been recorded.
    pub fn manual_branch(&self) -> Option<&str> {
        self.manual.as_ref().map(|r| r.branch.as_str())
    }

    /// The goal Ctrl+G hands to the agent when nothing is typed: fix the last failure.
    /// Returns (goal, verification command).
    pub fn fix_last_failure_goal(&self) -> Option<(String, String)> {
        let l = self.last.as_ref().filter(|l| l.failed())?;
        let goal = format!(
            "The command `{}` failed with exit code {}. Diagnose the root cause and fix it, so that the command succeeds.\n\nIts output ended with:\n{}",
            l.cmd,
            l.exit.unwrap_or(-1),
            tail_utf8(&l.output, 3000)
        );
        Some((goal, l.cmd.clone()))
    }
}

/// Predictions for the line editor: the statistical model on every keystroke, the local
/// SLM (if configured) when the user pauses and the model is unsure.
pub struct ShellAssist<'a> {
    pub predictor: &'a mut Predictor,
    pub cwd: &'a str,
    pub last: Option<&'a Last>,
    pub project: &'a ProjectInfo,
    pub slm: Option<&'a mut SlmWorker>,
    pub slm_ctx: Option<&'a SlmContext>,
    pub debounce: Duration,
    pub slm_score: f32,
    /// Generation of the outstanding SLM request.
    pub pending: Option<u64>,
    /// Score of the best statistical suggestion for the current line.
    pub top: f32,
}

impl Assist for ShellAssist<'_> {
    fn suggest(&mut self, line: &str) -> Vec<Candidate> {
        let q = Query {
            buffer: line,
            cwd: Some(self.cwd),
            last_cmd: self.last.map(|l| l.cmd.as_str()),
            last_exit: self.last.and_then(|l| l.exit),
            last_output: self.last.map(|l| l.output.as_str()),
            project: Some(self.project),
            now: now_ms(),
            limit: 6,
        };
        let out: Vec<Candidate> =
            self.predictor.predict(&q).into_iter().map(|s| Candidate { text: s.text, source: s.source.name(), score: s.score }).collect();
        self.top = out.first().map_or(0.0, |c| c.score);
        out
    }

    fn debounce(&self) -> Option<Duration> {
        self.slm.is_some().then_some(self.debounce)
    }

    fn idle(&mut self, line: &str) {
        // A confident statistical prediction needs no second opinion.
        if self.top >= 0.85 {
            return;
        }
        if let (Some(w), Some(ctx)) = (self.slm.as_deref_mut(), self.slm_ctx) {
            self.pending = Some(w.request(build_prompt(ctx, line), line.to_string()));
        }
    }

    fn pending(&self) -> bool {
        self.pending.is_some()
    }

    fn poll(&mut self, line: &str) -> Option<Candidate> {
        let generation = self.pending?;
        let done = self.slm.as_deref_mut()?.poll()?;
        if done.generation < generation {
            return None;
        }
        self.pending = None;
        let text = done.line?;
        (text.len() > line.len() && text.starts_with(line)).then_some(Candidate { text, source: "slm", score: self.slm_score })
    }

    fn reject(&mut self, text: &str) {
        self.predictor.model.reject(text);
    }
}

pub fn short_dir(p: &Path) -> String {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
    let (base, rest) = match home.as_deref().and_then(|h| p.strip_prefix(h).ok()) {
        Some(rest) => ("~".to_string(), rest.to_path_buf()),
        None => (String::new(), p.to_path_buf()),
    };
    let parts: Vec<String> = rest.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let sep = std::path::MAIN_SEPARATOR;
    if base.is_empty() {
        if parts.len() <= 4 {
            return p.display().to_string();
        }
        let ell = if style::fancy() { "…" } else { "..." };
        return format!("{}{sep}{ell}{sep}{}", parts[0].trim_end_matches(['\\', '/']), parts[parts.len() - 2..].join(&sep.to_string()));
    }
    match parts.len() {
        0 => base,
        n if n <= 3 => format!("{base}{sep}{}", parts.join(&sep.to_string())),
        n => {
            let ell = if style::fancy() { "…" } else { "..." };
            format!("{base}{sep}{ell}{sep}{}", parts[n - 2..].join(&sep.to_string()))
        }
    }
}

/// Current git branch (or `@<sha>` when detached) of `dir`.
pub fn git_branch(dir: &Path) -> Option<String> {
    git_info(dir).and_then(|g| g.branch.or(g.detached.map(|d| format!("@{d}"))))
}

pub fn slm_context(app: &App, st: &State) -> SlmContext {
    SlmContext {
        os: std::env::consts::OS.into(),
        shell: app.shell.name(),
        cwd: st.cwd.display().to_string(),
        git_branch: git_info(&st.cwd).and_then(|g| g.branch),
        project: st.project.kinds.iter().map(|k| k.name().to_string()).collect(),
        recent: st.recent.iter().rev().take(8).rev().cloned().collect(),
        last_output: st.last.as_ref().map(|l| tail_utf8(&l.output, 1500).to_string()),
    }
}

fn var_value(app: &App, name: &str) -> String {
    let hit = app.env.iter().rev().find(|(k, _)| if cfg!(windows) { k.eq_ignore_ascii_case(name) } else { k == name });
    match hit {
        Some((_, v)) => v.clone().unwrap_or_default(),
        None => std::env::var(name).unwrap_or_default(),
    }
}

/// Expand `$NAME`, `${NAME}`, `$env:NAME` and `%NAME%` against the overlay and process env.
pub fn expand_vars(app: &App, s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    let ident = |j: usize| {
        let mut k = j;
        while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_') {
            k += 1;
        }
        k
    };
    while i < b.len() {
        match b[i] {
            b'$' if s[i + 1..].starts_with('{') => {
                if let Some(end) = s[i + 2..].find('}') {
                    out.push_str(&var_value(app, &s[i + 2..i + 2 + end]));
                    i += end + 3;
                    continue;
                }
            }
            b'$' => {
                let start = if s.get(i + 1..i + 5).is_some_and(|p| p.eq_ignore_ascii_case("env:")) { i + 5 } else { i + 1 };
                let end = ident(start);
                if end > start {
                    out.push_str(&var_value(app, &s[start..end]));
                    i = end;
                    continue;
                }
            }
            b'%' => {
                let end = ident(i + 1);
                if end > i + 1 && b.get(end) == Some(&b'%') {
                    out.push_str(&var_value(app, &s[i + 1..end]));
                    i = end + 1;
                    continue;
                }
            }
            _ => {}
        }
        let ch = s[i..].chars().next().expect("in bounds");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

pub fn unquote(v: &str) -> &str {
    let v = v.trim();
    for q in ['"', '\''] {
        if v.len() >= 2 && v.starts_with(q) && v.ends_with(q) {
            return &v[1..v.len() - 1];
        }
    }
    v
}

fn set_env(app: &mut App, name: &str, value: Option<String>) {
    app.env.retain(|(k, _)| if cfg!(windows) { !k.eq_ignore_ascii_case(name) } else { k != name });
    app.env.push((name.to_string(), value));
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_') && !n.as_bytes()[0].is_ascii_digit()
}

/// Environment changes must outlive a single command, so wisker handles them itself.
/// Returns whether `line` was such a builtin.
pub fn env_builtin(app: &mut App, line: &str) -> bool {
    if let Some(rest) = line.strip_prefix("export ") {
        for assignment in split_words(rest, true).unwrap_or_default() {
            if let Some((k, v)) = assignment.split_once('=')
                && valid_name(k)
            {
                let v = expand_vars(app, v);
                set_env(app, k, Some(v));
            }
        }
        return true;
    }
    if let Some(rest) = line.strip_prefix("unset ") {
        for name in rest.split_whitespace() {
            set_env(app, name, None);
        }
        return true;
    }
    if line.len() > 5
        && line[..5].eq_ignore_ascii_case("$env:")
        && let Some((k, v)) = line[5..].split_once('=')
    {
        let k = k.trim();
        if valid_name(k) {
            let v = expand_vars(app, unquote(v));
            set_env(app, k, Some(v));
            return true;
        }
        return false;
    }
    if app.shell.flavor == Flavor::Cmd
        && line.len() > 4
        && line[..4].eq_ignore_ascii_case("set ")
        && let Some((k, v)) = line[4..].split_once('=')
        && valid_name(k.trim())
    {
        let v = expand_vars(app, v);
        set_env(app, k.trim(), Some(v));
        return true;
    }
    false
}

/// `cd` handled in-process so the directory persists. `Ok(Some(dir))` asks the caller to
/// show the new directory (`cd -`); `Err` is the message to show.
pub fn change_dir(app: &mut App, st: &mut State, target: &str, original: &str, private: bool) -> Result<Option<String>, String> {
    let target = unquote(target);
    let new = if target == "-" {
        match st.prev_dir.clone() {
            Some(p) => p,
            None => return Err("cd: no previous directory".into()),
        }
    } else {
        resolve_dir(&st.cwd.to_string_lossy(), &expand_vars(app, target))
    };
    let ok = new.is_dir() && std::env::set_current_dir(&new).is_ok();
    let shown = if ok {
        st.prev_dir = Some(std::mem::replace(&mut st.cwd, new.clone()));
        st.project = detect_project(&st.cwd);
        Ok((target == "-").then(|| st.cwd.display().to_string()))
    } else {
        Err(format!("cd: no such directory: {}", new.display()))
    };
    let exit = Some(if ok { 0 } else { 1 });
    if !private {
        let cwd = st.prev_dir.clone().filter(|_| ok).unwrap_or_else(|| st.cwd.clone());
        learn(app, original, &cwd, exit, 0);
        let _ = record_manual(app, st, original, &cwd, exit, 0, "", 0, false);
    }
    st.last_exit = if ok { 0 } else { 1 };
    shown
}

pub fn learn(app: &mut App, cmd: &str, cwd: &Path, exit: Option<i32>, ms: u64) {
    if let Ok(p) = app.predictor() {
        let rec = HistoryRecord {
            ts: now_ms(),
            cmd: cmd.to_string(),
            cwd: Some(cwd.to_string_lossy().into_owned()),
            exit,
            dur: Some(ms),
            src: Some("repl".into()),
        };
        let _ = p.record(rec);
    }
}

pub fn interrupted_exit(code: Option<i32>) -> bool {
    // 130 = SIGINT; 0xC000013A = STATUS_CONTROL_C_EXIT on Windows.
    matches!(code, Some(130) | Some(-1073741510))
}

/// What a finished command means for the user.
pub struct Outcome {
    pub interrupted: bool,
    pub failed: bool,
    /// A known fix for the failure: (command, rule name).
    pub fix: Option<(String, String)>,
    /// Recording into the store failed (recording is off for the rest of the run).
    pub warning: Option<String>,
}

/// Book-keeping after a command ran: learn it, version it, remember its output for
/// predictions and Ctrl+G, and look up a fix if it failed.
pub fn after_command(app: &mut App, st: &mut State, cmd: &str, r: &ExecResult, interrupted: bool, private: bool) -> Outcome {
    let interrupted = interrupted || r.interrupted || interrupted_exit(r.exit_code);
    let ms = r.duration.as_millis() as u64;
    let failed = !r.success() && !interrupted;
    let cwd = st.cwd.clone();
    let mut warning = None;
    if !private {
        learn(app, cmd, &cwd, r.exit_code, ms);
        warning = record_manual(app, st, cmd, &cwd, r.exit_code, ms, &r.output, r.output_bytes, interrupted);
    }
    let fix = if failed {
        app.predictor().ok().and_then(|p| p.rules.fixes(cmd, r.exit_code, &r.output).into_iter().next()).map(|f| (f.command, f.rule))
    } else {
        None
    };
    st.last_exit = r.exit_code.unwrap_or(1);
    st.recent.push((cmd.to_string(), r.exit_code));
    if st.recent.len() > 16 {
        st.recent.remove(0);
    }
    st.last = Some(Last { cmd: cmd.to_string(), exit: r.exit_code, output: r.output.clone(), interrupted });
    st.project = detect_project(&st.cwd);
    Outcome { interrupted, failed, fix, warning }
}

/// Version manual commands as an `m/<id>` session (output tails included, redacted).
/// Returns a warning when recording fails (it is then disabled for this run).
#[allow(clippy::too_many_arguments)]
pub fn record_manual(
    app: &mut App,
    st: &mut State,
    cmd: &str,
    cwd: &Path,
    exit: Option<i32>,
    ms: u64,
    output: &str,
    output_bytes: u64,
    interrupted: bool,
) -> Option<String> {
    if !app.cfg.record.manual_sessions || st.manual_broken {
        return None;
    }
    if app.cfg.record.redact_secrets && wisker_core::privacy::looks_sensitive(cmd) {
        return None;
    }
    let redact = app.cfg.record.redact_secrets;
    let shell_name = app.shell.name();
    let Ok(store) = app.store() else { return None };
    let mut go = || -> Result<()> {
        let cwd_s = cwd.to_string_lossy().into_owned();
        if st.manual.is_none() {
            let env = store.put_blob(EnvSnapshot::capture(cwd, &shell_name).describe().as_bytes())?;
            let start = Event::SessionStart {
                mode: SessionMode::Manual,
                goal: format!("interactive session in {cwd_s}"),
                cwd: cwd_s.clone(),
                os: std::env::consts::OS.into(),
                shell: shell_name.clone(),
                backend: None,
                model: None,
                effort: None,
                verify: None,
                recipe: None,
                env: Some(env),
                forked_from: None,
            };
            st.manual = Some(Recorder::begin(store, &start, "user")?);
        }
        let out = if output.is_empty() {
            None
        } else if redact {
            Some(store.put_blob(wisker_core::privacy::redact(output).as_bytes())?)
        } else {
            Some(store.put_blob(output.as_bytes())?)
        };
        let ev = Event::Command {
            command: cmd.to_string(),
            cwd: cwd_s,
            origin: Origin::User,
            exit_code: exit,
            duration_ms: ms,
            output: out,
            output_bytes,
            timed_out: false,
            interrupted,
            step: None,
        };
        st.manual.as_mut().expect("manual session started").record(store, &ev, "user")?;
        st.manual_commands += 1;
        Ok(())
    };
    match go() {
        Ok(()) => None,
        Err(e) => {
            st.manual_broken = true;
            Some(format!("{e:#} (manual session recording disabled for this run)"))
        }
    }
}

/// Close the manual session (if any commands were recorded).
pub fn finish(app: &mut App, st: &mut State) {
    if let Some(mut rec) = st.manual.take()
        && let Ok(store) = app.store()
    {
        let ev =
            Event::SessionEnd { status: SessionStatus::Completed, summary: format!("{} command(s) run interactively", st.manual_commands) };
        let _ = rec.record(store, &ev, "user");
        let _ = store.sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_dirs() {
        let home = PathBuf::from(std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap());
        let sep = std::path::MAIN_SEPARATOR;
        assert_eq!(short_dir(&home), "~");
        assert_eq!(short_dir(&home.join("a").join("b")), format!("~{sep}a{sep}b"));
        assert!(short_dir(&home.join("a").join("b").join("c").join("d")).ends_with(&format!("{sep}c{sep}d")));
    }

    #[test]
    fn quoting_helpers() {
        assert_eq!(unquote("\"a b\""), "a b");
        assert_eq!(unquote("'x'"), "x");
        assert_eq!(unquote("plain"), "plain");
        assert!(valid_name("PATH") && valid_name("_X1") && !valid_name("1X") && !valid_name("A-B"));
    }
}
