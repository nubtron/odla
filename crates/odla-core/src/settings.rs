//! The settings in `~/.odla/init.lua` that are not about models, which
//! [`crate::config`] reads. Each extension has a part of its own, and reads only that.
//!
//! A mistake in it turns off what it is about, and does not stop odla.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::init;

#[derive(Debug, Default, Deserialize)]
/// [`crate::config`] reports what is misspelled at the top.
#[serde(default)]
struct File {
    /// `false` turns one off.
    extensions: BTreeMap<String, Value>,
    keys: BTreeMap<String, Value>,
    secrets: Secrets,
    /// Read only for a reload, so that a mistake in it stops nothing else.
    reload: Value,
    terminal_workspace: Value,
    /// How many of the last messages to repaint when a session is opened.
    replayed_messages: Value,
}

/// How sign-ins are kept.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Secrets {
    /// Encrypted, with a key in the system's keychain.
    #[default]
    Keychain,
    /// In files that only the user can read, for where there is no keychain.
    Plain,
}

/// How a front end builds a new odla.
#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Reload {
    /// The checkout, if not the one that built this odla.
    pub from: Option<PathBuf>,
    /// What to run in a shell there, instead of Cargo.
    pub command: Option<String>,
}

/// How many of the last messages to repaint when a session is opened, unless `init.lua` says otherwise.
pub const REPLAYED_MESSAGES: usize = 200;

#[derive(Debug, Default)]
pub struct Settings {
    extensions: BTreeMap<String, Value>,
    /// What keys do, for a front end that has any. It says what is wrong with them.
    pub keys: BTreeMap<String, Value>,
    pub secrets: Secrets,
    reload: Value,
    terminal_workspace: Value,
    replayed_messages: Value,
    /// Why the file could not be used.
    broken: Option<String>,
}

impl Settings {
    /// Only the user's own file counts, never one in a project.
    pub fn load() -> Self {
        Self::load_from(&init::path())
    }

    fn load_from(path: &Path) -> Self {
        match init::load::<File>(path) {
            Ok(file) => Self {
                extensions: file.extensions, keys: file.keys, secrets: file.secrets, reload: file.reload,
                terminal_workspace: file.terminal_workspace, replayed_messages: file.replayed_messages, broken: None,
            },
            Err(error) => Self {
                broken: Some(format!("Extensions are off, because of a mistake: {error:#}")),
                ..Self::default()
            },
        }
    }

    /// While it is not known what the user turned off, only what is `strict` is on.
    pub fn enabled(&self, extension: &str, strict: bool) -> bool {
        (strict || self.broken.is_none()) && self.extensions.get(extension) != Some(&Value::Bool(false))
    }

    /// Whether the extension is set at all, as opposed to left at its default.
    /// For one that is off until asked for, like `pr-guard`.
    pub fn extension_set(&self, extension: &str) -> bool {
        self.extensions.contains_key(extension)
    }

    pub fn of<T: DeserializeOwned + Default>(&self, extension: &str) -> anyhow::Result<T> {
        anyhow::ensure!(self.broken.is_none(), "it cannot be read");
        match self.extensions.get(extension) {
            None | Some(Value::Null | Value::Bool(true)) => Ok(T::default()),
            Some(value) => Ok(T::deserialize(value)?),
        }
    }

    /// How many of the last messages to repaint when a session is opened.
    pub fn replayed_messages(&self) -> anyhow::Result<usize> {
        match &self.replayed_messages {
            Value::Null => Ok(REPLAYED_MESSAGES),
            Value::Number(number) => {
                let whole = number.as_u64().or_else(|| number.as_f64().filter(|n| n.fract() == 0.0 && *n >= 0.0).map(|n| n as u64));
                whole.and_then(|n| usize::try_from(n).ok()).ok_or_else(|| anyhow::anyhow!("init.lua: replayed_messages must be a whole number of 0 or more"))
            }
            _ => anyhow::bail!("init.lua: replayed_messages must be a whole number of 0 or more"),
        }
    }

    pub(crate) fn terminal_workspace(&self) -> anyhow::Result<&str> {
        match &self.terminal_workspace {
            Value::Null => Ok("auto"),
            Value::String(name) => Ok(name),
            _ => anyhow::bail!("init.lua: terminal_workspace must be a string"),
        }
    }

