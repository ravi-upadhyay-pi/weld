use std::collections::BTreeMap;
use std::collections::HashSet;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Result;

#[cfg(target_os = "linux")]
use std::ffi::CString;
#[cfg(target_os = "linux")]
use std::io;
#[cfg(target_os = "linux")]
use std::mem;
#[cfg(target_os = "linux")]
use std::mem::size_of;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::io::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::io::FromRawFd;
#[cfg(target_os = "linux")]
use std::os::unix::io::OwnedFd;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
#[cfg(target_os = "linux")]
use std::ptr;
#[cfg(target_os = "linux")]
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;

#[cfg(target_os = "linux")]
use anyhow::Context;

use crate::fs_util::canonicalize_clean;
use crate::fs_util::is_abs_host_path;
use crate::model::SandboxMode;

const SYSTEM_RO_DIRS: &[&str] = &[
    "/usr",
    "/lib",
    "/lib64",
    "/lib32",
    "/bin",
    "/sbin",
    "/etc",
    "/proc",
    "/sys",
    "/opt",
    "/run",
    "/var/cache",
    "/nix",
];
const RW_DEVICE_FILES: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/full",
    "/dev/random",
    "/dev/urandom",
    "/dev/tty",
    "/dev/ptmx",
];
#[cfg(target_os = "linux")]
const SYS_LANDLOCK_CREATE_RULESET: libc::c_long = 444;
#[cfg(target_os = "linux")]
const SYS_LANDLOCK_ADD_RULE: libc::c_long = 445;
#[cfg(target_os = "linux")]
const SYS_LANDLOCK_RESTRICT_SELF: libc::c_long = 446;
#[cfg(target_os = "linux")]
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1 << 0;
#[cfg(target_os = "linux")]
const LANDLOCK_RULE_PATH_BENEATH: u32 = 1;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_EXECUTE: u64 = 1 << 0;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_READ_FILE: u64 = 1 << 2;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_READ_DIR: u64 = 1 << 3;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_REFER: u64 = 1 << 13;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_TRUNCATE: u64 = 1 << 14;
#[cfg(target_os = "linux")]
const LANDLOCK_ACCESS_FS_ABI1_MASK: u64 = (1 << 13) - 1;

#[cfg(target_os = "linux")]
#[repr(C)]
struct LandlockRulesetAttr {
    handled_access_fs: u64,
}

#[cfg(target_os = "linux")]
#[repr(C, packed)]
struct LandlockPathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[cfg(target_os = "linux")]
const _: () = assert!(size_of::<LandlockPathBeneathAttr>() == 12);

/// Host and workspace boundaries used to build an action's sandbox policy after resolving `argv[0]`.
pub struct SandboxContext<'a> {
    pub mode: SandboxMode,
    pub trees_root: Option<&'a Path>,
    pub cas_dir: Option<&'a Path>,
    pub workspace_roots: &'a [PathBuf],
}

/// Resolved filesystem allowlist enforced for one local `ActionKind::Run` subprocess.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub rw_dirs: Vec<PathBuf>,
    pub rw_files: Vec<PathBuf>,
    pub ro_paths: Vec<PathBuf>,
}

/// Compiled OS sandbox handle kept alive on the parent thread or via attached `Command` hooks.
pub struct PreparedSandbox {
    #[cfg(target_os = "linux")]
    ruleset_fd: Arc<OwnedFd>,
}

pub(super) struct BlockedPaths {
    exact: HashSet<PathBuf>,
    prefixes: Vec<PathBuf>,
    nested_targets: Vec<PathBuf>,
}

/// Returns the supported Linux Landlock ABI version, cached once per process.
#[cfg(target_os = "linux")]
pub fn landlock_abi_version() -> Option<u32> {
    static ABI: OnceLock<Option<u32>> = OnceLock::new();
    *ABI.get_or_init(|| {
        // SAFETY: Querying ABI version passes a null ruleset pointer and zero size per kernel ABI.
        let version = unsafe {
            libc::syscall(
                SYS_LANDLOCK_CREATE_RULESET,
                ptr::null::<LandlockRulesetAttr>(),
                0usize,
                LANDLOCK_CREATE_RULESET_VERSION,
            )
        };
        (version >= 1).then_some(version as u32)
    })
}

