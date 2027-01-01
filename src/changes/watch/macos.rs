use std::borrow::Cow;
use std::ffi::CStr;
use std::ffi::CString;
use std::fs;
use std::mem;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;
use std::ptr;
use std::slice;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use anyhow::bail;
use libc::c_char;
use libc::c_void;
use parking_lot::Condvar;
use parking_lot::Mutex;

use crate::changes::observe::is_ignored_repo_path;
use crate::changes::watch::DirtySet;
use crate::changes::watch::PlatformWatcher;
use crate::changes::watch::mark_dirty_overflow;
use crate::changes::watch::record_dirty_path;

type CFAllocatorRef = *const c_void;
type CFArrayRef = *const c_void;
type CFStringRef = *const c_void;
type CFRunLoopRef = *const c_void;
type CFRunLoopMode = CFStringRef;
type CFIndex = isize;
type CFTimeInterval = f64;
type Boolean = u8;
type FSEventStreamRef = *mut c_void;
type ConstFSEventStreamRef = *const c_void;
type FSEventStreamEventFlags = u32;
type FSEventStreamEventId = u64;
type FSEventStreamCreateFlags = u32;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW: FSEventStreamEventId = u64::MAX;
const K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER: FSEventStreamCreateFlags = 0x0000_0002;
const K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS: FSEventStreamCreateFlags = 0x0000_0010;
const K_FS_EVENT_STREAM_EVENT_FLAG_MUST_SCAN_SUBDIRS: FSEventStreamEventFlags = 0x0000_0001;
const K_FS_EVENT_STREAM_EVENT_FLAG_USER_DROPPED: FSEventStreamEventFlags = 0x0000_0002;
const K_FS_EVENT_STREAM_EVENT_FLAG_KERNEL_DROPPED: FSEventStreamEventFlags = 0x0000_0004;
const K_FS_EVENT_STREAM_EVENT_FLAG_EVENT_IDS_WRAPPED: FSEventStreamEventFlags = 0x0000_0008;
const K_FS_EVENT_STREAM_EVENT_FLAG_ROOT_CHANGED: FSEventStreamEventFlags = 0x0000_0020;
const K_FS_EVENT_STREAM_EVENT_FLAG_MOUNT: FSEventStreamEventFlags = 0x0000_0040;
const K_FS_EVENT_STREAM_EVENT_FLAG_UNMOUNT: FSEventStreamEventFlags = 0x0000_0080;
const K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_REMOVED: FSEventStreamEventFlags = 0x0000_0200;
const K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_RENAMED: FSEventStreamEventFlags = 0x0000_0800;
const K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_IS_DIR: FSEventStreamEventFlags = 0x0002_0000;
const OVERFLOW_FLAGS: FSEventStreamEventFlags = K_FS_EVENT_STREAM_EVENT_FLAG_MUST_SCAN_SUBDIRS
    | K_FS_EVENT_STREAM_EVENT_FLAG_USER_DROPPED
    | K_FS_EVENT_STREAM_EVENT_FLAG_KERNEL_DROPPED
    | K_FS_EVENT_STREAM_EVENT_FLAG_EVENT_IDS_WRAPPED
    | K_FS_EVENT_STREAM_EVENT_FLAG_ROOT_CHANGED
    | K_FS_EVENT_STREAM_EVENT_FLAG_MOUNT
    | K_FS_EVENT_STREAM_EVENT_FLAG_UNMOUNT;
const DIR_TREE_INVALIDATION_FLAGS: FSEventStreamEventFlags =
    K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_RENAMED | K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_REMOVED;
const RUN_LOOP_SLICE_SECS: CFTimeInterval = 0.2;
const LATENCY_SECS: CFTimeInterval = 0.01;
const BARRIER_PREFIX: &str = "weld-out/.weld-fs-barrier-";
const BARRIER_TIMEOUT: Duration = Duration::from_millis(500);

