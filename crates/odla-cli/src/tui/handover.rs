//! `/reload` on Windows, where no program can take the place of another in its process.
//!
//! A shell waits for the process that it started. When that one ended and left the
//! terminal to a new odla, both would read the keys. So the odla of the shell stays: it
//! lets go of all it has, starts the new one and waits. When that one reloads, it ends
//! with [`RELOADS`], and the one that waits starts the next. There are never more than two.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use anyhow::Context;
use serde::{Deserialize, Serialize};

/// The exit code that asks who waits for another one. Nothing else in odla ends with it.
const RELOADS: i32 = 113;

/// What to go on with.
#[derive(Serialize, Deserialize)]
pub struct Next {
    pub binary: PathBuf,
    pub cwd: PathBuf,
    pub arguments: Vec<OsString>,
    /// Here and not in `arguments`, which others can read.
    pub draft: Option<String>,
}

static NEXT: Mutex<Option<Next>> = Mutex::new(None);
/// The file for a [`Next`] that the odla that waits for this one gave it.
static FILE: OnceLock<PathBuf> = OnceLock::new();

/// To be started by [`go_on`], once nothing of this odla runs any more.
pub fn set(next: Next) {
    *NEXT.lock().unwrap() = Some(next);
}

/// Take the draft that came in `file`, which is also for what goes back.
pub fn take_draft(file: PathBuf) -> anyhow::Result<Option<String>> {
    let next: Next = serde_json::from_slice(&std::fs::read(&file)?)?;
    std::fs::write(&file, "")?;
    let _ = FILE.set(file);
    Ok(next.draft)
}

/// Go on with what was [`set`], if anything. Then this does not return, unless it fails.
pub fn go_on() -> anyhow::Result<()> {
    let Some(next) = NEXT.lock().unwrap().take() else { return Ok(()) };
    if let Some(file) = FILE.get() {
        std::fs::write(file, serde_json::to_vec(&next)?)?;
        std::process::exit(RELOADS);
    }
    let file = tempfile::Builder::new().prefix("odla-reload-").tempfile()?.into_temp_path();
    let code = wait(next, &file).context("the session is kept: `odla -c` goes on with it")?;
    drop(file);
    std::process::exit(code)
}

/// Start `next`, and those that come after it, until one ends for good.
fn wait(mut next: Next, file: &Path) -> anyhow::Result<i32> {
    loop {
        std::fs::write(file, serde_json::to_vec(&next)?)?;
        let status = Command::new(&next.binary).current_dir(&next.cwd).args(&next.arguments).arg("--handed").arg(file)
            .status().with_context(|| format!("running {}", next.binary.display()))?;
        if status.code() != Some(RELOADS) {
            return Ok(status.code().unwrap_or(1));
        }
        next = serde_json::from_slice(&std::fs::read(file)?).context("reading what to reload")?;
    }
}

/// Let a new program be written to `path` while the one there runs. That cannot be
/// overwritten, but renamed. A copy takes its place, so there is an odla also if the
/// build fails.
pub fn make_room(path: &Path) -> anyhow::Result<()> {
    let (Some(directory), Some(name)) = (path.parent(), path.file_stem().and_then(|name| name.to_str())) else { return Ok(()) };
    if !path.exists() {
        return Ok(());
    }
    let prefix = format!("{name}-old-");
    for entry in std::fs::read_dir(directory)?.flatten() {
        if entry.file_name().to_str().is_some_and(|name| name.starts_with(&prefix)) {
            // One that still runs stays until a later reload.
            let _ = std::fs::remove_file(entry.path());
        }
    }
    let at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis();
    let old = directory.join(format!("{prefix}{at}.exe"));
    std::fs::rename(path, &old).with_context(|| format!("renaming {}", path.display()))?;
    if let Err(error) = std::fs::copy(&old, path) {
        std::fs::rename(&old, path)?;
        return Err(error).with_context(|| format!("copying {}", path.display()));
    }
    Ok(())
}

/// Where Cargo installs odla: where this one is installed, else where Cargo does by itself.
pub fn root() -> anyhow::Result<PathBuf> {
    let odla = odla_core::paths::executable()?;
    let own = odla.ancestors().nth(2).filter(|root| root.join(".crates.toml").exists());
    let set = |name| std::env::var_os(name).filter(|value| !value.is_empty()).map(PathBuf::from);
    own.map(Path::to_path_buf).or_else(|| set("CARGO_INSTALL_ROOT")).or_else(|| set("CARGO_HOME"))
        .or_else(|| Some(odla_core::sys::home_dir()?.join(".cargo"))).context("there is no home directory")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn it_starts_one_after_the_other_until_one_ends_for_good() {
        let dir = tempfile::tempdir().unwrap();
        let next = |script: &str| Next {
            binary: odla_core::sys::bash(), cwd: dir.path().into(), draft: Some("a draft".into()),
            // `$1` is the file, after `--handed`.
            arguments: ["-c", script].map(Into::into).into(),
        };
        std::fs::write(dir.path().join("second"), serde_json::to_vec(&next("echo second >> ran; exit 7")).unwrap()).unwrap();
        let first = next("grep -q 'a draft' \"$1\" && echo first >> ran; cp second \"$1\"; exit 113");
        assert_eq!(wait(first, &dir.path().join("file")).unwrap(), 7);
        assert_eq!(std::fs::read_to_string(dir.path().join("ran")).unwrap(), "first\nsecond\n");
    }

    #[test]
    fn a_program_that_runs_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("odla.exe");
        std::fs::copy(Path::new(&std::env::var_os("SystemRoot").unwrap()).join("System32/PING.EXE"), &program).unwrap();
        let start = || Command::new(&program).args(["-n", "30", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let mut runs = start();
        assert!(std::fs::write(&program, "new").is_err());
        make_room(&program).unwrap();
        // It is there all the time, also if no new one comes.
        let mut other = start();
        other.kill().unwrap();
        other.wait().unwrap();
        std::fs::write(&program, "new").unwrap();
        let files = || std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(files(), 2);
        assert!(runs.try_wait().unwrap().is_none());
        runs.kill().unwrap();
        runs.wait().unwrap();
        // The next time, the first one is removed.
        make_room(&program).unwrap();
        assert_eq!(files(), 2);
    }
}
