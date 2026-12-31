use std::fs::File;
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::process::Command;
use tokio::time::{sleep, timeout};

use crate::sys::process::{Group, keep_reading};
use super::{MAX_LINES, MAX_PRINTED, MAX_WHOLE, Tool, ToolCtx, ToolOutput, ToolSpec, parse, argument, in_cwd};
use crate::extension::go_to_background;
use crate::view::View;

const DEFAULT_TIMEOUT: u64 = 120;
/// How long to wait for more output after the shell exits, in case a process
/// it left in the background still holds the pipe.
const DRAIN: Duration = Duration::from_millis(100);
/// The same when it prints all the time.
const DRAIN_ALL: Duration = Duration::from_secs(1);
/// The most a spilled file may hold: a backstop only, so that a command that prints
/// forever cannot fill the disk (or RAM, where /tmp is a tmpfs). Output a script is
/// given its path for is often larger than the 16 MiB it gets in memory, so this is
/// far larger; the broker already refuses MCP messages over 64 MiB.
pub(super) const SPILL_MAX: usize = 64 * 1024 * 1024;
/// How much spilled output is kept in all, and how long: what sits in a session
/// history may still be read when it is opened again, so this is generous.
const SPILL_TOTAL: u64 = 512 * 1024 * 1024;
const SPILL_OLD: Duration = Duration::from_secs(30 * 24 * 3600);
/// Files changed within this are not pruned for size: another odla may still
/// write to them, or be about to read them.
const SPILL_RECENT: Duration = Duration::from_secs(3600);

const BACKGROUND: &str = "Do not wait: you go on at once and get the result by itself when it ends. For a server, or when \
                          you have other work meanwhile; else just wait, which costs nothing";

/// A timeout in whole seconds, at least one.
fn whole_seconds<'de, D>(deserializer: D) -> Result<Option<Duration>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<u64>::deserialize(deserializer)?.map(|seconds| Duration::from_secs(seconds.max(1))))
}

#[derive(Default)]
pub struct Bash {
    /// Stop a command only after the time that the call gives, if any, and let the
    /// model choose not to wait for it.
    pub patient: bool,
}

#[derive(Deserialize)]
struct BashArgs {
    command: String,
    /// Whole seconds as given; a `Duration` inside, so tests need not wait whole seconds.
    #[serde(default, deserialize_with = "whole_seconds")]
    timeout: Option<Duration>,
    cwd: Option<String>,
    #[serde(default)]
    check: bool,
    #[serde(default)]
    background: bool,
    /// For scripts: files to read stdin from, and to add stderr to.
    stdin_from: Option<PathBuf>,
    stderr_to: Option<PathBuf>,
}

#[async_trait]
impl Tool for Bash {
    fn shell_arguments(&self) -> &'static [&'static str] {
        &["command"]
    }

    fn spec(&self) -> ToolSpec {
        let mut spec = ToolSpec {
            name: "bash".into(),
            description: format!(
                "Run a bash command in the working directory. Returns stdout and stderr together, up to \
                 {MAX_LINES} lines or {} KB; of longer output, the start and the end, and a file with all of it, up to {} MiB. \
                 What it starts with & goes on after it, also at the timeout.",
                MAX_PRINTED / 1024,
                SPILL_MAX / 1024 / 1024
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "cwd": {"type": "string", "description": "Run in this directory instead (relative or absolute)"},
                    "timeout": {
                        "type": "integer", "minimum": 1,
                        "description": if self.patient {
                            "Seconds before the command is stopped (default never)".to_owned()
                        } else {
                            format!("Seconds before the command is stopped (default {DEFAULT_TIMEOUT})")
                        }
                    }
                },
                "required": ["command"]
            }),
        };
        if self.patient {
            spec.parameters["properties"]["background"] = json!({"type": "boolean", "description": BACKGROUND});
        }
        spec
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        View::code("sh", in_cwd(arguments, argument(arguments, "command")))
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let mut args: BashArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        if !self.patient {
            args.timeout.get_or_insert(Duration::from_secs(DEFAULT_TIMEOUT));
        } else if args.background {
            go_to_background();
        }
        match run(&args, ctx).await {
            Ok(output) => output,
            Err(error) => ToolOutput::error(format!("Could not run the command: {error}")),
        }
    }
}

