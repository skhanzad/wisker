//! Fully local, offline backends: Ollama's chat API and any OpenAI-compatible
//! `/v1/chat/completions` server (llama.cpp, LM Studio, vLLM, LocalAI).
//!
//! Effort maps onto each API's own knob (`think` for Ollama, `reasoning_effort` for
//! OpenAI-compatible servers). Models and servers that do not support it reject the
//! field, so a rejected request is retried once without it and the knob is then left
//! off for the rest of the session.

use anyhow::{Result, anyhow};
use serde_json::json;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::{Backend, LlmReply, LlmRequest};
use wisker_core::config::{Effort, HttpBackendConfig};

/// POST `body`; if the server rejects the effort field (`field` named in the error),
/// drop it from the body, remember that, and try once more.
fn post_with_optional(url: &str, mut body: serde_json::Value, field: &str, enabled: &mut bool, timeout: Duration) -> Result<String> {
    if !*enabled {
        body.as_object_mut().map(|o| o.remove(field));
    }
    match wisker_core::http::post_json(url, &body.to_string(), timeout) {
        Err(e) if *enabled && e.to_string().to_ascii_lowercase().contains(field.split('_').next().unwrap_or(field)) => {
            *enabled = false;
            body.as_object_mut().map(|o| o.remove(field));
            wisker_core::http::post_json(url, &body.to_string(), timeout)
        }
        other => other,
    }
}

pub struct OllamaChat {
    url: String,
    model: String,
    effort: Effort,
    /// Still sending `think` (cleared when the model rejects it).
    think: bool,
    timeout: Duration,
}

impl OllamaChat {
    pub fn new(cfg: &HttpBackendConfig, model: Option<String>, effort: Effort) -> Self {
        Self {
            url: cfg.url.clone().unwrap_or_else(|| "http://127.0.0.1:11434".into()),
            model: model.unwrap_or_else(|| "qwen2.5-coder:7b".into()),
            effort,
            think: effort != Effort::Auto,
            timeout: Duration::from_secs(cfg.timeout_secs.unwrap_or(600)),
        }
    }

    fn body(&self, req: &LlmRequest<'_>) -> serde_json::Value {
        let format = req.schema.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()).unwrap_or(json!("json"));
        let mut body = json!({
            "model": self.model,
            "messages": [{"role": "system", "content": req.system}, {"role": "user", "content": req.prompt}],
            "stream": false,
            "format": format,
            "keep_alive": "30m",
            "options": {"temperature": 0.2, "num_ctx": 16384},
        });
        if let Some(level) = self.effort.three_level() {
            body["think"] = json!(level);
        }
        body
    }
}

impl Backend for OllamaChat {
    fn id(&self) -> String {
        "ollama".into()
    }
    fn model(&self) -> String {
        self.model.clone()
    }
    fn complete(&mut self, req: &LlmRequest<'_>, _cancel: &AtomicBool) -> Result<LlmReply> {
        let url = format!("{}/api/chat", self.url.trim_end_matches('/'));
        let body = self.body(req);
        let text = post_with_optional(&url, body, "think", &mut self.think, self.timeout)?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        let content = v.pointer("/message/content").and_then(|c| c.as_str()).ok_or_else(|| anyhow!("unexpected Ollama response"))?;
        Ok(LlmReply { text: content.to_string(), model: self.model.clone(), cost_usd: Some(0.0) })
    }
    fn check(&self) -> Result<String> {
        let r = wisker_core::http::get(&format!("{}/api/tags", self.url.trim_end_matches('/')), Duration::from_secs(3))?;
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap_or_default();
        let models: Vec<String> = v
            .get("models")
            .and_then(|m| m.as_array())
            .map(|a| a.iter().filter_map(|m| m.get("name")?.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        let has = models.iter().any(|m| *m == self.model || m.split(':').next() == Some(self.model.as_str()));
        Ok(format!("{} at {} ({} models{})", self.model, self.url, models.len(), if has { "" } else { "; model not pulled yet" }))
    }
    fn effort(&self) -> Effort {
        self.effort
    }
}

pub struct OpenAiChat {
    url: String,
    model: String,
    effort: Effort,
    /// Still sending `reasoning_effort` (cleared when the server rejects it).
    reasoning: bool,
    timeout: Duration,
}

impl OpenAiChat {
    pub fn new(cfg: &HttpBackendConfig, model: Option<String>, effort: Effort) -> Self {
        Self {
            url: cfg.url.clone().unwrap_or_else(|| "http://127.0.0.1:8080".into()),
            model: model.unwrap_or_else(|| "local".into()),
            effort,
            reasoning: effort != Effort::Auto,
            timeout: Duration::from_secs(cfg.timeout_secs.unwrap_or(600)),
        }
    }

    fn body(&self, req: &LlmRequest<'_>) -> serde_json::Value {
        let mut body = json!({
            "model": self.model,
            "messages": [{"role": "system", "content": req.system}, {"role": "user", "content": req.prompt}],
            "temperature": 0.2,
        });
        if let Some(level) = self.effort.three_level() {
            body["reasoning_effort"] = json!(level);
        }
        body
    }
}

impl Backend for OpenAiChat {
    fn id(&self) -> String {
        "openai".into()
    }
    fn model(&self) -> String {
        self.model.clone()
    }
    fn complete(&mut self, req: &LlmRequest<'_>, _cancel: &AtomicBool) -> Result<LlmReply> {
        let url = format!("{}/v1/chat/completions", self.url.trim_end_matches('/'));
        let body = self.body(req);
        let text = post_with_optional(&url, body, "reasoning_effort", &mut self.reasoning, self.timeout)?;
        let v: serde_json::Value = serde_json::from_str(&text)?;
        let content = v
            .pointer("/choices/0/message/content")
            .and_then(|c| c.as_str())
            .ok_or_else(|| anyhow!("unexpected chat completion response"))?;
        Ok(LlmReply { text: content.to_string(), model: self.model.clone(), cost_usd: Some(0.0) })
    }
    fn check(&self) -> Result<String> {
        let r = wisker_core::http::get(&format!("{}/v1/models", self.url.trim_end_matches('/')), Duration::from_secs(3))?;
        Ok(format!("{} at {} (HTTP {})", self.model, self.url, r.status))
    }
    fn effort(&self) -> Effort {
        self.effort
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> LlmRequest<'static> {
        LlmRequest { system: "s", prompt: "p", cwd: std::path::Path::new("."), schema: None }
    }

    #[test]
    fn effort_fields_are_sent_only_when_chosen() {
        let cfg = HttpBackendConfig::default();
        assert!(OllamaChat::new(&cfg, None, Effort::Auto).body(&req()).get("think").is_none());
        assert_eq!(OllamaChat::new(&cfg, None, Effort::Max).body(&req())["think"], "high");
        assert!(OpenAiChat::new(&cfg, None, Effort::Auto).body(&req()).get("reasoning_effort").is_none());
        assert_eq!(OpenAiChat::new(&cfg, None, Effort::Low).body(&req())["reasoning_effort"], "low");
    }
}
