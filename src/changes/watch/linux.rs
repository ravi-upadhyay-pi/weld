use std::collections::HashMap;
use std::ffi::CStr;
use std::ffi::CString;
use std::fs;
use std::io::Error as IoError;
use std::io::ErrorKind;
use std::mem;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::thread;
use std::thread::JoinHandle;

use anyhow::Result;
use anyhow::bail;
use libc::EAGAIN;
use libc::EINTR;
use libc::EWOULDBLOCK;
use libc::IN_ATTRIB;
use libc::IN_CLOEXEC;
use libc::IN_CLOSE_WRITE;
use libc::IN_CREATE;
use libc::IN_DELETE;
use libc::IN_DELETE_SELF;
use libc::IN_IGNORED;
use libc::IN_ISDIR;
use libc::IN_MODIFY;
use libc::IN_MOVE_SELF;
use libc::IN_MOVED_FROM;
use libc::IN_MOVED_TO;
use libc::IN_NONBLOCK;
use libc::IN_Q_OVERFLOW;
use libc::O_CLOEXEC;
use libc::O_NONBLOCK;
use libc::POLLIN;
use libc::c_int;
use libc::c_void;
use libc::inotify_event;
use libc::pollfd;
use parking_lot::Mutex;

use crate::changes::observe::is_ignored_repo_path;
use crate::changes::watch::DirtySet;
use crate::changes::watch::PlatformWatcher;
use crate::changes::watch::mark_dirty_overflow;
use crate::changes::watch::record_dirty_path;
use crate::model::label::join_repo_rel;

const WATCH_MASK: u32 = IN_MODIFY
    | IN_CLOSE_WRITE
    | IN_ATTRIB
    | IN_MOVED_FROM
    | IN_MOVED_TO
    | IN_CREATE
    | IN_DELETE
    | IN_DELETE_SELF
    | IN_MOVE_SELF;
const EVENT_BUF_LEN: usize = 64 * 1024;

struct WatcherCore {
    fd: c_int,
    repo_root: PathBuf,
    wd_to_rel: HashMap<c_int, String>,
    rel_to_wd: HashMap<String, c_int>,
    dirty: Arc<Mutex<DirtySet>>,
    event_buf: Vec<u8>,
}

pub(super) struct InotifyWatcher {
    core: Arc<Mutex<WatcherCore>>,
    wake_write_fd: c_int,
    stop: Arc<AtomicBool>,
    reader: Option<JoinHandle<()>>,
}

impl InotifyWatcher {
    pub(super) fn start(repo_root: PathBuf, dirty: Arc<Mutex<DirtySet>>) -> Result<Self> {
        let fd = unsafe { libc::inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
        if fd < 0 {
            bail!("inotify_init1 failed: {}", IoError::last_os_error());
        }
        let mut fds = [0 as c_int; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), O_NONBLOCK | O_CLOEXEC) } != 0 {
            let err = IoError::last_os_error();
            unsafe { libc::close(fd) };
            bail!("pipe2 failed: {err}");
        }
        let (wake_read_fd, wake_write_fd) = (fds[0], fds[1]);
        let mut core = WatcherCore {
            fd,
            repo_root: repo_root.clone(),
            wd_to_rel: HashMap::new(),
            rel_to_wd: HashMap::new(),
            dirty,
            event_buf: vec![0u8; EVENT_BUF_LEN],
        };
        if let Err(err) = core.register_tree(&repo_root, "", false) {
            unsafe {
                libc::close(fd);
                libc::close(wake_read_fd);
                libc::close(wake_write_fd);
            }
            return Err(err);
        }
        let shared = Arc::new(Mutex::new(core));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_core = Arc::clone(&shared);
        let thread_stop = Arc::clone(&stop);
        let reader = thread::spawn(move || {
            let mut pfds = [
                pollfd {
                    fd,
                    events: POLLIN,
                    revents: 0,
                },
                pollfd {
                    fd: wake_read_fd,
                    events: POLLIN,
                    revents: 0,
                },
            ];
            while !thread_stop.load(Ordering::Acquire) {
                let ready = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, -1) };
                if ready <= 0 {
                    continue;
                }
                if pfds[1].revents & POLLIN != 0 {
                    break;
                }
                if pfds[0].revents & POLLIN != 0 {
                    thread_core.lock().drain_events();
                }
            }
            unsafe {
                libc::close(wake_read_fd);
            }
        });
        Ok(Self {
            core: shared,
            wake_write_fd,
            stop,
            reader: Some(reader),
        })
    }
}

impl PlatformWatcher for InotifyWatcher {
    fn drain_pending(&self) {
        self.core.lock().drain_events();
    }
}

impl Drop for InotifyWatcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let byte = [1u8; 1];
        unsafe {
            libc::write(self.wake_write_fd, byte.as_ptr().cast::<c_void>(), 1);
        }
        if let Some(handle) = self.reader.take() {
            let _ = handle.join();
        }
        let fd = self.core.lock().fd;
        unsafe {
            libc::close(self.wake_write_fd);
            libc::close(fd);
        }
    }
}

