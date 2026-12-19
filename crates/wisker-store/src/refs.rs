//! Named refs (branches) and HEAD, persisted atomically, with an append-only reflog so
//! that every move of every ref is auditable.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::id::ObjectId;
use crate::model::{SessionMode, SessionStatus};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Refs {
    /// Name of the branch HEAD points at.
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub branches: BTreeMap<String, Branch>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Branch {
    pub tip: ObjectId,
    pub created: u64,
    pub updated: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub mode: Option<SessionMode>,
    #[serde(default)]
    pub status: Option<SessionStatus>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub steps: u32,
}

impl Refs {
    pub fn head_tip(&self) -> Option<ObjectId> {
        self.head.as_ref().and_then(|h| self.branches.get(h)).map(|b| b.tip)
    }
}

#[derive(Serialize)]
struct ReflogEntry<'a> {
    ts: u64,
    #[serde(rename = "ref")]
    name: &'a str,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    reason: &'a str,
}

pub struct RefStore {
    path: PathBuf,
    reflog: PathBuf,
    lock: File,
}

impl RefStore {
    pub fn open(dir: &Path) -> Result<Self> {
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("refs.lock"))
            .context("opening refs.lock")?;
        Ok(Self { path: dir.join("refs.json"), reflog: dir.join("reflog.jsonl"), lock })
    }

    pub fn read(&self) -> Result<Refs> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", self.path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Refs::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    /// Read-modify-write under an exclusive lock; changes to tips are written to the reflog.
    pub fn update<T>(&self, reason: &str, f: impl FnOnce(&mut Refs) -> Result<T>) -> Result<T> {
        self.lock.lock().context("locking refs")?;
        let result = (|| {
            let mut refs = self.read()?;
            let before: BTreeMap<String, ObjectId> = refs.branches.iter().map(|(k, v)| (k.clone(), v.tip)).collect();
            let head_before = refs.head.clone();
            let out = f(&mut refs)?;
            let tmp = self.path.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&refs)?).context("writing refs")?;
            std::fs::rename(&tmp, &self.path).context("committing refs")?;

            let now = wisker_core::time::now_ms();
            let mut log = String::new();
            let mut push = |name: &str, old: Option<ObjectId>, new: Option<ObjectId>| {
                if old != new
                    && let Ok(line) = serde_json::to_string(&ReflogEntry { ts: now, name, old, new, reason })
                {
                    log.push_str(&line);
                    log.push('\n');
                }
            };
            for (name, b) in &refs.branches {
                push(name, before.get(name).copied(), Some(b.tip));
            }
            for (name, old) in &before {
                if !refs.branches.contains_key(name) {
                    push(name, Some(*old), None);
                }
            }
            if refs.head != head_before {
                let new_head = refs.head_tip();
                push("HEAD", head_before.as_ref().and_then(|h| before.get(h).copied()), new_head);
            }
            if !log.is_empty() {
                let mut f = OpenOptions::new().create(true).append(true).open(&self.reflog)?;
                f.write_all(log.as_bytes())?;
            }
            Ok(out)
        })();
        let _ = self.lock.unlock();
        result
    }

    pub fn reflog_path(&self) -> &Path {
        &self.reflog
    }
}
