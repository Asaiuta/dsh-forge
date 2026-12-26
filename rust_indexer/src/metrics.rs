//! Opt-in per-RPC counters, including joined Rayon lookups.
use serde_json::{json, Value};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Default)]
pub(crate) struct Counters {
    source_hits: AtomicU64,
    source_misses: AtomicU64,
    semantic_hits: AtomicU64,
    semantic_misses: AtomicU64,
    disk_hits: AtomicU64,
}

thread_local! {
    static ACTIVE: RefCell<Option<Arc<Counters>>> = const { RefCell::new(None) };
}

pub(crate) fn current() -> Option<Arc<Counters>> {
    ACTIVE.with_borrow(Clone::clone)
}

pub(crate) fn scoped<T>(counters: &Option<Arc<Counters>>, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<Arc<Counters>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            ACTIVE.set(self.0.take());
        }
    }
    let _restore = Restore(ACTIVE.replace(counters.clone()));
    run()
}

pub(crate) fn source(hit: bool) {
    ACTIVE.with_borrow(|active| {
        if let Some(c) = active {
            let counter = if hit {
                &c.source_hits
            } else {
                &c.source_misses
            };
            counter.fetch_add(1, Relaxed);
        }
    });
}

pub(crate) fn semantic(hit: bool, disk: bool) {
    ACTIVE.with_borrow(|active| {
        if let Some(c) = active {
            let counter = if hit {
                &c.semantic_hits
            } else {
                &c.semantic_misses
            };
            counter.fetch_add(1, Relaxed);
            if disk {
                c.disk_hits.fetch_add(1, Relaxed);
            }
        }
    });
}

#[cfg(test)]
pub(crate) fn measure(req: &Value, prepare: Duration, run: impl FnOnce() -> Value) -> Value {
    measure_rpc(req.clone(), prepare, |_| run())
}

/// Transport fields must not reach strict per-method parameter validators.
pub(crate) fn measure_rpc(
    mut req: Value,
    prepare: Duration,
    run: impl FnOnce(&Value) -> Value,
) -> Value {
    let Some(fields) = req.as_object_mut() else {
        return run(&req);
    };
    if fields.remove("metrics") != Some(Value::Bool(true)) {
        return run(&req);
    }
    // Keep DSL compilation in executeUs even though it now precedes the queue.
    let queue_us = fields
        .remove("enqueuedAtUs")
        .and_then(|v| v.as_u64())
        .and_then(|sent| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
            (now.as_micros() as u64)
                .checked_sub(sent)?
                .checked_sub(prepare.as_micros() as u64)
        });
    let started = Instant::now();
    let c = Arc::new(Counters::default());
    let mut response = scoped(&Some(c.clone()), || run(&req));
    let execute_us = (prepare + started.elapsed()).as_micros() as u64;
    response["metrics"] = json!({
        "queueUs": queue_us, "executeUs": execute_us,
        "sourceCache": { "hits": c.source_hits.load(Relaxed), "misses": c.source_misses.load(Relaxed) },
        "semanticCache": {
            "hits": c.semantic_hits.load(Relaxed), "misses": c.semantic_misses.load(Relaxed),
            "diskHits": c.disk_hits.load(Relaxed),
        },
    });
    response
}
