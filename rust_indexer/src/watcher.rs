//! Background OS directory watcher for incremental workspace index invalidation.
//!
//! On Windows, uses Win32 `CreateFileW` + `ReadDirectoryChangesW` with
//! `OVERLAPPED` I/O and dual-event `WaitForMultipleObjects` (`stop_event` and
//! `io_event`) so `Drop` wakes the watcher thread, cancels in-flight I/O, and
//! joins cleanly within milliseconds with no leaked handles.
//!
//! On non-Windows targets, `DirWatcher::start` returns `None` so
//! `workspace_index` falls back to the normal search walk.

use std::path::PathBuf;

/// Maximum unique dirty paths buffered before coalescing into a full rescan.
pub const MAX_DIRTY_PATHS: usize = 2_048;

/// Accumulated filesystem changes since the previous [`DirWatcher::drain`].
#[derive(Debug, Default, Clone)]
pub struct WatchDelta {
    pub dirty_paths: Vec<PathBuf>,
    pub needs_full_rescan: bool,
    /// A completed kernel notification may still be waiting to be decoded.
    pub busy: bool,
    /// A dead watcher must never certify another negative, even after a rescan.
    pub failed: bool,
}

#[cfg(windows)]
mod platform {
    use super::{WatchDelta, MAX_DIRTY_PATHS};
    use std::collections::HashSet;
    use std::ffi::{c_void, OsString};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::{Component, Path, PathBuf};
    use std::ptr;
    use std::sync::{mpsc, Arc, Mutex};
    use std::thread::{self, JoinHandle};

    type Handle = *mut c_void;

    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const FILE_LIST_DIRECTORY: u32 = 0x0001;
    const FILE_SHARE_READ: u32 = 0x0001;
    const FILE_SHARE_WRITE: u32 = 0x0002;
    const FILE_SHARE_DELETE: u32 = 0x0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;

    const FILE_NOTIFY_CHANGE_FILE_NAME: u32 = 0x0001;
    const FILE_NOTIFY_CHANGE_DIR_NAME: u32 = 0x0002;
    const FILE_NOTIFY_CHANGE_SIZE: u32 = 0x0008;
    const FILE_NOTIFY_CHANGE_LAST_WRITE: u32 = 0x0010;
    const NOTIFY_FILTER: u32 = FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | FILE_NOTIFY_CHANGE_SIZE
        | FILE_NOTIFY_CHANGE_LAST_WRITE;

    const WAIT_TIMEOUT: u32 = 258;
    const INFINITE: u32 = 0xFFFF_FFFF;
    const WAIT_OBJECT_0: u32 = 0;
    const ERROR_OPERATION_ABORTED: u32 = 995;
    const ERROR_IO_PENDING: u32 = 997;
    const ERROR_NOTIFY_ENUM_DIR: u32 = 1022;

