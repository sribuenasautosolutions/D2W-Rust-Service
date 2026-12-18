//! One browser and the processes it starts. Only these are ever stopped: no browser is looked up by its name, so the
//! user's own Chrome or Edge windows are never touched.
//!
//! Windows: the browser is put in a job object of its own before it runs. Ending the job ends every process in it, and
//! Windows ends the job by itself when this program stops for any reason. Linux: the browser leads a process group of its
//! own; when this program is killed, its service manager must stop the group (systemd does that by default).

use std::io::Result;
use std::time::Duration;
use tokio::process::{Child, Command};

pub struct BrowserProcess {
    child: Child,
    group: platform::Group,
}

impl BrowserProcess {
    pub fn start(mut command: Command) -> Result<Self> {
        platform::prepare(&mut command);
        command.kill_on_drop(true);
        let child = command.spawn()?;
        let group = platform::Group::of(&child)?;
        Ok(Self { child, group })
    }

    pub fn child(&mut self) -> &mut Child {
        &mut self.child
    }

    /// Waits for the browser to close by itself, then stops what is left of it and its children.
    pub async fn stop(&mut self, patience: Duration) {
        let _ = tokio::time::timeout(patience, self.child.wait()).await;
        self.group.kill();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.child.wait()).await;
    }
}

impl Drop for BrowserProcess {
    fn drop(&mut self) {
        self.group.kill();
    }
}

#[cfg(windows)]
mod platform {
    use std::ffi::c_void;
    use std::io::{Error, Result};
    use std::ptr::null;
    use tokio::process::{Child, Command};

    type Handle = *mut c_void;

