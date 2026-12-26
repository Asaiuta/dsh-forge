//! Protocol v2 plumbing: the response envelope and the bounded cursor store.
//!
//! Every v2 method answers exactly `{v:2, rendered, value}` or
//! `{v:2, error:{code,message,recover}}`. Cursors are process-local state:
//! opaque ids, a 30 minute TTL, and an 8 MiB total buffer (spec §2). A cursor
//! whose query key changed answers SEARCH_STALE instead of silently paginating
//! a different query.

use crate::budget::{json_bytes, V2Error, CURSOR_TOTAL_BYTES, CURSOR_TTL_MS};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Build a success envelope.
pub fn ok_response(id: &Value, rendered: String, value: Value) -> Value {
    let mut out = Map::new();
    out.insert("v".into(), json!(2));
    out.insert("id".into(), id.clone());
    out.insert("rendered".into(), Value::String(rendered));
    out.insert("value".into(), value);
    Value::Object(out)
}

/// Build a failure envelope.
pub fn error_response(id: &Value, error: &V2Error) -> Value {
    json!({ "v": 2, "id": id, "rendered": error.rendered(), "error": error.to_value() })
}

const MAX_CURSORS: usize = 200;

struct CursorEntry {
    id: String,
    key: String,
    payload: Arc<Value>,
    bytes: usize,
    at: Instant,
    reserved: bool,
}

#[derive(Default)]
struct Directory {
    entries: VecDeque<CursorEntry>,
    counter: u64,
}

#[derive(Default)]
struct Page {
    inputs: Vec<String>,
    outputs: VecDeque<CursorEntry>,
}

impl Directory {
    /// Only the directory is shared. Check capacity before changing any entry:
    /// another page's input must survive even if that page later aborts.
    fn publish(&mut self, page: &mut Page) -> Result<(), V2Error> {
        let now = Instant::now();
        let mut count = page.outputs.len();
        let mut bytes: usize = page.outputs.iter().map(|e| e.bytes).sum();
        for entry in &self.entries {
            if entry.reserved && !page.inputs.contains(&entry.id) {
                count += 1;
                bytes += entry.bytes;
            }
        }
        if count > MAX_CURSORS || bytes > CURSOR_TOTAL_BYTES {
            return Err(V2Error::epage(
                "cursor buffer in use by other pages",
                "narrow the query",
            ));
        }
        self.entries.retain(|entry| {
            if entry.reserved {
                return !page.inputs.contains(&entry.id);
            }
            if now.duration_since(entry.at).as_millis() > CURSOR_TTL_MS as u128 {
                return false;
            }
            count += 1;
            bytes += entry.bytes;
            true
        });
        // FIFO by publication, skipping outstanding reservations.
        self.entries.retain(|entry| {
            if !entry.reserved && (count > MAX_CURSORS || bytes > CURSOR_TOTAL_BYTES) {
                count -= 1;
                bytes -= entry.bytes;
                return false;
            }
            true
        });
        for entry in &mut page.outputs {
            entry.at = now;
        }
        self.entries.append(&mut page.outputs);
        page.inputs.clear();
        Ok(())
    }
}

/// Root handles own a shared directory. A pending page cannot be cloned or
/// used for a write plan. No directory lock spans parsing, I/O or rendering.
#[derive(Default)]
pub struct CursorStore {
    directory: Arc<Mutex<Directory>>,
    page: Option<Page>,
}

impl Drop for CursorStore {
    fn drop(&mut self) {
        let Some(page) = &self.page else { return };
        if !page.inputs.is_empty() {
            let mut directory = self.directory.lock().unwrap_or_else(|e| e.into_inner());
            for entry in &mut directory.entries {
                if entry.reserved && page.inputs.contains(&entry.id) {
                    entry.reserved = false;
                }
            }
        }
    }
}

impl CursorStore {
    /// Create root handles together; pending transactions never implement Clone.
    pub(crate) fn for_workers(count: usize) -> impl Iterator<Item = Self> {
        let directory = Arc::new(Mutex::new(Directory::default()));
        (0..count).map(move |_| Self {
            directory: Arc::clone(&directory),
            page: None,
        })
    }

    /// A cursor-free job must never mint a private successor or retry on another lane.
    pub fn require(store: Option<&mut Self>) -> Result<&mut Self, V2Error> {
        store.ok_or_else(|| {
            V2Error::eio(
                "cursor store unavailable on this lane",
                "report an invalid query dispatch",
            )
        })
    }

