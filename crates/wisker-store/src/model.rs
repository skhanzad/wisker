//! The versioned data model: commits form a DAG; each commit carries exactly one event.
//! A workflow (session) is the first-parent chain from its `SessionStart` to a branch tip,
//! so branching a workflow is as cheap as creating a ref.

use serde::{Deserialize, Serialize};

use crate::id::ObjectId;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Commit {
    pub parents: Vec<ObjectId>,
    pub event: ObjectId,
    /// Session the commit was written by (informational; lineage follows `parents`).
    pub session: String,
    /// Depth from the session start.
    pub seq: u32,
    /// Milliseconds since the Unix epoch.
    pub ts: u64,
    /// `user`, `agent:<backend>`, `policy`, `replay`.
    pub author: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    Agent,
    Manual,
    Replay,
}

impl SessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Manual => "manual",
            Self::Replay => "replay",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Running,
    /// Finished and the verification command passed.
    Verified,
    /// Finished without a verification step.
    Completed,
    Failed,
    /// Stopped by the user.
    Aborted,
    /// Ran out of steps.
    Exhausted,
    /// Process died / Ctrl-C / backend unavailable: resumable.
    Interrupted,
    /// Waiting on an answer from the user.
    NeedsInput,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Verified => "verified",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Aborted => "aborted",
            Self::Exhausted => "exhausted",
            Self::Interrupted => "interrupted",
            Self::NeedsInput => "needs-input",
        }
    }

    pub fn is_terminal_success(self) -> bool {
        matches!(self, Self::Verified | Self::Completed)
    }

    pub fn is_resumable(self) -> bool {
        matches!(self, Self::Running | Self::Interrupted | Self::NeedsInput | Self::Exhausted | Self::Failed)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    User,
    Agent,
    Replay,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Approved,
    Denied,
    Edited,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    SessionStart {
        mode: SessionMode,
        goal: String,
        cwd: String,
        os: String,
        shell: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        backend: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Reasoning effort requested from the backend (`low`..`max`; absent = default).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
        /// User-specified verification command (the definition of done).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verify: Option<String>,
        /// Recipe document (blob) for replay sessions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recipe: Option<ObjectId>,
        /// Environment description captured at start (blob).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<ObjectId>,
        /// Session this one was forked from, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        forked_from: Option<String>,
    },
    /// The user refined the objective mid-flight (or when resuming/forking).
    Refinement {
        text: String,
    },
    Plan {
        steps: Vec<String>,
    },
    /// One model round-trip; request and response are stored verbatim as blobs.
    LlmExchange {
        backend: String,
        model: String,
        request: ObjectId,
        response: ObjectId,
        latency_ms: u64,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    Thought {
        text: String,
    },
    Approval {
        command: String,
        risk: String,
        decision: Decision,
        /// `user`, `policy:<mode>`, `session-rule`.
        by: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        edited: Option<String>,
    },
    Command {
        command: String,
        cwd: String,
        origin: Origin,
        exit_code: Option<i32>,
        duration_ms: u64,
        /// Cleaned output tail (blob).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<ObjectId>,
        output_bytes: u64,
        #[serde(default, skip_serializing_if = "is_false")]
        timed_out: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        interrupted: bool,
        /// Recipe step index for replay sessions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        step: Option<u32>,
    },
    Verification {
        command: String,
        passed: bool,
        exit_code: Option<i32>,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<ObjectId>,
    },
    /// Git working-tree snapshot taken before a risky step.
    Checkpoint {
        repo: String,
        sha: String,
        reason: String,
    },
    Note {
        text: String,
    },
    SessionEnd {
        status: SessionStatus,
        summary: String,
    },
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Event {
    pub fn kind(&self) -> &'static str {
        match self {
            Event::SessionStart { .. } => "start",
            Event::Refinement { .. } => "refine",
            Event::Plan { .. } => "plan",
            Event::LlmExchange { .. } => "llm",
            Event::Thought { .. } => "thought",
            Event::Approval { .. } => "approval",
            Event::Command { .. } => "command",
            Event::Verification { .. } => "verify",
            Event::Checkpoint { .. } => "checkpoint",
            Event::Note { .. } => "note",
            Event::SessionEnd { .. } => "end",
        }
    }

    /// One-line human summary used by `log` and `diff`.
    pub fn summary(&self) -> String {
        use wisker_core::text::one_line;
        match self {
            Event::SessionStart { mode, goal, backend, .. } => {
                format!(
                    "{} session: {}{}",
                    mode.as_str(),
                    one_line(goal, 100),
                    backend.as_ref().map(|b| format!(" [{b}]")).unwrap_or_default()
                )
            }
            Event::Refinement { text } => format!("refine: {}", one_line(text, 100)),
            Event::Plan { steps } => format!("plan ({} steps): {}", steps.len(), one_line(&steps.join("; "), 100)),
            Event::LlmExchange { backend, latency_ms, ok, error, .. } => match (ok, error) {
                (true, _) => format!("llm {backend} ({})", wisker_core::time::format_duration_ms(*latency_ms)),
                (false, e) => format!("llm {backend} failed: {}", one_line(e.as_deref().unwrap_or("?"), 80)),
            },
            Event::Thought { text } => format!("thought: {}", one_line(text, 100)),
            Event::Approval { command, decision, by, risk, .. } => {
                let d = match decision {
                    Decision::Approved => "approved",
                    Decision::Denied => "denied",
                    Decision::Edited => "edited",
                };
                format!("{d} by {by} [{risk}]: {}", one_line(command, 80))
            }
            Event::Command { command, exit_code, duration_ms, timed_out, interrupted, .. } => {
                let status = if *timed_out {
                    "timeout".to_string()
                } else if *interrupted {
                    "interrupted".to_string()
                } else {
                    exit_code.map(|c| format!("exit {c}")).unwrap_or_else(|| "no exit code".into())
                };
                format!("$ {}  → {status} ({})", one_line(command, 90), wisker_core::time::format_duration_ms(*duration_ms))
            }
            Event::Verification { command, passed, .. } => {
                format!("verify {}: {}", if *passed { "PASSED" } else { "FAILED" }, one_line(command, 90))
            }
            Event::Checkpoint { sha, .. } => format!("checkpoint git {}", &sha[..sha.len().min(10)]),
            Event::Note { text } => format!("note: {}", one_line(text, 100)),
            Event::SessionEnd { status, summary } => format!("end [{}]: {}", status.as_str(), one_line(summary, 100)),
        }
    }

    /// Blobs referenced by this event (for integrity checks).
    pub fn blob_refs(&self) -> Vec<ObjectId> {
        match self {
            Event::SessionStart { recipe, env, .. } => recipe.iter().chain(env.iter()).copied().collect(),
            Event::LlmExchange { request, response, .. } => vec![*request, *response],
            Event::Command { output, .. } | Event::Verification { output, .. } => output.iter().copied().collect(),
            _ => Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_json_is_compact_and_tagged() {
        let e = Event::Command {
            command: "cargo test".into(),
            cwd: "/x".into(),
            origin: Origin::Agent,
            exit_code: Some(0),
            duration_ms: 12,
            output: None,
            output_bytes: 0,
            timed_out: false,
            interrupted: false,
            step: None,
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.starts_with("{\"type\":\"command\""));
        assert!(!json.contains("timed_out"));
        assert_eq!(serde_json::from_str::<Event>(&json).unwrap(), e);
    }
}
