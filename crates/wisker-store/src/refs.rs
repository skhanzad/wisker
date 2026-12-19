//! Named refs (branches) and HEAD.
//!
//! Refs are log-structured: the append-only reflog (`reflog.jsonl`) is the source of
//! truth. Every update appends one line per changed ref (old tip, new tip, reason, and
//! the ref's full new state) in a single write under `refs.lock`, so an update costs an
//! append instead of a file rewrite, and every move of every ref stays auditable.
//! `refs.json` is a compacted snapshot (state + the reflog offset it covers) rewritten
//! atomically every [`SNAPSHOT_EVERY`] updates to bound cold-start replay. Each handle
//! caches the state and only reads reflog bytes appended since its last look.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::id::ObjectId;
use crate::model::{SessionMode, SessionStatus};

/// Reflog lines between snapshot rewrites.
const SNAPSHOT_EVERY: u32 = 1000;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Refs {
    /// Name of the branch HEAD points at.
    #[serde(default)]
    pub head: Option<String>,
    #[serde(default)]
    pub branches: BTreeMap<String, Branch>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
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

#[derive(Serialize, Deserialize)]
struct Snapshot {
    #[serde(flatten)]
    refs: Refs,
    /// Reflog byte offset this snapshot reflects. Absent in snapshots written before
    /// refs became log-structured (those were rewritten on every update, so current).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reflog_offset: Option<u64>,
}

#[derive(Serialize, Deserialize)]
struct LogLine {
    ts: u64,
    #[serde(rename = "ref")]
    name: String,
    old: Option<ObjectId>,
    new: Option<ObjectId>,
    reason: String,
    /// The branch's full state after the change (absent for deletions and HEAD lines).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    state: Option<Branch>,
    /// For `HEAD` lines: the branch HEAD names after the change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
}

impl LogLine {
    fn apply(self, refs: &mut Refs) {
        if self.name == "HEAD" {
            refs.head = self.head;
        } else if self.new.is_none() {
            refs.branches.remove(&self.name);
        } else if let Some(state) = self.state {
            refs.branches.insert(self.name, state);
        } else if let (Some(b), Some(tip)) = (refs.branches.get_mut(&self.name), self.new) {
            b.tip = tip; // legacy line without state
        }
    }
}

struct Cache {
    refs: Refs,
    /// Reflog bytes consumed (always the end of a complete line).
    offset: u64,
    since_snapshot: u32,
}

pub struct RefStore {
    path: PathBuf,
    reflog_path: PathBuf,
    reflog: File,
    lock: File,
    cache: Mutex<Cache>,
}

fn read_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<usize> {
    #[cfg(unix)]
    return std::os::unix::fs::FileExt::read_at(f, buf, off);
    #[cfg(windows)]
    return std::os::windows::fs::FileExt::seek_read(f, buf, off);
}

fn read_range(f: &File, from: u64, to: u64) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; (to - from) as usize];
    let mut done = 0;
    while done < buf.len() {
        match read_at(f, &mut buf[done..], from + done as u64) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    buf.truncate(done);
    Ok(buf)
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
        let reflog_path = dir.join("reflog.jsonl");
        let reflog = OpenOptions::new().read(true).append(true).create(true).open(&reflog_path).context("opening reflog.jsonl")?;
        let path = dir.join("refs.json");
        let (refs, offset) = match std::fs::read(&path) {
            Ok(bytes) => {
                let snap: Snapshot = serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))?;
                let offset = snap.reflog_offset.unwrap_or(reflog.metadata()?.len());
                (snap.refs, offset)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Refs::default(), 0),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        let store = Self { path, reflog_path, reflog, lock, cache: Mutex::new(Cache { refs, offset, since_snapshot: 0 }) };
        {
            let mut c = store.cache.lock().unwrap_or_else(|e| e.into_inner());
            store.catch_up(&mut c)?;
        }
        Ok(store)
    }

    /// Apply reflog lines appended since the cache last looked. Lock-free: a line that
    /// is still being written (no trailing newline yet) is left for the next call.
    fn catch_up(&self, c: &mut Cache) -> Result<()> {
        let len = self.reflog.metadata()?.len();
        if len < c.offset {
            c.offset = len; // truncated behind our back; nothing sane to replay
            return Ok(());
        }
        if len == c.offset {
            return Ok(());
        }
        let bytes = read_range(&self.reflog, c.offset, len)?;
        let Some(end) = bytes.iter().rposition(|&b| b == b'\n') else { return Ok(()) };
        for line in bytes[..end].split(|&b| b == b'\n') {
            if line.is_empty() {
                continue;
            }
            if let Ok(l) = serde_json::from_slice::<LogLine>(line) {
                l.apply(&mut c.refs);
                c.since_snapshot += 1;
            }
        }
        c.offset += end as u64 + 1;
        Ok(())
    }

    pub fn read(&self) -> Result<Refs> {
        let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        self.catch_up(&mut c)?;
        Ok(c.refs.clone())
    }

    /// Read-modify-write under an exclusive lock; every changed ref is appended to the
    /// reflog in a single write.
    pub fn update<T>(&self, reason: &str, f: impl FnOnce(&mut Refs) -> Result<T>) -> Result<T> {
        self.lock.lock().context("locking refs")?;
        let result = (|| {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            self.catch_up(&mut c)?;
            let mut refs = c.refs.clone();
            let out = f(&mut refs)?;
            let now = wisker_core::time::now_ms();
            let mut log = Vec::new();
            let mut lines = 0u32;
            let mut push = |l: LogLine| -> Result<()> {
                serde_json::to_writer(&mut log, &l)?;
                log.push(b'\n');
                lines += 1;
                Ok(())
            };
            for (name, b) in &refs.branches {
                let old = c.refs.branches.get(name);
                if old != Some(b) {
                    push(LogLine {
                        ts: now,
                        name: name.clone(),
                        old: old.map(|o| o.tip),
                        new: Some(b.tip),
                        reason: reason.to_string(),
                        state: Some(b.clone()),
                        head: None,
                    })?;
                }
            }
            for (name, old) in &c.refs.branches {
                if !refs.branches.contains_key(name) {
                    push(LogLine {
                        ts: now,
                        name: name.clone(),
                        old: Some(old.tip),
                        new: None,
                        reason: reason.to_string(),
                        state: None,
                        head: None,
                    })?;
                }
            }
            if refs.head != c.refs.head {
                push(LogLine {
                    ts: now,
                    name: "HEAD".into(),
                    old: c.refs.head_tip(),
                    new: refs.head_tip(),
                    reason: reason.to_string(),
                    state: None,
                    head: refs.head.clone(),
                })?;
            }
            if log.is_empty() {
                return Ok(out);
            }
            // A torn line left by a crash is terminated first so it cannot swallow ours.
            let len = self.reflog.metadata()?.len();
            if len > c.offset {
                log.insert(0, b'\n');
            }
            (&self.reflog).write_all(&log).context("appending to the reflog")?;
            c.offset = len + log.len() as u64;
            c.refs = refs;
            c.since_snapshot += lines;
            if c.since_snapshot >= SNAPSHOT_EVERY {
                self.write_snapshot(&c)?;
                c.since_snapshot = 0;
            }
            Ok(out)
        })();
        let _ = self.lock.unlock();
        result
    }

    fn write_snapshot(&self, c: &Cache) -> Result<()> {
        let snap = Snapshot { refs: c.refs.clone(), reflog_offset: Some(c.offset) };
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&snap)?).context("writing refs snapshot")?;
        std::fs::rename(&tmp, &self.path).context("committing refs snapshot")?;
        Ok(())
    }

    /// Write the compacted snapshot now (e.g. before handing the store to others).
    pub fn compact(&self) -> Result<()> {
        self.lock.lock().context("locking refs")?;
        let result = (|| {
            let mut c = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            self.catch_up(&mut c)?;
            self.write_snapshot(&c)?;
            c.since_snapshot = 0;
            Ok(())
        })();
        let _ = self.lock.unlock();
        result
    }

    pub fn reflog_path(&self) -> &Path {
        &self.reflog_path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::id::ObjectKind;

    fn branch(tip: u8) -> Branch {
        Branch {
            tip: ObjectId::compute(ObjectKind::Commit, &[tip]),
            created: 1,
            updated: u64::from(tip),
            title: format!("t{tip}"),
            mode: Some(SessionMode::Agent),
            status: Some(SessionStatus::Running),
            cwd: None,
            session: None,
            steps: u32::from(tip),
        }
    }

    #[test]
    fn log_structured_refs_survive_reopen_snapshots_and_torn_lines() {
        let dir = std::env::temp_dir().join(format!("wisker-refs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = RefStore::open(&dir).unwrap();
        let b = RefStore::open(&dir).unwrap();
        for i in 0..5u8 {
            a.update("move", |r| {
                r.branches.insert("s/x".into(), branch(i));
                r.head = Some("s/x".into());
                Ok(())
            })
            .unwrap();
        }
        // Another handle sees the appended state without re-reading a snapshot.
        assert_eq!(b.read().unwrap().branches["s/x"], branch(4));
        b.update("other", |r| {
            r.branches.insert("s/y".into(), branch(9));
            r.branches.remove("s/x");
            Ok(())
        })
        .unwrap();
        assert!(!a.read().unwrap().branches.contains_key("s/x"));
        // A crash mid-append leaves a torn line: it is skipped and later writes survive.
        std::fs::OpenOptions::new().append(true).open(dir.join("reflog.jsonl")).unwrap().write_all(b"{\"ts\":1,\"ref\":\"s/z").unwrap();
        a.update("after crash", |r| {
            r.branches.insert("s/w".into(), branch(7));
            Ok(())
        })
        .unwrap();
        a.compact().unwrap();
        a.update("after snapshot", |r| {
            r.branches.insert("s/v".into(), branch(3));
            Ok(())
        })
        .unwrap();
        let fresh = RefStore::open(&dir).unwrap().read().unwrap();
        assert_eq!(fresh, a.read().unwrap());
        assert_eq!(fresh.branches.keys().cloned().collect::<Vec<_>>(), vec!["s/v", "s/w", "s/y"]);
        assert_eq!(fresh.head.as_deref(), Some("s/x"), "HEAD keeps naming the deleted branch, as recorded");
        // Without the snapshot, the reflog alone reproduces the same state.
        std::fs::remove_file(dir.join("refs.json")).unwrap();
        assert_eq!(RefStore::open(&dir).unwrap().read().unwrap(), fresh);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