/// Always returns `None` on platforms without Linux Landlock.
#[cfg(not(target_os = "linux"))]
pub fn landlock_abi_version() -> Option<u32> {
    None
}

impl SandboxPolicy {
    /// Builds the minimal filesystem allowlist for a single resolved `ActionKind::Run` invocation.
    pub fn for_action(
        exec_root: &Path,
        tmp_dir: &Path,
        ctx: &SandboxContext<'_>,
        program: &Path,
        args: &[String],
        env_map: &BTreeMap<String, String>,
    ) -> Self {
        let mut policy = Self::default();
        let mut seen_rw = HashSet::new();
        let mut seen_ro = HashSet::new();
        for dir in [exec_root, tmp_dir, Path::new("/dev/shm")] {
            push_unique(&mut policy.rw_dirs, &mut seen_rw, dir.to_path_buf());
        }
        for file in RW_DEVICE_FILES {
            push_unique(&mut policy.rw_files, &mut seen_rw, PathBuf::from(file));
        }
        for root in [ctx.trees_root, ctx.cas_dir].into_iter().flatten() {
            push_unique_ro(
                &mut policy.ro_paths,
                &seen_rw,
                &mut seen_ro,
                root.to_path_buf(),
            );
        }
        let blocked = BlockedPaths::from_env_and_roots(ctx.workspace_roots);
        for dir in SYSTEM_RO_DIRS {
            add_system_ro_dir(
                Path::new(dir),
                &blocked,
                &mut policy.ro_paths,
                &seen_rw,
                &mut seen_ro,
            );
        }
        allow_program_paths(
            program,
            &blocked,
            &mut policy.ro_paths,
            &seen_rw,
            &mut seen_ro,
        );
        allow_argv_paths(args, &blocked, &mut policy.ro_paths, &seen_rw, &mut seen_ro);
        allow_env_paths(
            env_map,
            &blocked,
            &mut policy.ro_paths,
            &seen_rw,
            &mut seen_ro,
        );
        policy
    }
}

impl PreparedSandbox {
    /// Builds a Landlock ruleset from `policy`, returning `Ok(None)` when Landlock is unavailable.
    #[cfg(target_os = "linux")]
    pub fn prepare(policy: &SandboxPolicy) -> Result<Option<Self>> {
        let Some(abi) = landlock_abi_version() else {
            return Ok(None);
        };
        let handled_fs = handled_fs_for_abi(abi);
        let ruleset_fd = create_ruleset(handled_fs)?;
        let raw_ruleset = ruleset_fd.as_raw_fd();
        for path in &policy.rw_dirs {
            add_path_rule(raw_ruleset, path, true, handled_fs)?;
        }
        for path in &policy.rw_files {
            add_path_rule(raw_ruleset, path, true, handled_fs)?;
        }
        for path in &policy.ro_paths {
            add_path_rule(raw_ruleset, path, false, handled_fs)?;
        }
        Ok(Some(Self {
            ruleset_fd: Arc::new(ruleset_fd),
        }))
    }

    /// Clean no-op on platforms without Linux Landlock.
    #[cfg(not(target_os = "linux"))]
    pub fn prepare(_policy: &SandboxPolicy) -> Result<Option<Self>> {
        Ok(None)
    }

    /// Installs an async-signal-safe `pre_exec` hook restricting the spawned child to this ruleset.
    #[cfg(target_os = "linux")]
    pub fn attach(&self, cmd: &mut Command) {
        let ruleset_fd = Arc::clone(&self.ruleset_fd);
        // SAFETY: Only async-signal-safe syscalls run in `pre_exec`; `Arc<OwnedFd>` keeps the fd valid
        // even if `PreparedSandbox` is dropped before `spawn()`, and `FD_CLOEXEC` closes it on `execve`.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                if libc::syscall(SYS_LANDLOCK_RESTRICT_SELF, ruleset_fd.as_raw_fd(), 0u32) != 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    /// Clean no-op on platforms without Linux Landlock.
    #[cfg(not(target_os = "linux"))]
    pub fn attach(&self, _cmd: &mut Command) {}
}

impl BlockedPaths {
    pub(super) fn from_env_and_roots(workspace_roots: &[PathBuf]) -> Self {
        let mut exact = HashSet::new();
        let mut nested_targets = Vec::new();
        insert_with_canonical(&mut exact, Path::new("/"));
        insert_with_canonical(&mut exact, Path::new("/tmp"));
        if let Some(home) = env::var_os("HOME").filter(|value| !value.is_empty()) {
            insert_path_with_canonical(&mut exact, &mut nested_targets, Path::new(&home));
        }
        let mut prefixes = Vec::new();
        for root in workspace_roots {
            if root.as_os_str().is_empty() {
                continue;
            }
            prefixes.push(root.clone());
            push_if_nested_target(&mut nested_targets, root);
            if let Ok(canonical) = canonicalize_clean(root)
                && canonical != *root
            {
                prefixes.push(canonical.clone());
                push_if_nested_target(&mut nested_targets, &canonical);
            }
        }
        Self {
            exact,
            prefixes,
            nested_targets,
        }
    }

