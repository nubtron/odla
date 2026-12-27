//! Install from a trusted checkout and replace the interactive process.

use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::Context;
use async_trait::async_trait;
use serde_json::{Value, json};
use odle_core::tools::{Tool, ToolCtx, ToolOutput, ToolSpec};

use crate::Setup;

pub const TOOL_NAME: &str = "reload";

pub struct Reload;

#[async_trait]
impl Tool for Reload {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: TOOL_NAME.into(),
            description: "Request /reload: rebuild and install Odle from its trusted checkout and resume this \
                          session once idle. Use only if the user asks to reload Odle, and then at once: \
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
        ToolOutput::ok("Reload requested. Odle will reload once the session is idle.")
    }
}

pub fn source(cwd: &Path) -> anyhow::Result<PathBuf> {
    if let Some(path) = std::env::var_os("ODLE_RELOAD_FROM").filter(|path| !path.is_empty()) {
        return Ok(cwd.join(path));
    }

    // Remember the checkout that built this binary rather than trusting the
    // directory the user happens to be working in.
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let checkout = manifest_dir.ancestors().nth(2).filter(|root| {
        manifest_dir.is_absolute()
            && root.join("crates/odle-cli") == manifest_dir
            && manifest_dir.join("Cargo.toml").is_file()
            && root.join("Cargo.toml").is_file()
            && root.join("crates/odle-core/Cargo.toml").is_file()
    });
    checkout.map(Path::to_path_buf).context(
        "The checkout used to build Odle is unavailable. Set ODLE_RELOAD_FROM to a trusted checkout before starting Odle.",
    )
}

/// What waits in the place of `odle` when it sleeps.
pub fn ghost(odle: &Path) -> PathBuf {
    odle.with_file_name("odle-ghost")
}

/// The checkout to install `odle-ghost` from, and whether with the quick build, if it is
/// missing after a reload: an odle from before it installs only the new odle.
pub fn without_ghost(cwd: &Path) -> Option<(PathBuf, bool)> {
    let odle = std::env::current_exe().ok()?;
    let source = source(cwd).ok()?;
    let missing = !ghost(&odle).exists() && source.join("crates/odle-cli/src/bin/odle-ghost.rs").exists();
    missing.then(|| (source, odle.parent().is_some_and(|directory| directory.ends_with("quick"))))
}

/// `quick` builds with the `quick` profile of the checkout instead of `release`.
pub async fn install(source: &Path, quick: bool) -> anyhow::Result<PathBuf> {
    let output = tokio::process::Command::new("cargo")
        .args([
            "install", "--path", "crates/odle-cli", "--bins", "--locked", "--force",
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
            (event["reason"] == "compiler-artifact" && event["target"]["name"] == "odle")
                .then(|| event["executable"].as_str().map(|path| source.join(path)))
                .flatten()
        })
        .context("Cargo did not report an Odle executable")
}

/// What starts another odle with `session` as it is in this one.
pub fn arguments(setup: &Setup, session: &Path) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = ["--model", &setup.model.name, "--effort", setup.effort.name()].map(Into::into).into();
    // A session that hasn't received a prompt yet doesn't have a file.
    if session.exists() {
        arguments.extend(["--session".into(), session.into()]);
    }
    arguments.extend(setup.shared.arguments().map(Into::into));
    if setup.trust.is_some() {
        arguments.push(setup.trust_argument().into());
    }
    arguments
}

/// Returns only if replacing the process fails.
pub fn exec(binary: &Path, setup: &Setup, session: &Path, draft: &str) -> std::io::Error {
    let mut command = std::process::Command::new(binary);
    command.current_dir(&setup.cwd).args(arguments(setup, session));
    if !draft.is_empty() {
        // In one argument, as a draft may start with a dash.
        command.arg(format!("--draft={draft}"));
    }
    command.arg("--reloaded");
    command.exec()
}