#[repr(C)]
struct FSEventStreamContext {
    version: CFIndex,
    info: *mut c_void,
    retain: Option<extern "C" fn(*const c_void) -> *const c_void>,
    release: Option<extern "C" fn(*const c_void)>,
    copy_description: Option<extern "C" fn(*const c_void) -> CFStringRef>,
}

type FSEventStreamCallback = extern "C" fn(
    stream_ref: ConstFSEventStreamRef,
    client_call_back_info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const FSEventStreamEventFlags,
    event_ids: *const FSEventStreamEventId,
);

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: CFRunLoopMode;
    static kCFTypeArrayCallBacks: c_void;
    fn CFStringCreateWithCString(
        alloc: CFAllocatorRef,
        c_str: *const c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFArrayCreate(
        allocator: CFAllocatorRef,
        values: *const *const c_void,
        num_values: CFIndex,
        call_backs: *const c_void,
    ) -> CFArrayRef;
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(cf: *const c_void);
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopRunInMode(
        mode: CFRunLoopMode,
        seconds: CFTimeInterval,
        return_after_source_handled: Boolean,
    ) -> i32;
    fn CFRunLoopStop(rl: CFRunLoopRef);
    fn CFRunLoopWakeUp(rl: CFRunLoopRef);
}

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    fn FSEventStreamCreate(
        allocator: CFAllocatorRef,
        callback: FSEventStreamCallback,
        context: *mut FSEventStreamContext,
        paths_to_watch: CFArrayRef,
        since_when: FSEventStreamEventId,
        latency: CFTimeInterval,
        flags: FSEventStreamCreateFlags,
    ) -> FSEventStreamRef;
    fn FSEventStreamScheduleWithRunLoop(
        stream_ref: FSEventStreamRef,
        run_loop: CFRunLoopRef,
        run_loop_mode: CFRunLoopMode,
    );
    fn FSEventStreamStart(stream_ref: FSEventStreamRef) -> Boolean;
    fn FSEventStreamFlushAsync(stream_ref: FSEventStreamRef) -> FSEventStreamEventId;
    fn FSEventStreamStop(stream_ref: FSEventStreamRef);
    fn FSEventStreamInvalidate(stream_ref: FSEventStreamRef);
    fn FSEventStreamRelease(stream_ref: FSEventStreamRef);
}

