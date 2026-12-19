//! Content addresses: BLAKE3 over a kind byte plus the object's raw bytes.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum ObjectKind {
    Blob = 1,
    Event = 2,
    Commit = 3,
}

impl ObjectKind {
    pub fn from_u8(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Blob),
            2 => Some(Self::Event),
            3 => Some(Self::Commit),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Event => "event",
            Self::Commit => "commit",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObjectId(pub [u8; 32]);

impl ObjectId {
    /// Domain-separated hash: the same bytes stored as different kinds get different ids.
    pub fn compute(kind: ObjectKind, data: &[u8]) -> Self {
        let mut h = blake3::Hasher::new();
        h.update(&[kind as u8]);
        h.update(data);
        Self(*h.finalize().as_bytes())
    }

    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(64);
        for b in self.0 {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 15) as usize] as char);
        }
        s
    }

    /// 12 hex chars: 48 bits, ample for interactive use.
    pub fn short(&self) -> String {
        self.to_hex()[..12].to_string()
    }

    pub fn from_hex(s: &str) -> Option<Self> {
        if s.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, chunk) in s.as_bytes().chunks_exact(2).enumerate() {
            out[i] = (hex_val(chunk[0])? << 4) | hex_val(chunk[1])?;
        }
        Some(Self(out))
    }

    /// Does the hex form start with `prefix` (case-insensitive)?
    pub fn matches_prefix(&self, prefix: &str) -> bool {
        // Nibble-wise comparison: no allocation, runs over every object during rev lookup.
        prefix.len() <= 64
            && prefix.bytes().enumerate().all(|(i, c)| {
                let byte = self.0[i / 2];
                let nib = if i % 2 == 0 { byte >> 4 } else { byte & 15 };
                hex_val(c) == Some(nib)
            })
    }
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ObjectId({})", self.short())
    }
}

impl Serialize for ObjectId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for ObjectId {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        ObjectId::from_hex(&s).ok_or_else(|| serde::de::Error::custom(format!("invalid object id {s:?}")))
    }
}

/// Object ids are uniformly distributed already: hashing them again is wasted work.
#[derive(Default)]
pub struct IdHasher(u64);

impl Hasher for IdHasher {
    fn write(&mut self, bytes: &[u8]) {
        // Only ever fed the 32-byte array (via Hash for [u8; 32], which writes len + bytes).
        for chunk in bytes.chunks(8) {
            let mut buf = [0u8; 8];
            buf[..chunk.len()].copy_from_slice(chunk);
            self.0 ^= u64::from_le_bytes(buf);
        }
    }
    fn write_usize(&mut self, _: usize) {}
    fn finish(&self) -> u64 {
        self.0
    }
}

pub type IdBuildHasher = BuildHasherDefault<IdHasher>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_roundtrip_and_domain_separation() {
        let a = ObjectId::compute(ObjectKind::Blob, b"hello");
        let b = ObjectId::compute(ObjectKind::Event, b"hello");
        assert_ne!(a, b);
        assert_eq!(ObjectId::from_hex(&a.to_hex()), Some(a));
        assert!(a.matches_prefix(&a.short()));
        assert!(a.matches_prefix(&a.short().to_uppercase()));
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(serde_json::from_str::<ObjectId>(&json).unwrap(), a);
    }
}