/// Whether `file` can be read within `millis`, so the reader thread notices
/// its receiver going away even when nothing is arriving.
#[cfg(unix)]
fn readable(file: &std::io::PipeReader, millis: i32) -> bool {
    use std::os::fd::{AsFd as _, AsRawFd as _};
    let mut wanted = libc::pollfd { fd: file.as_fd().as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: `wanted` is one valid pollfd for `file`, which outlives the call.
    let ready = unsafe { libc::poll(&mut wanted, 1, millis) };
    ready > 0
}

enum End {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

async fn run(args: &BashArgs, ctx: &ToolCtx) -> std::io::Result<ToolOutput> {
    let (reader, writer) = std::io::pipe()?;
    let stdin = match &args.stdin_from {
        Some(path) => File::open(path)?.into(),
        None => Stdio::null(),
    };
    let stderr = match &args.stderr_to {
        Some(path) => File::options().append(true).open(path)?.into(),
        None => Stdio::from(writer.try_clone()?),
    };
    let mut command = Command::new(crate::sys::bash());
    command
        .arg("-c")
        .arg(&args.command)
        .current_dir(ctx.resolve(args.cwd.as_deref().unwrap_or(".")))
        .stdin(stdin)
        .stdout(writer)
        .stderr(stderr);
    crate::sys::process::configure(&mut command);
    for (name, value) in &ctx.env {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    let mut child = command.spawn()?;
    // The command holds the write end too; without this the pipe never closes.
    drop(command);
    let mut group = Group::new(&child);
    // A thread reads the pipe, as a process in the background may hold it
    // open past the command, and what it forwards is read here. The channel
    // is bounded, so a command printing faster than it is written out waits
    // on the thread instead of filling memory. When this side goes away
    // the thread ends, leaving the pipe to `keep_reading` below.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let mut thread_reader = reader.try_clone()?;
    std::thread::spawn(move || {
        let mut buffer = vec![0; 16 * 1024];
        loop {
            if tx.is_closed() {
                break;
            }
            #[cfg(unix)]
            if !readable(&thread_reader, 100) {
                continue;
            }
            match thread_reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => {
                    if tx.blocking_send(buffer[..read].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let deadline = async {
        match args.timeout {
            Some(limit) => sleep(limit).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    let mut output = Output::new(if ctx.whole { MAX_WHOLE } else { MAX_PRINTED });
    let mut open = true;
    ctx.printed.push(&[]);
    let end = loop {
        tokio::select! {
            biased;
            () = ctx.cancel.cancelled() => break End::Cancelled,
            () = &mut deadline => break End::TimedOut,
            chunk = rx.recv(), if open => match chunk {
                Some(bytes) => {
                    output.push(&bytes)?;
                    ctx.printed.push(&bytes);
                }
                None => open = false,
            },
            status = child.wait() => break End::Exited(status?),
        }
    };
    let background = match &end {
        End::TimedOut => group.stop_foreground(),
        _ => Vec::new(),
    };
    if matches!(end, End::Exited(_)) || !background.is_empty() {
        // Leave background processes alone: the command meant to start them.
        group.detach();
        let _ = child.wait().await;
        timeout(DRAIN_ALL, async {
            while open {
                match timeout(DRAIN, rx.recv()).await {
                    Ok(Some(bytes)) => output.push(&bytes)?,
                    Ok(None) => open = false,
                    Err(_) => break,
                }
            }
            std::io::Result::Ok(())
        })
        .await
        .unwrap_or(Ok(()))?;
        if open {
            keep_reading(reader)?;
        }
    } else {
        drop(group);
        let _ = child.wait().await;
    }

    // Errors can reach the model directly, without the script filtering them.
    let to_script = match &end {
        End::Exited(status) => status.success() || !args.check,
        End::TimedOut => !args.check,
        End::Cancelled => false,
    };
    if !to_script {
        output.max = MAX_PRINTED;
    }
    let (text, output_path) = output.finish_with_path()?;
    Ok(match end {
        End::Exited(status) if ctx.whole => {
            // As shells do for a command ended by a signal.
            let code = crate::sys::process::exit_code(&status);
            if args.check && code != 0 {
                return Ok(ToolOutput::error(format!("exit code {code}\n{text}")));
            }
            ToolOutput { text, data: None, is_error: code != 0, exit_code: Some(code), timed_out: false, output_path, images: Vec::new(), view: None }
        }
        End::Exited(status) if status.success() => {
            ToolOutput::ok(if text.is_empty() { "[No output]".into() } else { text })
        }
        End::Exited(status) => ToolOutput::error(format!("{text}\n[{status}]")),
        End::TimedOut => ToolOutput {
            timed_out: ctx.whole && !args.check,
            output_path,
            ..ToolOutput::error(format!("{text}\n[Stopped after {} s{}]", how_long(args.timeout.unwrap_or_default()), still_running(&background)))
        },
        End::Cancelled => ToolOutput::error(format!("{text}\n[Cancelled]")),
    })
}

/// A limit as the note shows it: whole seconds as before, and a fraction only when a test set one.
fn how_long(limit: Duration) -> String {
    let seconds = limit.as_secs_f64();
    if seconds.fract() == 0.0 { (seconds as u64).to_string() } else { format!("{seconds:.3}").trim_end_matches('0').trim_end_matches('.').to_owned() }
}

/// For the note about a command that was stopped.
fn still_running(background: &[u32]) -> String {
    let pids: Vec<String> = background.iter().map(|pid| pid.to_string()).collect();
    if pids.is_empty() { String::new() } else { format!(", but these processes go on in the background: {}", pids.join(", ")) }
}

/// The start and the end of the output, with everything in a file once it is too long.
pub(crate) struct Output {
    max: usize,
    /// All of it, or once that is too much, at least what [`ends`] says from each end.
    kept: Vec<u8>,
    /// Where in `kept` something is left out.
    gap: Option<usize>,
    /// How much there was in all.
    bytes: usize,
    spill: Option<tempfile::NamedTempFile>,
    /// How much of the output the spill file holds; past the cap it stops growing.
    spilled: usize,
    spill_max: usize,
}

/// A spilled file, in the place for them, pruned as it is made.
pub(super) fn spill_file(prefix: &str, suffix: &str) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::Builder::new().prefix(prefix).suffix(suffix).tempfile_in(spill_dir()?)
}

/// The place for spilled files: only the user can read what is in it.
fn spill_dir() -> std::io::Result<PathBuf> {
    let dir = crate::paths::output();
    crate::sys::private_dir(&dir)?;
    let now = SystemTime::now();
    prune(&dir, now - SPILL_OLD, now - SPILL_RECENT, SPILL_TOTAL);
    Ok(dir)
}

/// Remove spilled files changed before `older`, and enough of the rest, oldest
/// first, that at most `max_total` bytes are left. Files changed at or after
/// `recent` are spared the second: another odla may still write or read them.
fn prune(dir: &Path, older: SystemTime, recent: SystemTime, max_total: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            if !(name.starts_with("odla-output-") || name.starts_with("odla-mcp-")) {
                return None;
            }
            let meta = entry.metadata().ok()?;
            Some((meta.modified().ok()?, meta.len(), entry.path()))
        })
        .collect();
    files.retain(|(modified, _, path)| {
        if *modified < older {
            let _ = std::fs::remove_file(path);
            false
        } else {
            true
        }
    });
    files.sort_by_key(|(modified, _, _)| *modified);
    let mut total: u64 = files.iter().map(|(_, len, _)| *len).sum();
    for (modified, len, path) in &files {
        if total <= max_total {
            break;
        }
        if *modified >= recent {
            continue;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

impl Output {
    /// Keeps `max` bytes, and unless `max` is for a script, [`MAX_LINES`] lines:
    /// see [`ends`].
    pub(crate) fn new(max: usize) -> Self {
        Self { max, kept: Vec::new(), gap: None, bytes: 0, spill: None, spilled: 0, spill_max: SPILL_MAX }
    }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.bytes += bytes.len();
        self.kept.extend_from_slice(bytes);
        if let Some(file) = &mut self.spill {
            let room = self.spill_max.saturating_sub(self.spilled).min(bytes.len());
            file.write_all(&bytes[..room])?;
            self.spilled += room;
        } else if self.kept.len() > self.max {
            self.start_spill()?;
        }
        if self.kept.len() > self.max * 4 {
            self.drop_overwritten();
            let (start, end) = ends(self.max);
            let start = self.gap.unwrap_or(start);
            // Else there is room again.
            if self.kept.len() > self.max * 2 {
                self.kept.drain(start..self.kept.len() - end);
                self.gap = Some(start);
            }
        }
        Ok(())
    }

    /// Of a line that was printed over, as progress bars do, only the last state is for the
    /// model. A script gets, and the file has, all of them.
    fn drop_overwritten(&mut self) {
        if self.max != MAX_WHOLE {
            let after = self.kept.split_off(self.gap.unwrap_or_default());
            self.kept.extend(last_states(&after));
        }
    }

    fn start_spill(&mut self) -> std::io::Result<()> {
        let mut file = spill_file("odla-output-", ".log")?;
        let kept = self.kept.len().min(self.spill_max);
        file.write_all(&self.kept[..kept])?;
        self.spilled = kept;
        self.spill = Some(file);
        Ok(())
    }

    pub(crate) fn finish(self) -> std::io::Result<String> {
        Ok(self.finish_with_path()?.0)
    }

    fn finish_with_path(mut self) -> std::io::Result<(String, Option<PathBuf>)> {
        let max_lines = if self.max == MAX_WHOLE { usize::MAX } else { MAX_LINES };
        let lines = self.kept.iter().filter(|byte| **byte == b'\n').count();
        if self.spill.is_none() && (lines > max_lines || self.kept.len() > self.max) {
            self.start_spill()?;
        }
        self.drop_overwritten();
        let lines = self.kept.iter().filter(|byte| **byte == b'\n').count();
        let fits = self.gap.is_none() && lines <= max_lines && self.kept.len() <= self.max;
        let Some(file) = self.spill.filter(|_| !fits) else {
            return Ok((String::from_utf8_lossy(&self.kept).into_owned(), None));
        };
        let (_, path) = file.keep().map_err(|error| error.error)?;
        let ((start, end), (start_lines, end_lines)) = (ends(self.max), ends(max_lines));
        let start = first(&self.kept[..self.gap.unwrap_or(self.kept.len())], start, start_lines);
        let end = last(&self.kept[self.gap.unwrap_or_default()..], end, end_lines);
        let line = start.iter().filter(|byte| **byte == b'\n').count() + 1;
        let cut = self.bytes - start.len() - end.len();
        let start = String::from_utf8_lossy(start);
        let kept = if self.bytes > self.spilled {
            format!("The first {} KB are in {}", self.spilled.div_ceil(1024), path.display())
        } else {
            format!("All of it is in {}", path.display())
        };
        let text = format!(
            "{start}{}[{} of {} KB were cut here, from line {line} on. {kept}]\n{}",
            if start.is_empty() || start.ends_with('\n') { "" } else { "\n" },
            cut.div_ceil(1024),
            self.bytes.div_ceil(1024),
            String::from_utf8_lossy(end)
        );
        Ok((text, Some(path)))
    }
}

/// `text` with only what follows the last `\r` of each line, but for those at its end:
/// there may be a `\n` next, or nothing to print over it.
fn last_states(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for line in text.split_inclusive(|byte| *byte == b'\n') {
        let end = line.iter().rposition(|byte| !matches!(byte, b'\r' | b'\n')).unwrap_or_default();
        let from = line[..end].iter().rposition(|byte| *byte == b'\r').map_or(0, |at| at + 1);
        out.extend_from_slice(&line[from..]);
    }
    out
}

/// How much of `max` is for the start and for the end, where errors are more often.
fn ends(max: usize) -> (usize, usize) {
    (max / 3, max - max / 3)
}

/// Up to `max` bytes and `lines` lines from the start of `text`. They are whole
/// lines, unless that would leave out more than half: one line can be very long.
fn first(text: &[u8], max: usize, lines: usize) -> &[u8] {
    let part = &text[..max.min(text.len())];
    let ends = part.iter().enumerate().filter(|(_, byte)| **byte == b'\n').map(|(at, _)| at + 1);
    let (count, end) = ends.take(lines).fold((0, 0), |(count, _), end| (count + 1, end));
    if count == lines || end >= part.len() / 2 { &part[..end] } else { part }
}

/// The same from the end of `text`.
fn last(text: &[u8], max: usize, lines: usize) -> &[u8] {
    let from = text.len().saturating_sub(max);
    let part = &text[from..];
    // The end of the last line does not start another.
    let inner = &part[..part.len().saturating_sub(1)];
    let starts = inner.iter().enumerate().rev().filter(|(_, byte)| **byte == b'\n').map(|(at, _)| at + 1);
    let (count, start) = starts.take(lines).fold((0, part.len()), |(count, _), start| (count + 1, start));
    if count == lines || start <= part.len() / 2 { &part[start..] } else { part }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tokio_util::sync::CancellationToken;

    fn ctx() -> ToolCtx {
        ToolCtx { cwd: std::env::temp_dir(), env: Default::default(), cancel: CancellationToken::new(), whole: false, printed: Default::default() }
    }

    async fn bash(command: &str) -> ToolOutput {
        Bash::default().run(json!({"command": command}), &ctx()).await
    }

    /// A command with a limit a test can set below a second, which the tool's seconds cannot.
    async fn timed(command: &str, limit: Duration) -> ToolOutput {
        let args = BashArgs { command: command.into(), timeout: Some(limit), cwd: None, check: false, background: false, stdin_from: None, stderr_to: None };
        run(&args, &ctx()).await.unwrap()
    }

    #[tokio::test]
    async fn merges_streams_and_reports_failure() {
        assert_eq!(bash("echo a; echo b >&2").await, ToolOutput::ok("a\nb\n"));
        let out = bash("echo no; exit 3").await;
        assert!(out.is_error && out.text.contains("no\n") && out.text.contains('3'), "{}", out.text);
    }

    #[tokio::test]
    async fn does_not_wait_for_background_processes() {
        let start = Instant::now();
        assert_eq!(bash("sleep 5 & echo hi").await, ToolOutput::ok("hi\n"));
        assert!(start.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn stops_on_timeout_and_cancel_with_its_children() {
        let marker = tempfile::tempdir().unwrap();
        let file = marker.path().join("late");
        let started = Instant::now();
        let command = format!("(sleep 0.5; touch {}); true", file.display());
        let out = timed(&command, Duration::from_millis(100)).await;
        assert!(out.is_error && out.text.contains("Stopped after 0.1 s"), "{}", out.text);

        let ctx = ctx();
        ctx.cancel.cancel();
        assert!(Bash::default().run(json!({"command": "sleep 9"}), &ctx).await.text.contains("Cancelled"));
        // Past when the child would have touched it, it has not: it did not outlive the timeout.
        while started.elapsed() < Duration::from_millis(550) {
            assert!(!file.exists(), "the child outlived the timeout");
            sleep(Duration::from_millis(10)).await;
        }
        assert!(!file.exists(), "the child outlived the timeout");
    }

    /// On Unix what a command started with `&` goes on, so there is nothing like this.
    #[cfg(windows)]
    #[tokio::test]
    async fn stops_also_what_lost_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let (begun, late) = (dir.path().join("begun"), dir.path().join("late"));
        let ctx = ToolCtx { cwd: dir.path().into(), ..ctx() };
        let command = "bash -c '(touch begun; sleep 3; touch late) & until [ -e begun ]; do sleep .01; done'; sleep 9";
        let args = BashArgs { command: command.into(), timeout: Some(Duration::from_secs(2)), cwd: None, check: false, background: false, stdin_from: None, stderr_to: None };
        let out = run(&args, &ctx).await.unwrap();
        assert!(out.is_error && begun.exists() && !late.exists(), "{}", out.text);
        sleep(Duration::from_millis(2500)).await;
        assert!(!late.exists(), "it outlived the timeout");
    }

    /// Whether `file` gets longer within `within`, looked for every 10 ms rather than waited out.
    async fn grows(file: &std::path::Path, within: Duration) -> bool {
        let size = || std::fs::metadata(file).map_or(0, |file| file.len());
        let before = size();
        let end = Instant::now() + within;
        while Instant::now() < end {
            if size() > before {
                return true;
            }
            sleep(Duration::from_millis(10)).await;
        }
        size() > before
    }

    /// Processes in the background, killed also when an assertion fails before the end.
    #[cfg(unix)]
    struct Background(Vec<rustix::process::Pid>);

    #[cfg(unix)]
    impl Background {
        fn new<'a>(pids: impl IntoIterator<Item = &'a str>) -> Self {
            Self(pids.into_iter().map(|pid| rustix::process::Pid::from_raw(pid.parse().unwrap()).unwrap()).collect())
        }
    }

    #[cfg(unix)]
    impl Drop for Background {
        fn drop(&mut self) {
            for &pid in &self.0 {
                // It may have ended by itself.
                let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
            }
        }
    }

    /// Prints, and then writes to a file, so a print that fails is noticed. It ends by itself,
    /// as it is in a session of its own and would outlive tests that are interrupted.
    fn server(file: &std::path::Path) -> String {
        format!("(while ((SECONDS < 20)) && sleep 0.1; do echo tick; echo tick >> {}; done) &", file.display())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_server_goes_on_after_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ticks");
        let out = bash(&format!("{} echo $!", server(&file))).await;
        let server = Background::new(out.text.lines().next());
        assert!(!out.is_error && grows(&file, Duration::from_secs(2)).await, "{}", out.text);
        drop(server);
        assert!(!grows(&file, Duration::from_millis(300)).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn output_without_end_from_the_background_is_not_waited_for() {
        let start = Instant::now();
        // Without end as far as the test goes, but not when the test is interrupted.
        let out = bash("(while ((SECONDS < 20)); do echo tick; done) & echo $!").await;
        let elapsed = start.elapsed();
        let _printing = Background::new(out.text.lines().find(|line| line.parse::<i32>().is_ok()));
        assert!(elapsed < Duration::from_secs(4) && !out.is_error, "{elapsed:?}");
        if let Some(path) = out.text.lines().find_map(|line| line.split_once("All of it is in ")) {
            std::fs::remove_file(path.1.trim_end_matches(']')).unwrap();
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_timeout_stops_only_what_is_waited_for() {
        // As odla does. Without it, commands ignore SIGINT when what started the test does.
        let _handler = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (server_file, late) = (dir.path().join("ticks"), dir.path().join("late"));
        let started = Instant::now();
        // The last part ignores nothing but does not end at a SIGINT either.
        let command = format!("{} (trap : INT; sleep 0.5; touch {}); true", server(&server_file), late.display());
        let out = timed(&command, Duration::from_millis(100)).await;
        let (_, pids) = out.text.split_once("go on in the background: ").expect(&out.text);
        let server = Background::new(pids.trim_end_matches(']').split(", "));
        assert!(out.is_error && grows(&server_file, Duration::from_secs(2)).await, "{}", out.text);
        drop(server);
        // Past when the stopped part would have touched it, it has not.
        while started.elapsed() < Duration::from_millis(550) {
            assert!(!late.exists(), "the stopped part went on");
            sleep(Duration::from_millis(10)).await;
        }
        assert!(!late.exists() && !grows(&server_file, Duration::from_millis(300)).await);
    }

    #[tokio::test]
    async fn long_output_keeps_both_ends_and_saves_all() {
        let out = bash("seq 100001 400000").await;
        assert!(out.text.len() <= MAX_PRINTED + 300 && out.text.starts_with("100001\n100002\n") && out.text.ends_with("\n400000\n"));
        let lines: Vec<&str> = out.text.lines().collect();
        let note = lines.iter().position(|line| line.starts_with('[')).unwrap();
        assert!(lines[note].contains(&format!("from line {} on", note + 1)), "{}", lines[note]);
        // Two thirds are from the end, in whole lines.
        let start: usize = lines[..note].iter().map(|line| line.len() + 1).sum();
        let end: usize = lines[note + 1..].iter().map(|line| line.len() + 1).sum();
        assert!((MAX_PRINTED / 3 - 10..=MAX_PRINTED / 3).contains(&start), "{start}");
        assert!((MAX_PRINTED * 2 / 3 - 10..=MAX_PRINTED * 2 / 3).contains(&end), "{end}");
        let path = lines[note].rsplit(' ').next().unwrap().trim_end_matches(']');
        assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 300_000);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn only_the_last_state_of_a_line_is_shown() {
        let states = |text: &str| String::from_utf8(last_states(text.as_bytes())).unwrap();
        assert_eq!(states("a\n1%\r2%\r3%\nb"), "a\n3%\nb");
        assert_eq!(states("\r1%\r2%\r"), "2%\r");
        assert_eq!(states("a\r\n\r\nb\r\r\n\n"), "a\r\n\r\nb\r\r\n\n");
    }

    #[test]
    fn progress_bars_take_no_room_but_are_in_the_file() {
        let shown = |parts: &[&str], max: usize| {
            let mut output = Output::new(max);
            for part in parts {
                output.push(part.as_bytes()).unwrap();
            }
            output.finish_with_path().unwrap()
        };
        let bar: String = (0..20_000).map(|n| format!("\r{n} of 20000")).collect();
        // In pieces that end anywhere, as a pipe gives them.
        let pieces: Vec<&str> = bar.as_bytes().chunks(997).map(|piece| std::str::from_utf8(piece).unwrap()).collect();
        let all = [&["begin\n"][..], &pieces, &["\nend\n"]].concat();
        assert_eq!(shown(&all, MAX_PRINTED), ("begin\n19999 of 20000\nend\n".into(), None));
        assert_eq!(shown(&all, MAX_WHOLE).0, format!("begin\n{bar}\nend\n"));

        // With so much else that it is cut, before and after the bar.
        let lines: String = (0..20_000).map(|n| format!("line {n}\n")).collect();
        let (text, path) = shown(&[&[lines.as_str()][..], &all].concat(), MAX_PRINTED);
        assert!(text.starts_with("line 0\n") && text.ends_with("line 19999\nbegin\n19999 of 20000\nend\n"), "{text}");
        assert!(text.len() <= MAX_PRINTED + 300 && text.matches("line 0\n").count() == 1);
        let path = path.unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("{lines}begin\n{bar}\nend\n"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn whole_lines_are_kept_unless_one_is_very_long() {
        assert_eq!(first(b"one\ntwo\nthree\n", 10, 9), b"one\ntwo\n");
        assert_eq!(first(b"one\ntwo\nthree\n", 10, 1), b"one\n");
        assert_eq!(first(b"1\naaaaaaaaaaaaaaaa", 10, 9), b"1\naaaaaaaa");
        assert_eq!(last(b"one\ntwo\nthree\n", 11, 9), b"two\nthree\n");
        assert_eq!(last(b"one\ntwo\nthree\n", 11, 1), b"three\n");
        assert_eq!(last(b"aaaaaaaaaaaaaaaa\n1\n", 10, 9), b"aaaaaaa\n1\n");
    }

    #[test]
    fn a_spill_stops_at_its_cap_but_the_count_goes_on() {
        let mut output = Output::new(1024);
        output.spill_max = 3000;
        for chunk in vec![b'a'; 10_000].chunks(997) {
            output.push(chunk).unwrap();
        }
        let (text, path) = output.finish_with_path().unwrap();
        let path = path.unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 3000);
        assert_eq!(std::fs::read(&path).unwrap(), vec![b'a'; 3000]);
        assert!(text.contains("9 of 10 KB were cut here") && text.contains("The first 3 KB are in"), "{text}");
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn pruning_removes_old_spills_and_spares_recent_ones() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["odla-output-a.log", "odla-mcp-b.png"] {
            std::fs::write(dir.path().join(name), vec![0; 600]).unwrap();
        }
        std::fs::write(dir.path().join("keep.txt"), b"x").unwrap();
        let spills = |dir: &Path| {
            std::fs::read_dir(dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().starts_with("odla-")).count()
        };
        let now = SystemTime::now();
        prune(dir.path(), SystemTime::UNIX_EPOCH, SystemTime::UNIX_EPOCH, 0);
        assert_eq!(spills(dir.path()), 2, "recent spills are spared");
        prune(dir.path(), SystemTime::UNIX_EPOCH, now + Duration::from_secs(3600), 1000);
        assert_eq!(spills(dir.path()), 1, "oldest first, until the rest fits");
        prune(dir.path(), now + Duration::from_secs(3600), SystemTime::UNIX_EPOCH, u64::MAX);
        assert_eq!(spills(dir.path()), 0, "older than the cutoff is removed");
        assert!(dir.path().join("keep.txt").exists());
    }

    /// What a script gets has a much higher limit, but not when the command failed.
    #[tokio::test]
    async fn a_failure_in_a_script_is_cut_as_for_the_model() {
        let ctx = ToolCtx { whole: true, ..ctx() };
        for (command, size) in [("seq 1 300000", 1_988_895), ("yes | head -c 70000000", 70_000_000)] {
            let out = Bash::default().run(json!({"command": format!("{command}; exit 3"), "check": true}), &ctx).await;
            assert!(out.is_error && out.text.len() <= MAX_PRINTED + 300, "{}", out.text.len());
            let note = out.text.lines().find(|line| line.contains("were cut here")).unwrap();
            let path = note.rsplit(' ').next().unwrap().trim_end_matches(']');
            assert_eq!(std::fs::metadata(path).unwrap().len(), size.min(SPILL_MAX) as u64);
            if size > SPILL_MAX {
                assert!(note.contains(&format!("The first {} KB are in", SPILL_MAX / 1024)), "{note}");
            }
            std::fs::remove_file(path).unwrap();
        }
    }
}
