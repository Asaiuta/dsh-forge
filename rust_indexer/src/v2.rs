//! Protocol v2 plumbing: the response envelope and the bounded cursor store.
//!
//! Every v2 method answers exactly `{v:2, rendered, value}` or
//! `{v:2, error:{code,message,recover}}`. Cursors are process-local state:
//! opaque ids, a 30 minute TTL, and an 8 MiB total buffer (spec §2). A cursor
//! whose query key changed answers SEARCH_STALE instead of silently paginating
//! a different query.

use crate::budget::{json_bytes, V2Error, CURSOR_TOTAL_BYTES, CURSOR_TTL_MS};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;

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

#[derive(Clone)]
struct CursorEntry {
    /// Hash of the query parameters + root this cursor belongs to.
    key: String,
    payload: Arc<Value>,
    bytes: usize,
    at: std::time::Instant,
}

/// Opaque-id cursor store with TTL and a total byte budget. Oldest entries are
/// evicted first — pagination state is a cache, not a promise.
#[derive(Clone, Default)]
pub struct CursorStore {
    entries: HashMap<String, CursorEntry>,
    counter: u64,
}

impl CursorStore {
    /// Publish consumption, successor cursors and evictions together only
    /// after the whole read succeeds. Share immutable payloads across the
    /// bounded directory snapshots. Never wrap an edit or a plan commit.
    pub fn read_page<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> Result<T, V2Error>,
    ) -> Result<T, V2Error> {
        let mut pending = self.clone();
        let result = operation(&mut pending)?;
        *self = pending;
        Ok(result)
    }

    fn sweep(&mut self) {
        let now = std::time::Instant::now();
        self.entries
            .retain(|_, entry| now.duration_since(entry.at).as_millis() as u64 <= CURSOR_TTL_MS);
        let mut total: usize = self.entries.values().map(|e| e.bytes).sum();
        while self.entries.len() > 200 || total > CURSOR_TOTAL_BYTES {
            let oldest = match self.entries.iter().min_by_key(|(_, e)| e.at) {
                Some((key, _)) => key.clone(),
                None => break,
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                total -= entry.bytes;
            }
        }
    }

    /// Store a complete payload, evicting older entries before publication.
    /// A payload that cannot fit on its own never produces an unusable cursor.
    pub fn put(&mut self, key: String, payload: Value) -> Result<String, V2Error> {
        let bytes = json_bytes(&payload);
        if bytes > CURSOR_TOTAL_BYTES {
            return Err(V2Error::epage(
                format!("remaining results need {bytes} bytes, over the {CURSOR_TOTAL_BYTES}-byte cursor buffer; no cursor issued"),
                "narrow the path, glob, pattern or selected range before searching or reading again",
            ));
        }
        self.sweep();
        let mut total: usize = self.entries.values().map(|e| e.bytes).sum();
        while self.entries.len() >= 200 || total + bytes > CURSOR_TOTAL_BYTES {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.at)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            if let Some(entry) = self.entries.remove(&oldest) {
                total -= entry.bytes;
            }
        }
        self.counter += 1;
        let id = if key.starts_with("query-edit:") {
            // Uniqueness across sidecar restarts matters for locked write plans.
            format!("forge_p{}", crate::ledger::ticket_counter())
        } else {
            format!("forge_c{}", self.counter)
        };
        self.entries.insert(
            id.clone(),
            CursorEntry {
                key,
                payload: Arc::new(payload),
                bytes,
                at: std::time::Instant::now(),
            },
        );
        Ok(id)
    }

    /// Take the payload for `id`, verifying the query key. A missing or expired
    /// cursor, or one bound to a different key, is SEARCH_STALE (ECURSOR).
    pub fn take(&mut self, id: &str, key: &str) -> Result<Arc<Value>, V2Error> {
        self.sweep();
        let entry = self.entries.remove(id).ok_or_else(|| {
            V2Error::ecursor(
                format!("cursor {id} already consumed, expired or unavailable — SEARCH_STALE"),
                "re-run the original query without cursor. Cursors are single-use and expire after 30 minutes or a restart",
            )
        })?;
        if entry.key != key {
            // Re-insert: the stored cursor may still be valid for its own query.
            self.entries.insert(id.to_string(), entry);
            return Err(V2Error::ecursor(
                format!("cursor {id} does not match this query — SEARCH_STALE: root or query parameters changed since the cursor was issued"),
                r#"keep the original source arguments for search, files or symbols. Resume a batch with read(cursor="...") alone"#,
            ));
        }
        Ok(entry.payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_roundtrip_and_stale_key() {
        let mut store = CursorStore::default();
        let id = store.put("k1".into(), json!({"items": [1, 2]})).unwrap();
        assert_eq!(*store.take(&id, "k1").unwrap(), json!({"items": [1, 2]}));
        // Consumed.
        assert!(store.take(&id, "k1").is_err());
        let id = store.put("k1".into(), json!(1)).unwrap();
        let err = store.take(&id, "k2").unwrap_err();
        assert_eq!(err.code, "ECURSOR");
        assert!(err.message.contains("SEARCH_STALE"));
        // The mismatched take kept the original entry alive for its own query.
        assert_eq!(*store.take(&id, "k1").unwrap(), json!(1));
    }

    #[test]
    fn cursor_insert_rejects_oversized_payload_and_keeps_new_entries_readable() {
        let mut store = CursorStore::default();
        let original = store.put("small".into(), json!(1)).unwrap();
        let err = store
            .put("large".into(), json!("x".repeat(CURSOR_TOTAL_BYTES)))
            .unwrap_err();
        assert_eq!(err.code, "EPAGE");
        assert_eq!(*store.take(&original, "small").unwrap(), json!(1));
        let half = "x".repeat(CURSOR_TOTAL_BYTES / 2);
        let _old = store.put("old".into(), json!(half)).unwrap();
        let newest = store.put("new".into(), json!(half)).unwrap();
        assert!(store.entries.values().map(|e| e.bytes).sum::<usize>() <= CURSOR_TOTAL_BYTES);
        assert_eq!(*store.take(&newest, "new").unwrap(), json!(half));
    }

    #[test]
    fn failed_page_restores_input_and_evictions_without_leaking_successors() {
        let mut store = CursorStore::default();
        let original = store.put("page".into(), json!([1])).unwrap();
        let other = store.put("other".into(), json!(2)).unwrap();
        let fail = store.read_page(|pending| {
            pending.take(&original, "page")?;
            for i in 0..201 {
                pending.put("new".into(), json!(i))?;
            }
            Err::<(), _>(V2Error::epage("downstream failure", "narrow read"))
        });
        assert_eq!(fail.unwrap_err().code, "EPAGE");
        assert_eq!(store.entries.len(), 2);
        assert_eq!(*store.take(&other, "other").unwrap(), 2);
        let next = store.read_page(|pending| {
            assert_eq!(*pending.take(&original, "page")?, json!([1]));
            pending.put("page".into(), json!([2]))
        }).unwrap();
        assert!(store.take(&original, "page").is_err());
        assert_eq!(*store.take(&next, "page").unwrap(), json!([2]));
    }

    #[test]
    fn unknown_cursor_is_stale_not_a_panic() {
        let mut store = CursorStore::default();
        let err = store.take("forge_c999", "k").unwrap_err();
        assert_eq!(err.code, "ECURSOR");
        assert!(err.message.contains("SEARCH_STALE"));
    }
}