    /// Commit only after the outer read (including generation validation) succeeds.
    /// On error or unwind Drop releases just this page's reservations.
    pub fn read_page<T>(
        &self,
        operation: impl FnOnce(&mut Self) -> Result<T, V2Error>,
    ) -> Result<T, V2Error> {
        if self.page.is_some() {
            return Err(V2Error::eio(
                "nested cursor transaction",
                "report an invalid query dispatch",
            ));
        }
        let mut pending = Self {
            directory: self.directory.clone(),
            page: Some(Page::default()),
        };
        let result = operation(&mut pending)?;
        if let Some(page) = &mut pending.page {
            if !page.inputs.is_empty() || !page.outputs.is_empty() {
                self.directory.lock().unwrap().publish(page)?;
            }
        }
        Ok(result)
    }

    fn check_key(&self, key: &str) -> Result<(), V2Error> {
        if self.page.is_some() && key.starts_with("query-edit:") {
            return Err(V2Error::eio(
                "write plan inside a read page",
                "report an invalid query dispatch",
            ));
        }
        Ok(())
    }

    pub fn put(&mut self, key: String, payload: Value) -> Result<String, V2Error> {
        self.check_key(&key)?;
        let bytes = json_bytes(&payload);
        if bytes > CURSOR_TOTAL_BYTES {
            return Err(V2Error::epage(
                format!("remaining results need {bytes} bytes, over the {CURSOR_TOTAL_BYTES}-byte cursor buffer; no cursor issued"),
                "narrow the path, glob, pattern or selected range before searching or reading again",
            ));
        }
        // Never restore the allocator on failure: overlapping pages must not alias.
        let mut directory = self.directory.lock().unwrap();
        directory.counter = directory
            .counter
            .checked_add(1)
            .ok_or_else(|| V2Error::epage("cursor id space exhausted", "start a new sidecar"))?;
        let id = if key.starts_with("query-edit:") {
            format!("forge_p{}", crate::ledger::ticket_counter())
        } else {
            format!("forge_c{}", directory.counter)
        };
        let entry = CursorEntry {
            id: id.clone(),
            key,
            payload: Arc::new(payload),
            bytes,
            at: Instant::now(),
            reserved: false,
        };
        if let Some(page) = &mut self.page {
            drop(directory);
            let mut total: usize = page.outputs.iter().map(|e| e.bytes).sum();
            while page.outputs.len() >= MAX_CURSORS || total + bytes > CURSOR_TOTAL_BYTES {
                total -= page.outputs.pop_front().unwrap().bytes;
            }
            page.outputs.push_back(entry);
        } else {
            let mut immediate = Page::default();
            immediate.outputs.push_back(entry);
            directory.publish(&mut immediate)?;
        }
        Ok(id)
    }

    /// Inspect immutable routing data only. No reservation, consumption or TTL
    /// extension: execution must still win the normal single-use `take`.
    pub(crate) fn inspect_plan(&self, root: &str, id: &str) -> Option<Arc<Value>> {
        let key = crate::ops::plan_key(root);
        let directory = self.directory.lock().unwrap();
        directory.entries.iter()
            .find(|entry| entry.id == id && entry.key == key)
            .map(|entry| Arc::clone(&entry.payload))
    }