pub(super) struct FSEventsWatcher {
    repo_root: PathBuf,
    dirty: Arc<Mutex<DirtySet>>,
    barrier: Arc<BarrierSync>,
    barrier_seq: AtomicU64,
    stream: SendStream,
    run_loop: SendRunLoop,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FSEventsWatcher {
    pub(super) fn start(repo_root: PathBuf, dirty: Arc<Mutex<DirtySet>>) -> Result<Self> {
        let canonical_root = fs::canonicalize(&repo_root).unwrap_or(repo_root);
        let watcher_root = canonical_root.clone();
        let watcher_dirty = Arc::clone(&dirty);
        let barrier = Arc::new(BarrierSync {
            state: Mutex::new(BarrierState {
                seen_seq: 0,
                overflowed: false,
            }),
            ready: Condvar::new(),
        });
        let thread_barrier = Arc::clone(&barrier);
        let root_c = CString::new(canonical_root.as_os_str().as_bytes())?;
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(SendStream, SendRunLoop)>>(1);
        let handle = thread::spawn(move || {
            let started =
                match create_and_start_stream(&root_c, canonical_root, dirty, thread_barrier) {
                    Ok(started) => started,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
            let _ = ready_tx.send(Ok((started.stream, started.run_loop)));
            while !thread_stop.load(Ordering::Acquire) {
                // SAFETY: runs the dedicated thread's loop in bounded slices so `Drop` cannot deadlock on startup race.
                unsafe {
                    CFRunLoopRunInMode(kCFRunLoopDefaultMode, RUN_LOOP_SLICE_SECS, 0);
                }
            }
            // SAFETY: tear down the stream on the thread owning its `CFRunLoop` before freeing `CallbackContext`.
            unsafe {
                FSEventStreamStop(started.stream.0);
                FSEventStreamInvalidate(started.stream.0);
                FSEventStreamRelease(started.stream.0);
                drop(Box::from_raw(started.ctx_ptr));
            }
        });
        match ready_rx.recv() {
            Ok(Ok((stream, run_loop))) => Ok(Self {
                repo_root: watcher_root,
                dirty: watcher_dirty,
                barrier,
                barrier_seq: AtomicU64::new(0),
                stream,
                run_loop,
                stop,
                thread: Some(handle),
            }),
            Ok(Err(err)) => {
                let _ = handle.join();
                Err(err)
            }
            Err(err) => {
                let _ = handle.join();
                bail!("FSEvents thread exited before startup: {err}")
            }
        }
    }
}

impl PlatformWatcher for FSEventsWatcher {
    fn drain_pending(&self) {
        if self.dirty.lock().overflowed {
            return;
        }
        let seq = self.barrier_seq.fetch_add(1, Ordering::AcqRel) + 1;
        let barrier_path = self.repo_root.join(format!("{BARRIER_PREFIX}{seq}"));
        if let Some(parent) = barrier_path.parent()
            && !parent.is_dir()
            && fs::create_dir_all(parent).is_err()
        {
            mark_dirty_overflow(&mut self.dirty.lock());
            return;
        }
        if fs::write(&barrier_path, b"").is_err() {
            mark_dirty_overflow(&mut self.dirty.lock());
            return;
        }
        let _ = fs::remove_file(&barrier_path);
        // SAFETY: `stream` and `run_loop` remain alive until `Drop` stops and joins the thread.
        unsafe {
            let _ = FSEventStreamFlushAsync(self.stream.0);
            CFRunLoopWakeUp(self.run_loop.0);
        }
        let deadline = Instant::now() + BARRIER_TIMEOUT;
        let mut state = self.barrier.state.lock();
        while !state.overflowed && state.seen_seq < seq {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                drop(state);
                mark_dirty_overflow(&mut self.dirty.lock());
                return;
            }
            let _ = self.barrier.ready.wait_for(&mut state, remaining);
        }
    }
}

impl Drop for FSEventsWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // SAFETY: `run_loop` is retained until after join and stream teardown on the run-loop thread.
        unsafe {
            CFRunLoopStop(self.run_loop.0);
            CFRunLoopWakeUp(self.run_loop.0);
        }
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        // SAFETY: the run-loop thread has exited and stopped/released the stream.
        unsafe {
            CFRelease(self.run_loop.0);
        }
    }
}

#[derive(Clone, Copy)]
struct SendStream(FSEventStreamRef);
// SAFETY: `FSEventStreamFlushAsync` runs only while the owning run-loop thread keeps the stream alive.
unsafe impl Send for SendStream {}
unsafe impl Sync for SendStream {}

#[derive(Clone, Copy)]
struct SendRunLoop(CFRunLoopRef);
// SAFETY: `CFRunLoopRef` is retained until `Drop` and `CFRunLoopStop`/`CFRunLoopWakeUp` are thread-safe.
unsafe impl Send for SendRunLoop {}
unsafe impl Sync for SendRunLoop {}

struct BarrierState {
    seen_seq: u64,
    overflowed: bool,
}

struct BarrierSync {
    state: Mutex<BarrierState>,
    ready: Condvar,
}

struct CallbackContext {
    repo_root: PathBuf,
    dirty: Arc<Mutex<DirtySet>>,
    barrier: Arc<BarrierSync>,
}

struct CallbackContextGuard(*mut CallbackContext);

impl CallbackContextGuard {
    fn disarm(self) -> *mut CallbackContext {
        let ptr = self.0;
        mem::forget(self);
        ptr
    }
}

