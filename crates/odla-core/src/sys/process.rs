//! A command, its process group, and what its pipe does after the command.
//!
//! On Unix the group is a process group: the shell can be stopped, its
//! foreground jobs told from the ones it started with `&`. On Windows it is a
//! job object, which has all that the command started but does not tell those
//! apart, so nothing is left running by a timeout.

#[cfg(not(target_os = "linux"))]
use std::collections::HashMap;
use std::io;
use std::process::{ExitStatus, Stdio};

use tokio::process::Command;

/// The shell a command starts in, and everything it started.
///
/// Dropped, it stops them all and reaps their leader, unless
/// [`Group::detach`] was called: what a command started on purpose goes on.
pub struct Group {
    leader: Option<Leader>,
}

#[cfg(unix)]
type Leader = rustix::process::Pid;
#[cfg(windows)]
type Leader = Job;
#[cfg(not(any(unix, windows)))]
type Leader = u32;

impl Group {
    pub fn new(child: &tokio::process::Child) -> Self {
        #[cfg(unix)]
        let leader = child.id().and_then(|id| rustix::process::Pid::from_raw(id as i32));
        #[cfg(windows)]
        let leader = child.id().zip(child.raw_handle()).map(|(pid, process)| Job::new(pid, process));
        #[cfg(not(any(unix, windows)))]
        let leader = child.id();
        Self { leader }
    }

    /// The same for a `std` child.
    pub fn of_std(child: &std::process::Child) -> Self {
        #[cfg(unix)]
        let leader = rustix::process::Pid::from_raw(child.id() as i32);
        #[cfg(windows)]
        let leader = Some(Job::new(child.id(), std::os::windows::io::AsRawHandle::as_raw_handle(child)));
        #[cfg(not(any(unix, windows)))]
        let leader = Some(child.id());
        Self { leader }
    }

    /// Leave what the command started running.
    pub fn detach(&mut self) {
        self.leader = None;
    }

    /// Stops what the shell waits for, and returns the processes it started
    /// with `&`, which go on. On Windows all stop, as there is no way to
    /// tell the two apart there.
    pub fn stop_foreground(&self) -> Vec<u32> {
        match &self.leader {
            Some(leader) => stop(leader),
            None => Vec::new(),
        }
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(leader) = &self.leader {
            kill(leader);
            reap(leader);
        }
    }
}

/// Put the command in a group of its own, so stopping it stops only its own.
///
/// On Unix that is a session of its own, without a terminal. In a mere group, an
/// interactive shell that the command starts, as `zsh -ic` does, takes the terminal
/// from odla and does not give it back: the user's shell then suspends odla.
pub fn configure(command: &mut Command) {
    #[cfg(unix)]
    // SAFETY: `setsid` is a system call and allocates nothing, so it may run after a fork.
    unsafe {
        command.pre_exec(|| Ok(rustix::process::setsid().map(drop)?));
    }
    #[cfg(windows)]
    command.creation_flags(0x0000_0200); // CREATE_NEW_PROCESS_GROUP
}

/// Put a `std` command in a group of its own, as [`configure`] does for a tokio one.
pub fn configure_std(command: &mut std::process::Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(0x0000_0200);
    }
}

fn kill(leader: &Leader) {
    #[cfg(unix)]
    {
        use rustix::process::{Signal, kill_process_group};
        let _ = kill_process_group(*leader, Signal::KILL);
    }
    #[cfg(windows)]
    leader.kill();
    #[cfg(not(any(unix, windows)))]
    {
        let _ = leader;
    }
}

/// Reap the leader that [`kill`] stopped, so its pid stops answering.
///
/// A killed child of this process is a zombie until somebody waits for it,
/// and a dropped tokio child is only waited for when its runtime parks,
/// which a busy one may not do for a while. Waiting here is brief: the
/// leader has just been killed. Already reaped elsewhere ends the wait.
#[cfg(unix)]
fn reap(leader: &Leader) {
    loop {
        // SAFETY: `leader` is our child, and the status has where to put its end.
        let waited = unsafe { libc::waitpid(leader.as_raw_nonzero().get(), std::ptr::null_mut(), 0) };
        if waited >= 0 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            break;
        }
    }
}

