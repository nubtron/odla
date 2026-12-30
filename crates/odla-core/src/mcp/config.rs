//! `mcp.json`: which servers there are and how to reach them. The format is
//! that of other MCP clients, so entries can be copied; fields that are not
//! known are ignored.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, ensure};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::Value;

use super::keys;
use crate::approval;
use crate::config::MAIN;

const TIMEOUT: u64 = 60;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct File {
    #[serde(default)]
    mcp_servers: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ServerConfig {
    /// A program to start, for a local server.
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    /// The address of a remote one.
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub oauth: OAuth,
    /// What the server is for; the model sees it before it connects.
    pub description: Option<String>,
    /// The types of agents that do not get it, of which an odla without one is
    /// `main`; see [`super::Servers::split`].
    #[serde(alias = "exclude_agents")]
    pub exclude_agents: Vec<String>,
    /// What said that before: not for `main`.
    scout: bool,
    /// Seconds a call may take.
    timeout: Option<u64>,
    /// Minutes a server may be idle before it is stopped; 0 is never. See `idle`.
    idle_minutes: Option<f64>,
    enabled: Option<bool>,
    exposure: Option<String>,
    /// By name or pattern; `hidden` keeps a tool from the model.
    tool_exposure: IndexMap<String, String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OAuth {
    /// An app registered by hand, for a server that takes no others.
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub callback_port: Option<u16>,
    pub callback_url: Option<String>,
    /// Separated by spaces. What the server asks for, if not set.
    pub scope: Option<String>,
    pub client_name: Option<String>,
}

/// What the file at `path` has, also what the user has not approved.
pub(crate) fn entries(path: &Path) -> anyhow::Result<BTreeMap<String, Value>> {
    match approval::read(path) {
        Ok(text) => Ok(serde_json::from_str::<File>(&text)?.mcp_servers),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error.into()),
    }
}

/// The servers in the file at `path`, and what is wrong with the others.
pub fn load(path: &Path) -> (BTreeMap<String, ServerConfig>, Vec<String>) {
    let mut servers = BTreeMap::new();
    let mut problems = Vec::new();
    let mut entries = match entries(path) {
        Ok(entries) => entries,
        Err(error) => {
            problems.push(format!("{}: {error}", path.display()));
            return (servers, problems);
        }
    };
    approval::hold_servers(path, &mut entries);
    for (name, entry) in entries {
        match check(&name, entry) {
            Ok(config) if config.enabled == Some(false) || config.exposure.as_deref() == Some("hidden") => {}
            Ok(config) => {
                servers.insert(name, config);
            }
            Err(error) => problems.push(format!("MCP server `{name}`: {error:#}")),
        }
    }
    (servers, problems)
}

fn check(name: &str, entry: Value) -> anyhow::Result<ServerConfig> {
    ensure!(
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        "a name has only letters, digits, `_` and `-`"
    );
    // `mcp.help` is a function in scripts.
    ensure!(name != "help", "it needs another name");
    ensure!(entry["type"] != "sse", "`sse` is not supported; many such servers also have an address that ends in /mcp");
    let mut config: ServerConfig = serde_json::from_value(entry)?;
    if config.scout && !config.excludes(MAIN) {
        config.exclude_agents.push(MAIN.into());
    }
    ensure!(config.command.is_some() != config.url.is_some(), "it needs either a `command` or a `url`");
    if let Some(url) = &config.url {
        let url: reqwest::Url = url.parse().context("the `url` is not an address")?;
        ensure!(is_private(&url) || url.scheme() == "https", "the `url` has to start with https://");
    }
    ensure!(config.idle_minutes.is_none_or(|minutes| minutes >= 0.0), "`idleMinutes` cannot be negative");
    Ok(config)
}

/// Whether what is sent to `url` stays on this computer.
fn is_private(url: &reqwest::Url) -> bool {
    url.scheme() == "http" && matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

impl ServerConfig {
    pub fn timeout(&self) -> Duration {
        Duration::from_secs(self.timeout.unwrap_or(TIMEOUT))
    }

    /// How long this server may be idle before it is stopped: its own `idleMinutes`
    /// (0 is never), else `otherwise`, the session's time for all servers.
    pub fn idle(&self, otherwise: Option<Duration>) -> Option<Duration> {
        match self.idle_minutes {
            Some(minutes) => crate::config::minutes(minutes),
            None => otherwise,
        }
    }

    pub fn excludes(&self, agent: &str) -> bool {
        self.exclude_agents.iter().any(|name| name == agent)
    }

    /// Whether the user keeps `tool` from the model. An exact name wins over
    /// patterns, and the first pattern over the others.
    pub fn hides(&self, tool: &str) -> bool {
        let found = self.tool_exposure.get(tool);
        let found = found.or_else(|| Some(self.tool_exposure.iter().find(|(pattern, _)| crate::config::matches(pattern, tool))?.1));
        found.is_some_and(|exposure| exposure == "hidden")
    }

    /// The texts here that may start with `!`, whose command is then run for a key.
    fn key_texts(&self) -> Vec<&String> {
        let oauth = [&self.oauth.client_id, &self.oauth.client_secret].into_iter().flatten();
        self.command.iter().chain(&self.args).chain(self.env.values()).chain(self.headers.values()).chain(oauth).collect()
    }

    /// What the `!` commands here print, without the `!`.
    pub(crate) fn key_commands(&self) -> Vec<String> {
        self.key_texts().into_iter().filter_map(|text| text.strip_prefix('!').map(str::to_owned)).collect()
    }

    /// Whether `agent`, of the `types` there are, may have what `command` prints
    /// for this server. A server that excludes a type there is not is for nobody,
    /// as in `Servers::split`.
    pub(crate) fn allows_key(&self, command: &str, agent: &str, types: &[&str]) -> bool {
        !self.excludes(agent)
            && self.exclude_agents.iter().all(|name| types.contains(&name.as_str()))
            && self.key_commands().iter().any(|own| own == command)
    }

    /// Whether a command here printed something long ago, which may be why the
    /// server does not start. Those commands then run again.
    pub fn doubt_keys(&self) -> bool {
        // All of them, so not with `any`.
        self.key_texts().into_iter().filter_map(|text| text.strip_prefix('!')).filter(|command| keys::doubt(command)).count() > 0
    }

    /// Whether a header signs in, so no other way is needed.
    pub fn has_key(&self) -> bool {
        self.headers.keys().any(|name| name.eq_ignore_ascii_case("authorization"))
    }
}

/// `text` with each `${NAME}` replaced by that environment variable. If it
/// starts with `!`, what the command after it prints; see [`keys`]. May wait for that.
pub fn expand(text: &str) -> anyhow::Result<String> {
    if let Some(command) = text.strip_prefix('!') {
        return keys::get(command, None);
    }
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("${") {
        let (name, after) = after.split_once('}').context("a `${` has no `}`")?;
        out += before;
        let home = (name == "HOME").then(|| crate::sys::home_dir()).flatten();
        out += &std::env::var(name).ok().or_else(|| home.map(|dir| dir.to_string_lossy().into_owned())).with_context(|| format!("the environment variable {name} is not set"))?;
        rest = after;
    }
    Ok(out + rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> (BTreeMap<String, ServerConfig>, Vec<String>) {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        load(file.path())
    }

    #[test]
    fn a_bad_entry_does_not_hide_the_others() {
        let (servers, problems) = read(
            r#"{"mcpServers": {
                "jira": {"type": "http", "url": "https://mcp.example.com/mcp", "unknown": 1,
                         "toolExposure": {"delete_mine": "codemode", "delete_*": "hidden"}},
                "local": {"command": "npx", "args": ["-y", "x"]},
                "off": {"command": "x", "enabled": false},
                "plain": {"url": "http://mcp.example.com/mcp"},
                "old": {"type": "sse", "url": "https://mcp.example.com/sse"},
                "both": {"command": "x", "url": "https://a.b"},
                "a.b": {"command": "x"}
            }}"#,
        );
        assert_eq!(servers.keys().collect::<Vec<_>>(), ["jira", "local"]);
        assert_eq!(problems.len(), 4, "{problems:?}");
        let jira = &servers["jira"];
        assert!(jira.hides("delete_issue") && !jira.hides("delete_mine") && !jira.hides("search"));
        let (servers, _) = read(
            r#"{"mcpServers": {"old": {"command": "x", "scout": true}, "new": {"command": "x", "excludeAgents": ["scout"]}}}"#,
        );
        let excludes = |name: &str| (servers[name].excludes("main"), servers[name].excludes("scout"));
        assert_eq!((excludes("old"), excludes("new")), ((true, false), (false, true)));
        assert_eq!(read("{").1.len(), 1);
        assert_eq!(load(Path::new("/no/such/file")).1.len(), 0);
    }

    #[test]
    fn an_idle_time_comes_from_the_server_else_the_default() {
        let ten = Some(Duration::from_secs(600));
        let (servers, problems) = read(
            r#"{"mcpServers": {
                "plain": {"command": "x"},
                "hour": {"command": "x", "idleMinutes": 60},
                "brief": {"command": "x", "idleMinutes": 0.5},
                "kept": {"command": "x", "idleMinutes": 0},
                "negative": {"command": "x", "idleMinutes": -1}
            }}"#,
        );
        assert_eq!(servers["plain"].idle(ten), ten);
        assert_eq!(servers["hour"].idle(ten), Some(Duration::from_secs(3600)));
        assert_eq!(servers["brief"].idle(ten), Some(Duration::from_secs(30)));
        assert_eq!(servers["kept"].idle(ten), None);
        assert_eq!(servers["plain"].idle(None), None);
        assert!(!servers.contains_key("negative"));
        assert!(problems.iter().any(|problem| problem.contains("idleMinutes")), "{problems:?}");
    }

    #[test]
    fn a_key_command_belongs_to_the_agents_that_get_the_server() {
        let (servers, problems) = read(
            r#"{"mcpServers": {
                "brave": {"command": "x", "excludeAgents": ["main"], "env": {"BRAVE_API_KEY": "!op read brave"}},
                "gmail": {"url": "https://mcp.example.com/mcp", "excludeAgents": ["scout"], "headers": {"Authorization": "!op read gmail"}},
                "typo": {"command": "x", "excludeAgents": ["scouts"], "env": {"K": "!op read typo"}},
                "plain": {"command": "x", "env": {"K": "not a command"}}
            }}"#,
        );
        assert!(problems.is_empty(), "{problems:?}");
        let types = ["main", "scout"];
        let allows = |server: &str, command: &str, agent: &str| servers[server].allows_key(command, agent, &types);
        assert_eq!(servers["brave"].key_commands(), ["op read brave"]);
        assert!(allows("brave", "op read brave", "scout") && !allows("brave", "op read brave", "main"));
        assert!(allows("gmail", "op read gmail", "main") && !allows("gmail", "op read gmail", "scout"));
        // Excluding a type there is not is for nobody, and a command not there.
        assert!(!allows("typo", "op read typo", "main") && !allows("typo", "op read typo", "scout"));
        assert!(!allows("plain", "not a command", "main") && !allows("brave", "op read gmail", "scout"));
    }

    #[test]
    fn values_come_from_variables_and_commands() {
        let home = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")).unwrap();
        assert_eq!(expand("a ${HOME}/b ${HOME}").unwrap(), format!("a {home}/b {home}"));
        assert_eq!(expand("!echo Bearer x").unwrap(), "Bearer x");
        assert!(expand("${NO_SUCH_VARIABLE}").unwrap_err().to_string().contains("NO_SUCH_VARIABLE"));
        assert!(expand("!echo secret; exit 1").is_err_and(|error| !error.to_string().contains("secret\n")));
    }
}
