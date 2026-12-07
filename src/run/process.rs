//! Run one command as a process tree with a timeout, capturing its output without deadlocking.
//!
//! - **Windows:** the process is created suspended, assigned to a fresh Job Object with
//!   `KILL_ON_JOB_CLOSE`, and only then resumed. Every descendant is therefore created inside the job,
//!   and terminating or closing the job ends the whole tree.
//! - **Unix:** the process leads a new process group, and the group is killed. A descendant that calls
//!   `setsid` leaves the group and survives; see the limitations in `docs/PLAN.md`.
//!
//! In both cases the tree is killed after the main process exits as well as on timeout, so stragglers
//! cannot hold the output pipes open. Each pipe has its own reader thread that always drains it.

use std::io::{self, Read};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

/// How long to wait for the output readers once the process tree is gone. Readers only outlive the tree
/// when an escaped process still holds a pipe; they are then abandoned and the output marked truncated.
const READER_GRACE: Duration = Duration::from_secs(5);

/// A flag that, once set, makes running and future commands stop: the process tree is killed and
/// [`run`] fails with an error for which [`is_cancelled`] is true.
pub(crate) type Cancel<'a> = Option<&'a AtomicBool>;

#[derive(Debug)]
struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub(crate) fn is_cancelled(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|inner| inner.is::<Cancelled>())
}

fn cancelled(cancel: Cancel) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::SeqCst))
}

static INTERRUPT_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Install a handler for Ctrl-C (and Ctrl-Break and console close on Windows, SIGINT and SIGTERM on Unix)
/// that sets the returned flag instead of ending the process. Installing it again returns the same flag.
pub(crate) fn install_interrupt_handler() -> io::Result<Arc<AtomicBool>> {
    static INSTALLED: OnceLock<Result<(), String>> = OnceLock::new();
    let flag = Arc::clone(INTERRUPT_FLAG.get_or_init(|| Arc::new(AtomicBool::new(false))));
    INSTALLED
        .get_or_init(|| imp::install_interrupt_handler().map_err(|e| e.to_string()))
        .clone()
        .map_err(io::Error::other)?;
    Ok(flag)
}

fn on_interrupt() {
    if let Some(flag) = INTERRUPT_FLAG.get() {
        flag.store(true, Ordering::SeqCst);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    /// Unix only: terminated by this signal.
    Signal(i32),
    TimedOut,
}

#[derive(Debug)]
pub(crate) struct Captured {
    pub exit: Exit,
    /// The last `limit` bytes written to stdout.
    pub stdout: Vec<u8>,
    /// The last `limit` bytes written to stderr.
    pub stderr: Vec<u8>,
    /// More than `limit` bytes were written to a stream, or a stream could not be read to its end.
    pub truncated: bool,
    pub elapsed: Duration,
}

/// Run `cmd` with stdin closed. Each stream keeps its last `limit` bytes.
pub(crate) fn run(
    cmd: &mut Command,
    timeout: Duration,
    limit: usize,
    cancel: Cancel,
) -> io::Result<Captured> {
    if cancelled(cancel) {
        return Err(io::Error::other(Cancelled));
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let start = Instant::now();
    let (mut child, tree) = imp::spawn(cmd)?;

    let (tx, rx) = mpsc::channel();
    for (stream, pipe) in [
        (
            0,
            child
                .stdout
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        ),
        (
            1,
            child
                .stderr
                .take()
                .map(|p| Box::new(p) as Box<dyn Read + Send>),
        ),
    ] {
        let tx = tx.clone();
        let pipe = pipe.expect("stdout and stderr are piped");
        thread::spawn(move || {
            let _ = tx.send((stream, drain(pipe, limit)));
        });
    }
    drop(tx);

    let status = wait(&mut child, start, timeout, cancel);
    // Kill whatever is left of the tree, also after a normal exit, so no straggler keeps a pipe open.
    tree.kill();
    let exit = match status {
        Ok(Some(status)) => exit_of(status),
        Ok(None) => {
            child.wait()?;
            Exit::TimedOut
        }
        Err(e) => {
            let _ = child.wait();
            return Err(e);
        }
    };
    let elapsed = start.elapsed();
    // On Windows, Ctrl-C also reaches the children, which may exit before the flag is seen.
    if cancelled(cancel) {
        return Err(io::Error::other(Cancelled));
    }

    let mut streams = [(Vec::new(), true), (Vec::new(), true)];
    let deadline = Instant::now() + READER_GRACE;
    for _ in 0..2 {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((stream, captured)) => streams[stream] = captured,
            Err(_) => break,
        }
    }
    let [(stdout, out_cut), (stderr, err_cut)] = streams;
    Ok(Captured {
        exit,
        stdout,
        stderr,
        truncated: out_cut || err_cut,
        elapsed,
    })
}

/// Poll until the child exits (`Some`), the timeout passes (`None`) or `cancel` is set (an error).
fn wait(
    child: &mut Child,
    start: Instant,
    timeout: Duration,
    cancel: Cancel,
) -> io::Result<Option<ExitStatus>> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if cancelled(cancel) {
            return Err(io::Error::other(Cancelled));
        }
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            return Ok(None);
        }
        thread::sleep(pause.min(left));
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// Read `pipe` to its end, keeping the last `limit` bytes. Returns the bytes and whether any were dropped.
fn drain(mut pipe: impl Read, limit: usize) -> (Vec<u8>, bool) {
    let mut kept = Vec::new();
    let mut dropped = false;
    let mut buf = vec![0; 64 * 1024];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                kept.extend_from_slice(&buf[..n]);
                // Trim in batches so the cost stays linear in the bytes read.
                if kept.len() > limit.saturating_mul(2).max(buf.len()) {
                    kept.drain(..kept.len() - limit);
                    dropped = true;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                dropped = true;
                break;
            }
        }
    }
    if kept.len() > limit {
        kept.drain(..kept.len() - limit);
        dropped = true;
    }
    (kept, dropped)
}

