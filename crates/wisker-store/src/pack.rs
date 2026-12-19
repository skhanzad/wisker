//! Append-only object pack with a fixed-width index.
//!
//! ```text
//! objects.pack : "WSKPACK1" then records
//!   record     : kind u8 | flags u8 | 0u16 | raw_len u32 | stored_len u32 | id [32] | payload
//! objects.idx  : "WSKIDX01" then 48-byte entries, in pack order
//!   entry      : id [32] | (kind << 56 | offset) u64 | stored_len u32 | raw_len u32
//! ```
//!
//! * Writers serialize on `pack.lock` (a separate file, so readers are never blocked by
//!   Windows byte-range locks), append records, then append index entries.
//! * A crash can leave a torn record at the end of the pack; the next writer detects it
//!   under the lock and truncates it. A torn index entry is ignored until completed.
//! * Every read re-hashes the payload, so tampering or bit rot is detected immediately.
//! * Payloads over 128 bytes are LZ4 block-compressed when that saves at least 1/16.

use anyhow::{Context, Result, anyhow, bail};
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::id::{IdBuildHasher, ObjectId, ObjectKind};

const PACK_MAGIC: &[u8; 8] = b"WSKPACK1";
const IDX_MAGIC: &[u8; 8] = b"WSKIDX01";
const HDR: usize = 44;
const ENT: usize = 48;
const FLAG_LZ4: u8 = 1;
const OFFSET_MASK: u64 = (1 << 56) - 1;
const COMPRESS_MIN: usize = 128;

#[derive(Debug, Clone, Copy)]
pub struct Loc {
    pub offset: u64,
    pub stored: u32,
    pub raw: u32,
    pub kind: ObjectKind,
}

pub struct Pack {
    dir: PathBuf,
    pack: File,
    idx: File,
    lock: Arc<File>,
    index: HashMap<ObjectId, Loc, IdBuildHasher>,
    /// Pack bytes covered by `index`.
    covered: u64,
    /// Index-file bytes consumed.
    idx_read: u64,
}

struct LockGuard<'a>(&'a File);

impl<'a> LockGuard<'a> {
    fn new(f: &'a File) -> io::Result<Self> {
        f.lock()?;
        Ok(Self(f))
    }
}

