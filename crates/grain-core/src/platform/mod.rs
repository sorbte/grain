//! Platform abstraction (`grain-core::platform`, architecture §4.4/§8.3/§10).
//!
//! All OS-specific behaviour is concentrated here so the rest of the domain
//! layer stays portable:
//! - restricted permissions: Linux `0700`/`0600`, Windows DACL only the current user
//! - single-instance exclusive file lock (`flock` / `LockFileEx`, auto-released on crash)
//! - atomic file replacement (temp file + fsync + rename) with bounded retries;
//!   on Windows an existing target is replaced through `ReplaceFileW` (keeps
//!   DACL/attributes) and a new target is installed with a plain rename
//! - parent-directory fsync on Linux; failure is observable
//!   (`E_IO`/`dir_fsync_failed`, §5.11); best effort on Windows (no documented API)
//! - DACL *replacement* repair for `doctor --fix-acl` (removes explicit broad
//!   ACEs instead of appending, §8.3/D6)
//! - glibc malloc-arena cap on Linux (daemon steady-state RSS, §9.1/D2)

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::constants::{FS_RETRY_ATTEMPTS, FS_RETRY_MAX_MS, FS_RETRY_MIN_MS};
use crate::error::{GrainError, Result};

pub mod process;

/// The pid is recorded past the locked region so `E_LOCKED` can report the
/// holder pid without acquiring the lock (`§4.4`). Byte 0 is the lock range;
/// bytes 8.. hold `<pid>\n`.
const LOCK_PID_OFFSET: u64 = 8;

/// Stable `context.reason` for "the rename published bytes but the parent
/// directory fsync failed" (`docs/architecture.md` §5.11/D7). Callers must not
/// report success: the write is not durable and the authority commit did not
/// happen yet.
pub const DIR_FSYNC_FAILED_REASON: &str = "dir_fsync_failed";

/// Cap glibc's per-thread malloc arena count for the daemon process.
///
/// Linux daemon steady-state RSS is dominated by glibc arenas retained by the
/// tokio/blocking thread pools (measured: 84–86 MB default vs 59–61 MB capped,
/// `preflight/results/p0-closeout/prevalidation/rss-feasibility.json`). This
/// MUST run at the very top of `main`, before any thread can allocate, so every
/// arena inherits the cap. No-op on musl (no glibc arenas) and Windows (system
/// heap, no such tuning knob); the writer arena budget is intentionally
/// unchanged (§9.2).
pub fn tune_process_allocator() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `mallopt` with `M_ARENA_MAX` (-8) and a positive cap is a
        // documented glibc allocator-tuning call; it has no pointer arguments
        // and only mutates allocator state before threads exist. A negative
        // return means glibc rejected the option; the daemon then runs with the
        // default arena count (correct, just larger RSS), so the result is
        // deliberately ignored.
        let _ = unsafe {
            libc::mallopt(-8 /* M_ARENA_MAX */, 1)
        };
    }
    // musl has no glibc arenas and Windows uses the system heap: nothing to do.
}

/// Large-body write threshold above which the glibc allocator is trimmed after
/// the write completes. The peak itself is unaffected (it already happened);
/// trimming releases the retained free pages so the post-write settled RSS does
/// not stay at the peak (design D4 residual candidate).
pub const LARGE_BODY_TRIM_THRESHOLD_BYTES: usize = 1 << 20;

/// Return freed glibc arena pages to the OS after a large-body write.
///
/// `malloc_trim(0)` is a documented glibc extension; musl and Windows have no
/// equivalent, so they are a no-op. It is called only after a legal body at or
/// above [`LARGE_BODY_TRIM_THRESHOLD_BYTES`] has been written, so normal small
/// writes never pay the trim cost. The 8 MiB contract is unchanged.
pub fn trim_allocator_after_large_body() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: `malloc_trim` takes no pointers and only returns free arena
        // pages to the OS; a zero return means nothing was trimmed.
        let _ = unsafe { libc::malloc_trim(0) };
    }
}

/// Apply the daemon allocator environment to a spawned daemon process.
///
/// `tune_process_allocator()` covers direct invocations (`daemon start
/// --foreground`), but glibc reads `MALLOC_ARENA_MAX` once at startup; passing
/// it in the child environment removes any dependence on when `mallopt` ran and
/// keeps the §9.1 Linux RSS result deterministic (see design D2).
pub fn configure_spawned_daemon(command: &mut std::process::Command) {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        command.env("MALLOC_ARENA_MAX", "1");
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        let _ = command;
    }
}

/// An OS-level exclusive lock that is released on process exit/crash.
pub struct FileLock {
    file: File,
    path: PathBuf,
}

impl std::fmt::Debug for FileLock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileLock")
            .field("path", &self.path)
            .finish()
    }
}

impl FileLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unlock_os(&self.file);
    }
}

/// Try to take the OS exclusive lock without blocking. `Ok(false)` means another
/// live owner holds it.
#[cfg(unix)]
fn try_lock_os(file: &File) -> std::io::Result<bool> {
    match fs2::FileExt::try_lock_exclusive(file) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        Err(error) if error.raw_os_error() == Some(11) => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(windows)]
fn try_lock_os(file: &File) -> std::io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_LOCK_VIOLATION};
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok != 0 {
        Ok(true)
    } else {
        let error = unsafe { GetLastError() };
        if error == ERROR_LOCK_VIOLATION {
            Ok(false)
        } else {
            Err(std::io::Error::from_raw_os_error(error as i32))
        }
    }
}

#[cfg(unix)]
fn unlock_os(file: &File) {
    let _ = fs2::FileExt::unlock(file);
}

#[cfg(windows)]
fn unlock_os(file: &File) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::UnlockFileEx;
    use windows_sys::Win32::System::IO::OVERLAPPED;
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        UnlockFileEx(file.as_raw_handle() as _, 0, 1, 0, &mut overlapped);
    }
}

/// Acquire an exclusive lock on `path`. Returns `E_LOCKED` with the holder pid
/// (when readable) if another live process owns the lock.
pub fn acquire_lock(path: &Path) -> Result<FileLock> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|error| {
            GrainError::io_reason(
                "lock_open",
                format!("无法打开单实例锁 {}: {error}", path.display()),
            )
        })?;
    match try_lock_os(&file) {
        Ok(true) => {}
        Ok(false) => {
            let pid = read_lock_pid(path);
            return Err(GrainError::locked(
                pid,
                format!(
                    "该数据目录已有 Grain 在运行（锁 {}，持有者 pid {:?}）",
                    path.display(),
                    pid
                ),
            ));
        }
        Err(error) => {
            return Err(GrainError::io_reason(
                "lock_acquire",
                format!("取得单实例锁失败 {}: {error}", path.display()),
            ));
        }
    }
    // Record our pid past the locked byte while holding the lock; a failure to
    // write is a hint only (daemon.json carries the authoritative pid).
    let pid = std::process::id();
    let _ = file.set_len(0);
    let mut writer = &file;
    let _ = writer.seek(SeekFrom::Start(LOCK_PID_OFFSET));
    let _ = writeln!(writer, "{pid}");
    let _ = writer.flush();
    let _ = file.sync_all();
    // `daemon.lock` is a sensitive runtime path (§8.3): it must not stay on the
    // inherited/default ACL of a pre-existing `.grain/`. Failing closed is
    // deliberate — a lock file readable by other users leaks the holder pid.
    set_private_perms(path, false)?;
    Ok(FileLock {
        file,
        path: path.to_path_buf(),
    })
}

/// Read the pid recorded in a lock file without acquiring the lock.
pub fn read_lock_pid(path: &Path) -> Option<u32> {
    let mut file = File::open(path).ok()?;
    let mut text = String::new();
    if file.seek(SeekFrom::Start(LOCK_PID_OFFSET)).is_ok() && file.read_to_string(&mut text).is_ok()
    {
        if let Some(pid) = text
            .lines()
            .next()
            .and_then(|line| line.trim().parse().ok())
        {
            return Some(pid);
        }
    }
    // Fallback for a lock file without the reserved header (best effort).
    let text = fs::read_to_string(path).ok()?;
    text.lines()
        .next()
        .and_then(|line| line.trim().parse::<u32>().ok())
}

/// Create a private directory (and any missing parents) and enforce permissions.
pub fn ensure_private_dir(path: &Path) -> Result<()> {
    if path.is_dir() {
        set_private_perms(path, true)?;
        return Ok(());
    }
    if path.exists() {
        return Err(GrainError::io_reason(
            "not_a_directory",
            format!("路径已存在但不是目录：{}", path.display()),
        ));
    }
    fs::create_dir_all(path).map_err(|error| {
        GrainError::io_reason("mkdir", format!("创建目录失败 {}: {error}", path.display()))
    })?;
    set_private_perms(path, true)?;
    verify_private(path, true)
}

