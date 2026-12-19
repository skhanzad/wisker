//! OpenAI Codex CLI (`codex exec`), authenticated by the user's own ChatGPT plan.
//! Runs in a read-only sandbox, ephemeral, with schema-constrained output.

use anyhow::{Context, Result, bail};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::{Backend, LlmReply, LlmRequest, resolve, run_cli};
use wisker_core::config::{CliBackendConfig, Effort};

pub struct CodexCli {
    bin: Option<String>,
    model: Option<String>,
    effort: Effort,
    extra: Vec<String>,
    timeout: Duration,
    tmp: PathBuf,
}

impl CodexCli {
    pub fn new(cfg: &CliBackendConfig, model: Option<String>, effort: Effort, tmp: PathBuf) -> Self {
        Self {
            bin: cfg.bin.clone(),
            model,
            effort,
            extra: cfg.extra_args.clone(),
            timeout: Duration::from_secs(cfg.timeout_secs.unwrap_or(900)),
            tmp,
        }
    }

    /// Codex's `model_reasoning_effort` stops at `xhigh`.
    fn reasoning_effort(&self) -> Option<&'static str> {
        match self.effort {
            Effort::Auto => None,
            Effort::Low => Some("low"),
            Effort::Medium => Some("medium"),
            Effort::High => Some("high"),
            Effort::Xhigh | Effort::Max => Some("xhigh"),
        }
    }
}

impl Backend for CodexCli {
    fn id(&self) -> String {
        "codex".into()
    }

    fn model(&self) -> String {
        self.model.clone().unwrap_or_else(|| "default".into())
    }

    fn complete(&mut self, req: &LlmRequest<'_>, cancel: &AtomicBool) -> Result<LlmReply> {
        let bin = resolve(&self.bin, "codex")?;
        std::fs::create_dir_all(&self.tmp)?;
        let nonce = wisker_core::ids::random_u64();
        let out_file = self.tmp.join(format!("codex-{nonce:016x}.txt"));
        let mut args: Vec<String> = vec![
            "exec".into(),
            "--skip-git-repo-check".into(),
            "--ephemeral".into(),
            "--color".into(),
            "never".into(),
            "-s".into(),
            "read-only".into(),
            "-o".into(),
            out_file.to_string_lossy().into_owned(),
        ];
        let schema_file = match req.schema {
            Some(schema) => {
                let p = self.tmp.join(format!("schema-{:016x}.json", wisker_core::fxhash::hash_bytes(schema.as_bytes())));
                if !p.exists() {
                    std::fs::write(&p, schema)?;
                }
                args.push("--output-schema".into());
                args.push(p.to_string_lossy().into_owned());
                Some(p)
            }
            None => None,
        };
        if let Some(m) = &self.model {
            args.push("-m".into());
            args.push(m.clone());
        }
        if let Some(level) = self.reasoning_effort() {
            args.push("-c".into());
            args.push(format!("model_reasoning_effort={level}"));
        }
        args.extend(self.extra.iter().cloned());
        args.push("-".into());
        let input = format!(
            "{}\n\nIMPORTANT: do not run any commands or use any tools; wisker executes commands. Answer directly with the JSON object.\n\n{}",
            req.system, req.prompt
        );
        let result = run_cli(&bin, &args, &input, req.cwd, self.timeout, cancel);
        let text = std::fs::read_to_string(&out_file);
        let _ = std::fs::remove_file(&out_file);
        let _ = schema_file;
        let (_, stderr, code) = result?;
        let text = text
            .with_context(|| format!("codex produced no final message (exit {code:?}): {}", wisker_core::text::one_line(&stderr, 400)))?;
        if text.trim().is_empty() {
            bail!("codex returned an empty message (exit {code:?})");
        }
        Ok(LlmReply { text, model: self.model(), cost_usd: None })
    }

    fn check(&self) -> Result<String> {
        let bin = resolve(&self.bin, "codex")?;
        let never = AtomicBool::new(false);
        let (out, _, _) = run_cli(&bin, &["--version".into()], "", &std::env::temp_dir(), Duration::from_secs(20), &never)?;
        Ok(format!("{} ({})", out.trim(), bin.display()))
    }

    fn effort(&self) -> Effort {
        self.effort
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_maps_onto_codex_levels() {
        let codex = |e| CodexCli::new(&CliBackendConfig::default(), None, e, std::env::temp_dir());
        assert_eq!(codex(Effort::Auto).reasoning_effort(), None);
        assert_eq!(codex(Effort::Medium).reasoning_effort(), Some("medium"));
        assert_eq!(codex(Effort::Max).reasoning_effort(), Some("xhigh"));
    }
}