#[cfg(not(unix))]
fn reap(leader: &Leader) {
    let _ = leader;
}

/// A process and all that it starts from now on, also what loses its parent.
///
/// The process already runs when it gets into the job, but it still has to load its
/// libraries before it can start another. Closing the job stops nothing.
#[cfg(windows)]
struct Job {
    pid: u32,
    /// None if Windows refused it.
    handle: Option<std::os::windows::io::OwnedHandle>,
}

#[cfg(windows)]
impl Job {
    fn new(pid: u32, process: std::os::windows::io::RawHandle) -> Self {
        use std::os::windows::io::{AsRawHandle as _, FromRawHandle as _, OwnedHandle};
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        // SAFETY: both may be null, for the default security and no name.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        // SAFETY: it was just made, and nothing else owns it.
        let handle = (!job.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(job) });
        // SAFETY: the caller has the child, which keeps `process` open.
        let handle = handle.filter(|job| unsafe { AssignProcessToJobObject(job.as_raw_handle(), process) } != 0);
        Self { pid, handle }
    }

    fn kill(&self) {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        if let Some(job) = &self.handle {
            // SAFETY: the job is open as long as `self` is there.
            unsafe { TerminateJobObject(job.as_raw_handle(), 1) };
            return;
        }
        // The next best: it misses what lost its parent.
        let _ = std::process::Command::new("taskkill")
            .args(["/F", "/T", "/PID", &self.pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(unix)]
fn stop(&group: &rustix::process::Pid) -> Vec<u32> {
    use rustix::process::{Signal, kill_process, kill_process_group};
    // So that none starts another between the look and the end.
    let _ = kill_process_group(group, Signal::STOP);
    let members = members(group);
    let (background, foreground): (Vec<_>, Vec<_>) = members.keys().copied().partition(|&pid| is_background(pid, &members));
    // If the shell itself ignores SIGINT, that signal cannot tell its jobs apart.
    if background.is_empty() || !foreground.contains(&group) {
        let _ = kill_process_group(group, Signal::KILL);
        return Vec::new();
    }
    for pid in foreground.into_iter().filter(|&pid| pid != group) {
        let _ = kill_process(pid, Signal::KILL);
    }
    // Resume the survivors before killing the shell: a stopped process group
    // can get SIGHUP when it is orphaned.
    for &pid in &background {
        let _ = kill_process(pid, Signal::CONT);
    }
    let _ = kill_process(group, Signal::KILL);
    background.iter().map(|pid| pid.as_raw_nonzero().get() as u32).collect()
}

#[cfg(windows)]
fn stop(leader: &Job) -> Vec<u32> {
    leader.kill();
    Vec::new()
}

#[cfg(not(any(unix, windows)))]
fn stop(_leader: &Leader) -> Vec<u32> {
    Vec::new()
}

#[cfg(unix)]
struct Member {
    parent: Option<rustix::process::Pid>,
    ignores: bool,
}

#[cfg(unix)]
fn is_background(mut pid: rustix::process::Pid, members: &std::collections::HashMap<rustix::process::Pid, Member>) -> bool {
    // Limit the walk even if the snapshot races with exiting or recycled PIDs.
    for _ in 0..members.len() {
        let Some(member) = members.get(&pid) else { break };
        if member.ignores {
            return true;
        }
        let Some(parent) = member.parent else { break };
        pid = parent;
    }
    false
}

/// The processes of a group, their parents, and whether they ignore SIGINT.
#[cfg(target_os = "linux")]
fn members(group: rustix::process::Pid) -> std::collections::HashMap<rustix::process::Pid, Member> {
    use rustix::process::Pid;
    let look = |entry: std::fs::DirEntry| {
        let pid = Pid::from_raw(entry.file_name().to_str()?.parse().ok()?)?;
        let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
        // After the name, which may have spaces: state, parent, group.
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(1);
        let parent = Pid::from_raw(fields.next()?.parse().ok()?);
        let of: i32 = fields.next()?.parse().ok()?;
        if of != group.as_raw_nonzero().get() {
            return None;
        }
        let status = std::fs::read_to_string(entry.path().join("status")).ok()?;
        let ignored = status.lines().find_map(|line| line.strip_prefix("SigIgn:"))?;
        let ignores = ignores_interrupt(u64::from_str_radix(ignored.trim(), 16).ok()?);
        Some((pid, Member { parent, ignores }))
    };
    std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(look).collect()
}

/// `ps` does not show the ignored signals on macOS, and `libc` lacks this struct.
#[cfg(target_os = "macos")]
fn members(group: rustix::process::Pid) -> std::collections::HashMap<rustix::process::Pid, Member> {
    use rustix::process::Pid;
    /// `struct kinfo_proc` of `sys/sysctl.h`: its size and field offsets.
    const SIZE: usize = 648;
    const PID: usize = 40;
    const IGNORED: usize = 232;
    const PARENT: usize = 560;

    let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PGRP, group.as_raw_nonzero().get()];
    let mut call = |buffer: *mut libc::c_void, mut size: usize| {
        // SAFETY: `buffer` is null, to ask for the size, or has room for `size` bytes.
        let result = unsafe { libc::sysctl(name.as_mut_ptr(), name.len() as u32, buffer, &mut size, std::ptr::null_mut(), 0) };
        (result == 0).then_some(size)
    };
    let Some(size) = call(std::ptr::null_mut(), 0) else { return HashMap::new() };
    let mut buffer = vec![0u8; size];
    let Some(size) = call(buffer.as_mut_ptr().cast(), size) else { return HashMap::new() };
    let number = |process: &[u8], at: usize| u32::from_ne_bytes(process[at..at + 4].try_into().expect("four bytes"));
    buffer[..size].chunks_exact(SIZE).filter_map(|process| {
        let pid = Pid::from_raw(number(process, PID) as i32)?;
        let parent = Pid::from_raw(number(process, PARENT) as i32);
        let ignores = ignores_interrupt(number(process, IGNORED) as u64);
        Some((pid, Member { parent, ignores }))
    }).collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "windows")))]