    /// 64 KiB aligned buffer (maximum safe size across both local and SMB paths).
    const BUFFER_WORDS: usize = 16_384;
    const BUFFER_BYTES: u32 = (BUFFER_WORDS * 4) as u32;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        h_event: Handle,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: Handle,
        ) -> Handle;

        fn CreateEventW(
            lp_event_attributes: *mut c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> Handle;

        fn SetEvent(h_event: Handle) -> i32;
        fn ResetEvent(h_event: Handle) -> i32;

        fn ReadDirectoryChangesW(
            h_directory: Handle,
            lp_buffer: *mut c_void,
            n_buffer_length: u32,
            b_watch_subtree: i32,
            dw_notify_filter: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut Overlapped,
            lp_completion_routine: *mut c_void,
        ) -> i32;

        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const Handle,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;

        fn GetOverlappedResult(
            h_file: Handle,
            lp_overlapped: *mut Overlapped,
            lp_number_of_bytes_transferred: *mut u32,
            b_wait: i32,
        ) -> i32;

        fn CancelIoEx(h_file: Handle, lp_overlapped: *mut Overlapped) -> i32;
        fn CloseHandle(h_object: Handle) -> i32;
        fn GetLastError() -> u32;
    }

    /// Raw Win32 handle that can be moved across thread boundaries.
    #[derive(Clone, Copy)]
    struct SendHandle(Handle);

    // SAFETY: Win32 directory and event kernel handles are thread-safe to signal,
    // wait on, and close from another thread when ownership is synchronized.
    unsafe impl Send for SendHandle {}
    unsafe impl Sync for SendHandle {}

    /// RAII guard for a Win32 handle owned exclusively by one scope.
    struct OwnedHandle(Handle);

    // SAFETY: Ownership transfers cleanly to the watcher thread before use.
    unsafe impl Send for OwnedHandle {}

    impl OwnedHandle {
        fn raw(&self) -> Handle {
            self.0
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    #[derive(Default)]
    struct WatchState {
        dirty_paths: HashSet<PathBuf>,
        needs_full_rescan: bool,
        armed: bool,
    }

    impl WatchState {
        fn record_path(&mut self, path: PathBuf) {
            if self.needs_full_rescan {
                return;
            }
            if !self.dirty_paths.contains(&path) {
                if self.dirty_paths.len() >= MAX_DIRTY_PATHS {
                    self.dirty_paths.clear();
                    self.needs_full_rescan = true;
                    return;
                }
                self.dirty_paths.insert(path);
            }
        }

        fn mark_full_rescan(&mut self) {
            self.dirty_paths.clear();
            self.needs_full_rescan = true;
        }
    }

    pub struct DirWatcher {
        state: Arc<Mutex<WatchState>>,
        stop_event: SendHandle,
        io_event: OwnedHandle,
        thread: Option<JoinHandle<()>>,
    }

    impl DirWatcher {
        pub fn start(root: PathBuf) -> Option<Self> {
            if !root.is_dir() {
                return None;
            }

            let wide_root: Vec<u16> = root
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            let dir_raw = unsafe {
                CreateFileW(
                    wide_root.as_ptr(),
                    FILE_LIST_DIRECTORY,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    ptr::null_mut(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                    ptr::null_mut(),
                )
            };
            if dir_raw.is_null() || dir_raw == INVALID_HANDLE_VALUE {
                return None;
            }
            let dir_handle = OwnedHandle(dir_raw);

            let io_raw = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
            if io_raw.is_null() {
                return None;
            }
            let io_event = OwnedHandle(io_raw);

            let stop_raw = unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) };
            if stop_raw.is_null() {
                return None;
            }
            let stop_handle = SendHandle(stop_raw);

            let state = Arc::new(Mutex::new(WatchState::default()));
            let thread_state = Arc::clone(&state);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<bool>(1);

            let builder = thread::Builder::new().name("dsh-forge-dir-watcher".to_string());
            // The owner outlives the thread (including startup failure). A zero-time
            // wait on this manual-reset event never consumes a notification.
            let thread_event = SendHandle(io_event.0);
            let spawned = builder.spawn(move || {
                watch_loop(
                    root,
                    dir_handle,
                    thread_event,
                    stop_handle,
                    thread_state,
                    ready_tx,
                );
            });

            let thread = match spawned {
                Ok(handle) => handle,
                Err(_) => {
                    unsafe {
                        CloseHandle(stop_handle.0);
                    }
                    return None;
                }
            };

            // Wait until the first ReadDirectoryChangesW call is armed in the kernel so
            // writes immediately following `DirWatcher::start` are never missed.
            match ready_rx.recv() {
                Ok(true) => Some(Self {
                    state,
                    stop_event: stop_handle,
                    io_event,
                    thread: Some(thread),
                }),
                _ => {
                    unsafe {
                        SetEvent(stop_handle.0);
                    }
                    let _ = thread.join();
                    unsafe {
                        CloseHandle(stop_handle.0);
                    }
                    None
                }
            }
        }

        pub fn drain(&self) -> WatchDelta {
            let mut guard = match self.state.try_lock() {
                Ok(guard) => guard,
                Err(std::sync::TryLockError::WouldBlock) => {
                    return WatchDelta {
                        busy: true,
                        ..Default::default()
                    }
                }
                Err(_) => {
                    return WatchDelta {
                        failed: true,
                        ..Default::default()
                    }
                }
            };
            let needs_full_rescan = std::mem::take(&mut guard.needs_full_rescan);
            let dirty_paths: Vec<PathBuf> = guard.dirty_paths.drain().collect();
            let wait = unsafe { WaitForMultipleObjects(1, &self.io_event.0, 0, 0) };
            WatchDelta {
                dirty_paths,
                needs_full_rescan,
                busy: !guard.armed || wait == WAIT_OBJECT_0,
                failed: self
                    .thread
                    .as_ref()
                    .is_none_or(|thread| thread.is_finished())
                    || !matches!(wait, WAIT_TIMEOUT | WAIT_OBJECT_0),
            }
        }
    }

    impl Drop for DirWatcher {
        fn drop(&mut self) {
            unsafe {
                SetEvent(self.stop_event.0);
            }
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
            unsafe {
                CloseHandle(self.stop_event.0);
            }
        }
    }

    fn issue_watch(
        dir_handle: Handle,
        io_event: Handle,
        buf: &mut [u32],
        overlapped: &mut Overlapped,
    ) -> Result<(), u32> {
        unsafe {
            ResetEvent(io_event);
        }
        *overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: io_event,
        };
        let ok = unsafe {
            ReadDirectoryChangesW(
                dir_handle,
                buf.as_mut_ptr().cast::<c_void>(),
                BUFFER_BYTES,
                1,
                NOTIFY_FILTER,
                ptr::null_mut(),
                overlapped,
                ptr::null_mut(),
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let err = unsafe { GetLastError() };
        if err == ERROR_IO_PENDING {
            Ok(())
        } else {
            Err(err)
        }
    }

    fn cancel_and_wait(dir_handle: Handle, overlapped: &mut Overlapped) {
        let mut transferred: u32 = 0;
        unsafe {
            let cancelled = CancelIoEx(dir_handle, overlapped);
            if cancelled != 0 {
                // Must wait for the kernel to release `overlapped` and `buf` before returning.
                let _ = GetOverlappedResult(dir_handle, overlapped, &mut transferred, 1);
            }
        }
    }

    fn watch_loop(
        root: PathBuf,
        dir_handle: OwnedHandle,
        io_event: SendHandle,
        stop_event: SendHandle,
        state: Arc<Mutex<WatchState>>,
        ready_tx: mpsc::SyncSender<bool>,
    ) {
        let mut buf = vec![0u32; BUFFER_WORDS];
        let mut overlapped = Overlapped {
            internal: 0,
            internal_high: 0,
            offset: 0,
            offset_high: 0,
            h_event: io_event.0,
        };

        // Serialize the reset/re-arm gap with drain(). Before reset the signalled
        // event protects callers, even when this thread has not run yet.
        let arm = |buf: &mut [u32], overlapped: &mut Overlapped| {
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            let result = issue_watch(dir_handle.raw(), io_event.0, buf, overlapped);
            guard.armed = result.is_ok();
            result
        };
        if arm(&mut buf, &mut overlapped).is_err() {
            let _ = ready_tx.send(false);
            return;
        }
        let _ = ready_tx.send(true);

        let wait_handles = [stop_event.0, io_event.0];
        let mut io_pending = true;
        let mut enum_dir_backoff_ms: u32 = 10;

        loop {
            if !io_pending {
                match arm(&mut buf, &mut overlapped) {
                    Ok(()) => io_pending = true,
                    Err(ERROR_NOTIFY_ENUM_DIR) => {
                        mark_rescan(&state);
                        // Bounded exponential backoff (10ms..500ms); waiting on stop_event
                        // lets Drop wake the thread immediately.
                        let stop_check = unsafe {
                            WaitForMultipleObjects(1, &stop_event.0, 0, enum_dir_backoff_ms)
                        };
                        if stop_check == WAIT_OBJECT_0 {
                            break;
                        }
                        enum_dir_backoff_ms = enum_dir_backoff_ms.saturating_mul(2).min(500);
                        continue;
                    }
                    Err(_) => {
                        mark_rescan(&state);
                        break;
                    }
                }
            }

            let wait = unsafe { WaitForMultipleObjects(2, wait_handles.as_ptr(), 0, INFINITE) };

            if wait == WAIT_OBJECT_0 {
                if io_pending {
                    cancel_and_wait(dir_handle.raw(), &mut overlapped);
                }
                break;
            }

            if wait == WAIT_OBJECT_0 + 1 {
                io_pending = false;
                let mut bytes_transferred: u32 = 0;
                let ok = unsafe {
                    GetOverlappedResult(
                        dir_handle.raw(),
                        &mut overlapped,
                        &mut bytes_transferred,
                        0,
                    )
                };
                if ok == 0 {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_OPERATION_ABORTED {
                        break;
                    }
                    mark_rescan(&state);
                    if err == ERROR_NOTIFY_ENUM_DIR {
                        let stop_check = unsafe {
                            WaitForMultipleObjects(1, &stop_event.0, 0, enum_dir_backoff_ms)
                        };
                        if stop_check == WAIT_OBJECT_0 {
                            break;
                        }
                        enum_dir_backoff_ms = enum_dir_backoff_ms.saturating_mul(2).min(500);
                        continue;
                    }
                    break;
                }

                if bytes_transferred == 0 {
                    // Kernel notification buffer overflowed.
                    mark_rescan(&state);
                    continue;
                }

                enum_dir_backoff_ms = 10;
                let raw_bytes = unsafe {
                    std::slice::from_raw_parts(
                        buf.as_ptr().cast::<u8>(),
                        (bytes_transferred as usize).min(BUFFER_BYTES as usize),
                    )
                };
                ingest_notifications(&root, raw_bytes, &state);
            } else {
                if io_pending {
                    cancel_and_wait(dir_handle.raw(), &mut overlapped);
                }
                mark_rescan(&state);
                break;
            }
        }
    }

    fn mark_rescan(state: &Arc<Mutex<WatchState>>) {
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.mark_full_rescan();
    }

    // Only directories excluded unconditionally by the shared walker are safe to
    // ignore. Names such as src/target or build can contain searchable sources.
    fn is_ignored_rel(rel: &Path) -> bool {
        rel.parent().is_some_and(|parent| parent.components().any(|part| {
            matches!(part, Component::Normal(name) if crate::walk::VCS_DIRS.contains(&name.to_string_lossy().as_ref()))
        }))
    }

    fn ingest_notifications(root: &Path, bytes: &[u8], state: &Arc<Mutex<WatchState>>) {
        if bytes.len() < 12 {
            return mark_rescan(state);
        }
        let mut parsed: Vec<PathBuf> = Vec::new();
        let mut offset: usize = 0;
        let len = bytes.len();

        while offset + 12 <= len {
            let next_entry_offset = u32::from_le_bytes([
                bytes[offset],
                bytes[offset + 1],
                bytes[offset + 2],
                bytes[offset + 3],
            ]) as usize;
            let file_name_length = u32::from_le_bytes([
                bytes[offset + 8],
                bytes[offset + 9],
                bytes[offset + 10],
                bytes[offset + 11],
            ]) as usize;

            let name_start = offset + 12;
            if file_name_length == 0
                || file_name_length % 2 != 0
                || file_name_length > len - name_start
            {
                return mark_rescan(state);
            }

            let word_count = file_name_length / 2;
            let mut wide = Vec::with_capacity(word_count);
            for chunk in bytes[name_start..name_start + word_count * 2].chunks_exact(2) {
                wide.push(u16::from_le_bytes([chunk[0], chunk[1]]));
            }
            let rel = PathBuf::from(OsString::from_wide(&wide));
            if !rel.as_os_str().is_empty() && !is_ignored_rel(&rel) {
                parsed.push(root.join(rel));
            }

            if next_entry_offset == 0 {
                break;
            }
            match offset.checked_add(next_entry_offset) {
                Some(next)
                    if next >= name_start + file_name_length && next <= len.saturating_sub(12) =>
                {
                    offset = next
                }
                _ => return mark_rescan(state),
            }
        }

        if parsed.is_empty() {
            return;
        }
        let mut guard = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for path in parsed {
            guard.record_path(path);
        }
    }
}

#[cfg(not(windows))]
mod platform {
    use super::WatchDelta;
    use std::path::PathBuf;

    pub struct DirWatcher {
        _private: (),
    }

    impl DirWatcher {
        #[cfg(test)]
        pub fn test_only() -> Self {
            Self { _private: () }
        }

        pub fn start(_root: PathBuf) -> Option<Self> {
            None
        }

        pub fn drain(&self) -> WatchDelta {
            WatchDelta::default()
        }
    }

    impl Drop for DirWatcher {
        fn drop(&mut self) {}
    }
}

pub use platform::DirWatcher;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "dsh-forge-watcher-{}-{tag}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_watcher_detects_changes_filters_ignored_dirs_and_drops_cleanly() {
        let tmp = TempDir::new("lifecycle");
        std::fs::create_dir_all(tmp.path.join("src")).unwrap();
        std::fs::create_dir_all(tmp.path.join(".git")).unwrap();
        std::fs::create_dir_all(tmp.path.join("node_modules")).unwrap();
        std::fs::create_dir_all(tmp.path.join("target")).unwrap();

        let watcher = DirWatcher::start(tmp.path.clone()).expect("watcher should start on Windows");

        // The watcher conservatively passes all non-VCS changes to index reconciliation.
        std::fs::write(tmp.path.join(".git").join("HEAD"), "ref: refs/heads/main").unwrap();
        std::fs::write(
            tmp.path.join("node_modules").join("pkg.js"),
            "module.exports = 1;",
        )
        .unwrap();
        std::fs::write(tmp.path.join("target").join("build.log"), "ok").unwrap();

        // Write a real source file.
        let tracked = tmp.path.join("src").join("alpha.rs");
        std::fs::write(&tracked, "pub fn alpha() {}\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        let mut pending = vec![
            tracked,
            tmp.path.join("target/build.log"),
            tmp.path.join("node_modules/pkg.js"),
        ];
        while Instant::now() < deadline && !pending.is_empty() {
            for path in watcher.drain().dirty_paths {
                assert!(!path.starts_with(tmp.path.join(".git")));
                pending.retain(|expected| expected != &path);
            }
            if !pending.is_empty() {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(pending.is_empty(), "missing notifications for {pending:?}");

        // Verify clean, fast Drop (no hanging thread).
        let drop_start = Instant::now();
        drop(watcher);
        assert!(
            drop_start.elapsed() < Duration::from_secs(2),
            "DirWatcher::drop must shut down promptly"
        );

        // Directory should be removable immediately (proves no leaked directory handle).
        std::fs::remove_dir_all(&tmp.path).expect("directory should be unlocked after Drop");
    }

    #[cfg(windows)]
    #[test]
    fn windows_watcher_returns_none_for_missing_dir() {
        let missing =
            std::env::temp_dir().join(format!("dsh-forge-watcher-missing-{}", std::process::id()));
        assert!(DirWatcher::start(missing).is_none());
    }
}
