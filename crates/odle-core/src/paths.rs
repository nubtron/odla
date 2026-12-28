use std::path::{Path, PathBuf};

/// `$ODLE_HOME`, else `~/.odle`. Both Odle and Odla use the same state.
pub fn home() -> PathBuf {
    if let Some(dir) = std::env::var_os("ODLE_HOME").filter(|dir| !dir.is_empty()) {
        return dir.into();
    }
    let user = std::env::var_os("HOME").unwrap_or_else(|| ".".into());
    PathBuf::from(user).join(".odle")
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
