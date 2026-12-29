//! Status, session restoration and popups for the pane that runs odla.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::ensure;
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use serde_json::json;
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedReceiver;

use super::{RESULT, SEEN, STATUS, Update, agents_work, quote, set_replied, tidy, tmux};
use crate::agent::Outcome;
use crate::extension::parent_session;
use crate::session::Session;
use crate::paths;

/// Which session to open again after tmux restarts, in base64 of JSON.
const RESUME: &str = "@odla_session_resurrect_v1";

/// Apply updates in order, without waiting for a subprocess on the interface thread.
pub(super) async fn update(pane: String, mut updates: UnboundedReceiver<Update>) {
    let child = parent_session().is_some();
    while let Some(update) = updates.recv().await {
        match update {
            Update::Session { id, file, cwd, start } => {
                let file = canonical_file(&file).await;
                let marker = json!({"version": 1, "sessionId": id, "sessionFile": file, "cwd": cwd});
                let marker = BASE64_URL_SAFE_NO_PAD.encode(marker.to_string());
                let _ = tmux(&["set", "-p", "-t", &pane, RESUME, &marker]).await;
                match start {
                    Some(true) => working(&pane).await,
                    Some(false) => {
                        let mut args = vec!["set", "-p", "-t", &pane, STATUS, "ready"];
                        if !child {
                            args.extend([";", "set", "-pu", "-t", &pane, RESULT]);
                        }
                        let _ = tmux(&args).await;
                    }
                    None => {}
                }
            }
            Update::Working => working(&pane).await,
            Update::Finished { outcome, file, jobs } => {
                let result = match outcome {
                    Outcome::Done if jobs || (child && agents_work(&pane).await) => None,
                    Outcome::Done => Some(format!("done {}", file.display())),
                    Outcome::Failed(error) => Some(format!("failed {error}")),
                    Outcome::Aborted => None,
                };
                if let Some(result) = result {
                    finished(&pane, &result).await;
                }
            }
            Update::Idle => {
                idle(&pane).await;
                tidy(&pane, false).await;
            }
            Update::Flush(done) => { let _ = done.send(()); }
            Update::Exit(done) => {
                tidy(&pane, true).await;
                let mut args = vec!["set", "-pu", "-t", &pane, STATUS, ";", "set", "-pu", "-t", &pane, RESUME];
                if !child {
                    args.extend([";", "set", "-pu", "-t", &pane, RESULT]);
                }
                let _ = tmux(&args).await;
                let _ = done.send(());
                return;
            }
        }
    }
}

async fn canonical_file(file: &Path) -> PathBuf {
    if let Ok(path) = tokio::fs::canonicalize(file).await {
        return path;
    }
    let home = paths::home();
    if let (Ok(home_path), Ok(relative)) = (tokio::fs::canonicalize(&home).await, file.strip_prefix(&home)) {
        return home_path.join(relative);
    }
    file.into()
}

async fn working(pane: &str) {
    set_replied(pane, false).await;
    let mut args = vec!["set", "-p", "-t", pane, STATUS, "working"];
    for old in [RESULT, SEEN] {
        args.extend([";", "set", "-pu", "-t", pane, old]);
    }
    let _ = tmux(&args).await;
}

async fn finished(pane: &str, result: &str) {
    // A last semicolon would end the tmux command.
    let result = result.split_whitespace().collect::<Vec<_>>().join(" ");
    if tmux(&["set", "-p", "-t", pane, RESULT, result.trim_end_matches(';')]).await.is_ok() {
        set_replied(pane, true).await;
    }
}

async fn idle(pane: &str) {
    let status = |status| format!("set -p -t {pane} {STATUS} {status}");
    let (ready, unseen) = (status("ready"), status("done-unseen"));
    let _ = tmux(&["if", "-F", "-t", pane, "#{&&:#{window_active},#{session_attached}}", &ready, &unseen]).await;
}

/// Show what the shell command prints in less. The tool or command that opened
/// the popup can return before the user closes it.
async fn popup(pane: &str, title: &str, cwd: &Path, command: &[u8]) -> anyhow::Result<()> {
    let command = [command, b" | less -R"].concat();
    let mut popup = Command::new("tmux")
        .args(["display-popup", "-E", "-w", "90%", "-h", "90%", "-t", pane, "-T", title, "-d"]).arg(cwd)
        .arg(OsStr::from_bytes(&command)).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    tokio::spawn(async move { let _ = popup.wait().await; });
    Ok(())
}

pub(super) async fn diff(pane: &str, cwd: &Path) -> anyhow::Result<()> {
    let command = b"{ git -c color.status=always status --short; echo; git -c color.ui=always diff HEAD; } 2>&1";
    popup(pane, " Changes ", cwd, command).await
}

pub(super) async fn log(pane: &str, cwd: &Path, session: &Path) -> anyhow::Result<()> {
    ensure!(tokio::fs::try_exists(session).await?, "There is nothing in this session yet.");
    let mut command = quote(std::env::current_exe()?.as_os_str());
    command.extend_from_slice(b" __log ");
    command.extend(quote(session.as_os_str()));
    popup(pane, " Session ", cwd, &command).await
}

/// The last session in this pane, if it belongs to this directory and is available.
pub(super) async fn left(pane: &str, cwd: &Path) -> Option<PathBuf> {
    let format = format!("#{{{RESUME}}}");
    let text = tmux(&["display-message", "-p", "-t", pane, &format]).await.ok()?;
    let file = marker(&text, cwd)?;
    let file = if file.exists() { file } else { paths::relocated_session(&file)? };
    (!Session::in_use(&file)).then_some(file)
}

fn marker(text: &str, cwd: &Path) -> Option<PathBuf> {
    let decoded = BASE64_URL_SAFE_NO_PAD.decode(text.trim()).ok()?;
    let marker: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    if marker["version"].as_u64() != Some(1) {
        return None;
    }
    let theirs = Path::new(marker["cwd"].as_str()?);
    let same = match (theirs.canonicalize(), cwd.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => theirs == cwd,
    };
    same.then(|| marker["sessionFile"].as_str().map(PathBuf::from)).flatten()
}
#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(version: u64, cwd: &str, file: &str) -> String {
        BASE64_URL_SAFE_NO_PAD.encode(json!({"version": version, "sessionId": "x", "sessionFile": file, "cwd": cwd}).to_string())
    }

    #[test]
    fn a_marker_is_for_its_directory() {
        let good = encoded(1, "/p", "/sessions/x.jsonl");
        assert_eq!(marker(&good, Path::new("/p")), Some(PathBuf::from("/sessions/x.jsonl")));
        assert_eq!(marker(&good, Path::new("/q")), None);
        assert_eq!(marker(&encoded(2, "/p", "/sessions/x.jsonl"), Path::new("/p")), None);
        assert_eq!(marker("@{not base64}", Path::new("/p")), None);
        assert_eq!(marker("", Path::new("/p")), None);
    }
}