    pub fn reload(&self) -> anyhow::Result<Reload> {
        if let Some(broken) = &self.broken {
            anyhow::bail!("How to reload is not known. {broken}");
        }
        let mut reload = match &self.reload {
            Value::Null => Reload::default(),
            value => Reload::deserialize(value).context("init.lua: reload")?,
        };
        if let Some(from) = &mut reload.from {
            if let (Ok(rest), Some(home)) = (from.strip_prefix("~"), std::env::home_dir()) {
                *from = home.join(rest);
            }
            // Else it would depend on the project that odla runs in.
            anyhow::ensure!(from.is_absolute(), "init.lua: reload.from has to start with / or ~/");
        }
        anyhow::ensure!(reload.command.as_ref().is_none_or(|command| !command.trim().is_empty()), "init.lua: reload.command is empty");
        Ok(reload)
    }

    /// What is wrong with the file, given the names that it may have.
    pub fn problems(&self, known: impl Iterator<Item = &'static str>) -> Vec<String> {
        let known: Vec<&str> = known.collect();
        let unknown = self.extensions.keys().filter(|name| !known.contains(&name.as_str()));
        let unknown = unknown.map(|name| match name.as_str() {
            "monitor" => "init.lua: monitor is now part of triggers, with settings of its own".into(),
            _ => format!("init.lua: there is no extension {name}; there is {}", known.join(", ")),
        });
        self.broken.iter().cloned().chain(unknown).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension;

    /// The names of the extensions that are on, and the problems.
    fn loaded(text: &str) -> (Vec<&'static str>, Vec<String>) {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), text).unwrap();
        let (found, problems) = extension::load(&Settings::load_from(file.path()), true, None, &["main"]);
        (found.iter().map(|one| one.name()).collect(), problems)
    }

    #[test]
    fn extensions_are_on_unless_turned_off() {
        for on in ["", "-- nothing yet", "extensions = nil", "extensions.triggers = true", "extensions.triggers = {every = 5}"] {
            assert_eq!(loaded(on), (vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], vec![]), "{on}");
        }
        assert_eq!(loaded("extensions.triggers = false"), (vec!["agents", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], vec![]));
        assert_eq!(loaded("extensions.continuations = false"), (vec!["agents", "triggers", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], vec![]));
        assert_eq!(loaded("extensions['loop-guard'] = false"), (vec!["agents", "triggers", "continuations", "topic", "recap", "provider-colors", "pane-names", "exit"], vec![]));
        assert_eq!(loaded("extensions.exit = false"), (vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names"], vec![]));
        assert!(extension::load(&Settings::load_from(Path::new("/no/such/file")), true, None, &["main"]).1.is_empty());
    }

    #[test]
    fn the_guard_is_on_once_it_is_set_up() {
        for on in ["{allowed = {'a/b'}}", "{allowed = {}}", "{alowed = {'a/b'}}"] {
            assert_eq!(loaded(&format!("extensions['pr-guard'] = {on}")), (vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "pr-guard", "provider-colors", "pane-names", "exit"], vec![]), "{on}");
        }
    }

    #[test]
    fn the_worktree_guard_is_on_only_when_set() {
        for (set, on) in [("", false), ("extensions['worktree-guard'] = false", false), ("extensions['worktree-guard'] = true", true)] {
            let (found, problems) = loaded(set);
            assert_eq!((found.contains(&"worktree-guard"), problems), (on, vec![]), "{set}");
        }
        let (found, problems) = loaded("extensions['worktree-guard'] = {protect = {'~/a', '/b'}, instead = 'Ask.'}");
        assert!(found.contains(&"worktree-guard") && problems.is_empty(), "{problems:?}");
        let (found, problems) = loaded("extensions['worktree-guard'] = {protect = {'a'}}");
        assert!(!found.contains(&"worktree-guard") && problems[0].contains("has to start with / or ~/"), "{problems:?}");
    }

    #[test]
    fn a_bad_provider_colour_turns_only_it_off() {
        assert_eq!(loaded("extensions['provider-colors'] = {openrouter = '#a277d6'}"), (vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], vec![]));
        let (found, problems) = loaded("extensions['provider-colors'] = {openrouter = 'red'}");
        assert_eq!(found, ["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "pane-names", "exit"]);
        assert!(problems.len() == 1 && problems[0].contains("provider-colors") && problems[0].contains("openrouter"), "{problems:?}");
    }

    #[test]
    fn the_example_is_valid() {
        let [unchanged, used] = init::example();
        assert_eq!(loaded(&unchanged), (vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], vec![]));
        assert_eq!(loaded(&used), (vec!["agents", "triggers", "topic", "recap", "pr-guard", "worktree-guard", "provider-colors", "redact", "pane-names"], vec![]));
    }

    #[tokio::test]
    async fn terminal_workspace_selection_can_turn_off_detection() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (text, wanted) in [
            ("", "auto"),
            ("terminal_workspace = 'tmux'", "tmux"),
            ("terminal_workspace = os.getenv('ODLA_TEST_UNSET') or 'none'", "none"),
        ] {
            std::fs::write(file.path(), text).unwrap();
            let settings = Settings::load_from(file.path());
            assert_eq!(settings.terminal_workspace().unwrap(), wanted);
            if wanted == "none" {
                assert!(extension::detect_terminal_workspace(&settings).await.unwrap().is_none());
            }
        }
        for (text, wanted) in [
            ("terminal_workspace = 'tmx'", "tmx"),
            ("terminal_workspace = true", "must be a string"),
        ] {
            std::fs::write(file.path(), text).unwrap();
            let settings = Settings::load_from(file.path());
            let Err(error) = extension::detect_terminal_workspace(&settings).await else {
                panic!("invalid terminal_workspace was accepted");
            };
            assert!(error.to_string().contains(wanted), "{error}");
            assert!(settings.enabled("agents", false));
        }
    }