    fn blocks(&self, path: &Path) -> bool {
        if self.matches_blocked(path) {
            return true;
        }
        let Ok(canonical) = canonicalize_clean(path) else {
            return false;
        };
        self.matches_blocked(&canonical)
    }

    fn matches_blocked(&self, path: &Path) -> bool {
        self.exact.contains(path)
            || self.prefixes.iter().any(|prefix| path.starts_with(prefix))
            || self
                .nested_targets
                .iter()
                .any(|target| target.starts_with(path))
    }
}

fn insert_with_canonical(set: &mut HashSet<PathBuf>, path: &Path) {
    set.insert(path.to_path_buf());
    if let Ok(canonical) = canonicalize_clean(path) {
        set.insert(canonical);
    }
}

fn insert_path_with_canonical(
    exact: &mut HashSet<PathBuf>,
    nested_targets: &mut Vec<PathBuf>,
    path: &Path,
) {
    exact.insert(path.to_path_buf());
    push_if_nested_target(nested_targets, path);
    if let Ok(canonical) = canonicalize_clean(path) {
        if canonical != path {
            push_if_nested_target(nested_targets, &canonical);
        }
        exact.insert(canonical);
    }
}

fn push_if_nested_target(targets: &mut Vec<PathBuf>, path: &Path) {
    if path != Path::new("/") && path != Path::new("/tmp") && !targets.iter().any(|t| t == path) {
        targets.push(path.to_path_buf());
    }
}

fn add_system_ro_dir(
    dir: &Path,
    blocked: &BlockedPaths,
    ro_paths: &mut Vec<PathBuf>,
    seen_rw: &HashSet<PathBuf>,
    seen_ro: &mut HashSet<PathBuf>,
) {
    let Ok(resolved) = canonicalize_clean(dir) else {
        return;
    };
    let nested_blocked: Vec<&Path> = blocked
        .nested_targets
        .iter()
        .map(PathBuf::as_path)
        .filter(|target| target.starts_with(&resolved))
        .collect();
    if nested_blocked.is_empty() {
        push_unique_ro(ro_paths, seen_rw, seen_ro, dir.to_path_buf());
        return;
    }
    if nested_blocked.iter().any(|target| *target == resolved) {
        return;
    }
    expand_dir_excluding(
        &resolved,
        &nested_blocked,
        blocked,
        ro_paths,
        seen_rw,
        seen_ro,
    );
}

/// Expands `dir` into sibling read-only entries so nested blocked paths and symlinks to them stay excluded.
pub(super) fn expand_dir_excluding(
    dir: &Path,
    blocked_targets: &[&Path],
    blocked: &BlockedPaths,
    ro_paths: &mut Vec<PathBuf>,
    seen_rw: &HashSet<PathBuf>,
    seen_ro: &mut HashSet<PathBuf>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let child = entry.path();
        if blocked_targets.iter().any(|target| *target == child) {
            continue;
        }
        let is_symlink = entry
            .file_type()
            .or_else(|_| fs::symlink_metadata(&child).map(|meta| meta.file_type()))
            .is_ok_and(|file_type| file_type.is_symlink());
        if is_symlink {
            if !is_blocked_symlink(&child, blocked_targets, blocked) {
                push_unique_ro(ro_paths, seen_rw, seen_ro, child);
            }
            continue;
        }
        let descendants: Vec<&Path> = blocked_targets
            .iter()
            .copied()
            .filter(|target| target.starts_with(&child))
            .collect();
        if descendants.is_empty() {
            push_unique_ro(ro_paths, seen_rw, seen_ro, child);
        } else {
            expand_dir_excluding(&child, &descendants, blocked, ro_paths, seen_rw, seen_ro);
        }
    }
}

