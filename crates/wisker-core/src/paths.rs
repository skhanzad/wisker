//! On-disk layout of a wisker home directory.
//!
//! ```text
//! <home>/
//!   config.toml        user configuration
//!   history.jsonl      append-only command observations (source of truth for learning)
//!   predict.bin        binary snapshot of the prediction model (a cache, rebuildable)
//!   store/             content-addressed, versioned workflow store
//!   recipes/           shareable automation recipes (*.toml)
//!   tmp/               scratch files for backend invocations
//! ```

use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Paths {
    pub home: PathBuf,
}

impl Paths {
    /// `$WISKER_HOME`, else the platform's local data dir (`%LOCALAPPDATA%\wisker`,
    /// `~/.local/share/wisker`, `~/Library/Application Support/wisker`).
    pub fn resolve() -> Self {
        if let Some(h) = std::env::var_os("WISKER_HOME").filter(|h| !h.is_empty()) {
            return Self { home: PathBuf::from(h) };
        }
        let base = dirs::data_local_dir()
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        Self { home: base.join("wisker") }
    }

    pub fn at(home: impl Into<PathBuf>) -> Self {
        Self { home: home.into() }
    }

    pub fn ensure(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.home)?;
        std::fs::create_dir_all(self.recipes_dir())?;
        std::fs::create_dir_all(self.tmp_dir())?;
        Ok(())
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.toml")
    }
    pub fn history_file(&self) -> PathBuf {
        self.home.join("history.jsonl")
    }
    pub fn model_file(&self) -> PathBuf {
        self.home.join("predict.bin")
    }
    pub fn store_dir(&self) -> PathBuf {
        self.home.join("store")
    }
    pub fn recipes_dir(&self) -> PathBuf {
        self.home.join("recipes")
    }
    pub fn tmp_dir(&self) -> PathBuf {
        self.home.join("tmp")
    }
    pub fn home(&self) -> &Path {
        &self.home
    }
}
