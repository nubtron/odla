//! Install from a trusted checkout and replace the interactive process.

use std::ffi::OsString;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::Context;
use async_trait::async_trait;
use serde_json::{Value, json};
use odla_core::paths;
use odla_core::settings::Settings;
use odla_core::tools::{Tool, ToolCtx, ToolOutput, ToolSpec};

use crate::Setup;

pub const TOOL_NAME: &str = "reload";

pub struct Reload;

#[async_trait]
impl Tool for Reload {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TOOL_NAME.into(),
            description: "Request /reload: rebuild and install Odla from its trusted checkout and resume this \
                          session once idle. Use only if the user asks to reload Odla, and then at once: \
                          no tests, linters or other checks first.".into(),
            parameters: json!({"type": "object", "additionalProperties": false, "properties": {
                "quick": {"type": "boolean", "description": "/reload-quick instead: a less optimised build, in seconds"},
            }}),
        }
    }

    async fn run(&self, arguments: Value, _: &ToolCtx) -> ToolOutput {
        if !arguments.as_object().is_some_and(|all| all.iter().all(|(key, value)| key == "quick" && value.is_boolean())) {
            return ToolOutput::error("reload takes only `quick`, true or false.");
        }
        // The TUI handles the successful tool event after the agent settles.
        ToolOutput::ok("Reload requested. Odla will reload once the session is idle.")
    }
}

/// How to get a new odla.
pub struct Build {
    /// The checkout to install.
    pub source: PathBuf,
    /// What does it instead of Cargo.
    command: Option<String>,
}

/// Read anew each time, so that a change to the settings needs no restart.
pub fn build(cwd: &Path) -> anyhow::Result<Build> {
    let set = Settings::load().reload()?;
    Ok(Build { source: source(cwd, set.from)?, command: set.command })
}

fn source(cwd: &Path, set: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    if let Some(path) = std::env::var_os("ODLA_RELOAD_FROM").filter(|path| !path.is_empty()) {
        return Ok(cwd.join(path));
    }
    if let Some(path) = set {
        return Ok(path);
    }

    // Remember the checkout that built this binary rather than trusting the
    // directory the user happens to be working in.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let checkout = manifest_dir.ancestors().nth(2).filter(|root| {
        manifest_dir.is_absolute()
            && root.join("crates/odla-cli") == manifest_dir
            && manifest_dir.join("Cargo.toml").is_file()
            && root.join("Cargo.toml").is_file()
            && root.join("crates/odla-core/Cargo.toml").is_file()
    });
    checkout.map(Path::to_path_buf).context(
        "The checkout used to build Odla is unavailable. Set reload.from in init.lua to a trusted checkout, or ODLA_RELOAD_FROM before starting Odla.",
    )
}

/// What waits in the place of `odla` when it sleeps.
pub fn ghost(binary: &Path) -> PathBuf {
    binary.with_file_name("odla-ghost")
}

/// What to install `odla-ghost` with, and whether with the quick build, if it is
/// missing after a reload: an odla from before it installs only the new odla.
/// A command of the user has just run, and would do no more the next time.
pub fn without_ghost(cwd: &Path) -> Option<(Build, bool)> {
    let odla = paths::executable().ok()?;
    let build = build(cwd).ok().filter(|build| build.command.is_none())?;
    let missing = !ghost(&odla).exists() && build.source.join("crates/odla-cli/src/bin/odla-ghost.rs").exists();
    missing.then(|| (build, odla.parent().is_some_and(|directory| directory.ends_with("quick"))))
}

/// `quick` builds with the `quick` profile of the checkout instead of `release`.
pub async fn install(build: &Build, quick: bool) -> anyhow::Result<PathBuf> {
    let source = &build.source;
    if let Some(command) = &build.command {
        return run(command, source, quick).await;
    }
    let output = tokio::process::Command::new("cargo")
        .args([
            "install", "--path", "crates/odla-cli", "--bins", "--locked", "--force",
            "--message-format=json-render-diagnostics", "--profile", if quick { "quick" } else { "release" },
        ])
        .current_dir(source)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .with_context(|| format!("running cargo in {}", source.display()))?;
    if !output.status.success() {
        let diagnostics = String::from_utf8_lossy(&output.stderr);
        anyhow::bail!("Cargo install failed ({}).\n{}", output.status, diagnostics.trim_end());
    }
    // Resume with the artifact Cargo just installed, without guessing its
    // target directory or looking up a potentially different binary on PATH.
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|event| {
            (event["reason"] == "compiler-artifact" && event["target"]["name"] == env!("CARGO_PKG_NAME"))
                .then(|| event["executable"].as_str().map(|path| source.join(path)))
                .flatten()
        })
        .context("Cargo did not report an Odla executable")
}

/// Get the new odla from a command of the user, which prints its path last.
async fn run(command: &str, source: &Path, quick: bool) -> anyhow::Result<PathBuf> {
    let child = tokio::process::Command::new("sh")
        .args(["-c", command])
        .current_dir(source)
        .env("ODLA_RELOAD", if quick { "quick" } else { "release" })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("running reload.command in {}", source.display()))?;
    let mut group = Group(child.id());
    let output = child.wait_with_output().await?;
    group.0 = None;
    let printed = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let errors = String::from_utf8_lossy(&output.stderr);
        let said = if errors.trim().is_empty() { &printed } else { &errors };
        anyhow::bail!("reload.command failed ({}).\n{}", output.status, said.trim_end());
    }
    let last = printed.lines().map(str::trim).rfind(|line| !line.is_empty());
    let binary = source.join(last.context("reload.command did not print the path of the new odla")?);
    anyhow::ensure!(binary.is_file(), "reload.command has to print the path of the new odla last, and {} is no file", binary.display());
    Ok(binary)
}

/// Stops all that a command started, unless it ended by itself.
struct Group(Option<u32>);

impl Drop for Group {
    fn drop(&mut self) {
        if let Some(id) = self.0 {
            // SAFETY: it only sends a signal, to the group that the command leads.
            unsafe { libc::killpg(id as i32, libc::SIGKILL) };
        }
    }
}

impl Setup {
    /// The options another odla needs to work like this one.
    pub(crate) fn launch_arguments(&self, session: Option<&Path>) -> Vec<OsString> {
        let mut arguments: Vec<OsString> = ["--model", &self.model.name, "--effort", self.effort.name()].map(Into::into).into();
        if let Some(session) = session {
            arguments.extend(["--session".into(), session.into()]);
        }
        arguments.extend(self.shared.arguments().map(Into::into));
        if self.trust.is_some() {
            arguments.push(self.trust_argument().into());
        }
        arguments.push(if self.shared.shows.results { "--show-results" } else { "--hide-results" }.into());
        if self.shared.shows.thinking {
            arguments.push("--show-thinking".into());
        }
        arguments.push(if self.shared.shows.compact { "--compact" } else { "--hide-compact" }.into());
        arguments
    }
}

/// What starts another odla with this session, even when it has no file yet.
pub fn arguments(setup: &Setup, session: &Path) -> Vec<OsString> {
    setup.launch_arguments(Some(session))
}

/// Returns only if replacing the process fails. The draft, if any, is in a file
/// with no name (`sleep::draft_file`), so its text is on no command line.
pub fn exec(binary: &Path, setup: &Setup, session: &Path, draft: Option<&File>) -> std::io::Error {
    let mut command = std::process::Command::new(binary);
    command.current_dir(&setup.cwd).args(arguments(setup, session));
    if let Some(draft) = draft {
        command.arg(format!("--draft-fd={}", draft.as_raw_fd()));
    }
    command.arg("--reloaded");
    command.exec()
}