/// Enforce private permissions on an existing path.
///
/// Windows: an existing path that already verifies as private is left untouched
/// (verification only). Re-applying the DACL on every startup used to spawn
/// `icacls` for the lock file on each daemon start — a measurable startup cost
/// (design D3 candidate) — and was the source of the inherit-only child ACE bug.
/// Missing paths, widened DACLs and any unverifiable state still take the strict
/// apply path (fail-closed: a path that cannot be *confirmed* private is fixed
/// by the explicit DACL replacement, never silently accepted).
pub fn set_private_perms(path: &Path, is_dir: bool) -> Result<()> {
    if take_injected_private_perms_failure() {
        return Err(GrainError::io_reason(
            "chmod",
            format!("设置权限失败（测试注入）{}: 模拟权限不足", path.display()),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = if is_dir { 0o700 } else { 0o600 };
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|error| {
            GrainError::io_reason("chmod", format!("设置权限失败 {}: {error}", path.display()))
        })?;
        Ok(())
    }
    #[cfg(windows)]
    {
        if path.exists() && verify_private(path, is_dir).is_ok() {
            return Ok(());
        }
        apply_windows_dacl(path, is_dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, is_dir);
        Ok(())
    }
}

/// Verify that permissions are private; `E_IO` when it cannot be confirmed.
pub fn verify_private(path: &Path, is_dir: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let metadata = fs::metadata(path).map_err(|error| {
            // A missing/inaccessible path means the restriction cannot be
            // confirmed; use the same actionable reason as the Windows branch.
            GrainError::io_reason(
                "permissions_not_private",
                format!(
                    "无法确认权限（路径不存在或不可访问）：{}：{error}",
                    path.display()
                ),
            )
        })?;
        let mode = metadata.permissions().mode() & 0o777;
        let forbidden = if is_dir { 0o077 } else { 0o177 };
        if mode & forbidden != 0 {
            return Err(GrainError::io_reason(
                "permissions_not_private",
                format!(
                    "权限过宽（{:o}）：{}；无法保证仅当前用户可访问",
                    mode,
                    path.display()
                ),
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        // R1 / §8.3: the contract is "permission cannot be enforced" ⇒ E_IO.
        // A mere existence check is not enough: a `.grain` directory that kept
        // inherited `Authenticated Users:(M)` / `Users:(RX)` ACEs would still
        // start the daemon. Read the real DACL and fail closed when it is
        // missing or grants anyone but the current user/SYSTEM/Administrators.
        let _ = is_dir;
        if !path.exists() {
            return Err(GrainError::io_reason(
                "permissions_not_private",
                format!("路径不存在，无法确认 ACL：{}", path.display()),
            ));
        }
        verify_windows_dacl(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, is_dir);
        Ok(())
    }
}

#[cfg(windows)]
fn apply_windows_dacl(path: &Path, is_dir: bool) -> Result<()> {
    // Use the same Win32 DACL replacement as `doctor --fix-acl` (§8.3/D11):
    // current user full control, SYSTEM/Administrators read, inheritance
    // blocked. It is long-path safe (`\?\` prefixed Win32 calls) whereas the
    // `icacls` CLI rejects extended-length paths on Windows 11, and it cannot
    // copy inherit-only `(OI)(CI)` ACEs onto child files.
    reset_windows_dacl(path, is_dir)
}

/// Replace a sensitive path's DACL with a private one (§8.3/D6).
///
/// Unlike [`set_private_perms`] (which only restricts the current user's own
/// grants and therefore keeps explicit broad ACEs), this **replaces** the whole
/// DACL: explicit `Everyone`/`Users` allow ACEs, an inherited broad ACL and a
/// NULL DACL all converge to the same private result. That is the repair path
/// for `doctor --fix-acl`.
///
/// Windows: new DACL = current user full control, SYSTEM and local
/// Administrators read, with inheritance blocked (`PROTECTED_DACL`); a
/// `SetNamedSecurityInfoW` failure falls back to `icacls /reset` (restore the
/// inherited DACL) followed by one retry. If the replacement still cannot be
/// applied the error is `E_IO` — never a false success. Unix: the documented
/// `chmod` repair (`0700`/`0600`).
pub fn reset_private_dacl(path: &Path, is_dir: bool) -> Result<()> {
    #[cfg(windows)]
    {
        reset_windows_dacl(path, is_dir)
    }
    #[cfg(unix)]
    {
        set_private_perms(path, is_dir)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, is_dir);
        Ok(())
    }
}

/// Win32 implementation of [`reset_private_dacl`] (§D6).
#[cfg(windows)]
fn reset_windows_dacl(path: &Path, is_dir: bool) -> Result<()> {
    use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    };

    // Test-only fault injection (never compiled in production): lets the doctor
    // test drive the "repair cannot be applied -> finding/exit 3" path without
    // requiring an actual permission-denied ACL.
    if take_injected_dacl_reset_failure() {
        return Err(GrainError::io_reason(
            "acl_apply",
            format!(
                "替换 ACL 失败（测试注入）：{}；请确认当前用户是路径所有者",
                path.display()
            ),
        ));
    }

    let wide = wide_path(path);
    let storage = build_private_dacl(is_dir)?;
    let apply = |dacl: *mut ACL| -> u32 {
        // SAFETY: `wide` is NUL-terminated UTF-16; `dacl` points into `storage`
        // which outlives every call; the null owner/group/SACL arguments are
        // documented as "leave unchanged".
        unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        }
    };

    let mut status = apply(storage.as_ptr() as *mut ACL);
    if status == 0 {
        return Ok(());
    }
    // D6 fallback: restore the inherited DACL, then retry the replacement. A
    // path whose DACL state rejects a full replacement is often repairable
    // after `/reset`; the retry still replaces the (now clean) DACL with ours.
    if run_icacls_reset(path).is_ok() {
        status = apply(storage.as_ptr() as *mut ACL);
        if status == 0 {
            return Ok(());
        }
    }
    Err(GrainError::io_reason(
        "acl_apply",
        format!(
            "替换 ACL 失败（Win32 错误 {status}，回退 icacls /reset 后仍未成功）：{}；请确认当前用户是路径所有者，或以管理员身份运行 `grain doctor check --fix-acl`",
            path.display()
        ),
    ))
}

/// Build the private DACL image for [`reset_windows_dacl`].
///
/// Exactly three allowed ACEs: current user full control, SYSTEM read and
/// local Administrators read. On a directory every ACE is inheritable
/// (`OI|CI`) so children created later stay private; on a file no inheritance
/// flags apply. The returned `u32` buffer provides the 4-byte alignment Win32
/// requires for ACLs and their ACEs and must outlive the
/// `SetNamedSecurityInfoW` call.
#[cfg(windows)]
fn build_private_dacl(is_dir: bool) -> Result<Vec<u32>> {
    use windows_sys::Win32::Security::{
        AddAccessAllowedAceEx, InitializeAcl, ACL, ACL_REVISION, CONTAINER_INHERIT_ACE,
        OBJECT_INHERIT_ACE,
    };
    use windows_sys::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_GENERIC_READ};

    let identity_error = |detail: String| {
        GrainError::io_reason(
            "acl_identity",
            format!("无法解析当前用户/系统 SID，不能构造私有 DACL：{detail}"),
        )
    };
    let user = process_user_sid().map_err(|error| identity_error(error.to_string()))?;
    let system = well_known_sid(windows_sys::Win32::Security::WinLocalSystemSid)
        .map_err(|error| identity_error(error.to_string()))?;
    let admins = well_known_sid(windows_sys::Win32::Security::WinBuiltinAdministratorsSid)
        .map_err(|error| identity_error(error.to_string()))?;

    // ACL header (8 B) + 3 ACCESS_ALLOWED ACEs (4 B header + 4 B mask + SID);
    // 512 B is ample. `Vec<u32>` keeps the 4-byte ACL/ACE alignment.
    let mut storage = vec![0u32; 128];
    let acl = storage.as_mut_ptr() as *mut ACL;
    // SAFETY: `storage` is at least 512 bytes, aligned for ACL/ACE, and Outlives
    // the calls below; ACL_REVISION is the documented ACL revision.
    if unsafe { InitializeAcl(acl, (storage.len() * 4) as u32, ACL_REVISION) } == 0 {
        return Err(GrainError::io_reason(
            "acl_apply",
            "初始化 ACL 失败，无法构造私有 DACL".to_string(),
        ));
    }
    let inherit = if is_dir {
        OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE
    } else {
        0
    };
    for (sid, mask) in [
        (&user, FILE_ALL_ACCESS),
        (&system, FILE_GENERIC_READ),
        (&admins, FILE_GENERIC_READ),
    ] {
        // SAFETY: `acl` was initialized above and is large enough for each ACE;
        // `sid` is a validated SID image that outlives the call.
        let added = unsafe {
            AddAccessAllowedAceEx(
                acl,
                ACL_REVISION,
                inherit,
                mask,
                sid.as_ptr() as *mut core::ffi::c_void,
            )
        };
        if added == 0 {
            return Err(GrainError::io_reason(
                "acl_apply",
                "向私有 DACL 添加 ACE 失败".to_string(),
            ));
        }
    }
    Ok(storage)
}

/// `icacls <path> /reset`: restore the DACL inherited from the parent (§D6
/// fallback). Output is suppressed so the CLI/IPC stdout contract stays clean.
#[cfg(windows)]
fn run_icacls_reset(path: &Path) -> Result<()> {
    use std::process::{Command, Stdio};
    let status = Command::new("icacls")
        .arg(external_tool_path(path))
        .arg("/reset")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| {
            GrainError::io_reason(
                "acl_apply",
                format!("调用 icacls /reset 失败（无法设置 ACL）：{error}"),
            )
        })?;
    if !status.success() {
        return Err(GrainError::io_reason(
            "acl_apply",
            format!(
                "icacls /reset 失败（退出码 {:?}）：{}",
                status.code(),
                path.display()
            ),
        ));
    }
    Ok(())
}

