//! Install from a trusted checkout and replace the interactive process.

use std::ffi::OsString;
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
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
                          session once idle. When asked to reload, call this at once, without checks or tests \
                          first: its build shows whether it compiles.".into(),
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
#[cfg(unix)]
pub fn ghost(binary: &Path) -> PathBuf {
    binary.with_file_name("odla-ghost")
}

/// What to install `odla-ghost` with, and whether with the quick build, if it is
/// missing after a reload: an odla from before it installs only the new odla.
/// A command of the user has just run, and would do no more the next time.
#[cfg(unix)]
pub fn without_ghost(cwd: &Path) -> Option<(Build, bool)> {
    let odla = paths::executable().ok()?;
    let build = build(cwd).ok().filter(|build| build.command.is_none())?;
    let missing = !ghost(&odla).exists() && build.source.join("crates/odla-cli/src/bin/odla-ghost.rs").exists();
    missing.then(|| (build, odla.parent().is_some_and(|directory| directory.ends_with("quick"))))
}

/// `quick` builds with the `quick` profile of the checkout instead of `release`.
pub async fn install(build: &Build, quick: bool) -> anyhow::Result<PathBuf> {
    let source = &build.source;
    #[cfg(windows)]
    if build.command.is_some() {
        super::handover::make_room(&paths::executable()?)?;
    }
    if let Some(command) = &build.command {
        return run(command, source, quick).await;
    }
    let mut cargo = tokio::process::Command::new("cargo");
    cargo.args([
        "install", "--path", "crates/odla-cli", "--locked", "--force",
        "--message-format=json-render-diagnostics", "--profile", if quick { "quick" } else { "release" },
    ]);
    #[cfg(unix)]
    cargo.arg("--bins");
    // Not the one in the target directory, which the next build could not write while it runs.
    #[cfg(windows)]
    let installed = {
        let root = super::handover::root()?;
        let installed = root.join("bin").join("odla.exe");
        super::handover::make_room(&installed)?;
        cargo.args(["--bin", "odla", "--root"]).arg(root);
        installed
    };
    let output = cargo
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
    #[cfg(windows)]
    return Ok(installed);
    // Resume with the artifact Cargo just installed, without guessing its
    // target directory or looking up a potentially different binary on PATH.
    #[cfg(unix)]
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
    let mut process = tokio::process::Command::new(odla_core::sys::sh());
    process.args(["-c", command]).current_dir(source).env("ODLA_RELOAD", if quick { "quick" } else { "release" }).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    odla_core::sys::process::configure(&mut process);
    let child = process.spawn().with_context(|| format!("running reload.command in {}", source.display()))?;
    let mut group = odla_core::sys::process::Group::new(&child);
    let output = child.wait_with_output().await?;
    group.detach();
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
#[cfg(unix)]
pub fn exec(binary: &Path, setup: &Setup, session: &Path, draft: Option<&File>, by_other: bool) -> std::io::Error {
    let mut command = std::process::Command::new(binary);
    command.current_dir(&setup.cwd).args(arguments(setup, session)).args(reloaded(by_other));
    if let Some(draft) = draft {
        command.arg(format!("--draft-fd={}", draft.as_raw_fd()));
    }
    command.exec()
}

/// What tells the next odla that it is one.
pub fn reloaded(by_other: bool) -> impl Iterator<Item = &'static str> {
    ["--reloaded"].into_iter().chain(by_other.then_some("--by-other"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use clap::Parser;
    use odla_core::config::{Config, Logo};
    use odla_core::extension::Host;
    use odla_core::mcp::Servers;
    use odla_core::model::Effort;

    use crate::{Cli, Shared};

    /// A `Setup` with only what `launch_arguments` reads varied, and nothing
    /// loaded from the user's own settings or MCP servers being started.
    fn setup(shows: crate::tui::Shows, trust: Option<bool>, agent: Option<String>, exclude_tools: Vec<String>, append_system_prompt: Option<String>) -> Setup {
        let cwd = std::env::temp_dir();
        let mcp = Arc::new(Servers::load(&cwd, None));
        let host = Host::with_mcp(crate::model_info, Arc::clone(&mcp));
        let config = Config::built_in();
        let model = config.model(config.default_model()).unwrap();
        Setup {
            model,
            compaction_model: None,
            decisions: None,
            checkpoints: false,
            summarize_after: None,
            sleep_after: None,
            logo: Logo::default(),
            shared: Shared {
                mcp: Arc::clone(&mcp),
                other_mcp: mcp,
                interactive: false,
                types: Arc::new(BTreeMap::new()),
                agent,
                exclude_tools,
                append_system_prompt,
                extensions: Vec::new(),
                panes: None,
                host,
                problems: Vec::new(),
                shows,
            },
            info: None,
            effort: Effort::High,
            efforts: Effort::ALL.to_vec(),
            cwd,
            trust,
        }
    }

    fn parse(args: &[OsString]) -> Cli {
        let all: Vec<OsString> = std::iter::once(OsString::from("odla")).chain(args.iter().cloned()).collect();
        Cli::try_parse_from(all).unwrap_or_else(|error| panic!("arguments {args:?} did not parse: {error}"))
    }

    /// What `exec` hands the next odla must still be command line it accepts,
    /// in every combination of shows, trust, agent and excluded tools: a
    /// renamed flag, or a new conflict in `Cli`, would otherwise only show
    /// when a reload finds nothing it can start.
    #[test]
    fn arguments_still_parse_as_the_command_line() {
        let session = Path::new("/some/home/sessions/project/abc.jsonl");
        for bits in 0..8 {
            let shows = crate::tui::Shows { results: bits & 1 != 0, thinking: bits & 2 != 0, compact: bits & 4 != 0 };
            for trust in [None, Some(true), Some(false)] {
                for (agent, exclude, append) in [(None, Vec::new(), None), (Some("scout".to_string()), vec!["bash".to_string(), "read".to_string()], Some("@review carefully.".to_string()))] {
                    let setup = setup(shows, trust, agent.clone(), exclude.clone(), append.clone());
                    let mut args = arguments(&setup, session);
                    args.push("--draft-fd=7".into());
                    args.push("--reloaded".into());
                    args.push("--by-other".into());
                    let cli = parse(&args);
                    assert_eq!(cli.model.as_deref(), Some(setup.model.name.as_str()), "{args:?}");
                    assert_eq!(cli.effort, Some(Effort::High), "{args:?}");
                    assert_eq!(cli.session.as_deref(), Some(session), "{args:?}");
                    assert_eq!(cli.agent.as_deref(), agent.as_deref(), "{args:?}");
                    assert_eq!(cli.exclude_tools, exclude, "{args:?}");
                    // A text starting with `@` goes out as `@@`, so it is not read as a file.
                    assert_eq!(cli.append_system_prompt, append.map(|text| format!("@{text}")).into_iter().collect::<Vec<_>>(), "{args:?}");
                    assert_eq!((cli.approve, cli.no_approve), match trust {
                        Some(true) => (true, false),
                        Some(false) => (false, true),
                        None => (false, false),
                    }, "{args:?}");
                    assert_eq!((cli.show_results, cli.hide_results), (shows.results, !shows.results), "{args:?}");
                    assert_eq!(cli.show_thinking, shows.thinking, "{args:?}");
                    assert_eq!((cli.compact, cli.hide_compact), (shows.compact, !shows.compact), "{args:?}");
                    assert_eq!(cli.draft_fd, Some(7), "{args:?}");
                    assert!(cli.reloaded && cli.by_other, "{args:?}");
                    assert!(cli.action.is_none() && cli.prompt.is_none(), "{args:?}");
                }
            }
        }
    }

    /// The other launch: a pane started from this session's options, with no
    /// session, and a woken sleeper, whose arguments `sleep` and the ghost add.
    #[test]
    fn launch_arguments_without_a_session_and_woken_still_parse() {
        let setup = setup(crate::tui::Shows::default(), Some(true), Some("scout".into()), Vec::new(), None);
        let cli = parse(&setup.launch_arguments(None));
        assert_eq!(cli.session, None);
        assert_eq!(cli.agent.as_deref(), Some("scout"));

        let session = Path::new("/some/home/sessions/project/abc.jsonl");
        let mut args = arguments(&setup, session);
        args.push("--woken={\"left\":{\"lock\":35,\"socket\":32,\"keys\":36},\"seen\":{\"width\":46,\"live\":[34,40]}}".into());
        args.push("--draft-fd=7".into());
        args.push("--caller=3".into());
        args.push("--resized".into());
        let cli = parse(&args);
        assert!(cli.woken.is_some(), "{args:?}");
        assert_eq!(cli.caller, Some(3), "{args:?}");
        assert!(cli.resized, "{args:?}");
    }
}
