//! wisker-predict: proactive command prediction.
//!
//! Hot path budget: a keystroke-to-suggestion round trip is a handful of microseconds
//! (one radix-trie walk plus a rerank of at most ~48 candidates). The optional local
//! SLM refines suggestions asynchronously and never blocks typing.

pub mod heads;
pub mod history;
pub mod model;
pub mod persist;
pub mod project;
pub mod rules;
pub mod slm;
pub mod trie;

use anyhow::Result;
use std::path::PathBuf;

use wisker_core::config::{Config, RecordConfig};
use wisker_core::paths::Paths;

pub use history::HistoryRecord;
pub use model::{Model, Query, Source, Suggestion};
pub use rules::{Fix, Rules};

/// Should this command be learned at all? (privacy filters)
pub fn should_learn(cmd: &str, cfg: &RecordConfig) -> bool {
    let t = cmd.trim();
    let private = cfg.ignore_space_prefixed && cmd.starts_with(' ');
    let secret = cfg.redact_secrets && wisker_core::privacy::looks_sensitive(t);
    !t.is_empty() && cfg.learn && !private && !secret
}

/// The model plus its persistence: snapshot + append-only history log.
pub struct Predictor {
    pub model: Model,
    pub rules: Rules,
    pub rule_errors: Vec<String>,
    model_path: PathBuf,
    history_path: PathBuf,
    offset: u64,
    unsaved: u32,
    record: RecordConfig,
}

impl Predictor {
    /// Load the snapshot and absorb any history appended since (e.g. by shell hooks).
    pub fn open(paths: &Paths, cfg: &Config) -> Result<Self> {
        let hl = cfg.predict.half_life_days;
        let (model, offset) = persist::load(&paths.model_file(), hl).unwrap_or_else(|_| (Model::new(hl), 0));
        let (rules, rule_errors) = Rules::with_user(&cfg.rules);
        let mut p = Self {
            model,
            rules,
            rule_errors,
            model_path: paths.model_file(),
            history_path: paths.history_file(),
            offset,
            unsaved: 0,
            record: cfg.record.clone(),
        };
        p.catch_up()?;
        Ok(p)
    }

    /// Discard the snapshot and relearn everything from the history log.
    pub fn rebuild(paths: &Paths, cfg: &Config) -> Result<Self> {
        let _ = std::fs::remove_file(paths.model_file());
        let mut p = Self::open(paths, cfg)?;
        p.save()?;
        Ok(p)
    }

    /// Absorb history records appended since the last call. Returns how many.
    pub fn catch_up(&mut self) -> Result<usize> {
        let (recs, off) = history::read_from(&self.history_path, self.offset)?;
        if off < self.offset {
            // The log shrank (rotated/edited): relearn from scratch.
            self.model = Model::new(self.model.half_life_ms / 86_400_000.0);
        }
        for r in &recs {
            self.model.observe(&r.cmd, r.cwd.as_deref(), r.exit, r.ts);
        }
        self.offset = off;
        self.unsaved += recs.len() as u32;
        Ok(recs.len())
    }

    /// Log a command (if privacy filters allow) and learn from it.
    pub fn record(&mut self, rec: HistoryRecord) -> Result<bool> {
        if !should_learn(&rec.cmd, &self.record) {
            return Ok(false);
        }
        history::append(&self.history_path, &[rec])?;
        self.catch_up()?;
        if self.unsaved >= 25 {
            self.save()?;
        }
        Ok(true)
    }

    pub fn save(&mut self) -> Result<()> {
        persist::save(&self.model, self.offset, &self.model_path)?;
        self.unsaved = 0;
        Ok(())
    }

    pub fn predict(&self, q: &Query<'_>) -> Vec<Suggestion> {
        self.model.predict(q, &self.rules)
    }

    pub fn history_path(&self) -> &std::path::Path {
        &self.history_path
    }
}

impl Drop for Predictor {
    fn drop(&mut self) {
        if self.unsaved > 0 {
            let _ = self.save();
        }
    }
}
