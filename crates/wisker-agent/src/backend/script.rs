//! Deterministic backend that replays canned replies: for tests, demos and CI.
//! File format: one reply per line (JSON objects), or a JSON array of objects.

use anyhow::{Context, Result};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::AtomicBool;

use super::{Backend, LlmReply, LlmRequest};

pub struct Scripted {
    replies: VecDeque<String>,
    /// Every prompt received, for assertions.
    pub prompts: Vec<String>,
}

impl Scripted {
    pub fn new(replies: impl IntoIterator<Item = String>) -> Self {
        Self { replies: replies.into_iter().collect(), prompts: Vec::new() }
    }

    pub fn from_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).with_context(|| format!("reading script {}", path.display()))?;
        let trimmed = text.trim_start();
        let replies: Vec<String> = if trimmed.starts_with('[') {
            let v: Vec<serde_json::Value> = serde_json::from_str(trimmed)?;
            v.into_iter().map(|x| x.to_string()).collect()
        } else {
            text.lines().filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with("//")).map(str::to_string).collect()
        };
        Ok(Self::new(replies))
    }
}

impl Backend for Scripted {
    fn id(&self) -> String {
        "script".into()
    }
    fn model(&self) -> String {
        "scripted".into()
    }
    fn complete(&mut self, req: &LlmRequest<'_>, _cancel: &AtomicBool) -> Result<LlmReply> {
        self.prompts.push(req.prompt.to_string());
        let text = self.replies.pop_front().unwrap_or_else(|| {
            r#"{"thought":"script exhausted","plan":[],"action":"fail","summary":"scripted backend ran out of replies"}"#.to_string()
        });
        Ok(LlmReply { text, model: "scripted".into(), cost_usd: Some(0.0) })
    }
    fn check(&self) -> Result<String> {
        Ok(format!("{} scripted replies", self.replies.len()))
    }
}
