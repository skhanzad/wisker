//! Claude Code in print mode (`claude -p`), authenticated by the user's own Claude
//! subscription. Tools are disabled: Claude acts purely as the planner, wisker executes.

use anyhow::{Result, anyhow, bail};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::{Backend, LlmReply, LlmRequest, resolve, run_cli, takes_rich_args};
use wisker_core::config::{CliBackendConfig, Effort};

pub struct ClaudeCode {
    bin: Option<String>,
    model: Option<String>,
    effort: Effort,
    extra: Vec<String>,
    timeout: Duration,
}

impl ClaudeCode {
    pub fn new(cfg: &CliBackendConfig, model: Option<String>, effort: Effort) -> Self {
        Self {
            bin: cfg.bin.clone(),
            model,
            effort,
            extra: cfg.extra_args.clone(),
            timeout: Duration::from_secs(cfg.timeout_secs.unwrap_or(600)),
        }
    }

    /// Command-line arguments for one planning call. `rich`: the binary takes arbitrary
    /// arguments (not a batch-file shim), so the JSON schema can be passed.
    fn args(&self, rich: bool, schema: Option<&str>) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "-p".into(),
            "--output-format".into(),
            "json".into(),
            "--tools".into(),
            String::new(),
            "--no-session-persistence".into(),
            "--system-prompt".into(),
            "You are the planning engine of an agentic terminal. Follow the protocol in the user message exactly and reply with a single JSON object.".into(),
        ];
        if let Some(m) = &self.model {
            args.push("--model".into());
            args.push(m.clone());
        }
        if self.effort != Effort::Auto {
            // Claude Code takes every level as is: low, medium, high, xhigh, max.
            args.push("--effort".into());
            args.push(self.effort.to_string());
        }
        if rich && let Some(schema) = schema {
            args.push("--json-schema".into());
            args.push(schema.to_string());
        }
        args.extend(self.extra.iter().cloned());
        args
    }
}

/// Pull the answer out of `--output-format json`.
pub(crate) fn parse_output(stdout: &str) -> Result<(String, Option<String>, Option<f64>)> {
    let v: serde_json::Value = serde_json::from_str(stdout.trim())
        .or_else(|_| {
            // Tolerate stray lines before the JSON document.
            stdout
                .lines()
                .rev()
                .find(|l| l.trim_start().starts_with('{'))
                .map(serde_json::from_str)
                .unwrap_or_else(|| serde_json::from_str("null"))
        })
        .map_err(|e| anyhow!("unparseable Claude Code output: {e}"))?;
    if v.is_null() {
        bail!("Claude Code produced no JSON output");
    }
    if v.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false) {
        let msg = v.get("result").and_then(|r| r.as_str()).unwrap_or("unknown error");
        bail!("Claude Code reported an error: {msg}");
    }
    let text = match v.get("structured_output") {
        Some(s) if !s.is_null() => s.to_string(),
        _ => v.get("result").and_then(|r| r.as_str()).ok_or_else(|| anyhow!("Claude Code output has no result"))?.to_string(),
    };
    // The planning model is the one that produced the most output tokens.
    let model = v
        .get("modelUsage")
        .and_then(|m| m.as_object())
        .and_then(|m| m.iter().max_by_key(|(_, u)| u.get("outputTokens").and_then(|t| t.as_u64()).unwrap_or(0)).map(|(k, _)| k.clone()));
    let cost = v.get("total_cost_usd").and_then(|c| c.as_f64());
    Ok((text, model, cost))
}

impl Backend for ClaudeCode {
    fn id(&self) -> String {
        "claude".into()
    }

    fn model(&self) -> String {
        self.model.clone().unwrap_or_else(|| "default".into())
    }

    fn complete(&mut self, req: &LlmRequest<'_>, cancel: &AtomicBool) -> Result<LlmReply> {
        let bin = resolve(&self.bin, "claude")?;
        let args = self.args(takes_rich_args(&bin), req.schema);
        // The full protocol travels on stdin: no command-line length or quoting limits.
        let input = format!("{}\n\n{}", req.system, req.prompt);
        let (stdout, stderr, code) = run_cli(&bin, &args, &input, req.cwd, self.timeout, cancel)?;
        if code != Some(0) && stdout.trim().is_empty() {
            bail!("claude exited with {:?}: {}", code, wisker_core::text::one_line(&stderr, 400));
        }
        let (text, model, cost_usd) = parse_output(&stdout)?;
        Ok(LlmReply { text, model: model.unwrap_or_else(|| self.model()), cost_usd })
    }

    fn effort(&self) -> Effort {
        self.effort
    }

    fn check(&self) -> Result<String> {
        let bin = resolve(&self.bin, "claude")?;
        let never = AtomicBool::new(false);
        let (out, _, _) = run_cli(&bin, &["--version".into()], "", &std::env::temp_dir(), Duration::from_secs(20), &never)?;
        Ok(format!("{} ({})", out.trim(), bin.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_structured_and_plain_results() {
        let out = r#"{"type":"result","is_error":false,"result":"{\"ok\":true}","structured_output":{"ok":true},"total_cost_usd":0.01,"modelUsage":{"claude-haiku-5-5":{"outputTokens":16},"claude-opus-5-5":{"outputTokens":74}}}"#;
        let (text, model, cost) = parse_output(out).unwrap();
        assert_eq!(text, r#"{"ok":true}"#);
        assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(cost, Some(0.01));
        let out = "warning: something\n{\"is_error\":false,\"result\":\"hello\"}";
        assert_eq!(parse_output(out).unwrap().0, "hello");
        assert!(parse_output(r#"{"is_error":true,"result":"Not logged in"}"#).unwrap_err().to_string().contains("Not logged in"));
    }

    #[test]
    fn effort_becomes_a_flag_only_when_chosen() {
        let cfg = CliBackendConfig::default();
        let auto = ClaudeCode::new(&cfg, None, Effort::Auto).args(true, None);
        assert!(!auto.iter().any(|a| a == "--effort"));
        let max = ClaudeCode::new(&cfg, Some("opus".into()), Effort::Max).args(false, Some("{}"));
        let i = max.iter().position(|a| a == "--effort").expect("--effort passed");
        assert_eq!(max[i + 1], "max");
        assert!(!max.iter().any(|a| a == "--json-schema"), "schema needs rich args");
    }
}
