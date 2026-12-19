//! Compact binary snapshot of the model (varints + little-endian floats). The snapshot
//! is a cache: the append-only history log is the source of truth, and the snapshot
//! records how many bytes of it were already absorbed.

use anyhow::{Result, anyhow, bail};
use std::path::Path;

use wisker_core::fxhash::FxHashMap;

use crate::model::{CmdId, Last, LEARNED, Model, Succ};

const MAGIC: &[u8; 8] = b"WSKPRD01";

struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn var(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f64(&mut self, v: f64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.var(s.len() as u64);
        self.0.extend_from_slice(s.as_bytes());
    }
}

struct R<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> R<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.p.checked_add(n).filter(|&e| e <= self.b.len()).ok_or_else(|| anyhow!("truncated model snapshot"))?;
        let s = &self.b[self.p..end];
        self.p = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn var(&mut self) -> Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.u8()?;
            v |= u64::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(v);
            }
        }
        bail!("varint overflow in model snapshot")
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_le_bytes(self.take(8)?.try_into()?))
    }
    fn f32(&mut self) -> Result<f32> {
        Ok(f32::from_le_bytes(self.take(4)?.try_into()?))
    }
    fn str(&mut self) -> Result<&'a str> {
        let n = self.var()? as usize;
        Ok(std::str::from_utf8(self.take(n)?)?)
    }
}

fn write_map<K: Copy + Into<u64>>(w: &mut W, map: &FxHashMap<K, Succ>, remap: &dyn Fn(u64) -> Option<u64>, key_remap: bool) {
    let rows: Vec<(u64, Vec<(u64, f32)>)> = map
        .iter()
        .filter_map(|(k, s)| {
            let k: u64 = (*k).into();
            let k = if key_remap { remap(k)? } else { k };
            let items: Vec<(u64, f32)> = s.items.iter().filter_map(|&(id, wt)| remap(u64::from(id)).map(|i| (i, wt))).collect();
            (!items.is_empty()).then_some((k, items))
        })
        .collect();
    w.var(rows.len() as u64);
    for (k, items) in rows {
        w.var(k);
        w.var(items.len() as u64);
        for (id, wt) in items {
            w.var(id);
            w.f32(wt);
        }
    }
}

fn read_map(r: &mut R<'_>, limit: u64) -> Result<FxHashMap<u32, Succ>> {
    let n = r.var()?;
    let mut map = FxHashMap::default();
    map.reserve(n.min(1 << 20) as usize);
    for _ in 0..n {
        let k = r.var()? as u32;
        let m = r.var()?;
        let mut items = Vec::with_capacity(m.min(256) as usize);
        for _ in 0..m {
            let id = r.var()?;
            let wt = r.f32()?;
            if id < limit {
                items.push((id as u32, wt));
            }
        }
        map.insert(k, Succ { items });
    }
    Ok(map)
}

/// Serialize, compacting away forgotten commands.
pub fn encode(m: &Model, history_offset: u64) -> Vec<u8> {
    // Live entries get dense new ids.
    let mut remap_tbl: Vec<u32> = vec![u32::MAX; m.entries.len()];
    let mut next = 0u32;
    for (i, e) in m.entries.iter().enumerate() {
        if !e.dead {
            remap_tbl[i] = next;
            next += 1;
        }
    }
    let remap = |id: u64| -> Option<u64> { remap_tbl.get(id as usize).copied().filter(|&x| x != u32::MAX).map(u64::from) };

    let mut w = W(Vec::with_capacity(64 + m.entries.len() * 48));
    w.0.extend_from_slice(MAGIC);
    w.u64(m.epoch);
    w.f64(m.half_life_ms);
    w.u64(m.observations);
    w.u64(history_offset);
    for x in m.weights {
        w.f32(x);
    }
    match m.last.and_then(|l| remap(u64::from(l.cmd)).map(|c| (c, l))) {
        Some((c, l)) => {
            w.u8(1);
            w.var(c);
            w.u8(u8::from(l.failed));
            w.u64(l.ts);
        }
        None => w.u8(0),
    }
    w.var(u64::from(next));
    for e in m.entries.iter().filter(|e| !e.dead) {
        w.str(&e.text);
        w.f64(e.score);
        w.u64(e.last);
        w.var(u64::from(e.count));
        w.var(u64::from(e.fails));
        w.var(u64::from(e.rejects));
    }
    w.var(m.dirs.len() as u64);
    for d in &m.dirs {
        w.str(d);
    }
    write_map(&mut w, &m.trans, &remap, true);
    write_map(&mut w, &m.fail_next, &remap, true);
    // Head transitions are keyed by head ids, which are recomputed on load from texts;
    // store head *texts* instead of ids for stability.
    w.var(m.head_trans.len() as u64);
    for (h, s) in &m.head_trans {
        w.str(&m.heads[*h as usize]);
        w.var(s.items.len() as u64);
        for &(hid, wt) in &s.items {
            w.str(&m.heads[hid as usize]);
            w.f32(wt);
        }
    }
    write_map(&mut w, &m.dir_cmds, &remap, false);
    w.0
}