    pub fn take(&mut self, id: &str, key: &str) -> Result<Arc<Value>, V2Error> {
        self.check_key(key)?;
        let mut directory = self.directory.lock().unwrap();
        let index = directory.entries.iter().position(|entry| {
            entry.id == id && !entry.reserved && entry.at.elapsed().as_millis() <= CURSOR_TTL_MS as u128
        }).ok_or_else(|| {
            V2Error::ecursor(
                format!("cursor {id} already consumed, expired or unavailable — SEARCH_STALE"),
                "re-run the original query without cursor. Cursors are single-use and expire after 30 minutes or a restart",
            )
        })?;
        let entry = &mut directory.entries[index];
        if entry.key != key {
            return Err(V2Error::ecursor(
                format!("cursor {id} does not match this query — SEARCH_STALE: root or query parameters changed since the cursor was issued"),
                r#"keep the original source arguments for search, files or symbols. Resume a batch with read(cursor="...") alone"#,
            ));
        }
        if let Some(page) = &mut self.page {
            page.inputs.push(id.to_owned());
            entry.reserved = true;
            Ok(entry.payload.clone())
        } else {
            // Immediate consumption for writes, including downstream failures.
            Ok(directory.entries.remove(index).unwrap().payload)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_query_continuations_have_one_successor() {
        let _guard = crate::ledger::test_lock();
        let root =
            std::env::temp_dir().join(format!("forge-pages-{}", crate::ledger::ticket_counter()));
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("a.txt"), "0123456789\n".repeat(12000)).unwrap();
        let store = CursorStore::default();
        let run = |dsl: &str| crate::query::query(&json!({"root":root,"dsl":dsl}), &store);
        let first = run("read(files=['a.txt'])").unwrap().0;
        let id = first["nextCursor"].as_str().unwrap();
        let dsl = format!("read(cursor='{id}')");
        let gate = std::sync::Barrier::new(6);
        let winners = std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..6)
                .map(|_| {
                    scope.spawn(|| {
                        gate.wait();
                        run(&dsl)
                    })
                })
                .collect();
            jobs.into_iter()
                .filter_map(|job| match job.join().unwrap() {
                    Ok((page, _)) => Some(page),
                    Err(err) => {
                        assert_eq!(err.code, "ECURSOR");
                        None
                    }
                })
                .collect::<Vec<_>>()
        });
        assert_eq!(winners.len(), 1);
        let next = winners[0]["nextCursor"].as_str().unwrap();
        assert_ne!(id, next);
        run(&format!("read(cursor='{next}')")).unwrap();
        assert_eq!(run(&dsl).unwrap_err().code, "ECURSOR");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn reserved_inputs_are_not_eviction_candidates_and_abort_preserves_peer_changes() {
        let mut store = CursorStore::default();
        let ids: Vec<_> = (0..MAX_CURSORS)
            .map(|n| store.put("k".into(), json!(n)).unwrap())
            .collect();
        let mut peer_id = String::new();
        let failed = store.read_page(|page| {
            for id in &ids[..MAX_CURSORS - 1] {
                page.take(id, "k")?;
            }
            let full = store.read_page(|other| {
                other.take(ids.last().unwrap(), "k")?;
                other.put("k".into(), json!(1))?;
                other.put("k".into(), json!(2))
            });
            assert_eq!(full.unwrap_err().code, "EPAGE");
            peer_id = store.read_page(|other| {
                other.take(ids.last().unwrap(), "k")?;
                other.put("k".into(), json!(42))
            })?;
            Err::<(), _>(V2Error::erev("changed during read", "check revisions"))
        });
        assert_eq!(failed.unwrap_err().code, "EREV");
        assert_eq!(*store.take(&peer_id, "k").unwrap(), 42);
        assert!(store.take(ids.last().unwrap(), "k").is_err());
        for (n, id) in ids[..MAX_CURSORS - 1].iter().enumerate() {
            assert_eq!(*store.take(id, "k").unwrap(), n);
        }
    }

    #[test]
    fn read_pages_cannot_stage_or_restore_a_write_plan() {
        let mut store = CursorStore::default();
        let key = "query-edit:ops:fixture";
        let id = store.put(key.into(), json!(1)).unwrap();
        assert!(store.read_page(|page| page.take(&id, key)).is_err());
        assert!(store
            .read_page(|page| page.put(key.into(), json!(2)))
            .is_err());
        assert_eq!(*store.take(&id, key).unwrap(), 1);
        assert_eq!(store.take(&id, key).unwrap_err().code, "ECURSOR");
    }

    #[test]
    fn overlapping_pages_cannot_consume_the_same_input_or_lose_a_peer_commit() {
        let mut store = CursorStore::default();
        let a = store.put("a".into(), json!(1)).unwrap();
        let b = store.put("b".into(), json!(2)).unwrap();
        let peer = &store;
        let (next_a, next_b) = store
            .read_page(|first| {
                first.take(&a, "a")?;
                let next_a = first.put("a".into(), json!(3))?;
                let next_b = peer.read_page(|second| {
                    assert_eq!(second.take(&a, "a").unwrap_err().code, "ECURSOR");
                    assert_eq!(second.take(&next_a, "a").unwrap_err().code, "ECURSOR");
                    second.take(&b, "b")?;
                    second.put("b".into(), json!(4))
                })?;
                Ok((next_a, next_b))
            })
            .unwrap();
        assert_ne!(next_a, next_b);
        assert!(store.take(&a, "a").is_err());
        assert!(store.take(&b, "b").is_err());
        assert_eq!(*store.take(&next_a, "a").unwrap(), 3);
        assert_eq!(*store.take(&next_b, "b").unwrap(), 4);
    }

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
        assert!(
            store
                .directory
                .lock()
                .unwrap()
                .entries
                .iter()
                .map(|e| e.bytes)
                .sum::<usize>()
                <= CURSOR_TOTAL_BYTES
        );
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
        assert_eq!(store.directory.lock().unwrap().entries.len(), 2);
        assert_eq!(*store.take(&other, "other").unwrap(), 2);
        let next = store
            .read_page(|pending| {
                assert_eq!(*pending.take(&original, "page")?, json!([1]));
                pending.put("page".into(), json!([2]))
            })
            .unwrap();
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