    const CREATE_SUSPENDED: u32 = 0x4;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    const TH32CS_SNAPTHREAD: u32 = 0x4;
    const THREAD_SUSPEND_RESUME: u32 = 0x2;
    const INVALID_HANDLE: Handle = -1isize as Handle;

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        per_process_user_time: i64,
        per_job_user_time: i64,
        limit_flags: u32,
        minimum_working_set: usize,
        maximum_working_set: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io_counters: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory: usize,
        peak_job_memory: usize,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ThreadEntry {
        size: u32,
        usage: u32,
        thread_id: u32,
        owner_process_id: u32,
        base_priority: i32,
        delta_priority: i32,
        flags: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> Handle;
        fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, size: u32) -> i32;
        fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
        fn TerminateJobObject(job: Handle, exit_code: u32) -> i32;
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> Handle;
        fn Thread32First(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
        fn Thread32Next(snapshot: Handle, entry: *mut ThreadEntry) -> i32;
        fn OpenThread(access: u32, inherit: i32, thread_id: u32) -> Handle;
        fn ResumeThread(thread: Handle) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    /// The browser starts paused, so that it cannot start a child before it is in the job.
    pub fn prepare(command: &mut Command) {
        command.creation_flags(CREATE_SUSPENDED);
    }

    /// A handle that is closed when it is no longer used.
    struct Owned(Handle);

    // A job or snapshot handle may be used and closed by any thread.
    unsafe impl Send for Owned {}
    unsafe impl Sync for Owned {}

    impl Drop for Owned {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    pub struct Group(Owned);

    impl Group {
        pub fn of(child: &Child) -> Result<Self> {
            let (Some(process), Some(id)) = (child.raw_handle(), child.id()) else {
                return Err(Error::other("the browser ended while it was being started"));
            };
            unsafe {
                let job = CreateJobObjectW(null(), null());
                if job.is_null() {
                    return Err(Error::last_os_error());
                }
                let job = Owned(job);
                let mut limits = ExtendedLimits::default();
                limits.basic.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(
                    job.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                    (&raw const limits).cast(),
                    size_of::<ExtendedLimits>() as u32,
                ) == 0
                    || AssignProcessToJobObject(job.0, process.cast()) == 0
                {
                    return Err(Error::last_os_error());
                }
                resume(id)?;
                Ok(Self(job))
            }
        }

        pub fn kill(&self) {
            unsafe { TerminateJobObject(self.0.0, 1) };
        }
    }

    /// Lets the paused process run. It has one thread until then.
    unsafe fn resume(process_id: u32) -> Result<()> {
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snapshot == INVALID_HANDLE {
                return Err(Error::last_os_error());
            }
            let snapshot = Owned(snapshot);
            let mut entry = ThreadEntry {
                size: size_of::<ThreadEntry>() as u32,
                ..Default::default()
            };
            let mut more = Thread32First(snapshot.0, &mut entry);
            while more != 0 {
                if entry.owner_process_id == process_id {
                    let thread = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.thread_id);
                    if thread.is_null() {
                        return Err(Error::last_os_error());
                    }
                    let thread = Owned(thread);
                    if ResumeThread(thread.0) == u32::MAX {
                        return Err(Error::last_os_error());
                    }
                    return Ok(());
                }
                more = Thread32Next(snapshot.0, &mut entry);
            }
            Err(Error::other("the browser's first thread was not found"))
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::io::{Error, Result};
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::process::{Child, Command};

    const SIGKILL: i32 = 9;

    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }

    pub fn prepare(command: &mut Command) {
        command.process_group(0);
    }

    pub struct Group {
        id: i32,
        stopped: AtomicBool,
    }

    impl Group {
        pub fn of(child: &Child) -> Result<Self> {
            let id = child
                .id()
                .and_then(|id| i32::try_from(id).ok())
                .filter(|id| *id > 1)
                .ok_or_else(|| Error::other("the browser ended while it was being started"))?;
            Ok(Self {
                id,
                stopped: AtomicBool::new(false),
            })
        }

        /// Once only: later the number can belong to another program.
        pub fn kill(&self) {
            if !self.stopped.swap(true, Ordering::SeqCst) {
                unsafe { kill(-self.id, SIGKILL) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Stdio;

    /// A program that starts a child of its own, like a browser does, and the process ids of both.
    #[cfg(windows)]
    fn parent_with_child(file: &std::path::Path) -> Command {
        let mut command = Command::new("powershell.exe");
        command.args(["-NoProfile", "-Command"]).arg(format!(
            "$c = Start-Process ping.exe -ArgumentList '-n','60','127.0.0.1' -WindowStyle Hidden -PassThru; \
             Set-Content -LiteralPath '{}' -Value $c.Id; Start-Sleep 60",
            file.display()
        ));
        command
    }

    #[cfg(windows)]
    fn is_running(id: u32) -> bool {
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {id}"), "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).contains(&id.to_string())
    }

    #[cfg(unix)]
    fn parent_with_child(file: &std::path::Path) -> Command {
        let mut command = Command::new("sh");
        command
            .arg("-c")
            .arg(format!("sleep 60 & echo $! > '{}'; wait", file.display()));
        command
    }

    #[cfg(unix)]
    fn is_running(id: u32) -> bool {
        std::fs::read_to_string(format!("/proc/{id}/stat")).is_ok_and(|stat| !stat.contains(") Z "))
    }

    async fn child_id(file: &std::path::Path) -> u32 {
        for _ in 0..150 {
            if let Some(id) = std::fs::read_to_string(file)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return id;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the test program did not start its child");
    }

    #[tokio::test]
    async fn stopping_ends_the_children_and_nothing_else() {
        let name = format!("boodmo-process-test-{}", std::process::id());
        let mine = std::env::temp_dir().join(format!("{name}-mine"));
        let other = std::env::temp_dir().join(format!("{name}-other"));
        let mut command = parent_with_child(&mine);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let mut process = BrowserProcess::start(command).unwrap();
        let mut command = parent_with_child(&other);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let unrelated = BrowserProcess::start(command).unwrap();
        let (mine_id, other_id) = (child_id(&mine).await, child_id(&other).await);
        assert!(is_running(mine_id) && is_running(other_id));

        process.stop(Duration::from_millis(100)).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!is_running(mine_id), "the child of the stopped program");
        assert!(is_running(other_id), "the same program started elsewhere");

        drop(unrelated);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!is_running(other_id), "dropping stops it too");
        let _ = std::fs::remove_file(mine);
        let _ = std::fs::remove_file(other);
    }
}
