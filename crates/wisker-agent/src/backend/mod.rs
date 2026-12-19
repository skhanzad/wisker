//! Model backends. wisker owns execution, approvals and versioning; a backend only
//! turns a prompt into the next action. That keeps behavior identical across
//! Claude Code, Codex CLI and fully local models.

mod claude;
mod codex;
mod local;
mod script;

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use wisker_core::config::{Config, Effort};
use wisker_core::paths::Paths;

pub use claude::ClaudeCode;
pub use codex::CodexCli;
pub use local::{OllamaChat, OpenAiChat};
pub use script::Scripted;

pub struct LlmRequest<'a> {
    pub system: &'a str,
    pub prompt: &'a str,
    pub cwd: &'a Path,
    /// JSON schema for structured output, when the backend supports it.
    pub schema: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct LlmReply {
    pub text: String,
    pub model: String,
    pub cost_usd: Option<f64>,
}

pub trait Backend: Send {
    /// Short identifier: `claude`, `codex`, `ollama`, `openai`, `script`.
    fn id(&self) -> String;
    fn model(&self) -> String;
    fn complete(&mut self, req: &LlmRequest<'_>, cancel: &AtomicBool) -> Result<LlmReply>;
    /// Is the backend usable? Returns a human description (version, endpoint...).
    fn check(&self) -> Result<String>;
    /// Reasoning effort this backend asks its model for.
    fn effort(&self) -> Effort {
        Effort::Auto
    }
}

/// Build a backend from a spec: `claude`, `codex`, `ollama[:model]`, `openai[:model]`,
/// `script:<path>`. `model` overrides the configured model; `effort` is passed to the
/// provider in its own terms (`auto` leaves the provider's default).
pub fn create(spec: &str, cfg: &Config, paths: &Paths, model: Option<&str>, effort: Effort) -> Result<Box<dyn Backend>> {
    let (kind, arg) = match spec.split_once(':') {
        Some((k, a)) => (k, Some(a)),
        None => (spec, None),
    };
    let pick = |configured: &Option<String>| model.map(str::to_string).or_else(|| arg.map(str::to_string)).or_else(|| configured.clone());
    Ok(match kind {
        "claude" | "claude-code" => {
            Box::new(ClaudeCode::new(&cfg.backends.claude, pick(&cfg.backends.claude.model).or(cfg.agent.model.clone()), effort))
        }
        "codex" | "chatgpt" => Box::new(CodexCli::new(
            &cfg.backends.codex,
            pick(&cfg.backends.codex.model).or(cfg.agent.model.clone()),
            effort,
            paths.tmp_dir(),
        )),
        "ollama" => Box::new(OllamaChat::new(&cfg.backends.ollama, pick(&cfg.backends.ollama.model), effort)),
        "openai" | "local" | "llamacpp" | "lmstudio" => {
            Box::new(OpenAiChat::new(&cfg.backends.openai, pick(&cfg.backends.openai.model), effort))
        }
        "script" => Box::new(Scripted::from_file(Path::new(arg.ok_or_else(|| anyhow!("script backend needs a path: script:<file>"))?))?),
        other => bail!("unknown backend {other:?} (expected claude, codex, ollama, openai or script:<file>)"),
    })
}

/// Run a CLI with `stdin` piped in, enforcing a timeout and honoring cancellation.
/// Returns (stdout, stderr, exit code).
pub(crate) fn run_cli(
    program: &Path,
    args: &[String],
    stdin: &str,
    cwd: &Path,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<(String, String, Option<i32>)> {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().with_context(|| format!("starting {}", program.display()))?;
    let mut sin = child.stdin.take().expect("piped stdin");
    let input = stdin.to_string();
    let writer = std::thread::spawn(move || {
        let _ = sin.write_all(input.as_bytes());
    });
    let mut out = child.stdout.take().expect("piped stdout");
    let mut err = child.stderr.take().expect("piped stderr");
    let out_t = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = out.read_to_end(&mut s);
        s
    });
    let err_t = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = err.read_to_end(&mut s);
        s
    });
    let start = Instant::now();
    let mut nap = Duration::from_millis(2);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if cancel.load(Ordering::Relaxed) {
            wisker_exec::kill_tree(&mut child, true);
            let _ = child.wait();
            bail!("cancelled");
        }
        if start.elapsed() > timeout {
            wisker_exec::kill_tree(&mut child, true);
            let _ = child.wait();
            bail!("{} timed out after {:?}", program.display(), timeout);
        }
        std::thread::sleep(nap);
        nap = (nap * 2).min(Duration::from_millis(25));
    };
    let _ = writer.join();
    let stdout = String::from_utf8_lossy(&out_t.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_t.join().unwrap_or_default()).into_owned();
    Ok((stdout, stderr, status.code()))
}

pub(crate) fn resolve(bin: &Option<String>, default: &str) -> Result<PathBuf> {
    let name = bin.as_deref().unwrap_or(default);
    wisker_core::shell::resolve_program(name)
        .ok_or_else(|| anyhow!("`{name}` was not found on PATH; install it or set backends.{default}.bin in config.toml"))
}

/// Can this program receive arbitrary (multi-line, quoted) arguments safely? Batch-file
/// shims (npm's `.cmd`) go through cmd.exe argument parsing, so we keep those simple.
pub(crate) fn takes_rich_args(p: &Path) -> bool {
    !p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}