pub fn decode(bytes: &[u8], half_life_days: f64) -> Result<(Model, u64)> {
    let mut r = R { b: bytes, p: 0 };
    if r.take(8)? != MAGIC {
        bail!("not a wisker model snapshot");
    }
    let mut m = Model::new(half_life_days);
    m.epoch = r.u64()?;
    let stored_half_life = r.f64()?;
    m.observations = r.u64()?;
    let offset = r.u64()?;
    let mut weights = [0f32; LEARNED];
    for x in &mut weights {
        *x = r.f32()?;
    }
    if weights.iter().all(|w| w.is_finite() && *w > 0.0) {
        m.weights = weights;
    }
    let last = if r.u8()? == 1 {
        let cmd = r.var()? as CmdId;
        let failed = r.u8()? != 0;
        let ts = r.u64()?;
        Some(Last { cmd, failed, ts })
    } else {
        None
    };
    let n = r.var()?;
    m.entries.reserve(n.min(1 << 22) as usize);
    for _ in 0..n {
        let text = r.str()?;
        let id = m.intern(text);
        let e = &mut m.entries[id as usize];
        e.score = r.f64()?;
        e.last = r.u64()?;
        e.count = r.var()? as u32;
        e.fails = r.var()? as u32;
        e.rejects = r.var()? as u32;
    }
    let ndirs = r.var()?;
    for _ in 0..ndirs {
        let d = r.str()?.to_string();
        m.intern_dir(&d);
    }
    let limit = m.entries.len() as u64;
    m.trans = read_map(&mut r, limit)?;
    m.fail_next = read_map(&mut r, limit)?;
    let nh = r.var()?;
    for _ in 0..nh {
        let from = r.str()?;
        let from_id = intern_head_text(&mut m, from);
        let k = r.var()?;
        let mut s = Succ::default();
        for _ in 0..k {
            let to = r.str()?;
            let to_id = intern_head_text(&mut m, to);
            let wt = r.f32()?;
            s.items.push((to_id, wt));
        }
        m.head_trans.insert(from_id, s);
    }
    m.dir_cmds = read_map(&mut r, limit)?;
    m.last = last.filter(|l| u64::from(l.cmd) < limit);
    // Honor a changed half-life setting by rescaling nothing: the epoch formulation means
    // the new half-life simply applies to future observations.
    let _ = stored_half_life;
    m.rebuild_trie();
    Ok((m, offset))
}

fn intern_head_text(m: &mut Model, h: &str) -> u32 {
    if let Some(&id) = m.head_lookup.get(h) {
        return id;
    }
    let id = m.heads.len() as u32;
    m.heads.push(h.into());
    m.head_lookup.insert(h.into(), id);
    id
}

pub fn save(m: &Model, history_offset: u64, path: &Path) -> Result<()> {
    let bytes = encode(m, history_offset);
    let tmp = path.with_extension("bin.tmp");
    std::fs::write(&tmp, &bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

pub fn load(path: &Path, half_life_days: f64) -> Result<(Model, u64)> {
    let bytes = std::fs::read(path)?;
    decode(&bytes, half_life_days)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Query;
    use crate::rules::Rules;

    #[test]
    fn roundtrip_preserves_predictions_and_compacts() {
        let mut m = Model::new(14.0);
        let mut t = m.epoch;
        for c in ["git add .", "git commit -m x", "git push", "secret-cmd", "git add .", "git commit -m y", "git push"] {
            m.observe(c, Some("/repo"), Some(0), t);
            t += 60_000;
        }
        m.forget("secret-cmd");
        let q = Query { buffer: "git ", cwd: Some("/repo"), limit: 5, ..Default::default() };
        let before = m.predict(&q, &Rules::builtin());
        let bytes = encode(&m, 1234);
        let (m2, off) = decode(&bytes, 14.0).unwrap();
        assert_eq!(off, 1234);
        assert_eq!(m2.len(), 4);
        let after = m2.predict(&q, &Rules::builtin());
        assert_eq!(before.iter().map(|s| &s.text).collect::<Vec<_>>(), after.iter().map(|s| &s.text).collect::<Vec<_>>());
        assert!(decode(&bytes[..bytes.len() / 2], 14.0).is_err());
    }
}
