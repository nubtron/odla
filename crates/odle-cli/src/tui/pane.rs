//! What tmux and the tools around it are told about this pane, and popups.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::Context;
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use serde_json::json;
use odle_core::paths;
use odle_core::session::Session;
use odle_core::tools::tmux::{self, CHILD, RESULT, SEEN, STATUS, quote};

/// Which session to open again after tmux restarts, in base64 of JSON.
const RESUME: &str = "@odle_session_resurrect_v1";

/// The tmux pane this process is in, if any. Dropping it clears what was set.
pub struct Pane(Option<String>);

impl Pane {
    /// `works` is whether it starts with a prompt. If it were ready until that is
    /// sent, the agent that started this one could take it to have nothing to do,
    /// and report before it has the reply.
    pub fn new(works: bool) -> Self {
        let pane = Self(tmux::pane());
        if works {
            pane.working();
            return pane;
        }
        pane.tmux(|id| {
            let mut args = vec!["set", "-p", "-t", id, STATUS, "ready"];
            // After a reload, the agent that started this one may still ask for it.
            if std::env::var_os(CHILD).is_none() {
                args.extend([";", "set", "-pu", "-t", id, RESULT]);
            }
            args
        });
        pane
    }

    /// Waits for tmux, so that a later change cannot overtake this one. It
    /// takes a few milliseconds. Not much is lost when it fails.
    fn tmux<'a>(&'a self, args: impl FnOnce(&'a str) -> Vec<&'a str>) {
        if let Some(id) = &self.0 {
            let _ = quiet(Command::new("tmux").args(args(id))).status();
        }
    }

    pub fn session(&self, session: &Session) {
        // Without links in it. A new session's file is not there yet.
        let new = || {
            let home = paths::home();
            Some(home.canonicalize().ok()?.join(session.path.strip_prefix(&home).ok()?))
        };
        let file = session.path.canonicalize().ok().or_else(new).unwrap_or_else(|| session.path.clone());
        let marker = json!({"version": 1, "sessionId": session.id, "sessionFile": file, "cwd": session.cwd()});
        let marker = BASE64_URL_SAFE_NO_PAD.encode(marker.to_string());
        self.tmux(|id| vec!["set", "-p", "-t", id, RESUME, &marker]);
    }

    pub fn working(&self) {
        tmux::set_replied(false);
        self.tmux(|id| {
            let mut args = vec!["set", "-p", "-t", id, STATUS, "working"];
            for old in [RESULT, SEEN] {
                args.extend([";", "set", "-pu", "-t", id, old]);
            }
            args
        });
    }

    /// Whether an agent that was started here works. Then there will be another
    /// reply, which matters only when someone waits for it.
    pub fn is_awaited(&self) -> bool {
        std::env::var_os(CHILD).is_some() && self.0.as_deref().is_some_and(tmux::agents_work)
    }

    /// The work ended, with a result if there is one for who waits for it.
    pub fn idle(&self, result: Option<&str>) {
        if result.is_some() {
            tmux::set_replied(true);
        }
        // One line, and a last `;` would end the tmux command.
        let result = result.map(|text| text.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches(';').to_owned());
        // Named here too: `if` does not pass its pane on.
        let status = |status| format!("set -p -t {} {STATUS} {status}", self.0.as_deref().unwrap_or_default());
        let (ready, unseen) = (status("ready"), status("done-unseen"));
        self.tmux(|id| {
            let mut args = Vec::new();
            if let Some(result) = &result {
                args.extend(["set", "-p", "-t", id, RESULT, result, ";"]);
            }
            args.extend(["if", "-F", "-t", id, "#{&&:#{window_active},#{session_attached}}"]);
            args.extend([ready.as_str(), &unseen]);
            args
        });
    }

    /// Show what the shell command `command` prints in `less`, over the pane.
    fn popup(&self, title: &str, cwd: &Path, command: &[u8]) -> anyhow::Result<()> {
        let id = self.0.as_deref().context("This opens a tmux popup, and odle is not in tmux.")?;
        let command = [command, b" | less -R"].concat();
        let mut tmux = Command::new("tmux");
        tmux.args(["display-popup", "-E", "-w", "90%", "-h", "90%", "-t", id, "-T", title, "-d"]).arg(cwd);
        // Ends when the popup is closed; the agent goes on meanwhile.
        let mut popup = quiet(tmux.arg(OsStr::from_bytes(&command))).spawn()?;
        std::thread::spawn(move || popup.wait());
        Ok(())
    }

    /// The uncommitted changes.
    pub fn diff(&self, cwd: &Path) -> anyhow::Result<()> {
        let command = b"{ git -c color.status=always status --short; echo; git -c color.ui=always diff HEAD; } 2>&1";
        self.popup(" Changes ", cwd, command)
    }

    /// The whole conversation, from the session's file.
    pub fn log(&self, cwd: &Path, session: &Path) -> anyhow::Result<()> {
        anyhow::ensure!(session.exists(), "There is nothing in this session yet.");
        let mut command = quote(std::env::current_exe()?.as_os_str());
        command.extend_from_slice(b" __log ");
        command.extend(quote(session.as_os_str()));
        self.popup(" Session ", cwd, &command)
    }
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.tmux(|id| {
            let mut args = vec!["set", "-pu", "-t", id, STATUS, ";", "set", "-pu", "-t", id, RESUME];
            // The agent that started this one may not have read it yet.
            if std::env::var_os(CHILD).is_none() {
                args.extend([";", "set", "-pu", "-t", id, RESULT]);
            }
            args
        });
    }
}

fn quiet(command: &mut Command) -> &mut Command {
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
}
