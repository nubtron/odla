//! The tmux terminal workspace adapter.

mod pane;

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::Write as _;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::process::Command;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

use crate::settings::Settings;
use crate::tools::{Env, shell_quote as quote};
use super::terminal::{TerminalWorkspace, OpenPane, Pane, PaneChange, PaneResult, Placement, SessionLocation, Status};
use super::process_running;

pub(super) const NAME: &str = "tmux";
const OWNER: &str = "@odla_owner";
const LABEL: &str = "@odla_agent";
const RESULT: &str = "@odla_result";
const SEEN: &str = "@odla_seen";
const STATUS: &str = "@pi_agent_status";
const TOPIC: &str = "@odla_topic";
const DIRECTION: &str = "#{?#{e|>:#{pane_width},#{e|*:#{pane_height},4}},-h,-v}";
/// How long a tmux call may take. It only asks the server for metadata, which
/// takes milliseconds; a server that does not answer is wedged, and waiting
/// for it would only hang whoever called.
const TIMEOUT: Duration = Duration::from_secs(2);

struct Tmux {
    pane: String,
    instance: String,
}

pub(super) fn detect(_: &Settings) -> BoxFuture<'_, Option<Arc<dyn TerminalWorkspace>>> {
    Box::pin(async {
        std::env::var_os("TMUX").filter(|value| !value.is_empty())?;
        let pane = std::env::var("TMUX_PANE").ok().filter(|id| is_id(id))?;
        let format = "#{pane_id} #{pid} #{start_time}";
        let found = timeout(Duration::from_secs(1), tmux(&["display-message", "-p", "-t", &pane, format])).await.ok()?.ok()?;
        let (id, server) = found.split_once(' ')?;
        let (pid, started) = server.split_once(' ')?;
        if id != pane {
            return None;
        }
        Some(Arc::new(Tmux { pane, instance: format!("tmux:{pid}:{started}") }) as Arc<dyn TerminalWorkspace>)
    })
}

#[async_trait]
impl TerminalWorkspace for Tmux {
    fn instance(&self) -> &str {
        &self.instance
    }

    fn current_pane(&self) -> &str {
        &self.pane
    }

    fn instance_running(&self, instance: &str) -> Option<bool> {
        if instance == self.instance {
            return Some(true);
        }
        let (pid, _) = instance.strip_prefix("tmux:")?.split_once(':')?;
        (!process_running(pid.parse().ok()?)).then_some(false)
    }

    fn can_capture(&self) -> bool {
        true
    }

    fn can_show_popup(&self) -> bool {
        true
    }