fn exit_of(status: ExitStatus) -> Exit {
    if let Some(code) = status.code() {
        return Exit::Code(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Exit::Signal(signal);
        }
    }
    unreachable!("an exit status without a code is a Unix signal")
}

#[cfg(windows)]
mod imp {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};
    use std::ptr;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    use windows_sys::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, SetConsoleCtrlHandler,
    };

    unsafe extern "system" fn handle_ctrl(event: u32) -> windows_sys::core::BOOL {
        match event {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT => {
                super::on_interrupt();
                1
            }
            _ => 0,
        }
    }

    pub(super) fn install_interrupt_handler() -> io::Result<()> {
        // SAFETY: `handle_ctrl` is a valid handler for the life of the process.
        if unsafe { SetConsoleCtrlHandler(Some(handle_ctrl), 1) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// An owned kernel handle, closed on drop.
    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            // SAFETY: the handle is owned by this value and closed exactly once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// A Job Object holding the process tree. Dropping it closes the job, which kills any process left in it.
    pub(super) struct Tree(Handle);

    impl Tree {
        pub(super) fn kill(&self) {
            // SAFETY: the job handle is valid while `self` lives. Failure (e.g. an already empty job) is harmless.
            unsafe { TerminateJobObject(self.0.0, 1) };
        }
    }

    pub(super) fn spawn(cmd: &mut Command) -> io::Result<(Child, Tree)> {
        let tree = Tree(new_job()?);
        cmd.creation_flags(CREATE_SUSPENDED);
        let mut child = cmd.spawn()?;
        // SAFETY: both handles are valid; the child cannot have run any code yet, since it is suspended.
        let assigned =
            unsafe { AssignProcessToJobObject(tree.0.0, child.as_raw_handle() as HANDLE) } != 0;
        let started = if assigned {
            resume_main_thread(child.id())
        } else {
            Err(io::Error::last_os_error())
        };
        if let Err(e) = started {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e);
        }
        Ok((child, tree))
    }

    fn new_job() -> io::Result<Handle> {
        // SAFETY: null attributes and name create an anonymous job with default security.
        let job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = Handle(job);
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: `info` is a valid JOBOBJECT_EXTENDED_LIMIT_INFORMATION of the size passed.
        let ok = unsafe {
            SetInformationJobObject(
                job.0,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(job)
    }

    /// Resume the only thread of a process created suspended.
    fn resume_main_thread(pid: u32) -> io::Result<()> {
        // SAFETY: plain FFI call; the result is checked before use.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = Handle(snapshot);
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut threads = Vec::new();
        // SAFETY: `entry` is a valid THREADENTRY32 with `dwSize` set, as both functions require.
        let mut more = unsafe { Thread32First(snapshot.0, &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                threads.push(entry.th32ThreadID);
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snapshot.0, &mut entry) } != 0;
        }
        let [thread] = threads[..] else {
            return Err(io::Error::other(format!(
                "expected one thread in suspended process {pid}, found {}",
                threads.len()
            )));
        };
        // SAFETY: plain FFI call; the result is checked before use.
        let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        let handle = Handle(handle);
        // SAFETY: `handle` was opened with THREAD_SUSPEND_RESUME.
        if unsafe { ResumeThread(handle.0) } == u32::MAX {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(unix)]
mod imp {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    const SIGINT: i32 = 2;
    const SIGKILL: i32 = 9;
    const SIGTERM: i32 = 15;
    const SIG_ERR: usize = usize::MAX;

    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
        fn signal(signum: i32, handler: usize) -> usize;
    }

    extern "C" fn handle_signal(_: i32) {
        // Only an atomic store: async-signal-safe.
        super::on_interrupt();
    }

    pub(super) fn install_interrupt_handler() -> io::Result<()> {
        for sig in [SIGINT, SIGTERM] {
            // A function item must become a function pointer before an integer (`function_casts_as_integer`).
            let handler = handle_signal as extern "C" fn(i32) as usize;
            // SAFETY: `handle_signal` only performs an atomic store.
            if unsafe { signal(sig, handler) } == SIG_ERR {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// The process group led by the child.
    pub(super) struct Tree(i32);

    impl Tree {
        pub(super) fn kill(&self) {
            // SAFETY: plain libc call; a negative pid addresses the process group. Errors (no such group) are harmless.
            unsafe { kill(-self.0, SIGKILL) };
        }
    }

    pub(super) fn spawn(cmd: &mut Command) -> io::Result<(Child, Tree)> {
        cmd.process_group(0);
        let child = cmd.spawn()?;
        let pgid = i32::try_from(child.id()).map_err(io::Error::other)?;
        Ok((child, Tree(pgid)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_keeps_the_tail() {
        let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let (kept, dropped) = drain(&data[..], 1000);
        assert!(dropped);
        assert_eq!(kept, data[data.len() - 1000..]);

        let (kept, dropped) = drain(&data[..10], 1000);
        assert!(!dropped);
        assert_eq!(kept, data[..10]);
    }
}
