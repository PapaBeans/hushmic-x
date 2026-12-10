//! Subprocess lifetime management and forceful cancellation across platforms.
//!
//! Ensures worker-owned helper binaries (such as `ffmpeg` and `ffprobe`) are
//! terminated cleanly when cancelled or when the parent/guard exits, breaking any
//! blocking pipe read immediately.

use std::process::{Child, Command};
use std::sync::{Arc, Mutex};

pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Configure a command to run silently in the background without creating a console window.
pub fn configure_background(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::process::Child;

    #[repr(C)]
    struct BasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct ExtendedLimitInformation {
        basic_limit_information: BasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *mut c_void, name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            job: *mut c_void,
            class: i32,
            info: *const c_void,
            size: u32,
        ) -> i32;
        fn AssignProcessToJobObject(job: *mut c_void, process: *mut c_void) -> i32;
        fn TerminateJobObject(job: *mut c_void, exit_code: u32) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    /// Best-effort per-child Windows Job Object: closing it when dropped terminates
    /// the child process tree automatically.
    pub struct ChildLifetime(*mut c_void);

    // SAFETY: Win32 Job Object handles may be transferred across and closed from any thread.
    unsafe impl Send for ChildLifetime {}

    impl ChildLifetime {
        /// Assign `child` to a dedicated Job Object configured with `KILL_ON_JOB_CLOSE`.
        pub fn for_child(child: &Child) -> Option<Self> {
            const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
            const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
            unsafe {
                let job = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
                if job.is_null() {
                    return None;
                }
                let mut limits = ExtendedLimitInformation {
                    basic_limit_information: BasicLimitInformation {
                        per_process_user_time_limit: 0,
                        per_job_user_time_limit: 0,
                        limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                        minimum_working_set_size: 0,
                        maximum_working_set_size: 0,
                        active_process_limit: 0,
                        affinity: 0,
                        priority_class: 0,
                        scheduling_class: 0,
                    },
                    io_info: IoCounters {
                        read_operation_count: 0,
                        write_operation_count: 0,
                        other_operation_count: 0,
                        read_transfer_count: 0,
                        write_transfer_count: 0,
                        other_transfer_count: 0,
                    },
                    process_memory_limit: 0,
                    job_memory_limit: 0,
                    peak_process_memory_used: 0,
                    peak_job_memory_used: 0,
                };
                let configured = SetInformationJobObject(
                    job,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&mut limits as *mut ExtendedLimitInformation).cast(),
                    std::mem::size_of::<ExtendedLimitInformation>() as u32,
                ) != 0;
                let assigned = configured
                    && AssignProcessToJobObject(job, child.as_raw_handle() as *mut c_void) != 0;
                if assigned {
                    Some(Self(job))
                } else {
                    let _ = CloseHandle(job);
                    None
                }
            }
        }

        /// Forcefully terminate every process inside this Job Object.
        pub fn terminate(&self) {
            unsafe {
                let _ = TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for ChildLifetime {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::process::Child;

    /// Best-effort per-child handle storing the child PID for out-of-band termination.
    pub struct ChildLifetime {
        pid: i32,
    }

    impl ChildLifetime {
        /// Capture `child`'s PID for cancellation and drop cleanup.
        pub fn for_child(child: &Child) -> Option<Self> {
            i32::try_from(child.id()).ok().map(|pid| Self { pid })
        }

        /// Forcefully kill the child process with `SIGKILL`.
        pub fn terminate(&self) {
            if self.pid > 0 {
                unsafe {
                    let _ = libc::kill(self.pid, libc::SIGKILL);
                }
            }
        }
    }

    impl Drop for ChildLifetime {
        fn drop(&mut self) {
            self.terminate();
        }
    }
}

pub use platform::ChildLifetime;

#[derive(Default)]
struct ChildKillerState {
    cancelled: bool,
    child_pid: Option<u32>,
    job: Option<ChildLifetime>,
}

/// Thread-safe handle allowing a UI/control thread to abort a blocking subprocess
/// immediately while another worker thread is reading from its stdout/stderr pipe.
#[derive(Clone, Default)]
pub struct ChildKiller {
    state: Arc<Mutex<ChildKillerState>>,
}

impl ChildKiller {
    /// Create a fresh uncancelled kill handle.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a spawned `Child`. If already cancelled before attach runs, kills `child`
    /// immediately and records its PID.
    pub fn attach(&self, child: &mut Child) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let pid = child.id();
        if guard.cancelled {
            let _ = child.kill();
            guard.child_pid = Some(pid);
            guard.job = None;
            return;
        }
        guard.child_pid = Some(pid);
        guard.job = ChildLifetime::for_child(child);
    }

    /// Disarm the lifetime guard after the child has cleanly exited.
    pub fn detach(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.child_pid = None;
        guard.job = None;
    }

    /// Mark cancelled and immediately terminate any attached child/Job Object.
    pub fn terminate(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancelled = true;
        if let Some(job) = guard.job.take() {
            job.terminate();
            drop(job);
        }
        if let Some(pid) = guard.child_pid.take() {
            force_kill_pid(pid);
        }
    }

    /// Returns whether [`ChildKiller::terminate`] has been called.
    pub fn is_cancelled(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).cancelled
    }
}

fn force_kill_pid(pid: u32) {
    #[cfg(unix)]
    {
        if let Ok(pid) = i32::try_from(pid) {
            if pid > 0 {
                unsafe {
                    let _ = libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
    #[cfg(windows)]
    {
        // Best-effort fallback if Job Object assignment failed on an inherited nested job.
        const PROCESS_TERMINATE: u32 = 0x0001;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
            fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
            fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        }
        unsafe {
            let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !handle.is_null() {
                let _ = TerminateProcess(handle, 1);
                let _ = CloseHandle(handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    fn spawn_sleeping_command() -> Child {
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 15"]);
            c
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sleep");
            c.arg("15");
            c
        };
        configure_background(&mut cmd);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleeping command")
    }

    #[test]
    fn terminate_unblocks_pipe_reader_quickly() {
        let killer = ChildKiller::new();
        let mut child = spawn_sleeping_command();
        killer.attach(&mut child);
        let mut stdout = child.stdout.take().expect("stdout piped");

        let reader_thread = std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = stdout.read_to_end(&mut buf);
        });

        let killer_clone = killer.clone();
        std::thread::sleep(Duration::from_millis(80));
        let started = Instant::now();
        killer_clone.terminate();

        reader_thread.join().expect("reader thread finishes");
        let _ = child.wait();
        killer.detach();
        assert!(started.elapsed() < Duration::from_secs(2));
        assert!(killer.is_cancelled());
    }

    #[test]
    fn precancelled_attach_immediately_kills_child() {
        let killer = ChildKiller::new();
        killer.terminate();
        assert!(killer.is_cancelled());

        let mut child = spawn_sleeping_command();
        let started = Instant::now();
        killer.attach(&mut child);
        let status = child.wait().expect("child exits");
        assert!(!status.success());
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
