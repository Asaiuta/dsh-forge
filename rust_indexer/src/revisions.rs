//! Session/agent/workspace-scoped short revision handles (`r<p>.<n>`).
//!
//! Model-facing output emits short handles instead of repeating 64-char SHA-256
//! digests. Incoming edits and fileops pass either a full SHA-256 or a handle,
//! and Rust resolves handles back to the exact full SHA-256 before CAS checks.

use crate::budget::V2Error;
use crate::paths::{normalize_path_key, provider_path};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TTL: Duration = Duration::from_secs(15 * 60);
const MAX_ENTRIES_PER_SCOPE: usize = 512;
const MAX_SCOPES: usize = 64;

#[derive(Clone, Debug)]
struct RevEntry {
    file_key: String,
    digest: String,
    expires: Instant,
    last_used: u64,
}

#[derive(Default)]
struct ScopeState {
    entries: HashMap<String, RevEntry>,
    last_used: u64,
}

pub struct RevisionTable {
    prefix: String,
    serial: u64,
    tick: u64,
    scopes: HashMap<(String, String), ScopeState>,
}

fn process_prefix() -> String {
    let mut hasher = Sha256::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(nanos.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    let digest = hasher.finalize();
    let val = u16::from_be_bytes([digest[0], digest[1]]) % (36 * 36);
    const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let hi = CHARS[(val / 36) as usize] as char;
    let lo = CHARS[(val % 36) as usize] as char;
    format!("r{hi}{lo}.")
}

fn to_base36(mut n: u64) -> String {
    const CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut buf = Vec::new();
    while n > 0 {
        buf.push(CHARS[(n % 36) as usize] as char);
        n /= 36;
    }
    buf.into_iter().rev().collect()
}

pub fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Default for RevisionTable {
    fn default() -> Self {
        Self::new()
    }
}

impl RevisionTable {
    pub fn new() -> Self {
        Self {
            prefix: process_prefix(),
            serial: 0,
            tick: 0,
            scopes: HashMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    fn scope_key(scope: &str, root: &str) -> (String, String) {
        (scope.to_owned(), normalize_path_key(root))
    }

    fn file_key(root: &str, file: &str) -> String {
        normalize_path_key(&provider_path(root, file))
    }

    /// Issue or reuse a short handle for `(scope, root, file, digest)`.
    /// When `scope` is empty or `digest` is not a 64-hex SHA-256, returns `digest` unchanged.
    pub fn issue(&mut self, scope: &str, root: &str, file: &str, digest: &str) -> String {
        if scope.is_empty() || file.is_empty() || !is_sha256(digest) {
            return digest.to_string();
        }
        let digest_lower = digest.to_ascii_lowercase();
        let now = Instant::now();
        let tick = self.next_tick();
        let skey = Self::scope_key(scope, root);
        let fkey = Self::file_key(root, file);

        if !self.scopes.contains_key(&skey) && self.scopes.len() >= MAX_SCOPES {
            if let Some(oldest) = self
                .scopes
                .iter()
                .min_by_key(|(_, s)| s.last_used)
                .map(|(k, _)| k.clone())
            {
                self.scopes.remove(&oldest);
            }
        }

        let state = self.scopes.entry(skey).or_default();
        state.last_used = tick;
        state.entries.retain(|_, e| e.expires > now);

        for (handle, entry) in state.entries.iter_mut() {
            if entry.file_key == fkey && entry.digest == digest_lower {
                entry.expires = now + TTL;
                entry.last_used = tick;
                return handle.clone();
            }
        }

        if state.entries.len() >= MAX_ENTRIES_PER_SCOPE {
            if let Some(oldest) = state
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            {
                state.entries.remove(&oldest);
            }
        }

        self.serial += 1;
        let handle = format!("{}{}", self.prefix, to_base36(self.serial));
        state.entries.insert(
            handle.clone(),
            RevEntry {
                file_key: fkey,
                digest: digest_lower,
                expires: now + TTL,
                last_used: tick,
            },
        );
        handle
    }

    /// Resolve a revision string (`r...` handle, `"absent"`, or full SHA-256).
    pub fn resolve(
        &mut self,
        scope: &str,
        root: &str,
        file: &str,
        revision: &str,
    ) -> Result<String, V2Error> {
        let trimmed = revision.trim();
        if trimmed == "absent" || is_sha256(trimmed) {
            return Ok(trimmed.to_ascii_lowercase());
        }
        if !trimmed.starts_with('r') {
            return Ok(trimmed.to_string());
        }
        let now = Instant::now();
        let skey = Self::scope_key(scope, root);
        let fkey = Self::file_key(root, file);
        let err = || {
            V2Error::erev(
                "revision reference expired or belongs to another file, agent or workspace",
                "Read the file again.",
            )
        };
        let Some(state) = self.scopes.get_mut(&skey) else {
            return Err(err());
        };
        state.entries.retain(|_, e| e.expires > now);
        let Some(entry) = state.entries.get(trimmed) else {
            return Err(err());
        };
        if entry.file_key != fkey {
            return Err(err());
        }
        Ok(entry.digest.clone())
    }

    /// Drop this exact agent/session token across roots. Tokens are opaque.
    pub fn forget(&mut self, scope: &str) {
        self.scopes.retain(|(token, _), _| token != scope);
    }

    #[cfg(test)]
    pub fn clear(&mut self) {
        self.scopes.clear();
    }
}

static GLOBAL_REVISIONS: OnceLock<Mutex<RevisionTable>> = OnceLock::new();

pub fn global() -> &'static Mutex<RevisionTable> {
    GLOBAL_REVISIONS.get_or_init(|| Mutex::new(RevisionTable::new()))
}

pub fn issue(scope: &str, root: &str, file: &str, digest: &str) -> String {
    global()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .issue(scope, root, file, digest)
}

pub fn resolve(scope: &str, root: &str, file: &str, revision: &str) -> Result<String, V2Error> {
    global()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .resolve(scope, root, file, revision)
}

pub fn forget(scope: &str) {
    global()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .forget(scope);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forgetting_a_scope_keeps_other_opaque_tokens_intact() {
        let mut table = RevisionTable::new();
        let digest = "a".repeat(64);
        let a = table.issue("s:a1", "/repo", "a.ts", &digest);
        let b = table.issue("s:a1|nested:a2", "/repo", "a.ts", &digest);
        let c = table.issue("s:a1", "/other", "a.ts", &digest);
        table.forget("s:a1");
        assert_eq!(table.resolve("s:a1", "/repo", "a.ts", &a).unwrap_err().code, "EREV");
        assert_eq!(table.resolve("s:a1", "/other", "a.ts", &c).unwrap_err().code, "EREV");
        assert_eq!(table.resolve("s:a1|nested:a2", "/repo", "a.ts", &b).unwrap(), digest);
    }

    #[test]
    fn expired_handles_are_not_revived_by_reissuing_the_same_revision() {
        let mut table = RevisionTable::new();
        let digest = "b".repeat(64);
        let old = table.issue("s:a1", "/repo", "a.ts", &digest);
        let state = table.scopes.values_mut().next().unwrap();
        state.entries.get_mut(&old).unwrap().expires = Instant::now();
        assert_eq!(table.resolve("s:a1", "/repo", "a.ts", &old).unwrap_err().code, "EREV");
        let new = table.issue("s:a1", "/repo", "a.ts", &digest);
        assert_ne!(old, new);
        assert_eq!(table.resolve("s:a1", "/repo", "a.ts", &new).unwrap(), digest);
    }

    #[test]
    fn issue_and_resolve_bind_to_scope_and_file() {
        let mut table = RevisionTable::new();
        let digest = "a".repeat(64);
        let h1 = table.issue("sess1:agent1", "/repo", "src/a.ts", &digest);
        assert!(h1.starts_with('r') && h1.len() < 12, "handle={h1}");
        // Same file + digest reuses handle.
        let h2 = table.issue("sess1:agent1", "/repo", "src/a.ts", &digest);
        assert_eq!(h1, h2);
        // Resolves for the exact same file & scope.
        assert_eq!(
            table.resolve("sess1:agent1", "/repo", "src/a.ts", &h1).unwrap(),
            digest
        );
        // Rejects another file.
        assert!(table.resolve("sess1:agent1", "/repo", "src/b.ts", &h1).is_err());
        // Rejects another agent/scope.
        assert!(table.resolve("sess1:agent2", "/repo", "src/a.ts", &h1).is_err());
        // Forget clears scope.
        table.forget("sess1:agent1");
        assert!(table.resolve("sess1:agent1", "/repo", "src/a.ts", &h1).is_err());
    }
}