impl Drop for LockGuard<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let r = std::os::unix::fs::FileExt::read_at(f, buf, off);
        #[cfg(windows)]
        let r = std::os::windows::fs::FileExt::seek_read(f, buf, off);
        match r {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                buf = &mut buf[n..];
                off += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Pack {
    pub fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating store dir {}", dir.display()))?;
        let open = |name: &str| -> Result<File> {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(dir.join(name))
                .with_context(|| format!("opening {}", dir.join(name).display()))
        };
        let lock = Arc::new(open("pack.lock")?);
        let mut pack = Self {
            dir: dir.to_path_buf(),
            pack: open("objects.pack")?,
            idx: open("objects.idx")?,
            lock: lock.clone(),
            index: HashMap::default(),
            covered: PACK_MAGIC.len() as u64,
            idx_read: IDX_MAGIC.len() as u64,
        };
        {
            let _g = LockGuard::new(&lock)?;
            pack.init_files_locked()?;
            pack.catch_up_locked()?;
        }
        Ok(pack)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn init_files_locked(&mut self) -> Result<()> {
        for (file, magic, what) in [(&mut self.pack, PACK_MAGIC, "pack"), (&mut self.idx, IDX_MAGIC, "index")] {
            let len = file.metadata()?.len();
            if len == 0 {
                file.write_all(magic)?;
                file.flush()?;
            } else {
                let mut m = [0u8; 8];
                read_exact_at(file, &mut m, 0).with_context(|| format!("reading {what} header"))?;
                if &m != magic {
                    bail!("{} is not a wisker {what} file (bad magic)", self.dir.display());
                }
            }
        }
        Ok(())
    }

    /// Absorb index entries appended by other processes (whole entries only; lock-free).
    fn load_idx_tail(&mut self) -> Result<()> {
        let len = self.idx.metadata()?.len();
        if len <= self.idx_read {
            return Ok(());
        }
        let whole = (len - self.idx_read) / ENT as u64 * ENT as u64;
        if whole == 0 {
            return Ok(());
        }
        let mut buf = vec![0u8; whole as usize];
        read_exact_at(&self.idx, &mut buf, self.idx_read)?;
        self.index.reserve(buf.len() / ENT);
        for e in buf.chunks_exact(ENT) {
            let id = ObjectId(e[..32].try_into().unwrap());
            let ok = u64::from_le_bytes(e[32..40].try_into().unwrap());
            let stored = u32::from_le_bytes(e[40..44].try_into().unwrap());
            let raw = u32::from_le_bytes(e[44..48].try_into().unwrap());
            let kind = ObjectKind::from_u8((ok >> 56) as u8).ok_or_else(|| anyhow!("corrupt index entry kind"))?;
            let offset = ok & OFFSET_MASK;
            self.covered = self.covered.max(offset + HDR as u64 + u64::from(stored));
            self.index.insert(id, Loc { offset, stored, raw, kind });
        }
        self.idx_read += whole;
        Ok(())
    }

    /// Bring the index fully in sync with the pack. Caller must hold the lock.
    fn catch_up_locked(&mut self) -> Result<()> {
        // Drop a torn trailing index entry (only possible after a crash, since we hold the lock).
        let idx_len = self.idx.metadata()?.len();
        let rem = (idx_len - IDX_MAGIC.len() as u64) % ENT as u64;
        if rem != 0 {
            self.idx.set_len(idx_len - rem)?;
        }
        self.load_idx_tail()?;
        let pack_len = self.pack.metadata()?.len();
        if self.covered > pack_len {
            // Index references bytes that do not exist: rebuild it from the pack.
            self.idx.set_len(IDX_MAGIC.len() as u64)?;
            self.index.clear();
            self.covered = PACK_MAGIC.len() as u64;
            self.idx_read = IDX_MAGIC.len() as u64;
        }
        let mut off = self.covered;
        let mut new_entries = Vec::new();
        while off < pack_len {
            if off + HDR as u64 > pack_len {
                self.pack.set_len(off)?; // torn header
                break;
            }
            let mut hdr = [0u8; HDR];
            read_exact_at(&self.pack, &mut hdr, off)?;
            let kind = ObjectKind::from_u8(hdr[0]);
            let raw = u32::from_le_bytes(hdr[4..8].try_into().unwrap());
            let stored = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
            let end = off + HDR as u64 + u64::from(stored);
            let Some(kind) = kind.filter(|_| end <= pack_len) else {
                self.pack.set_len(off)?; // torn or garbage record
                break;
            };
            let id = ObjectId(hdr[12..44].try_into().unwrap());
            let loc = Loc { offset: off, stored, raw, kind };
            // Validate the payload before trusting it.
            if self.read_loc(&id, loc).is_err() {
                self.pack.set_len(off)?;
                break;
            }
            self.index.insert(id, loc);
            new_entries.extend_from_slice(&encode_entry(&id, loc));
            off = end;
        }
        self.covered = off;
        if !new_entries.is_empty() {
            self.idx.seek(SeekFrom::End(0))?;
            self.idx.write_all(&new_entries)?;
            self.idx.flush()?;
            self.idx_read += new_entries.len() as u64;
        }
        Ok(())
    }

    pub fn contains(&self, id: &ObjectId) -> bool {
        self.index.contains_key(id)
    }

    pub fn len(&self) -> usize {
        self.index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    pub fn entries(&self) -> impl Iterator<Item = (&ObjectId, &Loc)> {
        self.index.iter()
    }

    /// Store several objects under one lock acquisition and one write syscall.
    pub fn put_many(&mut self, items: &[(ObjectKind, &[u8])]) -> Result<Vec<ObjectId>> {
        let ids: Vec<ObjectId> = items.iter().map(|(k, d)| ObjectId::compute(*k, d)).collect();
        if ids.iter().all(|id| self.index.contains_key(id)) {
            return Ok(ids);
        }
        let lock = self.lock.clone();
        let _g = LockGuard::new(&lock)?;
        self.catch_up_locked()?;
        let mut offset = self.pack.seek(SeekFrom::End(0))?;
        let mut buf = Vec::new();
        let mut entries = Vec::new();
        let mut fresh: Vec<(ObjectId, Loc)> = Vec::new();
        for ((kind, data), id) in items.iter().zip(&ids) {
            if self.index.contains_key(id) || fresh.iter().any(|(f, _)| f == id) {
                continue;
            }
            let raw_len = u32::try_from(data.len()).map_err(|_| anyhow!("object too large ({} bytes)", data.len()))?;
            let compressed = (data.len() >= COMPRESS_MIN)
                .then(|| lz4_flex::block::compress(data))
                .filter(|c| c.len() < data.len() - data.len() / 16);
            let (flags, payload): (u8, &[u8]) = match &compressed {
                Some(c) => (FLAG_LZ4, c),
                None => (0, data),
            };
            let stored = payload.len() as u32;
            buf.push(*kind as u8);
            buf.push(flags);
            buf.extend_from_slice(&[0, 0]);
            buf.extend_from_slice(&raw_len.to_le_bytes());
            buf.extend_from_slice(&stored.to_le_bytes());
            buf.extend_from_slice(&id.0);
            buf.extend_from_slice(payload);
            let loc = Loc { offset, stored, raw: raw_len, kind: *kind };
            entries.extend_from_slice(&encode_entry(id, loc));
            fresh.push((*id, loc));
            offset += HDR as u64 + u64::from(stored);
        }
        if fresh.is_empty() {
            return Ok(ids);
        }
        self.pack.write_all(&buf)?;
        self.pack.flush()?;
        self.idx.seek(SeekFrom::End(0))?;
        self.idx.write_all(&entries)?;
        self.idx.flush()?;
        self.idx_read += entries.len() as u64;
        self.covered = offset;
        self.index.extend(fresh);
        Ok(ids)
    }

    pub fn put(&mut self, kind: ObjectKind, data: &[u8]) -> Result<ObjectId> {
        Ok(self.put_many(&[(kind, data)])?[0])
    }

    pub fn get(&mut self, id: &ObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>> {
        if !self.index.contains_key(id) {
            self.load_idx_tail()?; // another process may have written it
        }
        match self.index.get(id).copied() {
            Some(loc) => Ok(Some((loc.kind, self.read_loc(id, loc)?))),
            None => Ok(None),
        }
    }

    pub fn loc(&self, id: &ObjectId) -> Option<Loc> {
        self.index.get(id).copied()
    }

    fn read_loc(&self, id: &ObjectId, loc: Loc) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; HDR + loc.stored as usize];
        read_exact_at(&self.pack, &mut buf, loc.offset).with_context(|| format!("reading object {}", id.short()))?;
        if buf[0] != loc.kind as u8 || &buf[12..44] != id.0.as_slice() {
            bail!("object {} header mismatch at offset {}", id.short(), loc.offset);
        }
        let payload = &buf[HDR..];
        let data = if buf[1] & FLAG_LZ4 != 0 {
            lz4_flex::block::decompress(payload, loc.raw as usize).map_err(|e| anyhow!("object {} is corrupt: {e}", id.short()))?
        } else {
            buf.drain(..HDR);
            buf
        };
        if data.len() != loc.raw as usize || ObjectId::compute(loc.kind, &data) != *id {
            bail!("object {} failed its integrity check (content does not match its hash)", id.short());
        }
        Ok(data)
    }

    pub fn sync(&self) -> Result<()> {
        self.pack.sync_data()?;
        self.idx.sync_data()?;
        Ok(())
    }

    /// Byte size of the pack file.
    pub fn size_bytes(&self) -> u64 {
        self.pack.metadata().map(|m| m.len()).unwrap_or(0)
    }

    /// Read the raw pack bytes of every object, in pack order (for verification).
    pub fn scan_order(&self) -> Vec<(ObjectId, Loc)> {
        let mut v: Vec<(ObjectId, Loc)> = self.index.iter().map(|(k, v)| (*k, *v)).collect();
        v.sort_unstable_by_key(|(_, l)| l.offset);
        v
    }

    pub fn read_verified(&self, id: &ObjectId, loc: Loc) -> Result<Vec<u8>> {
        self.read_loc(id, loc)
    }
}

fn encode_entry(id: &ObjectId, loc: Loc) -> [u8; ENT] {
    let mut e = [0u8; ENT];
    e[..32].copy_from_slice(&id.0);
    e[32..40].copy_from_slice(&(((loc.kind as u64) << 56) | loc.offset).to_le_bytes());
    e[40..44].copy_from_slice(&loc.stored.to_le_bytes());
    e[44..48].copy_from_slice(&loc.raw.to_le_bytes());
    e
}

#[allow(dead_code)]
fn read_all(path: &Path) -> io::Result<Vec<u8>> {
    let mut v = Vec::new();
    File::open(path)?.read_to_end(&mut v)?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wisker-pack-{name}-{}", wisker_core::ids::random_u64()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn put_get_dedup_and_compress() {
        let dir = tmpdir("basic");
        let mut p = Pack::open(&dir).unwrap();
        let big = "line of repetitive build output\n".repeat(200);
        let a = p.put(ObjectKind::Blob, big.as_bytes()).unwrap();
        let b = p.put(ObjectKind::Blob, b"tiny").unwrap();
        let a2 = p.put(ObjectKind::Blob, big.as_bytes()).unwrap();
        assert_eq!(a, a2);
        assert_eq!(p.len(), 2);
        assert!(p.loc(&a).unwrap().stored < p.loc(&a).unwrap().raw, "should compress");
        assert_eq!(p.get(&a).unwrap().unwrap().1, big.as_bytes());
        assert_eq!(p.get(&b).unwrap().unwrap().1, b"tiny");
        drop(p);
        // Reopen: index is loaded from disk.
        let mut p = Pack::open(&dir).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p.get(&b).unwrap().unwrap().1, b"tiny");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recovers_from_torn_write_and_missing_index() {
        let dir = tmpdir("torn");
        let mut p = Pack::open(&dir).unwrap();
        let a = p.put(ObjectKind::Blob, b"first").unwrap();
        let b = p.put(ObjectKind::Blob, b"second").unwrap();
        drop(p);
        // Simulate a crash mid-append: garbage tail on the pack.
        {
            let mut f = OpenOptions::new().append(true).open(dir.join("objects.pack")).unwrap();
            f.write_all(&[3, 0, 0, 0, 99, 0, 0, 0, 99, 0, 0, 0, 1, 2, 3]).unwrap();
        }
        // ...and lose the index entirely.
        std::fs::remove_file(dir.join("objects.idx")).unwrap();
        let mut p = Pack::open(&dir).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p.get(&a).unwrap().unwrap().1, b"first");
        assert_eq!(p.get(&b).unwrap().unwrap().1, b"second");
        let c = p.put(ObjectKind::Blob, b"third").unwrap();
        drop(p);
        let mut p = Pack::open(&dir).unwrap();
        assert_eq!(p.get(&c).unwrap().unwrap().1, b"third");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn detects_tampering() {
        let dir = tmpdir("tamper");
        let mut p = Pack::open(&dir).unwrap();
        let a = p.put(ObjectKind::Blob, b"audit me").unwrap();
        let loc = p.loc(&a).unwrap();
        drop(p);
        let mut bytes = read_all(&dir.join("objects.pack")).unwrap();
        bytes[loc.offset as usize + HDR] ^= 0x20; // flip a payload bit
        std::fs::write(dir.join("objects.pack"), &bytes).unwrap();
        let mut p = Pack::open(&dir).unwrap();
        let err = p.get(&a).unwrap_err().to_string();
        assert!(err.contains("integrity"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn two_handles_see_each_other() {
        let dir = tmpdir("multi");
        let mut p1 = Pack::open(&dir).unwrap();
        let mut p2 = Pack::open(&dir).unwrap();
        let a = p1.put(ObjectKind::Event, b"{\"x\":1}").unwrap();
        let b = p2.put(ObjectKind::Event, b"{\"y\":2}").unwrap();
        assert_eq!(p2.get(&a).unwrap().unwrap().1, b"{\"x\":1}");
        assert_eq!(p1.get(&b).unwrap().unwrap().1, b"{\"y\":2}");
        std::fs::remove_dir_all(&dir).ok();
    }
}