impl Drop for CallbackContextGuard {
    fn drop(&mut self) {
        // SAFETY: only runs when the stream never started or was already invalidated and released.
        unsafe {
            drop(Box::from_raw(self.0));
        }
    }
}

struct StartedStream {
    stream: SendStream,
    run_loop: SendRunLoop,
    ctx_ptr: *mut CallbackContext,
}

fn create_and_start_stream(
    root_c: &CString,
    repo_root: PathBuf,
    dirty: Arc<Mutex<DirtySet>>,
    barrier: Arc<BarrierSync>,
) -> Result<StartedStream> {
    // SAFETY: `root_c` is a valid NUL-terminated UTF-8 path string.
    let cf_path = unsafe {
        CFStringCreateWithCString(ptr::null(), root_c.as_ptr(), K_CF_STRING_ENCODING_UTF8)
    };
    if cf_path.is_null() {
        bail!("CFStringCreateWithCString failed");
    }
    let values = [cf_path];
    // SAFETY: `values` holds one retained `CFStringRef` and `kCFTypeArrayCallBacks` is valid.
    let cf_array = unsafe {
        CFArrayCreate(
            ptr::null(),
            values.as_ptr(),
            1,
            ptr::addr_of!(kCFTypeArrayCallBacks),
        )
    };
    // SAFETY: `cf_array` retains `cf_path` or we are releasing it on error.
    unsafe { CFRelease(cf_path) };
    if cf_array.is_null() {
        bail!("CFArrayCreate failed");
    }
    let ctx_guard = CallbackContextGuard(Box::into_raw(Box::new(CallbackContext {
        repo_root,
        dirty,
        barrier,
    })));
    let mut stream_ctx = FSEventStreamContext {
        version: 0,
        info: ctx_guard.0.cast::<c_void>(),
        retain: None,
        release: None,
        copy_description: None,
    };
    let flags = K_FS_EVENT_STREAM_CREATE_FLAG_FILE_EVENTS | K_FS_EVENT_STREAM_CREATE_FLAG_NO_DEFER;
    // SAFETY: `stream_ctx`, `cf_array`, and `on_fs_event` remain valid for the stream lifetime.
    let stream = unsafe {
        FSEventStreamCreate(
            ptr::null(),
            on_fs_event,
            &mut stream_ctx,
            cf_array,
            K_FS_EVENT_STREAM_EVENT_ID_SINCE_NOW,
            LATENCY_SECS,
            flags,
        )
    };
    // SAFETY: `FSEventStreamCreate` retains its own copy of the paths array.
    unsafe { CFRelease(cf_array) };
    if stream.is_null() {
        bail!("FSEventStreamCreate failed");
    }
    // SAFETY: `CFRunLoopGetCurrent` returns the current thread's run loop.
    let run_loop = unsafe { CFRunLoopGetCurrent() };
    // SAFETY: `stream` and `run_loop` are valid; `kCFRunLoopDefaultMode` is a valid global.
    unsafe {
        FSEventStreamScheduleWithRunLoop(stream, run_loop, kCFRunLoopDefaultMode);
    }
    // SAFETY: `stream` is scheduled on `run_loop`.
    if unsafe { FSEventStreamStart(stream) } == 0 {
        // SAFETY: invalidate and release the unstarted stream before `ctx_guard` drops `CallbackContext`.
        unsafe {
            FSEventStreamInvalidate(stream);
            FSEventStreamRelease(stream);
        }
        bail!("FSEventStreamStart failed");
    }
    // SAFETY: `CFRetain` keeps `run_loop` valid across thread exit until `Drop` calls `CFRelease`.
    let retained_run_loop = unsafe { CFRetain(run_loop) };
    Ok(StartedStream {
        stream: SendStream(stream),
        run_loop: SendRunLoop(retained_run_loop),
        ctx_ptr: ctx_guard.disarm(),
    })
}

