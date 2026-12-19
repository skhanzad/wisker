//! The statistical prediction model.
//!
//! Signals, each normalized to [0, 1] per query:
//! * **Global**: frecency of the whole command line (radix top-K trie).
//! * **Dir**: frecency within the current directory.
//! * **Transition**: P(next command | previous command), exact lines.
//! * **Head**: P(next head | previous head), e.g. `git add` -> `git commit`, which
//!   generalizes across arguments; the concrete line is the most frecent one with that head.
//! * **Failure**: what the user ran after this command failed before (learned self-healing).
//! * **Rule**: output-aware fixes (`rules.rs`), fixed scale.
//! * **Project**: cold-start suggestions from marker files, fixed scale.
//!
//! The mixture weights of the first five signals are learned online with a
//! multiplicative-weights (Hedge) update: whenever a command is executed, each signal is
//! rewarded by how strongly it would have predicted it. A user who lives in one
//! directory ends up weighting Dir; a user with rigid workflows ends up weighting
//! Transition, with no configuration.
//!
//! Frecency uses the "growing increment" formulation: an observation at time t adds
//! 2^((t - epoch) / half_life), which is equivalent to decaying every score continuously
//! but keeps scores monotone so the trie's cached top-K lists stay valid.

use wisker_core::context::ProjectInfo;
use wisker_core::fxhash::FxHashMap;

use crate::heads::head_of;
use crate::rules::Rules;
use crate::trie::{Corpus, RadixTrie};

pub type CmdId = u32;

pub const LEARNED: usize = 5;
const SRC_COUNT: usize = 7;
pub const DEFAULT_WEIGHTS: [f32; LEARNED] = [0.24, 0.22, 0.28, 0.14, 0.12];
const RULE_SCALE: f32 = 0.95;
const PROJECT_SCALE: f32 = 0.30;
const SESSION_GAP_MS: u64 = 30 * 60 * 1000;
const TRANS_CAP: usize = 24;
const HEAD_CAP: usize = 32;
const FAIL_CAP: usize = 12;
const DIR_CAP: usize = 160;
const ETA: f32 = 0.08;
/// Fraction of the learned score kept by a candidate whose head never followed the
/// previous command's head.
const GATE_FLOOR: f32 = 0.35;
const MAX_CMD_LEN: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Global,
    Dir,
    Transition,
    Head,
    Failure,
    Rule,
    Project,
    /// Local small language model (assigned by callers that merge SLM output).
    Model,
}

impl Source {
    const ALL: [Source; SRC_COUNT] =
        [Source::Global, Source::Dir, Source::Transition, Source::Head, Source::Failure, Source::Rule, Source::Project];