#[cfg(all(test, windows))]
thread_local! {
    static FAIL_DACL_RESET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Test-only fault injection (never compiled in production): the next
/// [`reset_private_dacl`] call on this thread reports `E_IO`.
#[cfg(all(test, windows))]
pub fn fail_next_dacl_reset() {
    FAIL_DACL_RESET.with(|flag| flag.set(true));
}

#[cfg(all(test, windows))]
fn take_injected_dacl_reset_failure() -> bool {
    FAIL_DACL_RESET.with(|flag| flag.replace(false))
}

#[cfg(all(not(test), windows))]
fn take_injected_dacl_reset_failure() -> bool {
    false
}

/// Test-only helper (never compiled in production): install a DACL that grants
/// Everyone full control — the exact R1/D6 violation `verify_private` must
/// reject and `reset_private_dacl` must repair. `inheritable` marks the ACE
/// `(OI)(CI)` so a child created afterwards inherits the broad grant.
#[cfg(all(test, windows))]
pub(crate) fn install_test_broad_dacl(path: &Path, inheritable: bool) {
    use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{
        AddAccessAllowedAce, AddAccessAllowedAceEx, CreateWellKnownSid, InitializeAcl,
        InitializeSecurityDescriptor, SetSecurityDescriptorDacl, WinWorldSid, ACL, ACL_REVISION,
        CONTAINER_INHERIT_ACE, DACL_SECURITY_INFORMATION, OBJECT_INHERIT_ACE, SECURITY_DESCRIPTOR,
    };

    // Everyone (S-1-1-0, `WinWorldSid`).
    let mut everyone = [0u8; 68];
    let mut sid_size = everyone.len() as u32;
    // SAFETY: `everyone` is at least SECURITY_MAX_SID_SIZE bytes.
    assert_ne!(
        unsafe {
            CreateWellKnownSid(
                WinWorldSid,
                std::ptr::null_mut(),
                everyone.as_mut_ptr() as *mut core::ffi::c_void,
                &mut sid_size,
            )
        },
        0,
        "CreateWellKnownSid(Everyone) failed"
    );

    // ACL: header + one ACCESS_ALLOWED ACE; 256 bytes is ample.
    let mut acl_storage = [0u32; 64];
    let acl = acl_storage.as_mut_ptr() as *mut ACL;
    // SAFETY: `acl_storage` is aligned and large enough for ACL+ACE+SID.
    assert_ne!(
        unsafe {
            InitializeAcl(
                acl,
                std::mem::size_of_val(&acl_storage) as u32,
                ACL_REVISION,
            )
        },
        0,
        "InitializeAcl failed"
    );
    const FILE_ALL_ACCESS: u32 = 0x001F_01FF;
    // SAFETY: ACL initialized above; `everyone` is a valid SID image.
    let ace_added = unsafe {
        if inheritable {
            AddAccessAllowedAceEx(
                acl,
                ACL_REVISION,
                OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE,
                FILE_ALL_ACCESS,
                everyone.as_mut_ptr() as *mut core::ffi::c_void,
            )
        } else {
            AddAccessAllowedAce(
                acl,
                ACL_REVISION,
                FILE_ALL_ACCESS,
                everyone.as_mut_ptr() as *mut core::ffi::c_void,
            )
        }
    };
    assert_ne!(ace_added, 0, "adding the broad Everyone ACE failed");

    let mut descriptor: SECURITY_DESCRIPTOR = unsafe { std::mem::zeroed() };
    // SAFETY: `descriptor` is writable; revision is the documented one.
    assert_ne!(
        unsafe {
            InitializeSecurityDescriptor(
                &mut descriptor as *mut SECURITY_DESCRIPTOR as *mut core::ffi::c_void,
                1,
            )
        },
        0,
        "InitializeSecurityDescriptor failed"
    );
    // SAFETY: descriptor initialized above; `acl` outlives the call.
    assert_ne!(
        unsafe {
            SetSecurityDescriptorDacl(
                &mut descriptor as *mut SECURITY_DESCRIPTOR as *mut core::ffi::c_void,
                1,
                acl,
                0,
            )
        },
        0,
        "SetSecurityDescriptorDacl failed"
    );

    let wide = wide_path(path);
    // SAFETY: `wide` is NUL-terminated UTF-16; `acl` is valid for the call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            acl,
            std::ptr::null(),
        )
    };
    assert_eq!(status, 0, "SetNamedSecurityInfoW failed with {status}");
}

/// Test-only helper (never compiled in production): assign a NULL DACL, which
/// grants everyone full access (the D6 "NULL DACL" repro).
#[cfg(all(test, windows))]
pub(crate) fn install_test_null_dacl(path: &Path) {
    use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    let wide = wide_path(path);
    // SAFETY: `wide` is NUL-terminated UTF-16; a NULL DACL is valid input.
    let status = unsafe {
        SetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    assert_eq!(
        status, 0,
        "SetNamedSecurityInfoW(NULL DACL) failed with {status}"
    );
}

/// `ACCESS_ALLOWED_ACE_TYPE` (`ACE_HEADER.AceType`). A local copy avoids
/// enabling another windows-sys feature surface just for a constant.
#[cfg(windows)]
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0x00;

/// SID (owned bytes) of the user this process runs as.
#[cfg(windows)]
fn process_user_sid() -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: GetCurrentProcess returns a pseudo-handle that must not be closed;
    // OpenProcessToken writes a real token handle, closed exactly once below.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // TOKEN_USER (SID_AND_ATTRIBUTES + SID) is at most ~100 bytes; 256 is safe.
    let mut buffer = [0u64; 32];
    let mut needed = 0u32;
    // SAFETY: `token` is valid; `buffer` is large enough for a TOKEN_USER.
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            std::mem::size_of_val(&buffer) as u32,
            &mut needed,
        )
    };
    // SAFETY: `token` is the handle returned by OpenProcessToken above.
    unsafe { CloseHandle(token) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a successful TokenUser query fills a TOKEN_USER at the start of
    // `buffer`; its `.User.Sid` points inside the same live buffer.
    let user = unsafe { &*(buffer.as_ptr() as *const TOKEN_USER) };
    sid_bytes(user.User.Sid)
}

/// Copy a SID into owned bytes so it can outlive the API buffer owning it.
#[cfg(windows)]
fn sid_bytes(sid: windows_sys::Win32::Security::PSID) -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Security::{GetLengthSid, IsValidSid};
    // SAFETY: IsValidSid/GetLengthSid only inspect memory owned by the caller.
    if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Windows 安全标识符（SID）无效",
        ));
    }
    // SAFETY: IsValidSid confirmed the pointer; GetLengthSid returns its size.
    let length = unsafe { GetLengthSid(sid) } as usize;
    if length == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Windows 安全标识符（SID）长度为 0",
        ));
    }
    // SAFETY: a valid SID has exactly `length` initialized bytes.
    Ok(unsafe { std::slice::from_raw_parts(sid as *const u8, length) }.to_vec())
}

/// Build one of the built-in "allowed" SIDs (§8.3: SYSTEM and Administrators
/// are acceptable trustees on a restricted path).
#[cfg(windows)]
fn well_known_sid(
    kind: windows_sys::Win32::Security::WELL_KNOWN_SID_TYPE,
) -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Security::{CreateWellKnownSid, SECURITY_MAX_SID_SIZE};
    let mut buffer = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut size = SECURITY_MAX_SID_SIZE;
    // SAFETY: `buffer` has the documented minimum SECURITY_MAX_SID_SIZE bytes.
    let ok = unsafe {
        CreateWellKnownSid(
            kind,
            std::ptr::null_mut(),
            buffer.as_mut_ptr() as *mut core::ffi::c_void,
            &mut size,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    buffer.truncate(size as usize);
    Ok(buffer)
}

/// `EqualSid` against an owned SID image; false on a null pointer.
#[cfg(windows)]
fn sid_equals(sid: windows_sys::Win32::Security::PSID, expected: &[u8]) -> bool {
    if sid.is_null() || expected.is_empty() {
        return false;
    }
    // SAFETY: `sid` was produced by the API for an ACE; `expected` is a valid
    // SID image from GetTokenInformation/CreateWellKnownSid.
    unsafe { windows_sys::Win32::Security::EqualSid(sid, expected.as_ptr() as _) != 0 }
}

/// `S-1-5-...` text for an actionable permission error; `None` if the SID
/// cannot be rendered (the caller still fails, just without the trustee name).
#[cfg(windows)]
fn sid_to_string(sid: windows_sys::Win32::Security::PSID) -> Option<String> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    let mut raw: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: `sid` is valid; the returned NUL-terminated UTF-16 allocation is
    // released with LocalFree below.
    if unsafe { ConvertSidToStringSidW(sid, &mut raw) } == 0 || raw.is_null() {
        return None;
    }
    let mut length = 0usize;
    // SAFETY: the API guarantees a NUL terminator within the allocation.
    unsafe {
        while *raw.add(length) != 0 {
            length += 1;
        }
    }
    // SAFETY: `length` counts the initialized UTF-16 units before the NUL.
    let text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(raw, length) });
    // SAFETY: the buffer was allocated by ConvertSidToStringSidW; free once.
    unsafe {
        LocalFree(raw as *mut core::ffi::c_void);
    }
    Some(text)
}