extern "C" fn on_fs_event(
    _stream_ref: ConstFSEventStreamRef,
    client_call_back_info: *mut c_void,
    num_events: usize,
    event_paths: *mut c_void,
    event_flags: *const FSEventStreamEventFlags,
    _event_ids: *const FSEventStreamEventId,
) {
    if client_call_back_info.is_null()
        || event_paths.is_null()
        || event_flags.is_null()
        || num_events == 0
    {
        return;
    }
    // SAFETY: `client_call_back_info` points to `CallbackContext` alive until stream teardown completes.
    let ctx = unsafe { &*(client_call_back_info as *const CallbackContext) };
    // SAFETY: FSEvents passes `num_events` C string pointers and `num_events` flags.
    let paths = unsafe { slice::from_raw_parts(event_paths as *const *const c_char, num_events) };
    let flags = unsafe { slice::from_raw_parts(event_flags, num_events) };
    let mut max_barrier_seen = 0u64;
    let mut saw_overflow = false;
    {
        let mut dirty = ctx.dirty.lock();
        if dirty.overflowed {
            saw_overflow = true;
        } else {
            for (raw_path, flag) in paths.iter().zip(flags.iter()) {
                if flag & OVERFLOW_FLAGS != 0 {
                    mark_dirty_overflow(&mut dirty);
                    saw_overflow = true;
                    break;
                }
                if raw_path.is_null() {
                    continue;
                }
                // SAFETY: FSEvents provides valid NUL-terminated UTF-8 path strings.
                let Ok(path_str) = (unsafe { CStr::from_ptr(*raw_path) }).to_str() else {
                    mark_dirty_overflow(&mut dirty);
                    saw_overflow = true;
                    break;
                };
                let event_path = Path::new(path_str);
                if event_path == ctx.repo_root {
                    mark_dirty_overflow(&mut dirty);
                    saw_overflow = true;
                    break;
                }
                let Some(rel_path) = relativize_event_path(&ctx.repo_root, event_path) else {
                    continue;
                };
                if let Some(seq_str) = rel_path.strip_prefix(BARRIER_PREFIX)
                    && let Ok(seq) = seq_str.parse::<u64>()
                {
                    max_barrier_seen = max_barrier_seen.max(seq);
                    continue;
                }
                if is_ignored_repo_path(&rel_path) {
                    continue;
                }
                if rel_path == ".gitignore"
                    || rel_path.ends_with("/.gitignore")
                    || (flag & K_FS_EVENT_STREAM_EVENT_FLAG_ITEM_IS_DIR != 0
                        && flag & DIR_TREE_INVALIDATION_FLAGS != 0)
                {
                    mark_dirty_overflow(&mut dirty);
                    saw_overflow = true;
                    break;
                }
                record_dirty_path(&mut dirty, rel_path);
                if dirty.overflowed {
                    saw_overflow = true;
                    break;
                }
            }
        }
    }
    if max_barrier_seen > 0 || saw_overflow {
        let mut state = ctx.barrier.state.lock();
        let mut wake = false;
        if max_barrier_seen > state.seen_seq {
            state.seen_seq = max_barrier_seen;
            wake = true;
        }
        if saw_overflow && !state.overflowed {
            state.overflowed = true;
            wake = true;
        }
        if wake {
            ctx.barrier.ready.notify_all();
        }
    }
}

fn relativize_event_path(repo_root: &Path, event_path: &Path) -> Option<String> {
    let stripped = event_path.strip_prefix(repo_root).ok()?;
    let lossy = stripped.to_string_lossy();
    let normalized = if lossy.contains('\\') {
        Cow::Owned(lossy.replace('\\', "/"))
    } else {
        lossy
    };
    let trimmed = normalized.trim_matches('/');
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.len() == normalized.len() {
        return Some(normalized.into_owned());
    }
    Some(trimmed.to_string())
}