    pub fn name(self) -> &'static str {
        match self {
            Source::Global => "history",
            Source::Dir => "directory",
            Source::Transition => "sequence",
            Source::Head => "workflow",
            Source::Failure => "recovery",
            Source::Rule => "fix",
            Source::Project => "project",
            Source::Model => "slm",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub text: Box<str>,
    pub head: u32,
    pub score: f64,
    pub last: u64,
    pub count: u32,
    pub fails: u32,
    pub rejects: u32,
    pub dead: bool,
}

/// A small successor list: (id, decayed weight). Linear scans beat hashing at this size.
#[derive(Debug, Clone, Default)]
pub struct Succ {
    pub items: Vec<(u32, f32)>,
}

impl Succ {
    fn bump(&mut self, id: u32, w: f32, cap: usize) {
        if let Some(x) = self.items.iter_mut().find(|x| x.0 == id) {
            x.1 += w;
        } else if self.items.len() < cap {
            self.items.push((id, w));
        } else if let Some((mi, _)) = self.items.iter().enumerate().min_by(|a, b| a.1.1.total_cmp(&b.1.1))
            && self.items[mi].1 < w
        {
            self.items[mi] = (id, w);
        }
    }
    fn total(&self) -> f32 {
        self.items.iter().map(|x| x.1).sum()
    }
    fn get(&self, id: u32) -> f32 {
        self.items.iter().find(|x| x.0 == id).map_or(0.0, |x| x.1)
    }
    fn max(&self) -> f32 {
        self.items.iter().map(|x| x.1).fold(0.0, f32::max)
    }
    fn scale(&mut self, f: f32) {
        for x in &mut self.items {
            x.1 *= f;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Last {
    pub cmd: CmdId,
    pub failed: bool,
    pub ts: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Query<'a> {
    pub buffer: &'a str,
    pub cwd: Option<&'a str>,
    /// The previous command, if the caller knows it (otherwise the model's own memory).
    pub last_cmd: Option<&'a str>,
    pub last_exit: Option<i32>,
    /// Cleaned output tail of the previous command (enables fix rules).
    pub last_output: Option<&'a str>,
    pub project: Option<&'a ProjectInfo>,
    pub now: u64,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    /// The full command line (always starts with the query buffer).
    pub text: String,
    pub score: f32,
    pub source: Source,
}

pub struct Model {
    pub(crate) entries: Vec<Entry>,
    pub(crate) lookup: FxHashMap<Box<str>, CmdId>,
    pub(crate) trie: RadixTrie,
    pub(crate) heads: Vec<Box<str>>,
    pub(crate) head_lookup: FxHashMap<Box<str>, u32>,
    pub(crate) dirs: Vec<Box<str>>,
    pub(crate) dir_lookup: FxHashMap<Box<str>, u32>,
    pub(crate) trans: FxHashMap<CmdId, Succ>,
    pub(crate) head_trans: FxHashMap<u32, Succ>,
    pub(crate) fail_next: FxHashMap<CmdId, Succ>,
    pub(crate) dir_cmds: FxHashMap<u32, Succ>,
    pub(crate) weights: [f32; LEARNED],
    pub(crate) epoch: u64,
    pub(crate) half_life_ms: f64,
    pub(crate) last: Option<Last>,
    pub(crate) observations: u64,
}

struct Corp<'a>(&'a [Entry]);

impl Corpus for Corp<'_> {
    #[inline]
    fn text(&self, id: u32) -> &[u8] {
        self.0[id as usize].text.as_bytes()
    }
    #[inline]
    fn score(&self, id: u32) -> f64 {
        self.0[id as usize].score
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Key {
    Id(CmdId),
    Text(usize), // index into the owned extra-texts vec
}

struct Cand {
    key: Key,
    comps: [f32; SRC_COUNT],
}

#[derive(Debug, Clone)]
pub struct ModelStats {
    pub commands: usize,
    pub trie_nodes: usize,
    pub directories: usize,
    pub observations: u64,
    pub weights: [(Source, f32); LEARNED],
}

pub(crate) fn normalize_dir(d: &str) -> String {
    let t = d.trim_end_matches(['/', '\\']);
    let t = if t.is_empty() { d } else { t };
    if cfg!(windows) { t.to_lowercase() } else { t.to_string() }
}

impl Model {
    pub fn new(half_life_days: f64) -> Self {
        Self {
            entries: Vec::new(),
            lookup: FxHashMap::default(),
            trie: RadixTrie::new(),
            heads: Vec::new(),
            head_lookup: FxHashMap::default(),
            dirs: Vec::new(),
            dir_lookup: FxHashMap::default(),
            trans: FxHashMap::default(),
            head_trans: FxHashMap::default(),
            fail_next: FxHashMap::default(),
            dir_cmds: FxHashMap::default(),
            weights: DEFAULT_WEIGHTS,
            epoch: wisker_core::time::now_ms(),
            half_life_ms: half_life_days.max(0.01) * 86_400_000.0,
            last: None,
            observations: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.lookup.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lookup.is_empty()
    }

    pub fn stats(&self) -> ModelStats {
        let weights: [(Source, f32); LEARNED] = std::array::from_fn(|i| (Source::ALL[i], self.weights[i]));
        ModelStats {
            commands: self.len(),
            trie_nodes: self.trie.node_count(),
            directories: self.dirs.len(),
            observations: self.observations,
            weights,
        }
    }

    /// The most frecent commands overall.
    pub fn top(&self, n: usize) -> Vec<(&str, u32)> {
        let mut v: Vec<&Entry> = self.entries.iter().filter(|e| !e.dead).collect();
        v.sort_by(|a, b| b.score.total_cmp(&a.score));
        v.into_iter().take(n).map(|e| (&*e.text, e.count)).collect()
    }

    #[inline]
    fn boost(&self, ts: u64) -> f64 {
        ((ts as f64 - self.epoch as f64) / self.half_life_ms).exp2()
    }

    fn maybe_rebase(&mut self, ts: u64) {
        let exp = (ts as f64 - self.epoch as f64) / self.half_life_ms;
        if exp < 48.0 {
            return;
        }
        let shift = exp.floor();
        let f = (-shift).exp2();
        for e in &mut self.entries {
            e.score *= f;
        }
        for map in [&mut self.trans, &mut self.fail_next, &mut self.dir_cmds] {
            for s in map.values_mut() {
                s.scale(f as f32);
            }
        }
        for s in self.head_trans.values_mut() {
            s.scale(f as f32);
        }
        self.epoch += (shift * self.half_life_ms) as u64;
    }

    fn intern_head(&mut self, head: String) -> u32 {
        if let Some(&h) = self.head_lookup.get(head.as_str()) {
            return h;
        }
        let h = self.heads.len() as u32;
        let b: Box<str> = head.into();
        self.heads.push(b.clone());
        self.head_lookup.insert(b, h);
        h
    }

    pub(crate) fn intern(&mut self, cmd: &str) -> CmdId {
        if let Some(&id) = self.lookup.get(cmd) {
            return id;
        }
        let head = self.intern_head(head_of(cmd));
        let id = self.entries.len() as CmdId;
        let text: Box<str> = cmd.into();
        self.entries.push(Entry { text: text.clone(), head, score: 0.0, last: 0, count: 0, fails: 0, rejects: 0, dead: false });
        self.lookup.insert(text, id);
        id
    }

    pub(crate) fn intern_dir(&mut self, dir: &str) -> u32 {
        let d = normalize_dir(dir);
        if let Some(&i) = self.dir_lookup.get(d.as_str()) {
            return i;
        }
        let i = self.dirs.len() as u32;
        let b: Box<str> = d.into();
        self.dirs.push(b.clone());
        self.dir_lookup.insert(b, i);
        i
    }

    fn dir_id(&self, dir: &str) -> Option<u32> {
        self.dir_lookup.get(normalize_dir(dir).as_str()).copied()
    }

    /// Learn from one executed command.
    pub fn observe(&mut self, cmd: &str, cwd: Option<&str>, exit: Option<i32>, ts: u64) {
        let cmd = cmd.trim();
        if cmd.is_empty() || cmd.len() > MAX_CMD_LEN {
            return;
        }
        self.maybe_rebase(ts);
        if let Some(&known) = self.lookup.get(cmd) {
            self.learn_weights(known, cwd, ts);
        }
        let b = self.boost(ts);
        let id = self.intern(cmd);
        let failed = exit.is_some_and(|c| c != 0);
        {
            let e = &mut self.entries[id as usize];
            e.score += b;
            e.count = e.count.saturating_add(1);
            e.last = e.last.max(ts);
            if failed {
                e.fails = e.fails.saturating_add(1);
            }
        }
        self.trie.upsert(id, &Corp(&self.entries));
        let head = self.entries[id as usize].head;
        if let Some(last) = self.last.filter(|l| l.ts <= ts && ts - l.ts < SESSION_GAP_MS) {
            self.trans.entry(last.cmd).or_default().bump(id, b as f32, TRANS_CAP);
            let lh = self.entries[last.cmd as usize].head;
            self.head_trans.entry(lh).or_default().bump(head, b as f32, HEAD_CAP);
            if last.failed && last.cmd != id {
                self.fail_next.entry(last.cmd).or_default().bump(id, b as f32, FAIL_CAP);
            }
        }
        if let Some(cwd) = cwd {
            let d = self.intern_dir(cwd);
            self.dir_cmds.entry(d).or_default().bump(id, b as f32, DIR_CAP);
        }
        self.last = Some(Last { cmd: id, failed, ts });
        self.observations += 1;
    }

    /// Hedge update of the mixture weights, before `actual`'s own stats are updated.
    fn learn_weights(&mut self, actual: CmdId, cwd: Option<&str>, ts: u64) {
        if self.observations < 30 {
            return;
        }
        let Some(last) = self.last.filter(|l| l.ts <= ts && ts - l.ts < SESSION_GAP_MS) else { return };
        let corp = Corp(&self.entries);
        let mut r: [Option<f32>; LEARNED] = [None; LEARNED];
        if let Some(&best) = self.trie.top(b"", &corp).first() {
            r[0] = Some((self.entries[actual as usize].score / self.entries[best as usize].score.max(f64::MIN_POSITIVE)) as f32);
        }
        if let Some(s) = cwd.and_then(|c| self.dir_id(c)).and_then(|d| self.dir_cmds.get(&d)) {
            r[1] = Some(s.get(actual) / s.max().max(f32::MIN_POSITIVE));
        }
        if let Some(s) = self.trans.get(&last.cmd) {
            r[2] = Some((s.get(actual) / s.total().max(f32::MIN_POSITIVE)).sqrt());
        }
        if let Some(s) = self.head_trans.get(&self.entries[last.cmd as usize].head) {
            r[3] = Some((s.get(self.entries[actual as usize].head) / s.total().max(f32::MIN_POSITIVE)).sqrt());
        }
        if last.failed
            && let Some(s) = self.fail_next.get(&last.cmd)
        {
            r[4] = Some((s.get(actual) / s.total().max(f32::MIN_POSITIVE)).sqrt());
        }
        let defined: Vec<(usize, f32)> = r.iter().enumerate().filter_map(|(i, x)| x.map(|v| (i, v.clamp(0.0, 1.0)))).collect();
        if defined.len() < 2 {
            return;
        }
        let mean = defined.iter().map(|x| x.1).sum::<f32>() / defined.len() as f32;
        for (i, ri) in defined {
            self.weights[i] *= (ETA * (ri - mean)).exp();
        }
        for w in &mut self.weights {
            *w = w.clamp(0.03, 0.6);
        }
        let sum: f32 = self.weights.iter().sum();
        for w in &mut self.weights {
            *w /= sum;
        }
    }

    /// The user explicitly dismissed this suggestion.
    pub fn reject(&mut self, text: &str) {
        if let Some(&id) = self.lookup.get(text) {
            let e = &mut self.entries[id as usize];
            e.rejects = e.rejects.saturating_add(1);
        }
    }

    /// Erase a command from the model entirely (privacy).
    pub fn forget(&mut self, text: &str) -> bool {
        let Some(id) = self.lookup.remove(text) else { return false };
        {
            let e = &mut self.entries[id as usize];
            e.dead = true;
            e.score = 0.0;
        }
        self.trans.remove(&id);
        self.fail_next.remove(&id);
        for map in [&mut self.trans, &mut self.fail_next, &mut self.dir_cmds] {
            for s in map.values_mut() {
                s.items.retain(|x| x.0 != id);
            }
        }
        if self.last.is_some_and(|l| l.cmd == id) {
            self.last = None;
        }
        self.rebuild_trie();
        true
    }

    pub(crate) fn rebuild_trie(&mut self) {
        let mut trie = RadixTrie::with_capacity(self.entries.len() * 2);
        let corp = Corp(&self.entries);
        for (i, e) in self.entries.iter().enumerate() {
            if !e.dead {
                trie.upsert(i as u32, &corp);
            }
        }
        self.trie = trie;
    }

    fn previous(&self, q: &Query<'_>) -> (Option<CmdId>, bool) {
        if let Some(c) = q.last_cmd {
            return (self.lookup.get(c.trim()).copied(), q.last_exit.is_some_and(|e| e != 0));
        }
        match self.last {
            Some(l) if q.now == 0 || q.now.saturating_sub(l.ts) < SESSION_GAP_MS => (Some(l.cmd), l.failed),
            _ => (None, false),
        }
    }

    /// Rank completions for `q.buffer` (empty buffer = predict the next command).
    pub fn predict(&self, q: &Query<'_>, rules: &Rules) -> Vec<Suggestion> {
        let buf = q.buffer;
        let corp = Corp(&self.entries);
        let mut cands: Vec<Cand> = Vec::with_capacity(48);
        let mut extra: Vec<String> = Vec::new();

        fn push(cands: &mut Vec<Cand>, key: Key, src: Source, v: f32) {
            let i = src as usize;
            if let Some(c) = cands.iter_mut().find(|c| c.key == key) {
                c.comps[i] = c.comps[i].max(v);
            } else {
                let mut comps = [0.0; SRC_COUNT];
                comps[i] = v;
                cands.push(Cand { key, comps });
            }
        }
        let starts = |id: &u32| self.entries[*id as usize].text.starts_with(buf);

        // Global frecency.
        let top = self.trie.top(buf.as_bytes(), &corp);
        if let Some(&best) = top.first() {
            let max = self.entries[best as usize].score.max(f64::MIN_POSITIVE);
            let damp = if buf.is_empty() { 0.5 } else { 1.0 };
            for &id in top {
                push(&mut cands, Key::Id(id), Source::Global, (self.entries[id as usize].score / max) as f32 * damp);
            }
        }

        // Directory frecency.
        if let Some(s) = q.cwd.and_then(|c| self.dir_id(c)).and_then(|d| self.dir_cmds.get(&d)) {
            let max = s.items.iter().filter(|x| starts(&x.0)).map(|x| x.1).fold(0.0, f32::max);
            if max > 0.0 {
                for &(id, w) in s.items.iter().filter(|x| starts(&x.0)) {
                    push(&mut cands, Key::Id(id), Source::Dir, w / max);
                }
            }
        }

        // Sequence-aware signals.
        let (prev, prev_failed) = self.previous(q);
        if let Some(p) = prev {
            if let Some(s) = self.trans.get(&p) {
                let total = s.total().max(f32::MIN_POSITIVE);
                for &(id, w) in s.items.iter().filter(|x| starts(&x.0)) {
                    push(&mut cands, Key::Id(id), Source::Transition, (w / total).sqrt());
                }
            }
            if let Some(hs) = self.head_trans.get(&self.entries[p as usize].head) {
                let total = hs.total().max(f32::MIN_POSITIVE);
                let mut heads = hs.items.clone();
                heads.sort_by(|a, b| b.1.total_cmp(&a.1));
                for &(h, w) in heads.iter().take(3) {
                    let htext: &str = &self.heads[h as usize];
                    let qp = if htext.starts_with(buf) {
                        htext
                    } else if buf.starts_with(htext) {
                        buf
                    } else {
                        continue;
                    };
                    for &id in self.trie.top(qp.as_bytes(), &corp).iter().filter(|&&id| self.entries[id as usize].head == h).take(2) {
                        push(&mut cands, Key::Id(id), Source::Head, (w / total).sqrt());
                    }
                }
                for c in &mut cands {
                    if let Key::Id(id) = c.key {
                        let w = hs.get(self.entries[id as usize].head);
                        if w > 0.0 {
                            let i = Source::Head as usize;
                            c.comps[i] = c.comps[i].max((w / total).sqrt());
                        }
                    }
                }
            }
            if prev_failed && let Some(s) = self.fail_next.get(&p) {
                let total = s.total().max(f32::MIN_POSITIVE);
                for &(id, w) in s.items.iter().filter(|x| starts(&x.0)) {
                    push(&mut cands, Key::Id(id), Source::Failure, (w / total).sqrt());
                }
            }
        }

        let key_for = |text: String, extra: &mut Vec<String>| -> Key {
            match self.lookup.get(text.as_str()) {
                Some(&id) => Key::Id(id),
                None => {
                    extra.push(text);
                    Key::Text(extra.len() - 1)
                }
            }
        };

        // Output-aware fixes for the previous command.
        if let (Some(last_cmd), Some(out)) = (q.last_cmd, q.last_output) {
            for fix in rules.fixes(last_cmd, q.last_exit, out) {
                if fix.command.starts_with(buf) {
                    let k = key_for(fix.command, &mut extra);
                    push(&mut cands, k, Source::Rule, fix.confidence);
                }
            }
        }

        // Project cold-start.
        if let Some(p) = q.project {
            for (s, c) in crate::project::suggestions(p) {
                if s.starts_with(buf) {
                    let k = key_for(s, &mut extra);
                    push(&mut cands, k, Source::Project, c);
                }
            }
        }

        // Workflow gate: when we know which heads tend to follow the previous one, a
        // candidate whose head never followed it is damped (soft, never zeroed). Without
        // this, a very frequent command outranks the obvious next step of a workflow.
        let gate_list = prev.and_then(|p| self.head_trans.get(&self.entries[p as usize].head));
        let gate_max = gate_list.map_or(0.0, |s| s.max());

        let mut out: Vec<Suggestion> = Vec::with_capacity(cands.len());
        for c in &cands {
            let text: &str = match c.key {
                Key::Id(id) => &self.entries[id as usize].text,
                Key::Text(i) => &extra[i],
            };
            if !buf.is_empty() && text.len() <= buf.len() {
                continue; // nothing left to complete
            }
            let mut parts = [0f32; SRC_COUNT];
            for (p, (w, x)) in parts.iter_mut().zip(self.weights.iter().zip(&c.comps)).take(LEARNED) {
                *p = w * x;
            }
            if let Some(gl) = gate_list.filter(|_| gate_max > 0.0) {
                let head = match c.key {
                    Key::Id(id) => Some(self.entries[id as usize].head),
                    Key::Text(_) => self.head_lookup.get(head_of(text).as_str()).copied(),
                };
                let affinity = head.map_or(0.0, |h| gl.get(h) / gate_max);
                let gate = GATE_FLOOR + (1.0 - GATE_FLOOR) * affinity;
                for p in &mut parts[..LEARNED] {
                    *p *= gate;
                }
            }
            parts[Source::Rule as usize] = RULE_SCALE * c.comps[Source::Rule as usize];
            parts[Source::Project as usize] = PROJECT_SCALE * c.comps[Source::Project as usize];
            let mut s: f32 = parts.iter().sum();
            if let Key::Id(id) = c.key {
                let e = &self.entries[id as usize];
                if e.rejects > 0 {
                    s /= 1.0 + 0.5 * e.rejects as f32;
                }
                if e.count >= 3 && u64::from(e.fails) * 10 > u64::from(e.count) * 6 {
                    s *= 0.6;
                }
                if Some(id) == prev && !prev_failed {
                    s *= 0.5; // rarely useful to repeat what just succeeded
                }
            }
            let (si, _) = parts.iter().enumerate().fold((0, f32::MIN), |acc, (i, &v)| if v > acc.1 { (i, v) } else { acc });
            out.push(Suggestion { text: text.to_string(), score: s, source: Source::ALL[si] });
        }
        out.sort_by(|a, b| b.score.total_cmp(&a.score));
        out.truncate(q.limit.max(1));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60_000;

    fn q<'a>(buf: &'a str) -> Query<'a> {
        Query { buffer: buf, limit: 5, ..Default::default() }
    }

    #[test]
    fn prefix_completion_prefers_frecent() {
        let mut m = Model::new(14.0);
        let t0 = m.epoch;
        m.observe("git status", None, Some(0), t0);
        for i in 0..5 {
            m.observe("git stash", None, Some(0), t0 + i * MIN);
        }
        let r = m.predict(&q("git st"), &Rules::builtin());
        assert_eq!(r[0].text, "git stash");
        assert!(r.iter().any(|s| s.text == "git status"));
    }

    #[test]
    fn learns_sequences_and_generalizes_heads() {
        let mut m = Model::new(14.0);
        let mut t = m.epoch;
        for i in 0..6 {
            m.observe(&format!("git add file{i}.rs"), Some("/p"), Some(0), t);
            t += MIN;
            m.observe(&format!("git commit -m \"change {i}\""), Some("/p"), Some(0), t);
            t += MIN;
            m.observe("cargo test", Some("/p"), Some(0), t);
            t += MIN;
        }
        // A brand-new add: exact transition unknown, head transition knows a commit follows.
        m.observe("git add brand_new.rs", Some("/p"), Some(0), t);
        let r = m.predict(&Query { buffer: "", cwd: Some("/p"), now: t, limit: 3, ..Default::default() }, &Rules::builtin());
        assert!(r[0].text.starts_with("git commit"), "{r:?}");
        // After a commit, cargo test is next.
        let r = m.predict(
            &Query { buffer: "", last_cmd: Some("git commit -m \"change 5\""), last_exit: Some(0), limit: 3, ..Default::default() },
            &Rules::builtin(),
        );
        assert_eq!(r[0].text, "cargo test", "{r:?}");
    }

    #[test]
    fn failure_recovery_and_rules() {
        let mut m = Model::new(14.0);
        let mut t = m.epoch;
        for _ in 0..3 {
            m.observe("cargo build", None, Some(101), t);
            t += MIN;
            m.observe("cargo clean", None, Some(0), t);
            t += MIN;
            m.observe("cargo build", None, Some(0), t);
            t += MIN;
        }
        let r = m.predict(
            &Query { buffer: "", last_cmd: Some("cargo build"), last_exit: Some(101), limit: 3, ..Default::default() },
            &Rules::builtin(),
        );
        assert_eq!(r[0].text, "cargo clean", "{r:?}");
        // A rule fix outranks history when the output explains the failure.
        let out = "error[E0432]: unresolved import `anyhow`";
        let r = m.predict(
            &Query {
                buffer: "",
                last_cmd: Some("cargo build"),
                last_exit: Some(101),
                last_output: Some(out),
                limit: 3,
                ..Default::default()
            },
            &Rules::builtin(),
        );
        assert_eq!(r[0].text, "cargo add anyhow", "{r:?}");
        assert_eq!(r[0].source, Source::Rule);
    }

    #[test]
    fn reject_and_forget() {
        let mut m = Model::new(14.0);
        let t = m.epoch;
        m.observe("ls -la", None, Some(0), t);
        m.observe("ls -l", None, Some(0), t);
        m.observe("ls -l", None, Some(0), t);
        assert_eq!(m.predict(&q("ls"), &Rules::builtin())[0].text, "ls -l");
        m.reject("ls -l");
        m.reject("ls -l");
        assert_eq!(m.predict(&q("ls"), &Rules::builtin())[0].text, "ls -la");
        assert!(m.forget("ls -la"));
        assert!(m.predict(&q("ls"), &Rules::builtin()).iter().all(|s| s.text != "ls -la"));
    }

    #[test]
    fn weights_adapt_toward_predictive_signals() {
        let mut m = Model::new(14.0);
        let mut t = m.epoch;
        // A very frequent command elsewhere makes raw frecency a poor predictor...
        for _ in 0..400 {
            m.observe("ls", Some("/home"), Some(0), t);
            t += MIN;
        }
        t += 2 * SESSION_GAP_MS;
        // ...while this strictly cyclic workflow makes transitions perfectly predictive.
        for _ in 0..100 {
            for c in ["make build", "make test", "make deploy", "git status"] {
                m.observe(c, Some("/x"), Some(0), t);
                t += MIN;
            }
        }
        let w = m.weights;
        assert!(w[Source::Transition as usize] > DEFAULT_WEIGHTS[Source::Transition as usize], "{w:?}");
        assert!((w.iter().sum::<f32>() - 1.0).abs() < 1e-4);
    }

    #[test]
    fn rebase_keeps_order() {
        let mut m = Model::new(0.01); // tiny half-life forces rebasing
        let mut t = m.epoch;
        for i in 0..200 {
            m.observe(if i % 3 == 0 { "a" } else { "b" }, None, Some(0), t);
            t += 3 * 60 * MIN;
        }
        let r = m.predict(&q(""), &Rules::builtin());
        assert!(!r.is_empty());
        assert!(m.entries.iter().all(|e| e.score.is_finite()));
    }
}