    #[test]
    fn an_extension_can_be_asked_whether_it_is_set() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (text, set) in [("", false), ("extensions.redact = false", true), ("extensions.redact = {values = {'x'}}", true), ("extensions.triggers = {} ", false)] {
            std::fs::write(file.path(), text).unwrap();
            assert_eq!(Settings::load_from(file.path()).extension_set("redact"), set, "{text}");
        }
    }

    #[test]
    fn secrets_are_plain_only_if_asked() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (text, secrets) in [("", Secrets::Keychain), ("secrets = 'plain'", Secrets::Plain), ("secrets = 'plan'", Secrets::Keychain)] {
            std::fs::write(file.path(), text).unwrap();
            assert_eq!(Settings::load_from(file.path()).secrets, secrets, "{text}");
        }
    }

    #[test]
    fn a_reload_is_as_set() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let reload = |text: &str| {
            std::fs::write(file.path(), text).unwrap();
            Settings::load_from(file.path()).reload().map_err(|error| format!("{error:#}"))
        };
        for unset in ["", "reload = nil", "reload = {}"] {
            assert_eq!(reload(unset), Ok(Reload::default()), "{unset}");
        }
        let home = std::env::home_dir().unwrap();
        assert_eq!(
            reload("reload.from = '~/odla' reload.command = 'make'"),
            Ok(Reload { from: Some(home.join("odla")), command: Some("make".into()) })
        );
        for (text, said) in [
            ("reload.form = '/odla'", "form"),
            ("reload.from = 'odla'", "start with /"),
            ("reload.command = ' '", "is empty"),
            ("reload = = 1", "init.lua:1:"),
        ] {
            assert!(reload(text).unwrap_err().contains(said), "{text}");
        }
        // It stops nothing else.
        assert_eq!(loaded("reload.form = 1"), (vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], vec![]));
    }

    #[test]
    fn replayed_messages_are_as_set() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let replayed = |text: &str| {
            std::fs::write(file.path(), text).unwrap();
            Settings::load_from(file.path()).replayed_messages().map_err(|error| format!("{error:#}"))
        };
        for unset in ["", "replayed_messages = nil"] {
            assert_eq!(replayed(unset), Ok(REPLAYED_MESSAGES), "{unset}");
        }
        assert_eq!(replayed("replayed_messages = 5"), Ok(5));
        assert_eq!(replayed("replayed_messages = 0"), Ok(0));
        for text in ["replayed_messages = 'many'", "replayed_messages = -1", "replayed_messages = 1.5"] {
            assert!(replayed(text).unwrap_err().contains("whole number"), "{text}");
        }
        // It stops nothing else.
        assert_eq!(loaded("replayed_messages = 'many'"), (vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], vec![]));
    }

    #[test]
    fn a_mistake_is_named_and_stays_where_it_is() {
        for (text, on, said) in [
            ("extensions.triggers = {evry = 5}", vec!["agents", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], "evry"),
            ("extensions.triggers = {every = 0}", vec!["agents", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], "1 or more"),
            ("extensions.trigers = {every = 5}", vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], "no extension trigers"),
            ("extensions.monitor = {every = 5}", vec!["agents", "triggers", "continuations", "loop-guard", "topic", "recap", "provider-colors", "pane-names", "exit"], "now part of triggers"),
            // It stays on, to refuse all, and says so itself.
            ("secrets = 'none'", vec!["pr-guard"], "Extensions are off"),
            ("extensions = = 1", vec!["pr-guard"], "Extensions are off"),
        ] {
            let (found, problems) = loaded(text);
            assert_eq!(found, on, "{text}");
            assert!(problems.len() == 1 && problems[0].contains(said), "{text}: {problems:?}");
        }
    }
}
