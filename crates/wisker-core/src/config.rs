//! User configuration (`<home>/config.toml`). Every field has a sensible default so an
//! empty or partial file is always valid.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub shell: ShellConfig,
    pub agent: AgentConfig,
    pub predict: PredictConfig,
    pub record: RecordConfig,
    pub backends: BackendsConfig,
    pub ui: UiConfig,
    /// Extra output-aware fix rules, appended to the built-in set.
    pub rules: Vec<RuleConfig>,
}

/// How hard the planning model should think. `Auto` leaves the provider's default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    #[default]
    Auto,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl Effort {
    pub const ALL: [Effort; 6] = [Effort::Auto, Effort::Low, Effort::Medium, Effort::High, Effort::Xhigh, Effort::Max];

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.trim().to_ascii_lowercase().as_str() {
            "" | "auto" | "default" => Self::Auto,
            "low" | "min" | "minimal" => Self::Low,
            "medium" | "med" | "normal" => Self::Medium,
            "high" => Self::High,
            "xhigh" | "x-high" | "extra-high" | "extra" => Self::Xhigh,
            "max" | "maximum" => Self::Max,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    /// The next level, wrapping around (for cycling in the UI).
    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|e| *e == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// The closest level on a low/medium/high scale (for providers that stop at high).
    pub fn three_level(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High | Self::Xhigh | Self::Max => Some("high"),
        }
    }
}

impl std::fmt::Display for Effort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiConfig {
    /// `split`: the shell and the agent side by side (a vertical split), or `inline`:
    /// the classic single-column terminal.
    pub layout: String,
    /// Width of the shell pane in the split layout, in percent of the window.
    pub split_percent: u16,
    /// Mouse wheel scrolling and click-to-focus in the split layout. Hold Shift while
    /// dragging to select text.
    pub mouse: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self { layout: "split".into(), split_percent: 55, mouse: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ShellConfig {
    /// Shell used for commands that need one (pipes, redirects, builtins).
    /// `None` = auto: pwsh/powershell on Windows, `$SHELL` or `/bin/sh` elsewhere.
    /// Accepts `pwsh`, `powershell`, `cmd`, `bash`, `zsh`, `sh` or an absolute path.
    pub program: Option<String>,
    /// Load the user's shell profile for each command (slower, but sees aliases).
    pub load_profile: bool,
    /// Programs that need a real TTY and therefore run without output capture.
    pub interactive: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AgentConfig {
    /// `claude`, `codex`, `ollama[:model]`, `openai[:model]` or `script:<file>`.
    pub backend: String,
    pub model: Option<String>,
    /// `auto` (the provider's default), `low`, `medium`, `high`, `xhigh` or `max`.
    pub effort: Effort,
    pub max_steps: u32,
    /// `paranoid` | `safe` | `auto` | `yolo` (see `wisker_exec::policy`).
    pub approval: String,
    pub command_timeout_secs: u64,
    /// Snapshot the git working tree before risky agent commands so it can be restored.
    pub checkpoints: bool,
    /// Byte budget for command output included in each model prompt.
    pub output_context_bytes: usize,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            backend: "claude".into(),
            model: None,
            effort: Effort::Auto,
            max_steps: 30,
            approval: "safe".into(),
            command_timeout_secs: 900,
            checkpoints: true,
            output_context_bytes: 6_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PredictConfig {
    pub enabled: bool,
    /// Local small language model for inline completion: `off`, `ollama` or `openai`
    /// (any OpenAI-compatible `/v1/completions` server: llama.cpp, LM Studio, vLLM...).
    pub slm: String,
    pub slm_url: String,
    pub slm_model: String,
    pub slm_timeout_ms: u64,
    /// Idle time after a keystroke before the SLM is consulted.
    pub debounce_ms: u64,
    /// The SLM suggestion replaces the statistical one only when the latter scores below this.
    pub slm_override_below: f32,
    /// Frecency half-life.
    pub half_life_days: f64,
}

impl Default for PredictConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            slm: "off".into(),
            slm_url: "http://127.0.0.1:11434".into(),
            slm_model: "qwen2.5-coder:0.5b".into(),
            slm_timeout_ms: 1_500,
            debounce_ms: 90,
            slm_override_below: 0.35,
            half_life_days: 14.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RecordConfig {
    /// Version manual REPL commands too (each REPL run becomes an `m/<id>` session).
    pub manual_sessions: bool,
    /// Bytes of output tail kept per command in the store.
    pub output_tail_bytes: usize,
    /// Learn from commands (feed the prediction model).
    pub learn: bool,
    /// Like HISTCONTROL=ignorespace: commands starting with a space are never learned or stored.
    pub ignore_space_prefixed: bool,
    /// Skip learning commands that look like they contain secrets, and redact secrets in outputs.
    pub redact_secrets: bool,
}

impl Default for RecordConfig {
    fn default() -> Self {
        Self { manual_sessions: true, output_tail_bytes: 64 * 1024, learn: true, ignore_space_prefixed: true, redact_secrets: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BackendsConfig {
    pub claude: CliBackendConfig,
    pub codex: CliBackendConfig,
    pub ollama: HttpBackendConfig,
    pub openai: HttpBackendConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct CliBackendConfig {
    /// Executable name or path (defaults to `claude` / `codex`).
    pub bin: Option<String>,
    pub model: Option<String>,
    pub extra_args: Vec<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HttpBackendConfig {
    pub url: Option<String>,
    pub model: Option<String>,
    pub timeout_secs: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct RuleConfig {
    pub name: String,
    /// Regex matched against the (ANSI-stripped) output tail.
    pub output: String,
    /// Optional regex the failing command must match.
    pub command: Option<String>,
    /// Fire only when the command failed (default true).
    pub on_success: bool,
    /// Suggested command; `$1`.. are output captures, `{cmd}` the failed command,
    /// `{args1}` everything after the first word.
    pub suggest: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str(&text).with_context(|| format!("invalid config file {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_config_uses_defaults() {
        let cfg: Config = toml::from_str("[agent]\nbackend = \"codex\"\n").unwrap();
        assert_eq!(cfg.agent.backend, "codex");
        assert_eq!(cfg.agent.max_steps, 30);
        assert!(cfg.predict.enabled);
    }

    #[test]
    fn roundtrip() {
        let cfg = Config::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(back.agent.backend, cfg.agent.backend);
        assert_eq!(back.ui.layout, "split");
    }

    #[test]
    fn effort_levels_parse_cycle_and_serialize() {
        let cfg: Config = toml::from_str("[agent]\neffort = \"xhigh\"\n").unwrap();
        assert_eq!(cfg.agent.effort, Effort::Xhigh);
        assert_eq!(Effort::parse("Extra-High"), Some(Effort::Xhigh));
        assert_eq!(Effort::parse("default"), Some(Effort::Auto));
        assert_eq!(Effort::parse("ludicrous"), None);
        assert_eq!(Effort::Max.next(), Effort::Auto);
        assert_eq!(Effort::Auto.next(), Effort::Low);
        assert_eq!(Effort::Max.three_level(), Some("high"));
        assert!(toml::to_string(&cfg).unwrap().contains("effort = \"xhigh\""));
    }
}