impl WatcherCore {
    fn register_tree(&mut self, dir: &Path, rel: &str, record_entries: bool) -> Result<()> {
        if self.rel_to_wd.contains_key(rel) {
            return Ok(());
        }
        let c_path = CString::new(dir.as_os_str().as_bytes())?;
        let wd = unsafe { libc::inotify_add_watch(self.fd, c_path.as_ptr(), WATCH_MASK) };
        if wd < 0 {
            bail!(
                "inotify_add_watch failed on {}: {}",
                dir.display(),
                IoError::last_os_error()
            );
        }
        self.wd_to_rel.insert(wd, rel.to_string());
        self.rel_to_wd.insert(rel.to_string(), wd);
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            let raw_name = entry.file_name();
            let name = raw_name.to_string_lossy();
            if record_entries && name == ".gitignore" {
                mark_dirty_overflow(&mut self.dirty.lock());
                return Ok(());
            }
            let Ok(entry_rel) = join_repo_rel(rel, &name) else {
                continue;
            };
            if is_ignored_repo_path(&entry_rel) {
                continue;
            }
            if record_entries {
                self.record_path(&entry_rel);
            }
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                self.register_tree(&entry.path(), &entry_rel, record_entries)?;
            }
        }
        Ok(())
    }

    fn drain_events(&mut self) {
        let mut buffer = mem::take(&mut self.event_buf);
        loop {
            let read =
                unsafe { libc::read(self.fd, buffer.as_mut_ptr().cast::<c_void>(), buffer.len()) };
            if read == 0 {
                break;
            }
            if read < 0 {
                let err_code = IoError::last_os_error().raw_os_error();
                if err_code == Some(EINTR) {
                    continue;
                }
                if err_code != Some(EAGAIN) && err_code != Some(EWOULDBLOCK) {
                    mark_dirty_overflow(&mut self.dirty.lock());
                }
                break;
            }
            self.process_buffer(&buffer[..read as usize]);
        }
        self.event_buf = buffer;
    }

    fn process_buffer(&mut self, bytes: &[u8]) {
        let header_size = mem::size_of::<inotify_event>();
        let mut offset = 0usize;
        while offset + header_size <= bytes.len() {
            let header =
                unsafe { (bytes.as_ptr().add(offset) as *const inotify_event).read_unaligned() };
            offset += header_size;
            let name_end = (offset + header.len as usize).min(bytes.len());
            let name_bytes = &bytes[offset..name_end];
            offset = name_end;
            self.process_event(header, name_bytes);
        }
    }

    fn process_event(&mut self, header: inotify_event, name_bytes: &[u8]) {
        if header.mask & IN_Q_OVERFLOW != 0 {
            mark_dirty_overflow(&mut self.dirty.lock());
            return;
        }
        if !self.wd_to_rel.contains_key(&header.wd) {
            return;
        }
        if header.mask & IN_DELETE_SELF != 0 {
            if let Some(dir_rel) = self.remove_watch(header.wd) {
                if dir_rel.is_empty() {
                    mark_dirty_overflow(&mut self.dirty.lock());
                } else {
                    self.record_path(&dir_rel);
                }
            }
            return;
        }
        if header.mask & (IN_MOVE_SELF | IN_IGNORED) != 0 {
            self.remove_watch(header.wd);
            mark_dirty_overflow(&mut self.dirty.lock());
            return;
        }
        let Some(name) = CStr::from_bytes_until_nul(name_bytes)
            .ok()
            .and_then(|c| c.to_str().ok())
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let Some(dir_rel) = self.wd_to_rel.get(&header.wd) else {
            return;
        };
        let Ok(rel_path) = join_repo_rel(dir_rel, name) else {
            return;
        };
        if is_ignored_repo_path(&rel_path) {
            return;
        }
        if name == ".gitignore" {
            mark_dirty_overflow(&mut self.dirty.lock());
            return;
        }
        self.record_path(&rel_path);
        if header.mask & IN_ISDIR == 0 {
            return;
        }
        if header.mask & (IN_MOVED_FROM | IN_MOVED_TO | IN_DELETE) != 0 {
            mark_dirty_overflow(&mut self.dirty.lock());
        }
        if header.mask & IN_CREATE == 0 {
            return;
        }
        if let Some(old_wd) = self.rel_to_wd.remove(&rel_path) {
            self.wd_to_rel.remove(&old_wd);
        }
        let full = self.repo_root.join(&rel_path);
        if self.register_tree(&full, &rel_path, true).is_err() {
            mark_dirty_overflow(&mut self.dirty.lock());
        }
    }

    fn remove_watch(&mut self, wd: c_int) -> Option<String> {
        let dir_rel = self.wd_to_rel.remove(&wd)?;
        if self.rel_to_wd.get(&dir_rel) == Some(&wd) {
            self.rel_to_wd.remove(&dir_rel);
        }
        Some(dir_rel)
    }

    fn record_path(&self, rel_path: &str) {
        record_dirty_path(&mut self.dirty.lock(), rel_path.to_string());
    }
}
