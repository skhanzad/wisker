//! Optional local small language model for inline completion.
//!
//! The SLM never sits on the keystroke path. Statistical suggestions render instantly;
//! the SLM runs on a worker thread, requests are coalesced (only the newest matters),
//! results are cached by prompt, and a late answer is used only if it still extends
//! what the user has typed since. Works with Ollama (`/api/generate`, raw mode) and any
//! OpenAI-compatible `/v1/completions` server (llama.cpp, LM Studio, vLLM, LocalAI).

use anyhow::{Result, anyhow};
use serde_json::json;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Duration;

use wisker_core::config::PredictConfig;
use wisker_core::fxhash::{FxHashMap, hash_bytes};

pub trait Completer: Send {
    /// Continue `prompt`; returns raw generated text.
    fn complete(&self, prompt: &str) -> Result<String>;
    fn describe(&self) -> String;
}

pub struct Ollama {
    pub url: String,
    pub model: String,
    pub timeout: Duration,
}

impl Completer for Ollama {
    fn complete(&self, prompt: &str) -> Result<String> {
        let body = json!({
            "model": self.model,
            "prompt": prompt,
            "raw": true,
            "stream": false,
            "keep_alive": "30m",
            "options": {"num_predict": 48, "temperature": 0.1, "top_p": 0.9, "stop": ["\n", "\r"]},
        });
        let text =
            wisker_core::http::post_json(&format!("{}/api/generate", self.url.trim_end_matches('/')), &body.to_string(), self.timeout)?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        v.get("response").and_then(|r| r.as_str()).map(str::to_string).ok_or_else(|| anyhow!("unexpected Ollama response"))
    }
    fn describe(&self) -> String {
        format!("ollama:{} @ {}", self.model, self.url)
    }
}

pub struct OpenAiCompat {
    pub url: String,
    pub model: String,
    pub timeout: Duration,
}

impl Completer for OpenAiCompat {
    fn complete(&self, prompt: &str) -> Result<String> {
        let body = json!({"model": self.model, "prompt": prompt, "max_tokens": 48, "temperature": 0.1, "stop": ["\n"]});
        let text =
            wisker_core::http::post_json(&format!("{}/v1/completions", self.url.trim_end_matches('/')), &body.to_string(), self.timeout)?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        v.pointer("/choices/0/text").and_then(|r| r.as_str()).map(str::to_string).ok_or_else(|| anyhow!("unexpected completion response"))
    }
    fn describe(&self) -> String {
        format!("openai-compatible:{} @ {}", self.model, self.url)
    }
}

pub fn from_config(cfg: &PredictConfig) -> Option<Box<dyn Completer>> {
    let timeout = Duration::from_millis(cfg.slm_timeout_ms.max(100));
    match cfg.slm.as_str() {
        "ollama" => Some(Box::new(Ollama { url: cfg.slm_url.clone(), model: cfg.slm_model.clone(), timeout })),
        "openai" | "llamacpp" | "llama.cpp" | "lmstudio" => {
            Some(Box::new(OpenAiCompat { url: cfg.slm_url.clone(), model: cfg.slm_model.clone(), timeout }))
        }
        _ => None,
    }
}

/// What the SLM sees: a compact, privacy-filtered transcript.
#[derive(Debug, Clone, Default)]
pub struct SlmContext {
    pub os: String,
    pub shell: String,
    pub cwd: String,
    pub git_branch: Option<String>,
    pub project: Vec<String>,
    /// (command, exit code), oldest first.
    pub recent: Vec<(String, Option<i32>)>,
    /// Cleaned tail of the last command's output.
    pub last_output: Option<String>,
}

pub fn build_prompt(ctx: &SlmContext, buffer: &str) -> String {
    let mut p = format!("# {} terminal on {}. cwd: {}", ctx.shell, ctx.os, ctx.cwd);
    if let Some(b) = &ctx.git_branch {
        p.push_str(&format!(" (git branch {b})"));
    }
    if !ctx.project.is_empty() {
        p.push_str(&format!(" (project: {})", ctx.project.join(", ")));
    }
    p.push('\n');
    let n = ctx.recent.len();
    for (i, (cmd, code)) in ctx.recent.iter().enumerate() {
        let cmd = wisker_core::privacy::redact(cmd);
        p.push_str(&format!("$ {}\n", wisker_core::text::one_line(&cmd, 200)));
        let is_last = i + 1 == n;
        if is_last && let Some(out) = &ctx.last_output {
            let out = wisker_core::privacy::redact(out);
            let tail: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
            for l in &tail[tail.len().saturating_sub(4)..] {
                p.push_str(&format!("# {}\n", wisker_core::text::one_line(l, 160)));
            }
        }
        if let Some(c) = code.filter(|c| *c != 0) {
            p.push_str(&format!("# (exit {c})\n"));
        }
    }
    p.push_str("$ ");
    p.push_str(buffer);
    p
}