    async fn open(&self, request: OpenPane<'_>) -> anyhow::Result<Option<String>> {
        if request.cancel.is_cancelled() {
            return Ok(None);
        }
        let content = launch_script(request.command, request.env, request.capture_to);
        let script = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
            let mut script = tempfile::Builder::new().prefix("odla-pane-").tempfile()?;
            script.write_all(&content)?;
            Ok(script.into_temp_path())
        }).await??;
        let foreground = matches!(request.placement, Placement::Foreground);
        let opened = if foreground {
            let direction = tmux(&["display-message", "-p", "-t", &self.pane, DIRECTION]).await?;
            if request.cancel.is_cancelled() {
                return Ok(None);
            }
            output(Command::new("tmux").args(["split-window", &direction, "-t", &self.pane, "-P", "-F", "#{pane_id}", "-c"])
                .arg(request.cwd).arg(crate::sys::bash()).arg(script.as_os_str())).await?
        } else {
            let Some(opened) = place(&self.pane, request.cwd, &script, request.cancel).await? else {
                return Ok(None);
            };
            opened
        };
        // The pane's shell deletes the script once it starts.
        script.keep()?;
        if let Some(owner) = request.owner {
            let mut args = vec!["set", "-p", "-t", &opened, OWNER, owner];
            if let Some(label) = request.label {
                args.extend([";", "set", "-p", "-t", &opened, LABEL, label.trim_end_matches(';')]);
            }
            let _ = tmux(&args).await;
        }
        Ok(Some(opened))
    }

    async fn panes(&self) -> anyhow::Result<Vec<Pane>> {
        let format = [
            "#{pane_id}", "#{session_id}", &format!("#{{{OWNER}}}"), &format!("#{{{SEEN}}}"), "#{&&:#{window_active},#{session_attached}}",
            "#{pane_dead}", "#{pane_pid}", &format!("#{{{STATUS}}}"), &format!("#{{{RESULT}}}"), &format!("#{{{LABEL}}}"), &format!("#{{{TOPIC}}}"),
        ].join(SEPARATOR);
        let panes = tmux(&["list-panes", "-a", "-F", &format]).await?;
        let mut panes: Vec<_> = panes.lines().filter_map(read_pane).collect();
        panes.sort_by_key(|pane| pane.id.trim_start_matches('%').parse::<u64>().unwrap_or_default());
        Ok(panes)
    }

    async fn close(&self, pane: &str) -> anyhow::Result<()> {
        match tmux(&["kill-pane", "-t", target(pane)?]).await {
            // What ran in it may end just before.
            Err(error) if !error.to_string().contains("can't find pane") => Err(error),
            _ => Ok(()),
        }
    }

    async fn focus(&self, pane: &str) -> anyhow::Result<()> {
        let window = tmux(&["display-message", "-p", "-t", target(pane)?, "#{window_id}"]).await?;
        let window = window.trim().to_owned();
        tmux(&["select-pane", "-t", target(pane)?]).await.map(drop)?;
        tmux(&["select-window", "-t", window.as_str()]).await.map(drop)
    }

    async fn update(&self, pane: &str, change: PaneChange<'_>) -> anyhow::Result<()> {
        let pane = target(pane)?;
        let result;
        let seen;
        let topic;
        let mut args = match change {
            PaneChange::Ready { .. } => vec!["set", "-p", "-t", pane, STATUS, "ready"],
            PaneChange::Working => vec!["set", "-p", "-t", pane, STATUS, "working", ";", "set", "-pu", "-t", pane, SEEN],
            PaneChange::Idle => {
                let ready = format!("set -p -t {pane} {STATUS} ready");
                let unseen = format!("set -p -t {pane} {STATUS} done-unseen");
                return tmux(&["if", "-F", "-t", pane, "#{&&:#{window_active},#{session_attached}}", &ready, &unseen]).await.map(drop);
            }
            PaneChange::Result(r) => {
                result = match r {
                    PaneResult::Done(file) => format!("done {}", file.display()),
                    PaneResult::Failed(error) => format!("failed {}", error.split_whitespace().collect::<Vec<_>>().join(" ")),
                };
                vec!["set", "-p", "-t", pane, RESULT, result.trim_end_matches(';')]
            }
            PaneChange::Seen(timestamp) => {
                seen = timestamp.to_string();
                vec!["set", "-p", "-t", pane, SEEN, &seen]
            }
            PaneChange::Topic(Some(text)) => {
                topic = text.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches(';').to_owned();
                if topic.is_empty() {
                    vec!["set", "-pu", "-t", pane, TOPIC]
                } else {
                    vec!["set", "-p", "-t", pane, TOPIC, &topic]
                }
            }
            PaneChange::Topic(None) => vec!["set", "-pu", "-t", pane, TOPIC],
            PaneChange::Clear { .. } => vec!["set", "-pu", "-t", pane, STATUS, ";", "set", "-pu", "-t", pane, TOPIC],
        };
        if matches!(change, PaneChange::Working | PaneChange::Ready { clear_result: true } | PaneChange::Clear { clear_result: true }) {
            args.extend([";", "set", "-pu", "-t", pane, RESULT]);
        }
        tmux(&args).await.map(drop)
    }

    async fn screen(&self, pane: &str) -> anyhow::Result<String> {
        tmux(&["capture-pane", "-p", "-J", "-S", "-", "-t", target(pane)?]).await
    }

    async fn popup(&self, title: &str, cwd: &Path, command: &[u8]) -> anyhow::Result<()> {
        let mut popup = Command::new("tmux")
            .args(["display-popup", "-E", "-w", "90%", "-h", "90%", "-t", &self.pane, "-T", title, "-d"]).arg(cwd)
            .arg(unsafe { OsStr::from_encoded_bytes_unchecked(command) }).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
        tokio::spawn(async move { let _ = popup.wait().await; });
        Ok(())
    }

    async fn previous_session(&self) -> Option<SessionLocation> {
        pane::previous_session(&self.pane).await
    }

    async fn remember_session(&self, session: Option<&SessionLocation>) -> anyhow::Result<()> {
        pane::remember(&self.pane, session).await
    }
}

fn target(pane: &str) -> anyhow::Result<&str> {
    if !is_id(pane) {
        bail!("`{pane}` is not a tmux pane ID");
    }
    Ok(pane)
}