fn is_blocked_symlink(child: &Path, blocked_targets: &[&Path], blocked: &BlockedPaths) -> bool {
    let Ok(resolved) = canonicalize_clean(child) else {
        return true;
    };
    blocked.blocks(&resolved)
        || blocked_targets.iter().any(|target| {
            resolved == *target || target.starts_with(&resolved) || resolved.starts_with(target)
        })
}

fn push_unique(target: &mut Vec<PathBuf>, seen: &mut HashSet<PathBuf>, path: PathBuf) {
    if seen.insert(path.clone()) {
        target.push(path);
    }
}

fn push_unique_ro(
    target: &mut Vec<PathBuf>,
    seen_rw: &HashSet<PathBuf>,
    seen_ro: &mut HashSet<PathBuf>,
    path: PathBuf,
) {
    if !seen_rw.contains(&path) && seen_ro.insert(path.clone()) {
        target.push(path);
    }
}

fn allow_if_unblocked(
    path: &Path,
    blocked: &BlockedPaths,
    ro_paths: &mut Vec<PathBuf>,
    seen_rw: &HashSet<PathBuf>,
    seen_ro: &mut HashSet<PathBuf>,
) -> bool {
    if !path.is_absolute() || blocked.blocks(path) {
        return false;
    }
    push_unique_ro(ro_paths, seen_rw, seen_ro, path.to_path_buf());
    true
}

fn allow_program_paths(
    program: &Path,
    blocked: &BlockedPaths,
    ro_paths: &mut Vec<PathBuf>,
    seen_rw: &HashSet<PathBuf>,
    seen_ro: &mut HashSet<PathBuf>,
) {
    allow_program_with_prefix(program, blocked, ro_paths, seen_rw, seen_ro);
    if let Ok(canonical) = canonicalize_clean(program)
        && canonical != program
    {
        allow_program_with_prefix(&canonical, blocked, ro_paths, seen_rw, seen_ro);
    }
}

fn allow_program_with_prefix(
    program: &Path,
    blocked: &BlockedPaths,
    ro_paths: &mut Vec<PathBuf>,
    seen_rw: &HashSet<PathBuf>,
    seen_ro: &mut HashSet<PathBuf>,
) {
    allow_if_unblocked(program, blocked, ro_paths, seen_rw, seen_ro);
    let Some(parent) = program.parent() else {
        return;
    };
    if parent.file_name() != Some(OsStr::new("bin")) {
        return;
    }
    if !parent.parent().is_some_and(|grandparent| {
        allow_if_unblocked(grandparent, blocked, ro_paths, seen_rw, seen_ro)
    }) {
        allow_if_unblocked(parent, blocked, ro_paths, seen_rw, seen_ro);
    }
}

fn allow_argv_paths(
    args: &[String],
    blocked: &BlockedPaths,
    ro_paths: &mut Vec<PathBuf>,
    seen_rw: &HashSet<PathBuf>,
    seen_ro: &mut HashSet<PathBuf>,
) {
    for arg in args {
        if is_abs_host_path(arg) {
            allow_if_unblocked(Path::new(arg), blocked, ro_paths, seen_rw, seen_ro);
            continue;
        }
        if arg.starts_with('-')
            && let Some((_, rhs)) = arg.split_once('=')
            && is_abs_host_path(rhs)
        {
            allow_if_unblocked(Path::new(rhs), blocked, ro_paths, seen_rw, seen_ro);
        }
    }
}

fn allow_env_paths(
    env_map: &BTreeMap<String, String>,
    blocked: &BlockedPaths,
    ro_paths: &mut Vec<PathBuf>,
    seen_rw: &HashSet<PathBuf>,
    seen_ro: &mut HashSet<PathBuf>,
) {
    for (key, value) in env_map {
        if key == "TMPDIR" || key == "WELD_SCRATCH_PATH" {
            continue;
        }
        if key == "PATH" {
            for dir in env::split_paths(value) {
                allow_if_unblocked(&dir, blocked, ro_paths, seen_rw, seen_ro);
                if dir.file_name() == Some(OsStr::new("bin"))
                    && let Some(parent) = dir.parent()
                {
                    allow_if_unblocked(parent, blocked, ro_paths, seen_rw, seen_ro);
                }
            }
            continue;
        }
        if is_abs_host_path(value) {
            allow_if_unblocked(Path::new(value), blocked, ro_paths, seen_rw, seen_ro);
        }
    }
}