/// Turn a raw generation into a full command line extending `buffer`, or reject it.
pub fn clean_completion(buffer: &str, raw: &str) -> Option<String> {
    let first = raw.split(['\n', '\r']).next().unwrap_or("");
    let first = first.trim_end();
    if first.is_empty() || first.starts_with('#') || first.contains("$ ") || first.len() > 300 {
        return None;
    }
    let line = format!("{buffer}{first}");
    (line.trim().len() > buffer.trim().len()).then_some(line)
}

pub struct Job {
    pub generation: u64,
    pub prompt: String,
    pub buffer: String,
}

#[derive(Debug, Clone)]
pub struct Done {
    pub generation: u64,
    pub buffer: String,
    /// Full command line suggested by the model, if any.
    pub line: Option<String>,
    pub error: Option<String>,
}

pub struct SlmWorker {
    tx: Sender<Job>,
    rx: Receiver<Done>,
    generation: u64,
    pub name: String,
}

impl SlmWorker {
    pub fn spawn(completer: Box<dyn Completer>) -> Self {
        let name = completer.describe();
        let (job_tx, job_rx) = mpsc::channel::<Job>();
        let (done_tx, done_rx) = mpsc::channel::<Done>();
        std::thread::Builder::new()
            .name("wisker-slm".into())
            .spawn(move || {
                let mut cache: FxHashMap<u64, Option<String>> = FxHashMap::default();
                while let Ok(mut job) = job_rx.recv() {
                    // Coalesce: only the newest request is worth answering.
                    loop {
                        match job_rx.try_recv() {
                            Ok(newer) => job = newer,
                            Err(TryRecvError::Empty) => break,
                            Err(TryRecvError::Disconnected) => return,
                        }
                    }
                    let key = hash_bytes(job.prompt.as_bytes());
                    let (line, error) = match cache.get(&key) {
                        Some(hit) => (hit.clone(), None),
                        None => match completer.complete(&job.prompt) {
                            Ok(raw) => {
                                let line = clean_completion(&job.buffer, &raw);
                                if cache.len() > 2048 {
                                    cache.clear();
                                }
                                cache.insert(key, line.clone());
                                (line, None)
                            }
                            Err(e) => (None, Some(e.to_string())),
                        },
                    };
                    if done_tx.send(Done { generation: job.generation, buffer: job.buffer, line, error }).is_err() {
                        return;
                    }
                }
            })
            .expect("spawn SLM worker");
        Self { tx: job_tx, rx: done_rx, generation: 0, name }
    }

    /// Queue a request; returns its generation number.
    pub fn request(&mut self, prompt: String, buffer: String) -> u64 {
        self.generation += 1;
        let _ = self.tx.send(Job { generation: self.generation, prompt, buffer });
        self.generation
    }

    /// Latest finished result, if any (drains older ones).
    pub fn poll(&self) -> Option<Done> {
        let mut last = None;
        while let Ok(d) = self.rx.try_recv() {
            last = Some(d);
        }
        last
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    impl Completer for Echo {
        fn complete(&self, prompt: &str) -> Result<String> {
            std::thread::sleep(Duration::from_millis(5));
            Ok(if prompt.ends_with("git pu") { "sh origin main\n# junk".into() } else { "".into() })
        }
        fn describe(&self) -> String {
            "echo".into()
        }
    }

    #[test]
    fn prompt_and_cleaning() {
        let ctx = SlmContext {
            os: "linux".into(),
            shell: "bash".into(),
            cwd: "/r".into(),
            git_branch: Some("main".into()),
            project: vec!["rust".into()],
            recent: vec![("cargo build".into(), Some(101)), ("export TOKEN=abcdefgh123".into(), Some(0))],
            last_output: Some("error: x\n\nwarning: y".into()),
        };
        let p = build_prompt(&ctx, "git pu");
        assert!(p.contains("# (exit 101)"));
        assert!(!p.contains("abcdefgh123"), "secrets must be redacted: {p}");
        assert!(p.ends_with("$ git pu"));
        assert_eq!(clean_completion("git pu", "sh origin main\n").as_deref(), Some("git push origin main"));
        assert_eq!(clean_completion("x", "# comment"), None);
        assert_eq!(clean_completion("x", "   "), None);
    }

    #[test]
    fn worker_coalesces_and_answers() {
        let mut w = SlmWorker::spawn(Box::new(Echo));
        w.request("a".into(), "a".into());
        let g = w.request("$ git pu".into(), "git pu".into());
        let start = std::time::Instant::now();
        let done = loop {
            if let Some(d) = w.poll().filter(|d| d.generation == g) {
                break d;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(done.line.as_deref(), Some("git push origin main"));
    }
}
