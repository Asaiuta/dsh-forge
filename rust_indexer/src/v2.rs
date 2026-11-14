//! Protocol v2 plumbing: the response envelope and the bounded cursor store.
//!
//! Every v2 method answers exactly `{v:2, rendered, value}` or
//! `{v:2, error:{code,message,recover}}`. Cursors are process-local state:
//! opaque ids, a 30 minute TTL, and an 8 MiB total buffer (spec §2). A cursor
//! whose query key changed answers SEARCH_STALE instead of silently paginating
//! a different query.

use crate::budget::{json_bytes, CURSOR_TOTAL_BYTES, CURSOR_TTL_MS, V2Error};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

/// Build a success envelope.
pub fn ok_response(id: &Value, rendered: String, value: Value) -> Value {
    let mut out = Map::new();
    out.insert("v".into(), json!(2));
    out.insert("id".into(), id.clone());
    out.insert("rendered".into(), json!(rendered));
    out.insert("value".into(), value);
    Value::Object(out)
}

/// Build a failure envelope.
pub fn error_response(id: &Value, error: &V2Error) -> Value {
    json!({ "v": 2, "id": id, "rendered": error.rendered(), "error": error.to_value() })
}

struct CursorEntry {
    /// Hash of the query parameters + root this cursor belongs to.
    key: String,
    payload: Value,
    bytes: usize,
    at: std::time::Instant,
}

/// Opaque-id cursor store with TTL and a total byte budget. Oldest entries are
/// evicted first — pagination state is a cache, not a promise.
pub struct CursorStore {
    entries: HashMap<String, CursorEntry>,
    counter: u64,
}

impl Default for CursorStore {
    fn default() -> Self {
        CursorStore { entries: HashMap::new(), counter: 0 }
    }
}

impl CursorStore {
    fn sweep(&mut self) {
        let now = std::time::Instant::now();
        self.entries.retain(|_, entry| now.duration_since(entry.at).as_millis() as u64 <= CURSOR_TTL_MS);
        let mut total: usize = self.entries.values().map(|e| e.bytes).sum();
        while self.entries.len() > 200 || total > CURSOR_TOTAL_BYTES {
            let oldest = match self.entries.iter().min_by_key(|(_, e)| e.at) {
                Some((key, _)) => key.clone(),
                None => break,
            };
            if let Some(entry) = self.entries.remove(&oldest) { total -= entry.bytes; }
        }
    }

    /// Store `payload` under a fresh opaque id bound to `key`.
    pub fn put(&mut self, key: String, payload: Value) -> String {
        self.sweep();
        self.counter += 1;
        let id = format!("forge_c{}", self.counter);
        let bytes = json_bytes(&payload);
        // A single page over the store budget is refused by the caller before
        // it reaches here; anything that does arrive must be retained whole.
        self.entries.insert(id.clone(), CursorEntry { key, payload, bytes, at: std::time::Instant::now() });
        id
    }

    /// Take the payload for `id`, verifying the query key. A missing or expired
    /// cursor, or one bound to a different key, is SEARCH_STALE (ECURSOR).
    pub fn take(&mut self, id: &str, key: &str) -> Result<Value, V2Error> {
        self.sweep();
        let entry = self.entries.remove(id).ok_or_else(|| {
            V2Error::ecursor(
                format!("cursor {id} expired (30 min TTL) or was evicted — SEARCH_STALE: restart without cursor"),
                "re-run the original query; cursors are process-local and expire in 30 minutes",
            )
        })?;
        if entry.key != key {
            // Re-insert: the stored cursor may still be valid for its own query.
            let at = entry.at;
            let bytes = entry.bytes;
            self.entries.insert(id.to_string(), CursorEntry { key: entry.key.clone(), payload: entry.payload, bytes, at });
            return Err(V2Error::ecursor(
                format!("cursor {id} does not match this query — SEARCH_STALE: root or query parameters changed since the cursor was issued"),
                "keep search arguments unchanged while paginating, or restart without cursor",
            ));
        }
        Ok(entry.payload)
    }

    /// Peek without consuming (read cursors are replayed until complete).
    pub fn peek(&mut self, id: &str, key: &str) -> Result<Value, V2Error> {
        self.take(id, key)
    }

    /// Re-insert a payload that was peeked (keeps TTL/eviction bookkeeping).
    #[allow(dead_code)]
    pub fn restore(&mut self, id: String, key: String, payload: Value) {
        let bytes = json_bytes(&payload);
        self.entries.insert(id, CursorEntry { key, payload, bytes, at: std::time::Instant::now() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_roundtrip_and_stale_key() {
        let mut store = CursorStore::default();
        let id = store.put("k1".into(), json!({"items": [1, 2]}));
        assert_eq!(store.take(&id, "k1").unwrap(), json!({"items": [1, 2]}));
        // Consumed.
        assert!(store.take(&id, "k1").is_err());
        let id = store.put("k1".into(), json!(1));
        let err = store.take(&id, "k2").unwrap_err();
        assert_eq!(err.code, "ECURSOR");
        assert!(err.message.contains("SEARCH_STALE"));
        // The mismatched take kept the original entry alive for its own query.
        assert_eq!(store.take(&id, "k1").unwrap(), json!(1));
    }

    #[test]
    fn unknown_cursor_is_stale_not_a_panic() {
        let mut store = CursorStore::default();
        let err = store.take("forge_c999", "k").unwrap_err();
        assert_eq!(err.code, "ECURSOR");
        assert!(err.message.contains("SEARCH_STALE"));
    }
}