fn members(_: rustix::process::Pid) -> std::collections::HashMap<rustix::process::Pid, Member> {
    HashMap::new()
}

/// Signal 1 is the lowest bit.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ignores_interrupt(signals: u64) -> bool {
    use rustix::process::Signal;
    signals & (1 << (Signal::INT.as_raw() - 1)) != 0
}

/// What a shell does in the time it takes to be ended by a signal: its code.
pub fn exit_code(status: &ExitStatus) -> i32 {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt as _;
        status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default())
    }
    #[cfg(not(unix))]
    {
        status.code().unwrap_or(1)
    }
}

/// Reads on from a pipe that a process in the background holds, as it would end at the
/// next thing it prints if nobody did. `cat` does that also after odla exits or reloads.
/// A file instead of the pipe would lose output on Linux, where `> /dev/stderr` empties it.
pub fn keep_reading(pipe: std::io::PipeReader) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut command = Command::new(crate::sys::bash());
        command.arg("-c").arg("exec cat").stdin(pipe).stdout(Stdio::null()).stderr(Stdio::null());
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP: it goes on without a console.
        command.creation_flags(0x0000_0008 | 0x0000_0200);
        command.spawn()?;
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new("cat");
        command.current_dir("/").stdin(pipe).stdout(Stdio::null()).stderr(Stdio::null());
        configure(&mut command);
        command.spawn()?;
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_command_cannot_take_the_terminal() {
        use rustix::process::{Pid, getpgid, getsid};
        let mut command = Command::new("sleep");
        command.arg("30").kill_on_drop(true);
        configure(&mut command);
        let child = command.spawn().unwrap();
        let pid = Pid::from_raw(child.id().unwrap() as i32).unwrap();
        // A session of its own has no terminal, and its group can still be stopped.
        assert_eq!((getsid(Some(pid)).unwrap(), getpgid(Some(pid)).unwrap()), (pid, pid));
    }
}
