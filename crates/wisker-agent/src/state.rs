//! Event-sourced session state. The live agent and `resume` both build state by folding
//! the same events, so a resumed workflow sees exactly what the original saw.

use anyhow::Result;
use std::path::{Component, Path, PathBuf};

use wisker_store::{Decision, Entry, Event, ObjectId, SessionMode, SessionStatus, Store};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Command,
    Verification,
    Denied,
    Note,
}

#[derive(Debug, Clone)]
pub struct Step {
    pub kind: StepKind,
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub output: String,
    pub timed_out: bool,
    pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SessionState {
    pub goal: String,
    pub mode: SessionMode,
    pub verify: Option<String>,
    pub cwd: String,
    pub env_desc: String,
    pub backend: Option<String>,
    pub recipe: Option<ObjectId>,
    pub refinements: Vec<String>,
    pub plan: Vec<String>,
    pub steps: Vec<Step>,
    pub llm_calls: u32,
    pub cost_usd: f64,
    pub status: SessionStatus,
    pub summary: String,
    pub last_thought: String,
}

impl Default for SessionState {
    fn default() -> Self {
        Self {
            goal: String::new(),
            mode: SessionMode::Agent,
            verify: None,
            cwd: String::new(),
            env_desc: String::new(),
            backend: None,
            recipe: None,
            refinements: Vec::new(),
            plan: Vec::new(),
            steps: Vec::new(),
            llm_calls: 0,
            cost_usd: 0.0,
            status: SessionStatus::Running,
            summary: String::new(),
            last_thought: String::new(),
        }
    }
}

/// Lexically resolve `target` against `base` (no filesystem access, so replays are
/// deterministic). Handles `~`, absolute paths, `.` and `..`.
pub fn resolve_dir(base: &str, target: &str) -> PathBuf {
    let t = target.trim().trim_matches(|c| c == '"' || c == '\'');
    let joined = if t == "~" || t.starts_with("~/") || t.starts_with("~\\") {
        let home = dirs_home();
        if t.len() > 2 { home.join(&t[2..]) } else { home }
    } else {
        Path::new(base).join(t)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn dirs_home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// `cd <dir>` (or `Set-Location <dir>`, `chdir`) with nothing else on the line.
pub fn parse_cd(cmd: &str) -> Option<String> {
    let t = cmd.trim();
    let mut parts = t.splitn(2, char::is_whitespace);
    let first = parts.next()?.to_ascii_lowercase();
    if !matches!(first.as_str(), "cd" | "chdir" | "set-location" | "sl") {
        return None;
    }
    let rest = parts.next().unwrap_or("~").trim();
    let rest = rest.strip_prefix("-Path ").or_else(|| rest.strip_prefix("-LiteralPath ")).unwrap_or(rest).trim();
    if rest.contains(['&', '|', ';', '\n']) || rest.starts_with("/d ") {
        return None;
    }
    Some(if rest.is_empty() { "~".to_string() } else { rest.to_string() })
}

impl SessionState {
    /// Fold one event into the state. `blob` loads output/env blobs.
    pub fn apply(&mut self, ev: &Event, blob: &mut dyn FnMut(&ObjectId) -> Option<String>) {
        match ev {
            Event::SessionStart { mode, goal, cwd, backend, verify, recipe, env, .. } => {
                self.mode = *mode;
                self.goal = goal.clone();
                self.cwd = cwd.clone();
                self.backend = backend.clone();
                self.verify = verify.clone();
                self.recipe = *recipe;
                self.env_desc = env.as_ref().and_then(|id| blob(id)).unwrap_or_default();
                self.status = SessionStatus::Running;
            }
            Event::Refinement { text } => {
                self.refinements.push(text.clone());
                self.status = SessionStatus::Running;
            }
            Event::Plan { steps } => self.plan = steps.clone(),
            Event::LlmExchange { cost_usd, .. } => {
                self.llm_calls += 1;
                self.cost_usd += cost_usd.unwrap_or(0.0);
            }
            Event::Thought { text } => self.last_thought = text.clone(),
            Event::Approval { command, decision: Decision::Denied, reason, by, .. } => self.steps.push(Step {
                kind: StepKind::Denied,
                command: command.clone(),
                exit_code: None,
                duration_ms: 0,
                output: String::new(),
                timed_out: false,
                note: Some(format!("denied by {by}{}", reason.as_ref().map(|r| format!(": {r}")).unwrap_or_default())),
            }),
            Event::Approval { .. } | Event::Checkpoint { .. } => {}
            Event::Command { command, cwd, exit_code, duration_ms, output, timed_out, .. } => {
                if exit_code == &Some(0)
                    && let Some(target) = parse_cd(command)
                {
                    self.cwd = resolve_dir(cwd, &target).to_string_lossy().into_owned();
                }
                self.steps.push(Step {
                    kind: StepKind::Command,
                    command: command.clone(),
                    exit_code: *exit_code,
                    duration_ms: *duration_ms,
                    output: output.as_ref().and_then(|id| blob(id)).unwrap_or_default(),
                    timed_out: *timed_out,
                    note: None,
                });
            }
            Event::Verification { command, passed, exit_code, duration_ms, output } => self.steps.push(Step {
                kind: StepKind::Verification,
                command: command.clone(),
                exit_code: *exit_code,
                duration_ms: *duration_ms,
                output: output.as_ref().and_then(|id| blob(id)).unwrap_or_default(),
                timed_out: false,
                note: Some(if *passed { "verification passed".into() } else { "verification FAILED".into() }),
            }),
            Event::Note { text } => self.steps.push(Step {
                kind: StepKind::Note,
                command: String::new(),
                exit_code: None,
                duration_ms: 0,
                output: String::new(),
                timed_out: false,
                note: Some(text.clone()),
            }),
            Event::SessionEnd { status, summary } => {
                self.status = *status;
                self.summary = summary.clone();
            }
        }
    }

    /// Rebuild state from the workflow ending at `tip`.
    pub fn from_store(store: &mut Store, tip: ObjectId) -> Result<(Self, Vec<Entry>)> {
        let chain = store.session_chain(tip)?;
        let mut st = Self::default();
        for e in &chain {
            let mut load = |id: &ObjectId| store.get_blob_text(id).ok();
            st.apply(&e.event, &mut load);
        }
        Ok((st, chain))
    }

    pub fn command_count(&self) -> usize {
        self.steps.iter().filter(|s| matches!(s.kind, StepKind::Command | StepKind::Verification)).count()
    }

    /// How many times this exact command has failed in this session.
    pub fn failures_of(&self, command: &str) -> usize {
        self.steps.iter().filter(|s| s.kind == StepKind::Command && s.command == command && s.exit_code != Some(0)).count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cd_parsing_and_resolution() {
        assert_eq!(parse_cd("cd src").as_deref(), Some("src"));
        assert_eq!(parse_cd("Set-Location -Path ..").as_deref(), Some(".."));
        assert_eq!(parse_cd("cd"), Some("~".into()));
        assert_eq!(parse_cd("cd x && ls"), None);
        assert_eq!(parse_cd("cargo test"), None);
        let base = if cfg!(windows) { r"C:\work\proj" } else { "/work/proj" };
        let up = resolve_dir(base, "../other/./x");
        assert!(up.ends_with(Path::new("work").join("other").join("x")), "{up:?}");
    }
}
