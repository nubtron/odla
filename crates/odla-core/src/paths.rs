use std::path::{Path, PathBuf};

/// The running binary's path, as it can be started again by that path.
///
/// On Linux, once the binary has been replaced while running, `current_exe`
/// ends in ` (deleted)` and names no file there; the path without it names
/// the replacement. Elsewhere it is the path as it is.
pub fn executable() -> std::io::Result<PathBuf> {
    std::env::current_exe().map(undeleted)
}

#[cfg(unix)]
fn undeleted(path: PathBuf) -> PathBuf {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let bytes = path.as_os_str().as_bytes();
    let Some(stripped) = bytes.strip_suffix(b" (deleted)") else { return path };
    PathBuf::from(std::ffi::OsString::from_vec(stripped.to_vec()))
}

#[cfg(not(unix))]
fn undeleted(path: PathBuf) -> PathBuf {
    path
}

/// `$ODLA_HOME`, else `~/.odla`. Use the old home until the user moves it.
pub fn home() -> PathBuf {
    if let Some(dir) = ["ODLA_HOME", "ODLE_HOME"].into_iter().find_map(|name| std::env::var_os(name).filter(|dir| !dir.is_empty())) {
        return dir.into();
    }
    let user = std::env::var_os("HOME").unwrap_or_else(|| ".".into());
    home_in(Path::new(&user))
}

/// A session named by its old absolute path, after moving the default home.
pub fn relocated_session(path: &Path) -> Option<PathBuf> {
    let user = std::env::var_os("HOME")?;
    let old = Path::new(&user).join(".odle/sessions");
    let relative = path.strip_prefix(old).ok()?;
    let moved = sessions().join(relative);
    moved.is_file().then_some(moved)
}

fn home_in(user: &Path) -> PathBuf {
    let home = user.join(".odla");
    let old = user.join(".odle");
    if !home.exists() && old.is_dir() { old } else { home }
}

/// Where the user's own instructions and skills are, first choice first.
pub fn user() -> Vec<PathBuf> {
    let shared = std::env::var_os("HOME").into_iter().flat_map(|user| shared(&PathBuf::from(user)));
    [home()].into_iter().chain(shared).collect()
}

pub(crate) fn shared(dir: &Path) -> [PathBuf; 2] {
    [dir.join(".agents"), dir.join(".claude")]
}

pub fn auth() -> PathBuf {
    home().join("auth")
}

pub fn sessions() -> PathBuf {
    home().join("sessions")
}

/// Copies of the images that models were shown.
pub fn images() -> PathBuf {
    home().join("images")
}

/// What was summed up and why, to tune that by.
pub fn compactions() -> PathBuf {
    home().join("compactions.jsonl")
}

/// The sockets of the odlas that are open.
pub fn run() -> PathBuf {
    home().join("run")
}

/// What was started in tmux panes, until the model is told how it ended.
pub fn jobs() -> PathBuf {
    home().join("jobs")
}

/// Tool output too long to show, saved to files and pruned as they grow old.
pub fn output() -> PathBuf {
    home().join("output")
}

/// Which projects the user trusts.
pub fn trust() -> PathBuf {
    home().join("trust.json")
}

/// The MCP servers, in the format of other clients.
pub fn mcp() -> PathBuf {
    home().join("mcp.json")
}

/// Sign-ins to MCP servers, a file for each.
pub fn mcp_auth() -> PathBuf {
    home().join("mcp-auth")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_replaced_binary_loses_its_deleted_suffix() {
        assert_eq!(undeleted(PathBuf::from("/bin/odla (deleted)")), PathBuf::from("/bin/odla"));
        assert_eq!(undeleted(PathBuf::from("/bin/odla")), PathBuf::from("/bin/odla"));
    }

    #[test]
    fn uses_the_old_home_only_until_there_is_a_new_one() {
        let user = tempfile::tempdir().unwrap();
        let old = user.path().join(".odle");
        let home = user.path().join(".odla");
        assert_eq!(home_in(user.path()), home);
        std::fs::create_dir(&old).unwrap();
        assert_eq!(home_in(user.path()), old);
        std::fs::create_dir(&home).unwrap();
        assert_eq!(home_in(user.path()), home);
    }
}