#[cfg(target_os = "linux")]
fn handled_fs_for_abi(abi: u32) -> u64 {
    let mut mask = LANDLOCK_ACCESS_FS_ABI1_MASK;
    if abi >= 2 {
        mask |= LANDLOCK_ACCESS_FS_REFER;
    }
    if abi >= 3 {
        mask |= LANDLOCK_ACCESS_FS_TRUNCATE;
    }
    mask
}

#[cfg(target_os = "linux")]
fn create_ruleset(handled_access_fs: u64) -> Result<OwnedFd> {
    let attr = LandlockRulesetAttr { handled_access_fs };
    // SAFETY: `attr` is initialized and valid for the duration of the syscall.
    let fd = unsafe {
        libc::syscall(
            SYS_LANDLOCK_CREATE_RULESET,
            &attr as *const LandlockRulesetAttr,
            size_of::<LandlockRulesetAttr>(),
            0u32,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error()).context("create Landlock ruleset");
    }
    // SAFETY: `fd` is a newly created file descriptor owned exclusively by this wrapper.
    let owned = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    // SAFETY: `owned` is valid and setting `FD_CLOEXEC` prevents leaking it into unrelated forks.
    unsafe {
        libc::fcntl(owned.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
    }
    Ok(owned)
}

#[cfg(target_os = "linux")]
fn add_path_rule(ruleset_fd: i32, path: &Path, writable: bool, handled_fs: u64) -> Result<()> {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return Ok(());
    };
    // Omit `O_NOFOLLOW` so symlinked system dirs and toolchains grant access to their target inode.
    // SAFETY: `c_path` is a valid NUL-terminated path string.
    let raw_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if raw_fd < 0 {
        let err = io::Error::last_os_error();
        let ignorable = matches!(err.raw_os_error(), Some(libc::ENOENT | libc::EACCES))
            || (!writable
                && matches!(
                    err.raw_os_error(),
                    Some(libc::ENOTDIR | libc::ELOOP | libc::ENAMETOOLONG)
                ));
        if ignorable {
            return Ok(());
        }
        return Err(err).with_context(|| format!("open Landlock path '{}'", path.display()));
    }
    // SAFETY: `raw_fd` is a freshly opened descriptor owned by this call.
    let path_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let mut stat: libc::stat = unsafe { mem::zeroed() };
    // SAFETY: `path_fd` is valid and `stat` is writable for `sizeof(libc::stat)`.
    if unsafe { libc::fstat(path_fd.as_raw_fd(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("fstat Landlock path '{}'", path.display()));
    }
    let is_dir = (stat.st_mode & libc::S_IFMT) == libc::S_IFDIR;
    let allowed_access = access_mask(writable, is_dir, handled_fs);
    let attr = LandlockPathBeneathAttr {
        allowed_access,
        parent_fd: path_fd.as_raw_fd(),
    };
    // SAFETY: `ruleset_fd`, `path_fd`, and `attr` are valid for the duration of the syscall.
    let rc = unsafe {
        libc::syscall(
            SYS_LANDLOCK_ADD_RULE,
            ruleset_fd,
            LANDLOCK_RULE_PATH_BENEATH,
            &attr as *const LandlockPathBeneathAttr,
            0u32,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error())
            .with_context(|| format!("add Landlock rule for '{}'", path.display()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn access_mask(writable: bool, is_dir: bool, handled_fs: u64) -> u64 {
    match (writable, is_dir) {
        (true, true) => handled_fs,
        (false, true) => {
            (LANDLOCK_ACCESS_FS_EXECUTE
                | LANDLOCK_ACCESS_FS_READ_FILE
                | LANDLOCK_ACCESS_FS_READ_DIR)
                & handled_fs
        }
        (true, false) => {
            (LANDLOCK_ACCESS_FS_READ_FILE
                | LANDLOCK_ACCESS_FS_WRITE_FILE
                | LANDLOCK_ACCESS_FS_TRUNCATE)
                & handled_fs
        }
        (false, false) => (LANDLOCK_ACCESS_FS_EXECUTE | LANDLOCK_ACCESS_FS_READ_FILE) & handled_fs,
    }
}
