//! Fully local, offline backends: Ollama's chat API and any OpenAI-compatible
//! `/v1/chat/completions` server (llama.cpp, LM Studio, vLLM, LocalAI).

use anyhow::{Result, anyhow};
use serde_json::json;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::{Backend, LlmReply, LlmRequest};
use wisker_core::config::HttpBackendConfig;

pub struct OllamaChat {
    url: String,
    model: String,
    timeout: Duration,
}

impl OllamaChat {
    pub fn new(cfg: &HttpBackendConfig, model: Option<String>) -> Self {
        Self {
            url: cfg.url.clone().unwrap_or_else(|| "http://127.0.0.1:11434".into()),
            model: model.unwrap_or_else(|| "qwen2.5-coder:7b".into()),
            timeout: Duration::from_secs(cfg.timeout_secs.unwrap_or(600)),
        }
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
        let format = req.schema.and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok()).unwrap_or(json!("json"));
        let body = json!({
            "model": self.model,
            "messages": [{"role": "system", "content": req.system}, {"role": "user", "content": req.prompt}],
            "stream": false,
            "format": format,
            "keep_alive": "30m",
            "options": {"temperature": 0.2, "num_ctx": 16384},
        });
        let text = wisker_core::http::post_json(&format!("{}/api/chat", self.url.trim_end_matches('/')), &body.to_string(), self.timeout)?;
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
}

pub struct OpenAiChat {
    url: String,
    model: String,
    timeout: Duration,
}

impl OpenAiChat {
    pub fn new(cfg: &HttpBackendConfig, model: Option<String>) -> Self {
        Self {
            url: cfg.url.clone().unwrap_or_else(|| "http://127.0.0.1:8080".into()),
            model: model.unwrap_or_else(|| "local".into()),
            timeout: Duration::from_secs(cfg.timeout_secs.unwrap_or(600)),
        }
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
        let body = json!({
            "model": self.model,
            "messages": [{"role": "system", "content": req.system}, {"role": "user", "content": req.prompt}],
            "temperature": 0.2,
        });
        let text = wisker_core::http::post_json(
            &format!("{}/v1/chat/completions", self.url.trim_end_matches('/')),
            &body.to_string(),
            self.timeout,
        )?;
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
}
