//! Child-process tree control for external tools (`docs/architecture.md` §6.7).
//!
//! Git can spawn `ssh`, a pager or helpers; killing only the direct child leaves
//! grandchildren behind that keep `wait` blocked. Every external tool the sync
//! backend runs is therefore created as a *tree*:
//!
//! - **Windows**: `CreateProcess` runs with `CREATE_SUSPENDED`, the process is
//!   assigned to a `KILL_ON_JOB_CLOSE` Job Object and its primary thread is then
//!   resumed. If job assignment fails (an environment where nested jobs are not
//!   permitted), the child is still resumed and the timeout path falls back to
//!   enumerating the process tree with ToolHelp and terminating descendants.
//!   Closing the Job Object handle kills any remaining descendant (a git-spawned
//!   helper that outlived the parent cannot leak).
//! - **Linux**: the child starts in a fresh process group (`setpgid(0,0)`) and a
//!   timeout kills the whole group (`kill(-pgid, SIGKILL)`).
//!
//! This module is deliberately the only place with `unsafe` OS calls; each one
//! has a safety comment and is covered by the `sync` kill-tree tests.

use std::io;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus};

#[cfg(windows)]
use windows_sys::Win32::Foundation::HANDLE;

/// A spawned child plus the platform bookkeeping required to kill its tree.
pub struct TreeProcess {
    child: Child,
    #[cfg(windows)]
    job: HANDLE,
    #[cfg(unix)]
    pid: i32,
}

impl std::fmt::Debug for TreeProcess {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TreeProcess")
            .field("id", &self.id())
            .finish()
    }
}

impl TreeProcess {
    /// Spawn `command` as a killable process tree.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        #[cfg(windows)]
        {
            Self::spawn_windows(command)
        }
        #[cfg(unix)]
        {
            Self::spawn_unix(command)
        }
        #[cfg(not(any(windows, unix)))]
        {
            let child = command.spawn()?;
            Ok(Self { child })
        }
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    pub fn stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    pub fn stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        self.child.wait()
    }

    /// Terminate the direct child *and* every descendant.
    ///
    /// Best effort: the caller still reaps the child with [`Self::wait`], so a
    /// failed kill can never leave a zombie or hide the exit status.
    pub fn kill_tree(&mut self) {
        #[cfg(windows)]
        {
            self.kill_tree_windows();
        }
        #[cfg(unix)]
        {
            self.kill_tree_unix();
        }
        #[cfg(not(any(windows, unix)))]
        {
            let _ = self.child.kill();
        }
        // A direct kill is always attempted as a last resort; it is a no-op when
        // the tree kill already terminated the child.
        let _ = self.child.kill();
    }
}

