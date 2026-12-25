//! Negative-only filter for literal searches. Cache identities are the current
//! raw bytes' SHA-256, never file names or timestamps. A bitmap collision can
//! admit an extra file but cannot remove a literal match. Positive candidates
//! go through the ordinary matcher, including all its line and paging limits.
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

const SHARDS: usize = 32;
const PER_SHARD: usize = 256;
const WORDS: usize = 256;
const MIN_BYTES: usize = 1024;
const MAX_BYTES: usize = 256 * 1024;

type Revision = [u8; 32];
type Bits = [u64; WORDS];

#[derive(Default)]
struct Shard {
    files: HashMap<Revision, Box<Bits>>,
    fifo: VecDeque<Revision>,
}

static SHARED: OnceLock<[Mutex<Shard>; SHARDS]> = OnceLock::new();

#[inline]
fn gram(b: &[u8]) -> usize {
    let word = (u32::from(b[0].to_ascii_lowercase()) << 16)
        | (u32::from(b[1].to_ascii_lowercase()) << 8)
        | u32::from(b[2].to_ascii_lowercase());
    (word.wrapping_mul(0x9e37_79b1) >> 18) as usize
}

pub(crate) struct Literals {
    // OR between alternatives, AND within one. Taking a subset of a long
    // needle keeps query preparation bounded and only reduces selectivity.
    alternatives: Vec<Vec<usize>>,
    insensitive: bool,
}

impl Literals {
    pub fn new<'a>(terms: impl IntoIterator<Item = &'a str>, insensitive: bool) -> Option<Self> {
        let mut alternatives = Vec::new();
        for term in terms {
            if term.len() < 3 || (insensitive && !term.is_ascii()) {
                return None;
            }
            alternatives.push(term.as_bytes().windows(3).take(48).map(gram).collect());
        }
        (!alternatives.is_empty()).then_some(Self { alternatives, insensitive })
    }

    fn candidate(&self, bits: &Bits) -> bool {
        self.alternatives.iter().any(|term| {
            term.iter().all(|idx| bits[idx >> 6] & (1u64 << (idx & 63)) != 0)
        })
    }

    /// Only called after the normal binary, size and UTF-8 checks. Unicode
    /// case-fold equivalents (e.g. Kelvin sign) require the full matcher.
    pub fn candidate_bytes(&self, bytes: &[u8], known_revision: Option<Revision>) -> bool {
        if !(MIN_BYTES..=MAX_BYTES).contains(&bytes.len()) || (self.insensitive && !bytes.is_ascii()) {
            return true;
        }
        let revision = known_revision.unwrap_or_else(|| Sha256::digest(bytes).into());
        let shards = SHARED.get_or_init(|| std::array::from_fn(|_| Mutex::new(Shard::default())));
        let shard = &shards[revision[0] as usize % SHARDS];
        if let Ok(locked) = shard.lock() {
            if let Some(bits) = locked.files.get(&revision) {
                return self.candidate(bits);
            }
        } else {
            return true;
        }
        let mut bits = Box::new([0u64; WORDS]);
        for triplet in bytes.windows(3) {
            let idx = gram(triplet);
            bits[idx >> 6] |= 1u64 << (idx & 63);
        }
        let candidate = self.candidate(&bits);
        if let Ok(mut locked) = shard.lock() {
            if !locked.files.contains_key(&revision) {
                if locked.fifo.len() == PER_SHARD {
                    if let Some(old) = locked.fifo.pop_front() {
                        locked.files.remove(&old);
                    }
                }
                locked.fifo.push_back(revision);
                locked.files.insert(revision, bits);
            }
        }
        candidate
    }
}

pub fn clear_cache() {
    if let Some(shards) = SHARED.get() {
        for shard in shards {
            let mut locked = shard.lock().unwrap_or_else(|e| e.into_inner());
            locked.files.clear();
            locked.fifo.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_substrings_keep_candidates_even_with_case_folding_and_literal_or() {
        let body = "The_quick_Brown_FOX-jumped.123\n".repeat(80);
        let data = body.as_bytes();
        for start in 0..80 {
            for len in [3, 4, 7, 20, 64] {
                let needle = &body[start..start + len];
                let lower = needle.to_ascii_lowercase();
                assert!(Literals::new([needle], false).unwrap().candidate_bytes(data, None));
                assert!(Literals::new(["absent", &lower], true).unwrap().candidate_bytes(data, None));
            }
        }
        assert!(!Literals::new(["absent"], false).unwrap().candidate_bytes(data, None));
        assert!(Literals::new(["absent", "xx"], false).is_none());
        assert!(Literals::new(["ßeta"], true).is_none());
        let unicode = "fooKey ".repeat(300);
        assert!(Literals::new(["key"], true).unwrap().candidate_bytes(unicode.as_bytes(), None));
        assert!(Literals::new(["missing"], false).unwrap().candidate_bytes(&vec![b'a'; MAX_BYTES+1], None));
    }
}