fn is_id(pane: &str) -> bool {
    pane.strip_prefix('%').is_some_and(|number| !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Between what tmux says of a pane. Not a control character: tmux writes those as `\037`
/// since 3.4, and as `_` where the locale is not UTF-8.
const SEPARATOR: &str = "<|>";

fn read_pane(line: &str) -> Option<Pane> {
    let fields: Vec<_> = line.splitn(11, SEPARATOR).collect();
    let [id, group, owner, seen, visible, dead, pid, status, result, label, topic] = fields[..] else { return None };
    let result = match result.split_once(' ') {
        Some(("done", path)) => Some(PaneResult::Done(path.into())),
        Some(("failed", error)) => Some(PaneResult::Failed(error.into())),
        _ => None,
    };
    Some(Pane {
        id: id.into(), group: group.into(), pid: pid.parse().ok(), running: dead == "0", visible: visible == "1",
        owner: (!owner.is_empty()).then(|| owner.into()), label: (!label.is_empty()).then(|| label.into()),
        topic: (!topic.is_empty()).then(|| topic.into()),
        status: match status { "working" => Status::Working, "" => Status::Starting, _ => Status::Ready },
        seen: seen.parse().ok(), result,
    })
}

async fn output(command: &mut Command) -> anyhow::Result<String> {
    let output = timeout(TIMEOUT, command.output())
        .await
        .map_err(|_| anyhow!("tmux took more than {} s", TIMEOUT.as_secs()))?
        .context("running tmux")?;
    if !output.status.success() {
        bail!("tmux: {}", String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end_matches('\n').to_owned())
}

async fn tmux(args: &[&str]) -> anyhow::Result<String> {
    output(Command::new("tmux").args(args).kill_on_drop(true)).await
}

/// The start of a script for a new pane: it removes itself, and exports what `bash`
/// here has, with the changes of `env`. A new pane has the environment tmux was
/// started with, not this process's, and passing ours as arguments would show any
/// keys in it to other users.
fn exports(env: &Env) -> Vec<u8> {
    let mut text = b"rm -f \"$0\"\n".to_vec();
    let mut all: BTreeMap<OsString, Option<OsString>> = std::env::vars_os().map(|(name, value)| (name, Some(value))).collect();
    all.extend(env.iter().map(|(name, value)| (name.into(), value.as_ref().map(OsString::from))));
    for (name, value) in all {
        let name = name.to_string_lossy();
        let bytes = name.as_bytes();
        let valid = bytes.iter().all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
            && bytes.first().is_some_and(|byte| !byte.is_ascii_digit());
        // These belong to the pane and its shell, some of them read-only.
        let own = [&b"TMUX"[..], b"TERM", b"BASH"].iter().any(|start| bytes.starts_with(start))
            || matches!(bytes, b"PWD" | b"OLDPWD" | b"SHLVL" | b"SHELLOPTS" | b"UID" | b"EUID" | b"PPID" | b"_");
        if valid && !own {
            text.extend_from_slice(if value.is_some() { b"export " } else { b"unset " });
            text.extend_from_slice(bytes);
            if let Some(value) = value {
                text.push(b'=');
                text.extend(quote(&value));
            }
            text.push(b'\n');
        }
    }
    text
}

fn launch_script(command: &[u8], env: &Env, capture_to: Option<&Path>) -> Vec<u8> {
    let mut text = exports(env);
    if let Some(directory) = capture_to {
        text.extend_from_slice(b"_odla_record=");
        text.extend(quote(directory.as_os_str()));
        text.push(b'\n');
        text.extend_from_slice(COPY);
        text.extend(quote(unsafe { OsStr::from_encoded_bytes_unchecked(command) })); // SAFETY: the bytes are a command string;
        text.extend_from_slice(KEEP_CODE);
    } else {
        text.extend_from_slice(command);
        text.push(b'\n');
    }
    text
}

/// tmux expands `#` and `%` in the command. A Ctrl-C is for the command alone, and what
/// this shell says about its end is not output.
const COPY: &[u8] = br#"_odla_to=$(printf %q "$_odla_record/output"); _odla_to=${_odla_to//\#/##}; _odla_to=${_odla_to//\%/%%}
tmux pipe-pane -t "$TMUX_PANE" "exec cat > $_odla_to"
trap : INT QUIT
exec 3>&2 2> /dev/null
bash -c "#;
const KEEP_CODE: &[u8] = br#" 2>&3 3>&-
_odla_code=$?
printf '\033]5379;end-%s\a' $$
for _ in {1..100}; do
    tail -c 4096 "$_odla_record/output" | LC_ALL=C grep -aq "5379;end-$$" && break
    sleep .05
done
echo $_odla_code > "$_odla_record/code"
"#;

/// The window for work started in a window named `name`: `<name>/jobs`, or
/// that window itself when it already is one, so work started there stays there.
fn jobs_name(name: &str) -> String {
    format!("{}/jobs", name.strip_suffix("/jobs").unwrap_or(name))
}

/// The id of the window named `name`, in `list-windows` lines of `<id> <name>`.
fn window_named<'a>(windows: &'a str, name: &str) -> Option<&'a str> {
    windows.lines().filter_map(|line| {
        let (id, shown) = line.split_once(' ')?;
        (shown == name).then_some(id)
    }).next()
}

async fn place(owner: &str, cwd: &Path, script: &Path, cancel: &CancellationToken) -> anyhow::Result<Option<String>> {
    let launch = |args: &[&str]| {
        let mut command = Command::new("tmux");
        command.args(args).arg("-c").arg(cwd).args(["-P", "-F", "#{pane_id}", "bash"]).arg(script);
        command
    };
    let window = tmux(&["display-message", "-p", "-t", owner, "#{window_id} #{window_name}"]).await?;
    let (window, name) = window.split_once(' ').context("tmux did not name the window")?;
    let name = jobs_name(name);
    // All background work goes in the jobs window, never beside the owner:
    // splitting the owner's window would shrink what is being watched there.
    let windows = tmux(&["list-windows", "-t", window, "-F", "#{window_id} #{window_name}"]).await.unwrap_or_default();
    if let Some(jobs) = window_named(&windows, &name) {
        // Beside one of the owner's own panes there when it has one, so its
        // panes cluster; else beside the largest pane there, the user's included.
        let ours = format!("#{{==:#{{{OWNER}}},{owner}}}");
        let format = format!("#{{e|*:#{{pane_width}},#{{pane_height}}}} {DIRECTION} {ours} #{{pane_id}}");
        let panes = tmux(&["list-panes", "-t", jobs, "-F", &format]).await.unwrap_or_default();
        let mut beside: Vec<(bool, u64, &str, &str)> = panes.lines().filter_map(|line| {
            let mut fields = line.split(' ');
            let area = fields.next()?.parse().ok()?;
            let direction = fields.next()?;
            let own = fields.next()? == "1";
            let id = fields.next()?;
            Some((own, area, direction, id))
        }).collect();
        beside.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        for (_, _, direction, pane) in beside {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            // Fails when there is no room beside that pane; try the next.
            if let Ok(pane) = output(&mut launch(&["split-window", "-d", direction, "-t", pane])).await {
                return Ok(Some(pane));
            }
        }
    }
    if cancel.is_cancelled() {
        return Ok(None);
    }
    // No jobs window yet, or no room in it: make one after the owner's.
    output(&mut launch(&["new-window", "-d", "-a", "-t", window, "-n", &name])).await.map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quoted_word_reaches_the_command_as_it_is() {
        let text = "it's $HOME `x` \"y\"\nz\\";
        let mut command = b"printf %s ".to_vec();
        command.extend(quote(OsStr::new(text)));
        let output = std::process::Command::new(crate::sys::bash()).arg("-c").arg(unsafe { OsStr::from_encoded_bytes_unchecked(&command) }).output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), text);
    }

    #[test]
    fn a_pane_gets_the_changed_environment() {
        let env = Env::from([("ODLA_T".into(), Some("it's".into())), ("HOME".into(), None), ("a;b".into(), Some("x".into()))]);
        let text = String::from_utf8(launch_script(b"true", &env, None)).unwrap();
        assert!(text.contains("\nexport ODLA_T='it'\\''s'\n") && text.contains("\nunset HOME\n"), "{text}");
        assert!(!text.contains("export HOME=") && !text.contains("a;b"));
    }

    #[test]
    fn jobs_windows_are_named_after_the_window_they_serve() {
        assert_eq!(jobs_name("odla"), "odla/jobs");
        assert_eq!(jobs_name("odla/jobs"), "odla/jobs");
        assert_eq!(window_named("@1 main\n@2 main/jobs\n@3 other", "main/jobs"), Some("@2"));
        assert_eq!(window_named("@1 main\n@3 other", "main/jobs"), None);
    }

    #[test]
    fn a_pane_is_read() {
        let line = ["%3", "$0", "%0", "17", "1", "0", "42", "ready", "done /a b", "agent x", "a topic"].join(SEPARATOR);
        assert!(line.bytes().all(|byte| (b' '..=b'~').contains(&byte)), "tmux changes others");
        let pane = read_pane(&line).unwrap();
        assert_eq!((pane.id.as_str(), pane.owner.as_deref(), pane.pid, pane.topic.as_deref()), ("%3", Some("%0"), Some(42), Some("a topic")));
        assert!(pane.running && matches!(pane.result, Some(PaneResult::Done(_))));
    }

    #[test]
    fn only_ids_of_panes_are_taken() {
        assert!(is_id("%5") && is_id("%120"));
        assert!(!is_id("%") && !is_id("5") && !is_id("%5}") && !is_id("jobs"));
    }
}