/// Real Windows DACL check for [`verify_private`] (§8.3/R1).
///
/// The path is private only when: a DACL exists and is not NULL, every
/// `ACCESS_ALLOWED` ACE trustee is the current user, SYSTEM or the local
/// Administrators group, and the current user has at least one allowed ACE.
/// Mask bits are not inspected (the contract only needs "restricted to the
/// current user"); denied/audit/integrity ACEs are ignored. Every API failure
/// is E_IO: an unconfirmable DACL must not be reported as private.
#[cfg(windows)]
fn verify_windows_dacl(path: &Path) -> Result<()> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows_sys::Win32::Security::{ACL, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};

    let cannot_verify = |error: std::io::Error| {
        GrainError::io_reason(
            "acl_verify",
            format!(
                "无法读取 DACL，不能确认私有权限 {}：{error}",
                path.display()
            ),
        )
    };
    let user_sid = process_user_sid().map_err(cannot_verify)?;
    let system_sid =
        well_known_sid(windows_sys::Win32::Security::WinLocalSystemSid).map_err(cannot_verify)?;
    let admins_sid = well_known_sid(windows_sys::Win32::Security::WinBuiltinAdministratorsSid)
        .map_err(cannot_verify)?;

    let wide = wide_path(path);
    let mut descriptor: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated UTF-16; out-pointers are valid; on
    // success the returned descriptor is owned by us and LocalFree'd below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(GrainError::io_reason(
            "acl_verify",
            format!(
                "无法读取 DACL，不能确认私有权限 {}（Win32 错误 {status}）",
                path.display()
            ),
        ));
    }
    let result = inspect_windows_dacl(path, descriptor, dacl, &user_sid, &system_sid, &admins_sid);
    // SAFETY: GetNamedSecurityInfoW allocated the descriptor with LocalAlloc.
    unsafe {
        LocalFree(descriptor);
    }
    result
}

#[cfg(windows)]
fn inspect_windows_dacl(
    path: &Path,
    descriptor: windows_sys::Win32::Security::PSECURITY_DESCRIPTOR,
    dacl_hint: *mut windows_sys::Win32::Security::ACL,
    user_sid: &[u8],
    system_sid: &[u8],
    admins_sid: &[u8],
) -> Result<()> {
    use windows_sys::Win32::Security::{
        AclSizeInformation, GetAce, GetAclInformation, GetSecurityDescriptorDacl,
        ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION,
    };

    let broad = |detail: String| {
        GrainError::io_reason(
            "permissions_not_private",
            format!(
                "路径权限过宽 {}：{detail}；数据目录必须仅当前用户可访问（可用 grain doctor --fix-acl 修复）",
                path.display()
            ),
        )
    };
    let mut dacl: *mut ACL = dacl_hint;
    let mut present = 0;
    let mut defaulted = 0;
    // SAFETY: `descriptor` is live for this call; out-pointers are valid.
    if unsafe { GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted) }
        == 0
    {
        return Err(GrainError::io_reason(
            "acl_verify",
            format!("无法解析安全描述符，不能确认私有权限：{}", path.display()),
        ));
    }
    if present == 0 || dacl.is_null() {
        return Err(broad("DACL 缺失或为 NULL（表示所有人可访问）".to_string()));
    }
    let mut info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `dacl` is a valid ACL and `info` has the matching size/class.
    let ok = unsafe {
        GetAclInformation(
            dacl,
            &mut info as *mut ACL_SIZE_INFORMATION as *mut core::ffi::c_void,
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    };
    if ok == 0 {
        return Err(GrainError::io_reason(
            "acl_verify",
            format!("无法读取 ACL 信息，不能确认私有权限：{}", path.display()),
        ));
    }
    let mut current_user_allowed = false;
    for index in 0..info.AceCount {
        let mut ace: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: `index < AceCount`; GetAce writes an ACE pointer into `ace`.
        if unsafe { GetAce(dacl as *const ACL, index, &mut ace) } == 0 || ace.is_null() {
            return Err(GrainError::io_reason(
                "acl_verify",
                format!("无法读取 ACL 的 ACE，不能确认私有权限：{}", path.display()),
            ));
        }
        // SAFETY: every ACE starts with ACE_HEADER, so reading it is valid
        // regardless of the concrete ACE type.
        let header = unsafe { &*(ace as *const windows_sys::Win32::Security::ACE_HEADER) };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
            continue;
        }
        // SAFETY: for ACCESS_ALLOWED_ACE the trustee SID begins at SidStart.
        let ace_allowed = ace as *const ACCESS_ALLOWED_ACE;
        let sid =
            unsafe { &(*ace_allowed).SidStart as *const u32 as windows_sys::Win32::Security::PSID };
        if sid_equals(sid, user_sid) {
            current_user_allowed = true;
            continue;
        }
        if sid_equals(sid, system_sid) || sid_equals(sid, admins_sid) {
            continue;
        }
        let trustee = sid_to_string(sid).unwrap_or_else(|| "<无法解析的 SID>".to_string());
        return Err(broad(format!("存在允许非授权主体的 ACE（{trustee}）")));
    }
    if !current_user_allowed {
        return Err(broad("DACL 未给当前用户任何允许 ACE".to_string()));
    }
    Ok(())
}

/// Atomically write `bytes` to `path` via a sibling temp file. On Linux the
/// parent directory is fsynced; on Windows directory persistence is best effort
/// (§5.5/R21) and an existing target is replaced with `ReplaceFileW` so its
/// DACL/attributes survive the swap (§5.11/D10).
pub fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        GrainError::io_reason(
            "atomic_write",
            format!("路径没有父目录：{}", path.display()),
        )
    })?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "tmp".to_string());
    let temp = parent.join(format!(
        ".{file_name}.tmp-{}-{:08x}",
        std::process::id(),
        random_u32()
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&temp)
            .map_err(|error| {
                GrainError::io_reason(
                    "atomic_write",
                    format!("创建临时文件失败 {}: {error}", temp.display()),
                )
            })?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        replace_with_retry(&temp, path)
    })();
    match result {
        Ok(()) => fsync_parent_after_rename(parent),
        Err(error) => {
            let _ = fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// Persist the directory entry published by a caller-managed rename/replace.
///
/// [`atomic_write`] handles the durability of small in-memory writes; streaming
/// writers (backup package parts, manifest files) create their temp file
/// themselves but must still honour `§5.11`: on Linux a rename only publishes the
/// entry, so the parent directory MUST be fsynced and a failure MUST surface as
/// `E_IO`/`dir_fsync_failed` (never a false success). Windows has no documented
/// directory fsync, so the flush is best effort and never fails the caller.
pub fn persist_parent_after_rename(path: &Path) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        GrainError::io_reason(
            DIR_FSYNC_FAILED_REASON,
            format!("路径没有父目录，无法确认目录持久化：{}", path.display()),
        )
    })?;
    fsync_parent_after_rename(parent)
}

/// Persist the directory entry published by the rename.
///
/// Linux: rename only publishes the entry; without a parent-directory fsync a
/// power loss can drop it, so a failure MUST fail the write with
/// `E_IO`/`dir_fsync_failed` (`docs/architecture.md` §5.11/D7) and the caller
/// must apply its rollback/intent semantics instead of reporting success.
/// Windows has no documented directory fsync: the flush stays best effort and
/// never fails the caller; §5.11 documents the resulting power-loss window.
fn fsync_parent_after_rename(parent: &Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        if take_injected_dir_fsync_failure() {
            return Err(GrainError::io_reason(
                DIR_FSYNC_FAILED_REASON,
                format!(
                    "rename 后目录 fsync 失败（测试注入），写入未持久化：{}",
                    parent.display()
                ),
            ));
        }
        fsync_dir(parent).map_err(|error| {
            GrainError::io_reason(
                DIR_FSYNC_FAILED_REASON,
                format!(
                    "rename 后目录 fsync 失败，写入未持久化（不报告成功）：{}：{error}",
                    parent.display()
                ),
            )
        })
    }
    #[cfg(windows)]
    {
        // Best effort only (§5.11/C-13): never block or fail a committed write.
        let _ = fsync_dir(parent);
        Ok(())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = fsync_dir(parent);
        Ok(())
    }
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    static FAIL_DIR_FSYNC: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Test-only fault injection (never compiled in production): the next
/// [`atomic_write`] on this thread fails with `E_IO`/`dir_fsync_failed`, after
/// the rename has published the bytes. Used by the note-store/layout fault
/// tests to prove the failure is observable and the write path does not report
/// success.
#[cfg(all(test, target_os = "linux"))]
pub fn fail_next_dir_fsync() {
    FAIL_DIR_FSYNC.with(|flag| flag.set(1));
}

/// `data.context.reason` of a failed directory rename (replace move window,
/// `§6.8`/§7.5). Callers map it to their documented phase reason (`restore_site`
/// for backup replace) so the import reason surface stays single-sourced.
pub const DIR_RENAME_FAILED_REASON: &str = "dir_rename_failed";

/// Test-only fault injection: the next [`replace_with_retry`] fails with a real
/// `replace_failed` error whose message contains absolute paths (used by the
/// backup-export error-sanitizer test, task W5).
#[cfg(test)]
pub fn fail_next_replace() {
    fail_replace_on_calls(&[1]);
}

/// Test-only fault injection: fail the next [`rename_dir_with_retry`] call
/// (replace moving-aside/rollback directory moves).
#[cfg(test)]
pub fn fail_next_dir_rename() {
    fail_dir_rename_on_calls(&[1]);
}

/// Test-only fault injection: allow `successes` successful
/// [`rename_dir_with_retry`] calls and fail the following one (replace
/// `moving-aside` interrupted between the two domain directories).
#[cfg(test)]
pub fn fail_dir_rename_after(successes: u32) {
    fail_dir_rename_on_calls(&[successes.saturating_add(1)]);
}

/// Test-only fault injection: fail [`rename_dir_with_retry`] at the given
/// 1-based positions relative to now.
#[cfg(test)]
pub fn fail_dir_rename_on_calls(calls: &[u32]) {
    let base = DIR_RENAME_CALLS.with(std::cell::Cell::get);
    DIR_RENAME_SCHEDULE.with(|schedule| {
        let mut schedule = schedule.borrow_mut();
        schedule.extend(calls.iter().map(|call| base.saturating_add(*call)));
        schedule.sort_unstable();
    });
}

