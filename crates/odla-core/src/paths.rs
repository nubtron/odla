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

/// `$ODLA_HOME`, else `~/.odla`.
pub fn home() -> PathBuf {
    if let Some(dir) = std::env::var_os("ODLA_HOME").filter(|dir| !dir.is_empty()) {
        return dir.into();
    }
    let user = std::env::var_os("HOME").unwrap_or_else(|| ".".into());
    Path::new(&user).join(".odla")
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
}
