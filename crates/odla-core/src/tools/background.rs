//! What a command left in the background: which processes those are, and how they go on.

use std::process::Stdio;

use rustix::process::{Pid, Signal, kill_process, kill_process_group};
use tokio::net::unix::pipe;
use tokio::process::Command;

/// Stops what the shell that leads `group` waits for, and returns the processes that it
/// started with `&`, which go on.
///
/// A shell without job control starts those with SIGINT ignored, and so are their
/// children. A program that sets its signals anew, as Node.js does, is not known by
/// that and stops too.
pub(super) fn stop_foreground(group: Pid) -> Vec<Pid> {
    // So that none starts another between the look and the end.
    let _ = kill_process_group(group, Signal::STOP);
    let (background, foreground): (Vec<_>, Vec<_>) = members(group).into_iter().partition(|(_, ignores)| *ignores);
    // The shell ignores it when odla was started so and does not handle it: then it says nothing.
    if background.is_empty() || !foreground.iter().any(|(pid, _)| *pid == group) {
        let _ = kill_process_group(group, Signal::KILL);
        return Vec::new();
    }
    for (pid, _) in foreground {
        let _ = kill_process(pid, Signal::KILL);
    }
    let _ = kill_process_group(group, Signal::CONT);
    background.into_iter().map(|(pid, _)| pid).collect()
}

/// Reads on from a pipe that a process in the background holds, as it would end at the
/// next thing it prints if nobody did. `cat` does that also after odla exits or reloads.
/// A file instead of the pipe would lose output on Linux, where `> /dev/stderr` empties it.
pub(super) fn keep_reading(pipe: pipe::Receiver) -> std::io::Result<()> {
    Command::new("cat")
        .current_dir("/")
        .stdin(pipe.into_blocking_fd()?)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    Ok(())
}

/// The processes of a group, and whether each ignores SIGINT.
#[cfg(target_os = "linux")]
fn members(group: Pid) -> Vec<(Pid, bool)> {
    let look = |entry: std::fs::DirEntry| {
        let pid = Pid::from_raw(entry.file_name().to_str()?.parse().ok()?)?;
        let stat = std::fs::read_to_string(entry.path().join("stat")).ok()?;
        // After the name, which may have spaces: state, parent, group.
        let of: i32 = stat.rsplit_once(')')?.1.split_whitespace().nth(2)?.parse().ok()?;
        if of != group.as_raw_nonzero().get() {
            return None;
        }
        let status = std::fs::read_to_string(entry.path().join("status")).ok()?;
        let ignored = status.lines().find_map(|line| line.strip_prefix("SigIgn:"))?;
        Some((pid, ignores_interrupt(u64::from_str_radix(ignored.trim(), 16).ok()?)))
    };
    std::fs::read_dir("/proc").into_iter().flatten().flatten().filter_map(look).collect()
}

/// `ps` does not show the ignored signals on macOS, and `libc` lacks this struct.
#[cfg(target_os = "macos")]
fn members(group: Pid) -> Vec<(Pid, bool)> {
    /// `struct kinfo_proc` of `sys/sysctl.h`: its size, and where `p_pid` and `p_sigignore` are.
    const SIZE: usize = 648;
    const PID: usize = 40;
    const IGNORED: usize = 232;

    let mut name = [libc::CTL_KERN, libc::KERN_PROC, libc::KERN_PROC_PGRP, group.as_raw_nonzero().get()];
    let mut call = |buffer: *mut libc::c_void, mut size: usize| {
        // SAFETY: `buffer` is null, to ask for the size, or has room for `size` bytes.
        let result = unsafe { libc::sysctl(name.as_mut_ptr(), name.len() as u32, buffer, &mut size, std::ptr::null_mut(), 0) };
        (result == 0).then_some(size)
    };
    // The size it asks for has room for some more.
    let Some(size) = call(std::ptr::null_mut(), 0) else { return Vec::new() };
    let mut buffer = vec![0u8; size];
    let Some(size) = call(buffer.as_mut_ptr().cast(), size) else { return Vec::new() };
    let number = |process: &[u8], at: usize| u32::from_ne_bytes(process[at..at + 4].try_into().expect("four bytes"));
    buffer[..size]
        .chunks_exact(SIZE)
        .filter_map(|process| Some((Pid::from_raw(number(process, PID) as i32)?, ignores_interrupt(number(process, IGNORED).into()))))
        .collect()
}

/// Elsewhere none is known, so all stop.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn members(_: Pid) -> Vec<(Pid, bool)> {
    Vec::new()
}

/// Signal 1 is the lowest bit.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ignores_interrupt(signals: u64) -> bool {
    signals & (1 << (Signal::INT.as_raw() - 1)) != 0
}