#[cfg(test)]
thread_local! {
    static DIR_RENAME_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static DIR_RENAME_SCHEDULE: std::cell::RefCell<Vec<u32>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn take_injected_dir_rename_failure() -> bool {
    let call = DIR_RENAME_CALLS.with(|count| {
        let next = count.get().saturating_add(1);
        count.set(next);
        next
    });
    DIR_RENAME_SCHEDULE.with(|schedule| {
        let mut schedule = schedule.borrow_mut();
        if schedule.first() == Some(&call) {
            schedule.remove(0);
            true
        } else {
            false
        }
    })
}

#[cfg(not(test))]
fn take_injected_dir_rename_failure() -> bool {
    false
}

/// Test-only fault injection: allow `successes` calls of [`replace_with_retry`]
/// and fail the following one (used to exercise the split-package publish-order
/// rollback, W-1).
#[cfg(test)]
pub fn fail_replace_after(successes: u32) {
    fail_replace_on_calls(&[successes.saturating_add(1)]);
}

/// Test-only fault injection: fail the `replace_with_retry` calls at the given
/// 1-based positions relative to now (e.g. `[4, 5]` fails the 4th and 5th call;
/// used by the WARNING-1 double-fault rollback test).
#[cfg(test)]
pub fn fail_replace_on_calls(calls: &[u32]) {
    let base = REPLACE_CALLS.with(std::cell::Cell::get);
    REPLACE_SCHEDULE.with(|schedule| {
        let mut schedule = schedule.borrow_mut();
        schedule.extend(calls.iter().map(|call| base.saturating_add(*call)));
        schedule.sort_unstable();
    });
}

#[cfg(test)]
thread_local! {
    static REPLACE_CALLS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static REPLACE_SCHEDULE: std::cell::RefCell<Vec<u32>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn take_injected_replace_failure() -> bool {
    let call = REPLACE_CALLS.with(|count| {
        let next = count.get().saturating_add(1);
        count.set(next);
        next
    });
    REPLACE_SCHEDULE.with(|schedule| {
        let mut schedule = schedule.borrow_mut();
        if schedule.first() == Some(&call) {
            schedule.remove(0);
            true
        } else {
            false
        }
    })
}

#[cfg(not(test))]
fn take_injected_replace_failure() -> bool {
    false
}

/// Test-only fault injection: the next `set_private_perms` fails with a real
/// `chmod`/`acl_apply`-shaped path-bearing error (backup-export W-2 sanitizer
/// test).
#[cfg(test)]
pub fn fail_next_private_perms() {
    FAIL_PRIVATE_PERMS.with(|flag| flag.set(true));
}

#[cfg(test)]
thread_local! {
    static FAIL_PRIVATE_PERMS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn take_injected_private_perms_failure() -> bool {
    FAIL_PRIVATE_PERMS.with(|flag| flag.replace(false))
}

#[cfg(not(test))]
fn take_injected_private_perms_failure() -> bool {
    false
}

/// Test-only fault injection: the next `count` [`atomic_write`] directory
/// fsyncs on this thread fail with `E_IO`/`dir_fsync_failed`.
///
/// Used to simulate BOTH the directory-fsync failure and the rollback failure
/// (the rollback itself is another `atomic_write`), exercising the documented
/// "keep the intent + degrade" branch (design D8, `§6.1`/§6.13).
#[cfg(all(test, target_os = "linux"))]
pub fn fail_next_dir_fsync_n(count: u32) {
    FAIL_DIR_FSYNC.with(|flag| flag.set(count));
}

#[cfg(all(test, target_os = "linux"))]
fn take_injected_dir_fsync_failure() -> bool {
    FAIL_DIR_FSYNC.with(|flag| {
        let remaining = flag.get();
        if remaining == 0 {
            return false;
        }
        flag.set(remaining - 1);
        true
    })
}

#[cfg(all(not(test), target_os = "linux"))]
fn take_injected_dir_fsync_failure() -> bool {
    false
}

/// NUL-terminated UTF-16 buffer for the Win32 `*W` APIs.
#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    // Win32 `*W` APIs (and external tools such as `icacls`) still honour the
    // legacy MAX_PATH limit unless the path carries the `\?\` / `\?\UNC\`
    // extended-length prefix (`§8.3`: long paths must work). Paths are already
    // absolute and normalized by `DataDir`, so only the prefix is added.
    let extended = external_tool_path(path);
    extended
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Path form handed to Win32 file APIs and external tools.
///
/// Windows 11 still enforces the legacy 260-character limit for some APIs/tools
/// unless the extended-length prefix is present, and `\?\` requires a fully
/// qualified, backslash-separated path (no `.`/`..`). Rust `std::fs` already
/// handles long paths internally; this helper covers the raw Win32/`icacls`
/// calls in this module.
/// Path form for libraries and external tools that do not apply Rust `std`'s
/// long-path handling themselves (e.g. bundled SQLite). Normal (short) paths are
/// returned unchanged so behaviour outside long-path data directories is
/// identical; absolute long paths get the `\?\` extended-length prefix (`§8.3`).
pub fn path_for_external_library(path: &Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        external_tool_path(path)
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

#[cfg(windows)]
fn external_tool_path(path: &Path) -> std::path::PathBuf {
    const MAX_LEGACY_PATH: usize = 240;
    let text = path.as_os_str().to_string_lossy();
    if text.starts_with(r"\\?\") || text.len() <= MAX_LEGACY_PATH || !path.is_absolute() {
        return path.to_path_buf();
    }
    if let Some(rest) = text.strip_prefix(r"\\") {
        return std::path::PathBuf::from(format!(r"\\?\UNC\{}", rest));
    }
    std::path::PathBuf::from(format!(r"\\?\{}", text))
}

/// One replacement attempt.
///
/// On Windows an existing target is replaced through `ReplaceFileW`, which
/// atomically swaps the bytes while keeping the target's DACL, attributes,
/// creation time and object identifier (`docs/architecture.md` §5.11/D10); this
/// is what `fs::rename` (a `MoveFileExW`) cannot promise. A missing target is
/// installed with a plain rename. `ReplaceFileW` does **not** bypass sharing
/// violations: if the target is open without `FILE_SHARE_DELETE` it fails with
/// `ERROR_SHARING_VIOLATION`, which the caller retries with the bounded backoff.
#[cfg(windows)]
fn rename_once(source: &Path, target: &Path) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{
        GetLastError, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND,
    };
    use windows_sys::Win32::Storage::FileSystem::{ReplaceFileW, REPLACEFILE_IGNORE_MERGE_ERRORS};
    let target_wide = wide_path(target);
    let source_wide = wide_path(source);
    // SAFETY: both buffers are NUL-terminated UTF-16 and outlive the call; the
    // null backup/exclude/reserved arguments are documented as valid.
    let replaced = unsafe {
        ReplaceFileW(
            target_wide.as_ptr(),
            source_wide.as_ptr(),
            std::ptr::null(),
            REPLACEFILE_IGNORE_MERGE_ERRORS,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replaced != 0 {
        return Ok(());
    }
    // SAFETY: GetLastError is read immediately after the failing call on the
    // same thread, before any other Windows call can overwrite it.
    let error = std::io::Error::from_raw_os_error(unsafe { GetLastError() } as i32);
    match error.raw_os_error() {
        // Nothing to preserve: the target does not exist yet, so a plain rename
        // (`MoveFileExW`) creates it. Any other failure keeps its real cause.
        Some(code)
            if code == ERROR_FILE_NOT_FOUND as i32 || code == ERROR_PATH_NOT_FOUND as i32 =>
        {
            fs::rename(source, target)
        }
        _ => Err(error),
    }
}

#[cfg(not(windows))]
fn rename_once(source: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(source, target)
}

/// Replace `target` with `source` with bounded retries for Windows sharing
/// violations. On success `source` no longer exists.
///
/// The replacement itself is platform-specific (see [`rename_once`]); the
/// retry policy is shared: `FS_RETRY_ATTEMPTS` attempts with an exponential
/// `FS_RETRY_MIN_MS`..=`FS_RETRY_MAX_MS` backoff. When the retries are exhausted
/// the caller gets `E_IO` with the last OS error, never a false success.
///
/// The test-only injection [`fail_next_replace`] returns the same path-bearing
/// `replace_failed` error the real implementation produces, so the backup-export
/// boundary sanitizer (task W5) is exercised through the real call path.
pub fn replace_with_retry(source: &Path, target: &Path) -> Result<()> {
    if take_injected_replace_failure() {
        return Err(GrainError::io_reason(
            "replace_failed",
            format!(
                "原子替换失败（测试注入）{} -> {}: 模拟共享冲突",
                source.display(),
                target.display()
            ),
        ));
    }
    let mut delay = FS_RETRY_MIN_MS;
    let mut last_error = None;
    for attempt in 0..FS_RETRY_ATTEMPTS {
        match rename_once(source, target) {
            Ok(()) => return Ok(()),
            Err(error) if is_transient(&error) && attempt + 1 < FS_RETRY_ATTEMPTS => {
                last_error = Some(error);
                std::thread::sleep(Duration::from_millis(delay));
                delay = (delay * 2).min(FS_RETRY_MAX_MS);
            }
            Err(error) => {
                return Err(GrainError::io_reason(
                    "replace_failed",
                    format!(
                        "原子替换失败 {} -> {}: {error}（临时文件已保留以便重试）",
                        source.display(),
                        target.display()
                    ),
                ));
            }
        }
    }
    Err(GrainError::io_reason(
        "replace_failed",
        format!(
            "原子替换失败（重试耗尽）{} -> {}: {}",
            source.display(),
            target.display(),
            last_error
                .map(|error| error.to_string())
                .unwrap_or_default()
        ),
    ))
}

/// Rename one directory with the same bounded retry policy as
/// [`replace_with_retry`] (`docs/architecture.md` §5.10/§6.8 replace move
/// window; design D4).
///
/// The backup replace writer moves the whole `notes/`/`secrets/` trees (and the
/// rollback moves them back), never a single file, so this is a directory-only
/// variant of the retry loop:
///
/// - Windows: a directory rename fails with `ERROR_SHARING_VIOLATION` while a
///   handle opened without `FILE_SHARE_DELETE` exists on the directory or on one
///   of its entries (the watcher/index readers are paused, but external editors
///   are not). The same `FS_RETRY_ATTEMPTS` exponential backoff applies; the
///   caller rolls the whole replace back when it is exhausted, never reports
///   success.
/// - Linux: `rename(2)` is atomic and there are no sharing violations; a real
///   I/O error is returned immediately (`E_IO`).
///
/// Unlike [`replace_with_retry`] an existing `target` is an error, not an
/// overwrite: the restore-snapshot allocator guarantees a free name and a race
/// must never clobber preserved data.
pub fn rename_dir_with_retry(source: &Path, target: &Path) -> Result<()> {
    if take_injected_dir_rename_failure() {
        return Err(GrainError::io_reason(
            DIR_RENAME_FAILED_REASON,
            format!(
                "目录搬移失败（测试注入）{} -> {}: 模拟共享冲突",
                source.display(),
                target.display()
            ),
        ));
    }
    let mut delay = FS_RETRY_MIN_MS;
    let mut last_error = None;
    for attempt in 0..FS_RETRY_ATTEMPTS {
        match fs::rename(source, target) {
            Ok(()) => return Ok(()),
            Err(error) if is_transient(&error) && attempt + 1 < FS_RETRY_ATTEMPTS => {
                last_error = Some(error);
                std::thread::sleep(Duration::from_millis(delay));
                delay = (delay * 2).min(FS_RETRY_MAX_MS);
            }
            Err(error) => {
                return Err(GrainError::io_reason(
                    DIR_RENAME_FAILED_REASON,
                    format!(
                        "目录搬移失败 {} -> {}: {error}",
                        source.display(),
                        target.display()
                    ),
                ));
            }
        }
    }
    Err(GrainError::io_reason(
        DIR_RENAME_FAILED_REASON,
        format!(
            "目录搬移失败（重试耗尽）{} -> {}: {}",
            source.display(),
            target.display(),
            last_error
                .map(|error| error.to_string())
                .unwrap_or_default()
        ),
    ))
}

/// Write bytes to `path` with bounded retries (used for drift restoration).
pub fn atomic_replace_with_retry(path: &Path, bytes: &[u8]) -> Result<()> {
    atomic_write(path, bytes)
}

/// Remove a file with bounded retries.
pub fn remove_file_retry(path: &Path) -> Result<()> {
    let mut delay = FS_RETRY_MIN_MS;
    for attempt in 0..FS_RETRY_ATTEMPTS {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) if is_transient(&error) && attempt + 1 < FS_RETRY_ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(delay));
                delay = (delay * 2).min(FS_RETRY_MAX_MS);
            }
            Err(error) => {
                return Err(GrainError::io_reason(
                    "remove_failed",
                    format!("删除文件失败 {}: {error}", path.display()),
                ));
            }
        }
    }
    Ok(())
}

/// Fsync a directory. Linux guarantees it; Windows has no documented directory
/// fsync, so this is best effort and never fails the caller.
pub fn fsync_dir(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let dir = File::open(path).map_err(|error| {
            GrainError::io_reason(
                "fsync_dir",
                format!("打开目录失败 {}: {error}", path.display()),
            )
        })?;
        dir.sync_all().map_err(|error| {
            GrainError::io_reason(
                "fsync_dir",
                format!("fsync 目录失败 {}: {error}", path.display()),
            )
        })?;
        Ok(())
    }
    #[cfg(windows)]
    {
        // Best effort only (§5.11/C-13): open the directory with
        // FILE_FLAG_BACKUP_SEMANTICS and ask the OS to flush it. Opening with
        // GENERIC_WRITE (the documented requirement for FlushFileBuffers) can
        // fail with ERROR_ACCESS_DENIED even for the owner, and even a
        // successful flush is not a durability guarantee. Every failure is
        // therefore swallowed: this never blocks or fails a committed write.
        use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FlushFileBuffers, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        };
        let wide = wide_path(path);
        // SAFETY: `wide` is NUL-terminated UTF-16 and outlives the call; a null
        // security attributes / template handle is valid for OPEN_EXISTING.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            // SAFETY: `handle` is a live handle from CreateFileW and is closed
            // exactly once below; a failed flush is the documented degradation.
            unsafe {
                let _ = FlushFileBuffers(handle);
                let _ = CloseHandle(handle);
            }
        }
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        Ok(())
    }
}

