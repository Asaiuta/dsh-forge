//! One deadline per LRU slot, one writer for the process. Only the writer
//! freezes a snapshot; neither a burst nor a slow disk queues more images.
use super::{Workspace, FAILURES, MAX_WORKSPACES};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::{AcqRel, Relaxed, Release};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const QUIET: Duration = Duration::from_millis(100);
const MAX_DELAY: Duration = Duration::from_secs(1);

struct Slot {
    workspace: Arc<Workspace>,
    pending: Option<Window>,
}

struct Window {
    due: Instant,
    latest: Instant,
}

impl Slot {
    fn postpone(&mut self, now: Instant) {
        let latest = self.pending.as_ref().map_or(now + MAX_DELAY, |p| p.latest);
        self.pending = Some(Window {
            due: (now + QUIET).min(latest),
            latest,
        });
    }
}

struct Registry {
    slots: Vec<Slot>,
    running: bool,
}

static CACHE: Mutex<Registry> = Mutex::new(Registry {
    slots: Vec::new(),
    running: false,
});
static WAKE: Condvar = Condvar::new();

impl Workspace {
    pub(super) fn acquire(file: PathBuf) -> Option<Arc<Self>> {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let slots = &mut cache.slots;
        let slot = if let Some(index) = slots.iter().position(|s| s.workspace.file == file) {
            slots.remove(index)
        } else {
            // Never open a second copy while a batch or writer owns the first.
            // Pending saves also own a slot. When all four are busy, a new
            // workspace can use live sources rather than dropping a queued save.
            if slots.len() >= MAX_WORKSPACES {
                let idle = slots
                    .iter()
                    .position(|s| s.pending.is_none() && Arc::strong_count(&s.workspace) == 1)?;
                slots.remove(idle);
            }
            Slot {
                workspace: Arc::new(Self::new(file)),
                pending: None,
            }
        };
        let workspace = slot.workspace.clone();
        slots.push(slot);
        Some(workspace)
    }

    pub(super) fn schedule(self: &Arc<Self>) {
        if !self.dirty.swap(false, AcqRel) {
            return;
        }
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(index) = cache
            .slots
            .iter()
            .position(|s| Arc::ptr_eq(&s.workspace, self))
        else {
            return; // A reset detached this batch, possibly replacing it with the same path.
        };
        if !cache.running {
            if std::thread::Builder::new()
                .name("forge-semantic-save".into())
                .spawn(run)
                .is_err()
            {
                // A later batch can retry. Never fall back to synchronous I/O.
                self.dirty.store(true, Release);
                FAILURES.fetch_add(1, Relaxed);
                return;
            }
            cache.running = true;
        }
        cache.slots[index].postpone(Instant::now());
        WAKE.notify_one();
    }
}

fn run() {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let next = cache
            .slots
            .iter()
            .enumerate()
            .filter_map(|(i, slot)| Some((i, slot.pending.as_ref()?.due)))
            .min_by_key(|&(_, due)| due);
        let Some((index, due)) = next else {
            cache.running = false;
            WAKE.notify_all();
            return;
        };
        if let Some(delay) = due.checked_duration_since(Instant::now()) {
            cache = WAKE
                .wait_timeout(cache, delay)
                .unwrap_or_else(|e| e.into_inner())
                .0;
            continue;
        }
        let slot = &mut cache.slots[index];
        slot.pending = None;
        let workspace = slot.workspace.clone();
        drop(cache);
        if std::panic::catch_unwind(|| workspace.save()).is_err() {
            // A panicked save must not leave the entire registry marked running.
            workspace.dirty.store(true, Release);
            FAILURES.fetch_add(1, Relaxed);
        }
        drop(workspace);
        cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    }
}

pub(super) fn retire(file: Option<&Path>) {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.slots.retain(|slot| {
        if file.is_some_and(|path| path != slot.workspace.file) {
            return true;
        }
        // Fence only an atomic replacement in progress, not compression. The
        // writer never locks CACHE while holding this workspace's write lock.
        *slot
            .workspace
            .retired
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = true;
        false
    });
    if let Some(path) = file {
        let _ = std::fs::remove_file(path);
    }
    WAKE.notify_all();
}

/// Only at EOF, after both RPC lanes have joined. The cache is advisory;
/// a stalled filesystem must not keep the sidecar alive indefinitely.
pub(crate) fn drain() -> bool {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    for pending in cache.slots.iter_mut().filter_map(|s| s.pending.as_mut()) {
        pending.due = Instant::now();
    }
    WAKE.notify_all();
    let (cache, _) = WAKE
        .wait_timeout_while(cache, Duration::from_secs(2), |c| c.running)
        .unwrap_or_else(|e| e.into_inner());
    !cache.running
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_extends_the_quiet_period_without_starving_the_writer() {
        let start = Instant::now();
        let mut slot = Slot {
            workspace: Arc::new(Workspace::new(PathBuf::new())),
            pending: None,
        };
        slot.postpone(start);
        slot.postpone(start + QUIET / 2);
        assert_eq!(
            slot.pending.as_ref().unwrap().due,
            start + QUIET + QUIET / 2
        );
        slot.postpone(start + MAX_DELAY - QUIET / 2);
        assert_eq!(slot.pending.as_ref().unwrap().due, start + MAX_DELAY);
    }
}