#[cfg(unix)]
impl TreeProcess {
    fn spawn_unix(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt;
        // SAFETY: `setpgid(0, 0)` only changes the process group of the child
        // between fork and exec. It takes no pointers, cannot fail in a way that
        // matters here (the child keeps the parent's group if it does), and the
        // closure must be async-signal-safe: it only calls libc.
        unsafe {
            command.pre_exec(|| {
                if libc::setpgid(0, 0) != 0 {
                    // Not fatal: the parent still kills the direct child.
                    return Ok(());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        let pid = child.id() as i32;
        Ok(Self { child, pid })
    }

    fn kill_tree_unix(&mut self) {
        // SAFETY: `kill(2)` with a negated pid signals the process group led by
        // the child (set up in `pre_exec`). A stale/empty group is reported as
        // ESRCH which is ignored, exactly like the direct-child fallback below.
        unsafe {
            let group = -self.pid;
            let _ = libc::kill(group, libc::SIGKILL);
        }
    }
}

impl Drop for TreeProcess {
    fn drop(&mut self) {
        #[cfg(windows)]
        {
            if !self.job.is_null() {
                // Closing a KILL_ON_JOB_CLOSE job terminates every remaining
                // member: a helper that outlived its parent cannot leak.
                // SAFETY: `self.job` is a live handle created by
                // `CreateJobObjectW` in `spawn_windows` and closed exactly once
                // here (zeroed afterwards).
                unsafe {
                    windows_sys::Win32::Foundation::CloseHandle(self.job);
                }
                self.job = std::ptr::null_mut();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Liveness probe (test/acceptance evidence for "no residual children")
// ---------------------------------------------------------------------------

/// True when a process with `pid` is still running.
///
/// Used by the kill-tree tests to prove that a descendant is really gone after a
/// timeout, not merely that the direct child exited.
pub fn process_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        process_alive_windows(pid)
    }
    #[cfg(unix)]
    {
        // SAFETY: signal 0 performs existence/permission checking only; it does
        // not deliver a signal and takes no pointers.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
        false
    }
}

// ---------------------------------------------------------------------------
// Windows implementation
// ---------------------------------------------------------------------------

#[cfg(windows)]
impl TreeProcess {
    fn spawn_windows(command: &mut Command) -> io::Result<Self> {
        use std::os::windows::process::CommandExt as _;
        use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

        command.creation_flags(CREATE_SUSPENDED | CREATE_NO_WINDOW);
        let child = command.spawn()?;
        let pid = child.id();
        let job = create_kill_on_close_job().unwrap_or(std::ptr::null_mut());
        let mut assigned = false;
        if !job.is_null() {
            assigned = assign_to_job(job, pid);
        }
        if !assigned {
            // Degraded path (§6.7 "assign 前已 fork 孙进程"): the timeout path
            // enumerates descendants with ToolHelp instead of relying on the job.
            if !job.is_null() {
                // SAFETY: live handle created above; closed only here.
                unsafe { windows_sys::Win32::Foundation::CloseHandle(job) };
            }
            let mut process = Self {
                child,
                job: std::ptr::null_mut(),
            };
            if let Err(error) = resume_primary_thread(pid) {
                let _ = process.child.kill();
                let _ = process.child.wait();
                return Err(error);
            }
            return Ok(process);
        }
        let mut process = Self { child, job };
        if let Err(error) = resume_primary_thread(pid) {
            process.kill_tree_windows();
            let _ = process.child.wait();
            return Err(error);
        }
        Ok(process)
    }

    fn kill_tree_windows(&mut self) {
        if !self.job.is_null() {
            // SAFETY: live Job Object handle owned by this TreeProcess.
            unsafe {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(self.job, 1);
            }
        }
        // Also enumerate descendants: covers the degraded (no job) path and any
        // helper created before the assignment took effect.
        kill_descendants_toolhelp(self.id());
    }
}

#[cfg(windows)]
fn create_kill_on_close_job() -> Option<HANDLE> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    // SAFETY: no security attributes and no name; the returned handle is a live
    // Job Object owned by the caller (0/failure is checked).
    let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if job.is_null() {
        return None;
    }
    // SAFETY: the struct is plain-old-data and zeroed before use; only the
    // documented `LimitFlags` field is set.
    let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    let size = std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32;
    // SAFETY: `info` outlives the call and `size` is its exact size.
    let ok = unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            std::ptr::addr_of!(info).cast(),
            size,
        )
    };
    if ok == 0 {
        // SAFETY: the handle is still owned here and not used afterwards.
        unsafe { CloseHandle(job) };
        return None;
    }
    Some(job)
}

#[cfg(windows)]
fn assign_to_job(job: HANDLE, pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_QUOTA, PROCESS_TERMINATE,
    };

    // SAFETY: plain Win32 call; the returned handle (if any) is closed below.
    let process = unsafe {
        OpenProcess(
            PROCESS_SET_QUOTA | PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if process.is_null() {
        return false;
    }
    // SAFETY: both handles are live; neither is consumed by the call.
    let assigned = unsafe { AssignProcessToJobObject(job, process) } != 0;
    // SAFETY: handle opened above and no longer needed.
    unsafe { CloseHandle(process) };
    assigned
}

#[cfg(windows)]
fn resume_primary_thread(pid: u32) -> io::Result<()> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    // SAFETY: snapshot creation with a documented flag; the handle is checked and
    // closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
    let mut resumed = false;
    // SAFETY: `entry` is initialized with a valid `dwSize`; iteration follows the
    // documented First/Next protocol and every opened thread handle is closed.
    unsafe {
        if Thread32First(snapshot, &mut entry) != 0 {
            loop {
                if entry.th32OwnerProcessID == pid {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                    if !thread.is_null() {
                        resumed = ResumeThread(thread) != u32::MAX;
                        CloseHandle(thread);
                        if resumed {
                            break;
                        }
                    }
                }
                if Thread32Next(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    if resumed {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "无法恢复挂起的 git 子进程主线程（pid {pid}）"
        )))
    }
}

#[cfg(windows)]
fn kill_descendants_toolhelp(root: u32) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    // SAFETY: documented snapshot call; handle checked and closed below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return;
    }
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // Snapshot the parent links once, then terminate every descendant
    // bottom-up (deepest first) so a mid-tree kill cannot orphan grandchildren
    // into a reparented process we never see.
    let mut processes: Vec<(u32, u32)> = Vec::new();
    // SAFETY: `entry` has a valid `dwSize`; First/Next protocol as documented.
    unsafe {
        if Process32FirstW(snapshot, &mut entry) != 0 {
            loop {
                processes.push((entry.th32ProcessID, entry.th32ParentProcessID));
                if Process32NextW(snapshot, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snapshot);
    }
    let mut to_kill: Vec<u32> = Vec::new();
    let mut frontier = vec![root];
    while let Some(parent) = frontier.pop() {
        for (pid, ppid) in &processes {
            if *ppid == parent && *pid != root && !to_kill.contains(pid) {
                to_kill.push(*pid);
                frontier.push(*pid);
            }
        }
    }
    for pid in to_kill.into_iter().rev() {
        // SAFETY: plain Win32 calls; the process handle (if opened) is closed.
        unsafe {
            let process = OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if !process.is_null() {
                TerminateProcess(process, 1);
                CloseHandle(process);
            }
        }
    }
}

#[cfg(windows)]
fn process_alive_windows(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: plain Win32 calls; the handle (if any) is closed before returning.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut exit_code: u32 = 0;
        let ok = GetExitCodeProcess(process, &mut exit_code);
        CloseHandle(process);
        ok != 0 && exit_code == STILL_ACTIVE as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Spawn a real long-lived child and verify the direct process is reaped by
    /// the tree kill (the descendant assertions live in `sync`'s tests, where a
    /// "fake git" script records the grandchild pid).
    #[test]
    fn spawn_and_kill_tree_reaps_the_child() {
        let mut command = if cfg!(windows) {
            let mut command = Command::new("cmd");
            command.args(["/c", "ping -n 30 127.0.0.1 >NUL"]);
            command
        } else {
            let mut command = Command::new("sh");
            command.args(["-c", "sleep 30"]);
            command
        };
        command.stdout(std::process::Stdio::null());
        command.stderr(std::process::Stdio::null());
        let mut process = TreeProcess::spawn(&mut command).expect("spawn");
        let pid = process.id();
        assert!(process_alive(pid));
        process.kill_tree();
        let status = process.wait().expect("wait");
        assert!(!status.success(), "tree kill must not report success");
        // The child is reaped by `wait`; the pid must no longer exist.
        for _ in 0..100 {
            if !process_alive(pid) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("direct child {pid} still alive after tree kill");
    }
}