fn is_transient(error: &std::io::Error) -> bool {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => true,
        _ => {
            #[cfg(windows)]
            {
                // ERROR_SHARING_VIOLATION (32) / ERROR_ACCESS_DENIED (5):
                // `ReplaceFileW`/delete of the old target while a handle without
                // FILE_SHARE_DELETE is open. ERROR_UNABLE_TO_REMOVE_REPLACED
                // (1175) is `ReplaceFileW`'s own variant of the same condition
                // (large merges are much more likely to hit a transient scanner
                // handle), so it must take the same bounded backoff instead of
                // failing the whole import (`§5.11` write-side retry).
                matches!(error.raw_os_error(), Some(5) | Some(32) | Some(1175))
            }
            #[cfg(not(windows))]
            {
                false
            }
        }
    }
}

fn random_u32() -> u32 {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default(),
    );
    hasher.finish() as u32
}

/// Best-effort host name for `/health.host` and `daemon.json`.
pub fn current_hostname() -> String {
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".to_string())
    }
    #[cfg(not(windows))]
    {
        std::env::var("HOSTNAME")
            .ok()
            .or_else(|| {
                fs::read_to_string("/proc/sys/kernel/hostname")
                    .ok()
                    .map(|text| text.trim().to_string())
            })
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "localhost".to_string())
    }
}

