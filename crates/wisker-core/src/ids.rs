//! Short, time-sortable, collision-resistant identifiers for sessions.

use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz"; // Crockford-ish, no i/l/o/u

#[inline]
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// A process-unique pseudo random u64 (not cryptographic).
pub fn random_u64() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let stack_addr = &nanos as *const u64 as u64;
    let c = COUNTER.fetch_add(1, Ordering::Relaxed);
    splitmix64(nanos ^ (u64::from(std::process::id()) << 32) ^ stack_addr.rotate_left(17) ^ c.wrapping_mul(0xA24B_AED4_963E_E407))
}

/// `yymmdd-xxxxxx`: sorts by creation day, 30 bits of randomness within a day.
pub fn new_session_id() -> String {
    let date = crate::time::format_date(crate::time::now_ms()); // yyyy-mm-dd
    let mut id = String::with_capacity(13);
    id.push_str(&date[2..4]);
    id.push_str(&date[5..7]);
    id.push_str(&date[8..10]);
    id.push('-');
    let mut r = random_u64();
    for _ in 0..6 {
        id.push(ALPHABET[(r & 31) as usize] as char);
        r >>= 5;
    }
    id
}

#[cfg(test)]
mod tests {
    #[test]
    fn unique_and_shaped() {
        let a = super::new_session_id();
        let b = super::new_session_id();
        assert_eq!(a.len(), 13);
        assert_ne!(a, b);
        assert_eq!(&a[6..7], "-");
    }
}
