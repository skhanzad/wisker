//! Session recorder: appends events to a branch, one commit per event, keeping the
//! branch metadata (title, status, step count) current so listings never scan the pack.

use anyhow::{Result, bail};

use crate::id::ObjectId;
use crate::model::{Commit, Event, SessionMode, SessionStatus};
use crate::refs::Branch;
use crate::store::Store;

#[derive(Debug, Clone)]
pub struct Recorder {
    pub session: String,
    pub branch: String,
    pub tip: Option<ObjectId>,
    pub seq: u32,
}

impl Recorder {
    /// Start a new session on a fresh branch `<prefix>/<session-id>` (prefix by mode).
    pub fn begin(store: &mut Store, start: &Event, author: &str) -> Result<Self> {
        let Event::SessionStart { mode, goal, cwd, .. } = start else {
            bail!("a session must begin with a SessionStart event");
        };
        let session = wisker_core::ids::new_session_id();
        let prefix = match mode {
            SessionMode::Agent => "s/",
            SessionMode::Manual => "m/",
            SessionMode::Replay => "r/",
        };
        let branch = format!("{prefix}{session}");
        let now = wisker_core::time::now_ms();
        let commit =
            Commit { parents: vec![], event: ObjectId([0; 32]), session: session.clone(), seq: 0, ts: now, author: author.to_string() };
        let id = store.put_event_commit(start, commit)?;
        let (mode, title, cwd) = (*mode, wisker_core::text::one_line(goal, 120), cwd.clone());
        store.update_refs(&format!("session start ({})", mode.as_str()), |refs| {
            refs.branches.insert(
                branch.clone(),
                Branch {
                    tip: id,
                    created: now,
                    updated: now,
                    title,
                    mode: Some(mode),
                    status: Some(SessionStatus::Running),
                    cwd: Some(cwd),
                    session: Some(session.clone()),
                    steps: 1,
                },
            );
            if mode != SessionMode::Manual {
                refs.head = Some(branch.clone());
            }
            Ok(())
        })?;
        Ok(Self { session, branch, tip: Some(id), seq: 0 })
    }

    /// Continue recording on an existing branch.
    pub fn attach(store: &mut Store, branch: &str) -> Result<Self> {
        let refs = store.refs()?;
        let Some(b) = refs.branches.get(branch) else { bail!("no such branch {branch}") };
        let commit = store.get_commit(&b.tip)?;
        store.update_refs("attach", |r| {
            r.head = Some(branch.to_string());
            Ok(())
        })?;
        Ok(Self {
            session: b.session.clone().unwrap_or(commit.session.clone()),
            branch: branch.to_string(),
            tip: Some(b.tip),
            seq: commit.seq,
        })
    }

    /// Fork: create `new_branch` at commit `at` (copying metadata from `source_branch` if
    /// known) and continue recording there. The original branch is untouched.
    pub fn fork(store: &mut Store, at: ObjectId, new_branch: &str) -> Result<Self> {
        let commit = store.get_commit(&at)?;
        let refs = store.refs()?;
        if refs.branches.contains_key(new_branch) {
            bail!("branch {new_branch} already exists");
        }
        let chain = store.session_chain(at)?;
        let (title, mode, cwd) = match chain.first().map(|e| &e.event) {
            Some(Event::SessionStart { goal, mode, cwd, .. }) => (wisker_core::text::one_line(goal, 120), Some(*mode), Some(cwd.clone())),
            _ => (String::new(), None, None),
        };
        let now = wisker_core::time::now_ms();
        let steps = chain.len() as u32;
        store.update_refs(&format!("fork at {}", at.short()), |r| {
            r.branches.insert(
                new_branch.to_string(),
                Branch {
                    tip: at,
                    created: now,
                    updated: now,
                    title,
                    mode,
                    status: Some(SessionStatus::Running),
                    cwd,
                    session: Some(commit.session.clone()),
                    steps,
                },
            );
            r.head = Some(new_branch.to_string());
            Ok(())
        })?;
        Ok(Self { session: commit.session, branch: new_branch.to_string(), tip: Some(at), seq: commit.seq })
    }

    pub fn blob(&self, store: &mut Store, data: &[u8]) -> Result<ObjectId> {
        store.put_blob(data)
    }

    /// Append one event. The branch is advanced with compare-and-swap semantics: if
    /// someone else moved it meanwhile, nothing is overwritten and an error is returned.
    pub fn record(&mut self, store: &mut Store, ev: &Event, author: &str) -> Result<ObjectId> {
        let now = wisker_core::time::now_ms();
        let commit = Commit {
            parents: self.tip.into_iter().collect(),
            event: ObjectId([0; 32]),
            session: self.session.clone(),
            seq: self.seq + 1,
            ts: now,
            author: author.to_string(),
        };
        let id = store.put_event_commit(ev, commit)?;
        let expected = self.tip;
        let status = match ev {
            Event::SessionEnd { status, .. } => *status,
            _ => SessionStatus::Running,
        };
        let branch = self.branch.clone();
        store.update_refs(ev.kind(), |r| {
            let b = r.branches.get_mut(&branch).ok_or_else(|| anyhow::anyhow!("branch {branch} vanished"))?;
            if Some(b.tip) != expected {
                bail!("branch {branch} was moved by another process (expected {:?}, found {})", expected.map(|e| e.short()), b.tip.short());
            }
            b.tip = id;
            b.updated = now;
            b.steps += 1;
            b.status = Some(status);
            Ok(())
        })?;
        self.tip = Some(id);
        self.seq += 1;
        Ok(id)
    }
}
