//! What the commands in `mcp.json` printed, kept in memory only. Such a command
//! may ask the user each time, as a password manager does. An agent that
//! another started, such as a scout, asks that one, so that the user is asked
//! once and not for each scout.

use std::collections::HashMap;
use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use rustix::process::{Pid, Signal, kill_process_group};
use tokio::runtime::Handle;

use crate::extension::agents;

#[derive(Default)]
struct Held {
    value: Option<String>,
    /// It was not printed just now, so it may have expired.
    old: bool,
    /// What it was for failed.
    doubted: bool,
}

static HELD: LazyLock<Mutex<HashMap<String, Arc<Mutex<Held>>>>> = LazyLock::new(Mutex::default);

fn held(command: &str) -> Arc<Mutex<Held>> {
    Arc::clone(HELD.lock().unwrap().entry(command.to_owned()).or_default())
}

/// What `command` prints, or printed before if that is not `wrong`. Waits for
/// the command, and for others that want the same, so not for async code.
pub(crate) fn get(command: &str, wrong: Option<&str>) -> anyhow::Result<String> {
    let held = held(command);
    let mut held = held.lock().unwrap();
    if let Some(value) = held.value.clone().filter(|value| !held.doubted && Some(value.as_str()) != wrong) {
        held.old = true;
        return Ok(value);
    }
    let wrong = held.value.as_deref().filter(|_| held.doubted).or(wrong);
    let parent = Handle::try_current().ok().and_then(|runtime| runtime.block_on(agents::ask_parent(command, wrong)));
    let old = parent.is_some();
    let value = parent.unwrap_or_else(|| run(command))?;
    *held = Held { value: Some(value.clone()), old, doubted: false };
    Ok(value)
}

/// Run `command` again when it is next needed, if what it printed was old.
/// Returns whether it was.
pub(super) fn doubt(command: &str) -> bool {
    let held = held(command);
    let mut held = held.lock().unwrap();
    held.doubted |= held.old;
    held.doubted
}

/// All that is kept, for [`restore`].
pub(crate) fn save() -> anyhow::Result<Vec<u8>> {
    let held = HELD.lock().unwrap();
    let kept: HashMap<&String, String> = held.iter().filter_map(|(command, held)| Some((command, held.lock().unwrap().value.clone()?))).collect();
    Ok(serde_json::to_vec(&kept)?)
}

pub(crate) fn restore(kept: &[u8]) -> anyhow::Result<()> {
    for (command, value) in serde_json::from_slice::<HashMap<String, String>>(kept)? {
        *held(&command).lock().unwrap() = Held { value: Some(value), old: true, doubted: false };
    }
    Ok(())
}

/// How long a command may take to print a key. It may ask the user, as a
/// password manager does, hence minutes rather than seconds -- but not for
/// ever: until it ends it holds this command's lock, and everyone waiting
/// for the same command with it.
const TIMEOUT: Duration = Duration::from_secs(180);

fn run(command: &str) -> anyhow::Result<String> {
    run_within(command, TIMEOUT)
}

fn run_within(command: &str, within: Duration) -> anyhow::Result<String> {
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    // Read on threads, so a command printing a lot cannot fill a pipe and stop.
    let stdout = reading(child.stdout.take().expect("piped"));
    let stderr = reading(child.stderr.take().expect("piped"));
    let deadline = Instant::now() + within;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            kill(&child);
            let _ = child.wait();
            bail!("`{command}` printed nothing within {} s", within.as_secs());
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    // What it started may still hold a pipe after the command itself ended.
    let (Some(stdout), Some(stderr)) = (read(&stdout, deadline), read(&stderr, deadline)) else {
        kill(&child);
        let _ = child.wait();
        bail!("`{command}` printed nothing within {} s", within.as_secs());
    };
    // What it printed may be a key, so it is not shown.
    ensure!(status.success(), "`{command}` failed: {}", String::from_utf8_lossy(&stderr).trim());
    Ok(String::from_utf8(stdout).ok().context("a command printed something other than text")?.trim().to_owned())
}

/// What a thread reads from a pipe, by the deadline.
fn reading(mut pipe: impl Read + Send + 'static) -> mpsc::Receiver<Vec<u8>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut printed = Vec::new();
        let _ = pipe.read_to_end(&mut printed);
        let _ = tx.send(printed);
    });
    rx
}

fn read(rx: &mpsc::Receiver<Vec<u8>>, deadline: Instant) -> Option<Vec<u8>> {
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok()
}

fn kill(child: &std::process::Child) {
    // The command is its own group, so what it started goes with it.
    if let Some(pid) = Pid::from_raw(child.id() as i32) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_kept_can_go_to_another_process() {
        restore(br#"{"exit 7": "a key"}"#).unwrap();
        assert_eq!(get("exit 7", None).unwrap(), "a key");
        let saved: HashMap<String, String> = serde_json::from_slice(&save().unwrap()).unwrap();
        assert_eq!(saved["exit 7"], "a key");
        // It may have expired meanwhile.
        assert!(doubt("exit 7"));
    }

    #[test]
    fn a_command_runs_again_only_when_its_value_is_wrong() {
        let dir = tempfile::tempdir().unwrap();
        let command = format!("echo x >> {0}/n; wc -l < {0}/n", dir.path().display());
        assert_eq!(get(&command, None).unwrap(), "1");
        // It has just been printed, so running it again would not help.
        assert!(!doubt(&command));
        assert_eq!(get(&command, None).unwrap(), "1");
        assert!(doubt(&command));
        assert_eq!(get(&command, None).unwrap(), "2");
        assert_eq!(get(&command, Some("1")).unwrap(), "2");
        assert_eq!(get(&command, Some("2")).unwrap(), "3");
    }

    #[test]
    fn a_command_that_takes_too_long_is_stopped() {
        let start = Instant::now();
        assert!(run_within("sleep 5", Duration::from_millis(100)).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(run_within("printf key", Duration::from_secs(5)).unwrap(), "key");
    }

    #[test]
    fn a_failure_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let command = format!("cat {}/key", dir.path().display());
        assert!(get(&command, None).is_err());
        std::fs::write(dir.path().join("key"), "k").unwrap();
        assert_eq!(get(&command, None).unwrap(), "k");
    }
}
