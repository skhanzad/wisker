//! The public store API: typed objects, refs, revision parsing, history walks,
//! merge bases and full integrity verification.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};

use crate::id::{ObjectId, ObjectKind};
use crate::model::{Commit, Event};
use crate::pack::Pack;
use crate::refs::{RefStore, Refs};

/// Prefixes for session branches: agent, manual REPL, replay.
pub const SESSION_PREFIXES: [&str; 3] = ["s/", "m/", "r/"];

pub struct Store {
    dir: PathBuf,
    pack: Pack,
    refs: RefStore,
}

/// A commit together with its event.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: ObjectId,
    pub commit: Commit,
    pub event: Event,
}

#[derive(Debug, Default)]
pub struct VerifyReport {
    pub objects: usize,
    pub blobs: usize,
    pub events: usize,
    pub commits: usize,
    pub branches: usize,
    pub bytes: u64,
    pub errors: Vec<String>,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Self> {
        let pack = Pack::open(dir)?;
        let refs = RefStore::open(dir)?;
        Ok(Self { dir: dir.to_path_buf(), pack, refs })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    // ---- objects ---------------------------------------------------------------------

    pub fn put_blob(&mut self, data: &[u8]) -> Result<ObjectId> {
        self.pack.put(ObjectKind::Blob, data)
    }

    pub fn put_event(&mut self, ev: &Event) -> Result<ObjectId> {
        self.pack.put(ObjectKind::Event, &serde_json::to_vec(ev)?)
    }

    /// Write an event and the commit that records it in one batch. Returns the commit id.
    pub fn put_event_commit(&mut self, ev: &Event, mut commit: Commit) -> Result<ObjectId> {
        let ev_bytes = serde_json::to_vec(ev)?;
        commit.event = ObjectId::compute(ObjectKind::Event, &ev_bytes);
        let c_bytes = serde_json::to_vec(&commit)?;
        let ids = self.pack.put_many(&[(ObjectKind::Event, &ev_bytes), (ObjectKind::Commit, &c_bytes)])?;
        Ok(ids[1])
    }

    fn get_kind(&mut self, id: &ObjectId, want: ObjectKind) -> Result<Vec<u8>> {
        match self.pack.get(id)? {
            Some((k, data)) if k == want => Ok(data),
            Some((k, _)) => bail!("object {} is a {}, not a {}", id.short(), k.name(), want.name()),
            None => bail!("object {} not found", id.short()),
        }
    }

    pub fn get_blob(&mut self, id: &ObjectId) -> Result<Vec<u8>> {
        self.get_kind(id, ObjectKind::Blob)
    }

    pub fn get_blob_text(&mut self, id: &ObjectId) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.get_blob(id)?).into_owned())
    }

    pub fn get_event(&mut self, id: &ObjectId) -> Result<Event> {
        let data = self.get_kind(id, ObjectKind::Event)?;
        serde_json::from_slice(&data).with_context(|| format!("decoding event {}", id.short()))
    }

    pub fn get_commit(&mut self, id: &ObjectId) -> Result<Commit> {
        let data = self.get_kind(id, ObjectKind::Commit)?;
        serde_json::from_slice(&data).with_context(|| format!("decoding commit {}", id.short()))
    }

    pub fn entry(&mut self, id: &ObjectId) -> Result<Entry> {
        let commit = self.get_commit(id)?;
        let event = self.get_event(&commit.event)?;
        Ok(Entry { id: *id, commit, event })
    }

    /// Raw object lookup of any kind (for `show`).
    pub fn get_any(&mut self, id: &ObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>> {
        self.pack.get(id)
    }

    pub fn object_count(&self) -> usize {
        self.pack.len()
    }

    pub fn sync(&self) -> Result<()> {
        self.pack.sync()
    }

    // ---- refs ------------------------------------------------------------------------

    pub fn refs(&self) -> Result<Refs> {
        self.refs.read()
    }

    pub fn update_refs<T>(&self, reason: &str, f: impl FnOnce(&mut Refs) -> Result<T>) -> Result<T> {
        self.refs.update(reason, f)
    }

    pub fn reflog_path(&self) -> &Path {
        self.refs.reflog_path()
    }

    /// Find the branch for a session id or a branch name.
    pub fn find_branch(&self, name: &str) -> Result<Option<String>> {
        let refs = self.refs()?;
        if refs.branches.contains_key(name) {
            return Ok(Some(name.to_string()));
        }
        for p in SESSION_PREFIXES {
            let b = format!("{p}{name}");
            if refs.branches.contains_key(&b) {
                return Ok(Some(b));
            }
        }
        // Unique suffix match on session ids (e.g. the random part only).
        let hits: Vec<&String> = refs.branches.keys().filter(|k| k.len() > name.len() && k.ends_with(name) && name.len() >= 4).collect();
        Ok(if hits.len() == 1 { Some(hits[0].clone()) } else { None })
    }

    /// Resolve a revision: `HEAD`, `@`, branch, session id, hex prefix (≥4), with
    /// optional `~N` / `^` first-parent suffixes.
    pub fn resolve(&mut self, rev: &str) -> Result<ObjectId> {
        let rev = rev.trim();
        let split = rev.find(['~', '^']).unwrap_or(rev.len());
        let (base, suffix) = rev.split_at(split);
        let mut id = self.resolve_base(base)?;
        let mut steps = 0usize;
        let mut chars = suffix.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                '^' => steps += 1,
                '~' => {
                    let mut n = String::new();
                    while let Some(d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                        n.push(*d);
                        chars.next();
                    }
                    steps += if n.is_empty() { 1 } else { n.parse::<usize>()? };
                }
                _ => bail!("bad revision suffix in {rev:?}"),
            }
        }
        for _ in 0..steps {
            let c = self.get_commit(&id)?;
            id = *c.parents.first().ok_or_else(|| anyhow!("{rev}: walked past the first commit"))?;
        }
        Ok(id)
    }

    fn resolve_base(&mut self, base: &str) -> Result<ObjectId> {
        let refs = self.refs()?;
        if base.is_empty() || base == "HEAD" || base == "@" {
            return refs.head_tip().ok_or_else(|| anyhow!("HEAD does not point at anything yet (run an agent task first)"));
        }
        if let Some(b) = self.find_branch(base)? {
            return Ok(refs.branches[&b].tip);
        }
        if base.len() >= 4 && base.bytes().all(|c| c.is_ascii_hexdigit()) {
            let hits: Vec<ObjectId> = self
                .pack
                .entries()
                .filter(|(id, loc)| loc.kind == ObjectKind::Commit && id.matches_prefix(base))
                .map(|(id, _)| *id)
                .collect();
            match hits.len() {
                1 => return Ok(hits[0]),
                0 => {}
                n => bail!("revision {base} is ambiguous ({n} commits match); use more characters"),
            }
        }
        bail!("unknown revision {base:?}")
    }

    /// Like `resolve` but for any object kind by hex prefix (used by `show`).
    pub fn resolve_object(&mut self, rev: &str) -> Result<ObjectId> {
        if let Ok(id) = self.resolve(rev) {
            return Ok(id);
        }
        if rev.len() >= 4 && rev.bytes().all(|c| c.is_ascii_hexdigit()) {
            let hits: Vec<ObjectId> = self.pack.entries().filter(|(id, _)| id.matches_prefix(rev)).map(|(id, _)| *id).collect();
            match hits.len() {
                1 => return Ok(hits[0]),
                0 => {}
                n => bail!("{rev} is ambiguous ({n} objects match)"),
            }
        }
        bail!("unknown revision or object {rev:?}")
    }

    // ---- history ---------------------------------------------------------------------

    /// First-parent history from `tip`, newest first, at most `limit` entries.
    pub fn log(&mut self, tip: ObjectId, limit: usize) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        let mut cur = Some(tip);
        while let Some(id) = cur {
            if out.len() >= limit {
                break;
            }
            let e = self.entry(&id)?;
            cur = e.commit.parents.first().copied();
            out.push(e);
        }
        Ok(out)
    }

    /// The workflow ending at `tip`: from its `SessionStart` to `tip`, oldest first.
    pub fn session_chain(&mut self, tip: ObjectId) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        let mut cur = Some(tip);
        while let Some(id) = cur {
            let e = self.entry(&id)?;
            let is_start = matches!(e.event, Event::SessionStart { .. });
            cur = e.commit.parents.first().copied();
            out.push(e);
            if is_start {
                break;
            }
        }
        out.reverse();
        Ok(out)
    }

    /// Nearest common ancestor of two commits (BFS over all parents).
    pub fn merge_base(&mut self, a: ObjectId, b: ObjectId) -> Result<Option<ObjectId>> {
        let mut seen = HashSet::new();
        let mut q = VecDeque::from([a]);
        while let Some(id) = q.pop_front() {
            if seen.insert(id) {
                q.extend(self.get_commit(&id)?.parents);
            }
        }
        let mut visited = HashSet::new();
        let mut q = VecDeque::from([b]);
        while let Some(id) = q.pop_front() {
            if seen.contains(&id) {
                return Ok(Some(id));
            }
            if visited.insert(id) {
                q.extend(self.get_commit(&id)?.parents);
            }
        }
        Ok(None)
    }

    /// Entries on `tip`'s first-parent chain after `base` (exclusive), oldest first.
    pub fn range(&mut self, base: Option<ObjectId>, tip: ObjectId) -> Result<Vec<Entry>> {
        let mut out = Vec::new();
        let mut cur = Some(tip);
        while let Some(id) = cur {
            if Some(id) == base {
                break;
            }
            let e = self.entry(&id)?;
            cur = e.commit.parents.first().copied();
            out.push(e);
        }
        out.reverse();
        Ok(out)
    }

    // ---- integrity -------------------------------------------------------------------

    /// Re-hash every object and check every reference. Tamper-evident by construction:
    /// commits name their events and parents by hash, so any edit breaks the chain.
    pub fn verify(&mut self) -> Result<VerifyReport> {
        let mut r = VerifyReport { bytes: self.pack.size_bytes(), ..Default::default() };
        let order = self.pack.scan_order();
        r.objects = order.len();
        for (id, loc) in &order {
            let data = match self.pack.read_verified(id, *loc) {
                Ok(d) => d,
                Err(e) => {
                    r.errors.push(e.to_string());
                    continue;
                }
            };
            match loc.kind {
                ObjectKind::Blob => r.blobs += 1,
                ObjectKind::Event => {
                    r.events += 1;
                    match serde_json::from_slice::<Event>(&data) {
                        Ok(ev) => {
                            for b in ev.blob_refs() {
                                if !self.pack.contains(&b) {
                                    r.errors.push(format!("event {} references missing blob {}", id.short(), b.short()));
                                }
                            }
                        }
                        Err(e) => r.errors.push(format!("event {} does not decode: {e}", id.short())),
                    }
                }
                ObjectKind::Commit => {
                    r.commits += 1;
                    match serde_json::from_slice::<Commit>(&data) {
                        Ok(c) => {
                            if !self.pack.contains(&c.event) {
                                r.errors.push(format!("commit {} references missing event {}", id.short(), c.event.short()));
                            }
                            for p in &c.parents {
                                if !self.pack.contains(p) {
                                    r.errors.push(format!("commit {} references missing parent {}", id.short(), p.short()));
                                }
                            }
                        }
                        Err(e) => r.errors.push(format!("commit {} does not decode: {e}", id.short())),
                    }
                }
            }
        }
        let refs = self.refs()?;
        r.branches = refs.branches.len();
        for (name, b) in &refs.branches {
            if !self.pack.contains(&b.tip) {
                r.errors.push(format!("branch {name} points at missing commit {}", b.tip.short()));
            }
        }
        if let Some(h) = &refs.head
            && !refs.branches.contains_key(h)
        {
            r.errors.push(format!("HEAD points at missing branch {h}"));
        }
        Ok(r)
    }
}