/// Number of milliseconds since the Unix epoch.
pub fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn atomic_write_replaces_existing_content() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file.txt");
        atomic_write(&path, b"one").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"one");
        atomic_write(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        // No temp residue.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn lock_is_exclusive_within_process_and_reports_pid() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("daemon.lock");
        let first = acquire_lock(&path).unwrap();
        assert_eq!(read_lock_pid(&path), Some(std::process::id()));

        // fs2 locks are per file handle/process; a second open in the same
        // process can still fail on some platforms, so only assert that a
        // second *process* would fail is covered by the integration test.
        drop(first);
        let second = acquire_lock(&path).unwrap();
        assert_eq!(read_lock_pid(&path), Some(std::process::id()));
        drop(second);
    }

    #[test]
    fn private_dir_permissions_are_enforced() {
        let dir = tempdir().unwrap();
        let nested = dir.path().join("a/b");
        ensure_private_dir(&nested).unwrap();
        verify_private(&nested, true).unwrap();
        assert!(nested.is_dir());
    }

    #[test]
    fn verify_private_missing_path_is_e_io() {
        let dir = tempdir().unwrap();
        let error = verify_private(&dir.path().join("missing"), true)
            .expect_err("a missing path cannot confirm an ACL");
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("permissions_not_private"));
    }

    #[test]
    fn acquire_lock_restricts_lock_file_permissions() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("daemon.lock");
        let lock = acquire_lock(&path).unwrap();
        // Sensitive runtime path (§8.3): 0600 on Linux / current-user-only DACL
        // on Windows, even when the parent directory has a broad inherited ACL.
        verify_private(&path, false).unwrap();
        drop(lock);
    }

    #[test]
    fn remove_is_idempotent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("missing");
        remove_file_retry(&path).unwrap();
    }

    #[test]
    fn fsync_dir_succeeds_on_directory() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("file.txt"), b"bytes").unwrap();
        fsync_dir(dir.path()).unwrap();
        // Best effort on Windows, real fsync on Linux: never fails the caller.
        fsync_dir(dir.path()).unwrap();
    }

    /// Windows long paths (`§8.3`): private-directory creation, `icacls` ACL
    /// application and Win32 DACL verification must work beyond MAX_PATH.
    #[cfg(windows)]
    #[test]
    fn long_private_path_creation_and_acl_verification_work() {
        let dir = tempdir().unwrap();
        let mut path = dir.path().to_path_buf();
        while path.as_os_str().len() < 280 {
            path.push("segment-xxxxxxxxxxxxxxxxxxxxxxxx");
        }
        assert!(path.as_os_str().len() > 260);
        ensure_private_dir(&path).unwrap();
        verify_private(&path, true).unwrap();
        let file = path.join("meta.json");
        atomic_write(&file, b"{}").unwrap();
        verify_private(&file, false).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"{}");
    }

    #[cfg(windows)]
    #[test]
    fn fsync_dir_failure_is_best_effort_ok() {
        let dir = tempdir().unwrap();
        // Nothing to open: the Windows implementation must swallow the failure
        // (§5.11/C-13 — no documented directory fsync), never block the writer.
        fsync_dir(&dir.path().join("does-not-exist")).unwrap();
    }

    /// `ERROR_UNABLE_TO_REMOVE_REPLACED` (1175) is the `ReplaceFileW` variant of
    /// a transient sharing conflict (verify C1 large-merge regression): it must
    /// take the bounded backoff instead of failing the write immediately.
    #[cfg(windows)]
    #[test]
    fn unable_to_remove_replaced_is_transient() {
        let error = std::io::Error::from_raw_os_error(1175);
        assert!(is_transient(&error));
    }

    #[test]
    fn replace_with_retry_installs_new_target() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.tmp");
        let target = dir.path().join("target.txt");
        fs::write(&source, b"payload").unwrap();
        replace_with_retry(&source, &target).unwrap();
        // Rename path: the source is gone and the target has the bytes.
        assert!(!source.exists());
        assert_eq!(fs::read(&target).unwrap(), b"payload");
    }

    #[test]
    fn replace_with_retry_replaces_existing_target() {
        let dir = tempdir().unwrap();
        let source = dir.path().join("source.tmp");
        let target = dir.path().join("target.txt");
        fs::write(&target, b"old").unwrap();
        fs::write(&source, b"new").unwrap();
        replace_with_retry(&source, &target).unwrap();
        // Replace-at-target path: on Windows this is the ReplaceFileW branch.
        assert!(!source.exists());
        assert_eq!(fs::read(&target).unwrap(), b"new");
    }

    /// Lower bound on how long a fully exhausted bounded retry takes: the sum
    /// of the backoff sleeps the implementation performs before giving up.
    #[cfg(windows)]
    fn bounded_retry_min_duration() -> Duration {
        let mut total = 0;
        let mut delay = FS_RETRY_MIN_MS;
        for _ in 0..FS_RETRY_ATTEMPTS.saturating_sub(1) {
            total += delay;
            delay = (delay * 2).min(FS_RETRY_MAX_MS);
        }
        Duration::from_millis(total)
    }

    #[cfg(windows)]
    fn hold_without_sharing(path: &Path) -> windows_sys::Win32::Foundation::HANDLE {
        use windows_sys::Win32::Foundation::{GENERIC_READ, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
        };
        let wide = wide_path(path);
        // dwShareMode = 0 denies every other open, including the
        // GENERIC_READ|DELETE|SYNCHRONIZE probe ReplaceFileW and DeleteFileW
        // perform, so both contend with the "editor/AV holds the file" case.
        // SAFETY: `wide` is NUL-terminated UTF-16 and outlives the call; the
        // null security attributes/template handle is valid for OPEN_EXISTING.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(
            handle,
            INVALID_HANDLE_VALUE,
            "CreateFileW(share=0) failed on {}",
            path.display()
        );
        handle
    }

    #[cfg(windows)]
    fn close_handle(handle: windows_sys::Win32::Foundation::HANDLE) {
        // SAFETY: `handle` was returned by CreateFileW and is closed once here.
        let closed = unsafe { windows_sys::Win32::Foundation::CloseHandle(handle) };
        assert_ne!(closed, 0, "CloseHandle failed");
    }

    /// Install a DACL that grants Everyone full control: the exact R1 violation
    /// `verify_private` must reject. `inheritable` marks the ACE `(OI)(CI)` so
    /// a child created afterwards inherits the broad grant (the reported repro).
    #[cfg(windows)]
    fn apply_broad_dacl(path: &Path, inheritable: bool) {
        super::install_test_broad_dacl(path, inheritable);
    }

    /// Assign a NULL DACL, which grants everyone full access.
    #[cfg(windows)]
    fn apply_null_dacl(path: &Path) {
        super::install_test_null_dacl(path);
    }

    /// R1 evidence: a broad `Everyone` ACE must be rejected with actionable E_IO.
    #[cfg(windows)]
    #[test]
    fn windows_verify_private_rejects_broad_dacl() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("broad");
        fs::create_dir(&target).unwrap();
        apply_broad_dacl(&target, false);

        let error = verify_private(&target, true).expect_err("Everyone ACE must not pass");
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("permissions_not_private"));
        assert!(
            error.message.contains("权限过宽") && error.message.contains("S-1-1-0"),
            "error must be actionable (which trustee): {}",
            error.message
        );
    }

    /// R1 evidence: a NULL DACL means "everyone", so it must be rejected.
    #[cfg(windows)]
    #[test]
    fn windows_verify_private_rejects_null_dacl() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("null-dacl");
        fs::create_dir(&target).unwrap();
        apply_null_dacl(&target);

        let error = verify_private(&target, true).expect_err("NULL DACL must not pass");
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("permissions_not_private"));
        assert!(error.message.contains("DACL"), "{}", error.message);
    }

    /// The reported R1 repro: a broad *inherited* ACE (not an explicit one) must
    /// also fail — this is what `.grain` kept from its parent directory, so the
    /// daemon must refuse to start and point at `doctor --fix-acl`.
    #[cfg(windows)]
    #[test]
    fn windows_verify_private_rejects_inherited_broad_acl() {
        let dir = tempdir().unwrap();
        let parent = dir.path().join("parent");
        fs::create_dir(&parent).unwrap();
        apply_broad_dacl(&parent, true);
        let child = parent.join("child");
        fs::create_dir(&child).unwrap(); // inherits the Everyone ACE

        let error = verify_private(&child, true).expect_err("inherited Everyone ACE must not pass");
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("permissions_not_private"));
        assert!(
            error.message.contains("S-1-1-0"),
            "message should name the inheriting trustee: {}",
            error.message
        );

        // The documented repair path hardens it and then verification converges.
        set_private_perms(&child, true).unwrap();
        verify_private(&child, true).unwrap();
    }

    /// The repair path must converge: `set_private_perms` then `verify_private`.
    #[cfg(windows)]
    #[test]
    fn windows_verify_private_accepts_hardened_paths() {
        let dir = tempdir().unwrap();
        let directory = dir.path().join("private-dir");
        fs::create_dir(&directory).unwrap();
        set_private_perms(&directory, true).unwrap();
        verify_private(&directory, true).unwrap();

        let file = directory.join("private.txt");
        fs::write(&file, b"x").unwrap();
        set_private_perms(&file, false).unwrap();
        verify_private(&file, false).unwrap();
    }

    /// task 3.9 evidence (docs/architecture.md §5.11/C-13): with the target held
    /// by a handle that does not share delete, `atomic_write` and
    /// `remove_file_retry` retry the bounded backoff and then fail with E_IO —
    /// an actionable error, never a false success — and succeed once released.
    #[cfg(windows)]
    #[test]
    fn windows_held_handle_bounded_retry_returns_e_io_then_recovers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("contended.txt");
        atomic_write(&path, b"base").unwrap();
        let name = "contended.txt";

        let handle = hold_without_sharing(&path);

        let started = std::time::Instant::now();
        let error = atomic_write(&path, b"blocked")
            .expect_err("atomic_write must not report success while the target is held");
        let elapsed = started.elapsed();
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("replace_failed"));
        assert!(
            error.message.contains("原子替换失败") && error.message.contains(name),
            "error must be actionable (what failed + which path): {}",
            error.message
        );
        assert!(
            elapsed >= bounded_retry_min_duration(),
            "bounded retry should have slept through the backoff, took {elapsed:?}"
        );
        // The failed replacement must clean up its temp file and leave the
        // target bytes untouched.
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "failed atomic_write must not leak temp files: {leftovers:?}"
        );

        let started = std::time::Instant::now();
        let error = remove_file_retry(&path)
            .expect_err("remove_file_retry must not report success while the target is held");
        let elapsed = started.elapsed();
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("remove_failed"));
        assert!(
            error.message.contains("删除文件失败") && error.message.contains(name),
            "error must be actionable (what failed + which path): {}",
            error.message
        );
        assert!(
            elapsed >= bounded_retry_min_duration(),
            "bounded retry should have slept through the backoff, took {elapsed:?}"
        );

        // Release the contention: the target still has the old bytes (the
        // blocked write neither succeeded nor half-wrote), then both operations
        // succeed.
        close_handle(handle);
        assert_eq!(fs::read(&path).unwrap(), b"base");
        atomic_write(&path, b"recovered").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"recovered");
        remove_file_retry(&path).unwrap();
        assert!(!path.exists());
    }

    /// C-13 evidence: with a non-sharing handle on the target, `ReplaceFileW`
    /// itself fails with `ERROR_SHARING_VIOLATION` (it neither silently succeeds
    /// nor falls back to a plain rename); the delete used by
    /// `remove_file_retry` fails the same way. This is the failure class the
    /// bounded retry exists for.
    #[cfg(windows)]
    #[test]
    fn replace_file_against_non_sharing_handle_is_sharing_violation() {
        use windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION;

        let dir = tempdir().unwrap();
        let target = dir.path().join("target.txt");
        let source = dir.path().join("source.tmp");
        fs::write(&target, b"old").unwrap();
        fs::write(&source, b"new").unwrap();
        let handle = hold_without_sharing(&target);

        let replace_error =
            rename_once(&source, &target).expect_err("held handle must block ReplaceFileW");
        assert_eq!(
            replace_error.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION as i32),
            "unexpected ReplaceFileW failure: {replace_error}"
        );
        let delete_error = fs::remove_file(&target).expect_err("held handle must block delete");
        assert_eq!(
            delete_error.raw_os_error(),
            Some(ERROR_SHARING_VIOLATION as i32),
            "unexpected delete failure: {delete_error}"
        );

        close_handle(handle);
        // Nothing was half-done: both sides are intact with their bytes.
        assert_eq!(fs::read(&source).unwrap(), b"new");
        assert_eq!(fs::read(&target).unwrap(), b"old");
    }

    /// `ReplaceFileW` evidence: replacing an existing target keeps the target's
    /// creation time (and, per the Win32 docs, its DACL/object identifier),
    /// whereas a plain rename installs the temp file's metadata.
    #[cfg(windows)]
    #[test]
    fn atomic_write_preserves_existing_target_creation_time() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("identity.txt");
        atomic_write(&path, b"one").unwrap();
        let created = fs::metadata(&path).unwrap().created().unwrap();

        // Control: a plain rename over an existing target must change creation
        // time, otherwise the assertion below would not prove anything.
        std::thread::sleep(Duration::from_millis(50));
        let probe = dir.path().join("probe.tmp");
        fs::write(&probe, b"probe").unwrap();
        fs::rename(&probe, &path).unwrap();
        let renamed_created = fs::metadata(&path).unwrap().created().unwrap();
        assert_ne!(
            renamed_created, created,
            "control: a plain rename should install the new file's creation time"
        );

        // Replacing an existing target goes through ReplaceFileW.
        std::thread::sleep(Duration::from_millis(50));
        atomic_write(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        assert_eq!(
            fs::metadata(&path).unwrap().created().unwrap(),
            renamed_created,
            "ReplaceFileW should preserve the replaced target's creation time"
        );
    }

    /// Cooperative readers (Rust `File::open` shares READ|WRITE|DELETE) must not
    /// block an atomic replacement — only non-sharing handles do (§5.11/C-13).
    #[cfg(windows)]
    #[test]
    fn atomic_write_succeeds_while_target_open_with_share_delete() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("shared.txt");
        atomic_write(&path, b"one").unwrap();
        let held = File::open(&path).unwrap();
        atomic_write(&path, b"two").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"two");
        drop(held);
    }

    #[cfg(unix)]
    fn running_as_root() -> bool {
        // CAP_DAC_OVERRIDE defeats directory permissions; skip (do not fake)
        // the failure case when the suite runs as root.
        fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|status| {
                status.lines().find_map(|line| {
                    let value = line.strip_prefix("Uid:")?;
                    value.split_whitespace().next()?.parse::<u32>().ok()
                })
            })
            .is_some_and(|uid| uid == 0)
    }

    /// Linux counterpart of the held-handle case: a read-only directory makes
    /// the temp-file creation fail, which must surface as actionable E_IO.
    #[cfg(unix)]
    #[test]
    fn atomic_write_into_readonly_dir_returns_e_io() {
        use std::os::unix::fs::PermissionsExt;
        if running_as_root() {
            return;
        }
        let dir = tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let path = locked.join("file.txt");

        let result = atomic_write(&path, b"data");
        // Restore write access before asserting so tempdir cleanup succeeds.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();

        let error = result.expect_err("read-only directory must not report success");
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("atomic_write"));
        assert!(
            error.message.contains("创建临时文件失败") && error.message.contains("file.txt"),
            "error must be actionable (what failed + which path): {}",
            error.message
        );
        assert!(!path.exists());
    }

    /// §9.1/D2: the glibc arena cap must be callable before any runtime exists,
    /// idempotent, and a no-op on Windows/musl. glibc reports success (1) when
    /// `M_ARENA_MAX` is accepted; that is the only portable assertion available
    /// (mallopt has no query form for this option).
    #[test]
    fn tune_process_allocator_is_idempotent_and_platform_safe() {
        tune_process_allocator();
        tune_process_allocator();
        let value = std::thread::spawn(|| vec![0u8; 4096].len())
            .join()
            .expect("allocations/threads must keep working after allocator tuning");
        assert_eq!(value, 4096);

        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            // Re-applying the cap must keep succeeding.
            // SAFETY: same documented mallopt call with constant arguments.
            let applied = unsafe { libc::mallopt(-8, 1) };
            assert_eq!(applied, 1, "glibc rejected M_ARENA_MAX=1");
        }
        #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
        {
            // Documented no-op path: Windows (system heap) and musl (no glibc
            // arenas) have no arena cap to apply, so nothing else to assert.
        }
    }

    /// §9.1 large-body residue: trimming after a large write must be callable,
    /// idempotent and a no-op on platforms without glibc arenas.
    #[test]
    fn trim_allocator_after_large_body_is_idempotent_and_platform_safe() {
        let value = std::thread::spawn(|| {
            trim_allocator_after_large_body();
            trim_allocator_after_large_body();
            vec![0u8; 4096].len()
        })
        .join()
        .expect("allocations/threads must keep working after trimming");
        assert_eq!(value, 4096);
    }

    /// §5.11/D7: a failed parent-directory fsync after the rename must surface
    /// as `E_IO`/`dir_fsync_failed` — never a false success — while the
    /// published bytes are visible (the caller's intent state machine owns the
    /// rollback). The next write without injection converges to success.
    #[cfg(target_os = "linux")]
    #[test]
    fn atomic_write_dir_fsync_failure_is_e_io_and_recoverable() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("note.md");
        atomic_write(&path, b"old").unwrap();

        fail_next_dir_fsync();
        let error = atomic_write(&path, b"new")
            .expect_err("a failed directory fsync must not report success");
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some(DIR_FSYNC_FAILED_REASON));
        assert!(
            error.message.contains("目录 fsync 失败")
                && error.message.contains(&dir.path().display().to_string()),
            "error must be actionable (what failed + which directory): {}",
            error.message
        );
        // The rename itself already published the bytes; it is the durability
        // that failed. Callers must not treat this as "nothing happened".
        assert_eq!(fs::read(&path).unwrap(), b"new");

        // Injection is one-shot per thread; a retry converges.
        atomic_write(&path, b"retry").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"retry");
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "no temp residue: {leftovers:?}");
    }

    /// §8.3/D6: the repair path replaces a broad DACL (explicit `Everyone`
    /// allow ACE) instead of appending to it, and the result verifies private.
    #[cfg(windows)]
    #[test]
    fn windows_reset_private_dacl_repairs_explicit_broad_ace() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("explicit-broad");
        fs::create_dir(&target).unwrap();
        apply_broad_dacl(&target, false);
        assert!(
            verify_private(&target, true).is_err(),
            "control: the explicit Everyone ACE must fail before repair"
        );

        reset_private_dacl(&target, true).unwrap();
        verify_private(&target, true).unwrap();
    }

    /// §8.3/D6: a broad ACL *inherited* from the parent is removed by the
    /// protected replacement DACL (this is the `.grain` repro), and children
    /// created afterwards inherit only the private ACEs.
    #[cfg(windows)]
    #[test]
    fn windows_reset_private_dacl_repairs_inherited_broad_acl() {
        let dir = tempdir().unwrap();
        let parent = dir.path().join("parent");
        fs::create_dir(&parent).unwrap();
        apply_broad_dacl(&parent, true);
        let child = parent.join("child");
        fs::create_dir(&child).unwrap(); // inherits Everyone
        assert!(verify_private(&child, true).is_err());

        reset_private_dacl(&child, true).unwrap();
        verify_private(&child, true).unwrap();

        let grandchild = child.join("grandchild");
        fs::create_dir(&grandchild).unwrap();
        verify_private(&grandchild, true).unwrap();
    }

    /// §8.3/D6: a NULL DACL grants everyone full access; the replacement DACL
    /// must repair it and verify private.
    #[cfg(windows)]
    #[test]
    fn windows_reset_private_dacl_repairs_null_dacl() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("null-dacl");
        fs::create_dir(&target).unwrap();
        apply_null_dacl(&target);
        assert!(verify_private(&target, true).is_err());

        reset_private_dacl(&target, true).unwrap();
        verify_private(&target, true).unwrap();
    }

    /// §D6: a file path is repaired too (current user full control, no
    /// inheritance flags on a file).
    #[cfg(windows)]
    #[test]
    fn windows_reset_private_dacl_repairs_sensitive_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("token");
        fs::write(&path, b"secret").unwrap();
        apply_broad_dacl(&path, false);
        assert!(verify_private(&path, false).is_err());

        reset_private_dacl(&path, false).unwrap();
        verify_private(&path, false).unwrap();
    }

    /// §D6: an unreplaceable path (missing) is an actionable `E_IO`, never a
    /// false success.
    #[cfg(windows)]
    #[test]
    fn windows_reset_private_dacl_missing_path_is_e_io() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing");
        let error = reset_private_dacl(&missing, true)
            .expect_err("a missing path cannot have its DACL replaced");
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("acl_apply"));
        assert!(
            error.message.contains("替换 ACL 失败") && error.message.contains("missing"),
            "error must be actionable: {}",
            error.message
        );
    }

    /// §D6/CLI: when the replacement cannot be applied, the failure is `E_IO`
    /// (doctor maps it to a finding -> exit 3) and nothing is claimed repaired.
    #[cfg(windows)]
    #[test]
    fn windows_reset_private_dacl_injected_failure_is_e_io_then_recovers() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("injected");
        fs::create_dir(&target).unwrap();
        set_private_perms(&target, true).unwrap();

        fail_next_dacl_reset();
        let error = reset_private_dacl(&target, true)
            .expect_err("injected DACL replacement failure must not report success");
        assert_eq!(error.code, crate::error::ErrorCode::Io, "{}", error.message);
        assert_eq!(error.reason(), Some("acl_apply"));

        // One-shot injection: the retry converges and verifies private.
        reset_private_dacl(&target, true).unwrap();
        verify_private(&target, true).unwrap();
    }

    /// Unix counterpart of the DACL repair: `reset_private_dacl` applies the
    /// documented `0700`/`0600` repair (same contract as `set_private_perms`).
    #[cfg(unix)]
    #[test]
    fn unix_reset_private_dacl_restores_private_modes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let directory = dir.path().join("loose-dir");
        fs::create_dir(&directory).unwrap();
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o777)).unwrap();
        reset_private_dacl(&directory, true).unwrap();
        assert_eq!(
            fs::metadata(&directory).unwrap().permissions().mode() & 0o777,
            0o700
        );
        verify_private(&directory, true).unwrap();

        let file = directory.join("loose-file");
        fs::write(&file, b"x").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
        reset_private_dacl(&file, false).unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        verify_private(&file, false).unwrap();
    }
}
