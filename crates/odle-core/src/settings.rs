//! `~/.odle/config.yaml`: settings that are not about models, which have
//! `models.yaml`. Each extension has a part of its own, and reads only that.
//!
//! A mistake in it turns off what it is about, and does not stop odle.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::Path;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::config::is_empty;
use crate::paths;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
struct File {
    /// `false` turns one off.
    extensions: Option<BTreeMap<String, Value>>,
    secrets: Secrets,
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

#[derive(Debug, Default)]
pub struct Settings {
    extensions: BTreeMap<String, Value>,
    pub secrets: Secrets,
    /// Why the file could not be used.
    broken: Option<String>,
}

impl Settings {
    /// Only the user's own file counts, never one in a project.
    pub fn load() -> Self {
        Self::load_from(&paths::home().join("config.yaml"))
    }

    fn load_from(path: &Path) -> Self {
        let file = match std::fs::read_to_string(path) {
            Ok(text) if is_empty(&text) => Ok(File::default()),
            Ok(text) => serde_saphyr::from_str(&text).map_err(|error| error.to_string()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(File::default()),
            Err(error) => Err(error.to_string()),
        };
        match file {
            Ok(file) => Self { extensions: file.extensions.unwrap_or_default(), secrets: file.secrets, broken: None },
            Err(error) => Self {
                extensions: BTreeMap::new(),
                secrets: Secrets::default(),
                broken: Some(format!("All extensions are off, because of {}: {error}", path.display())),
            },
        }
    }

    /// Nothing is on while it is not known what the user turned off.
    pub fn enabled(&self, extension: &str) -> bool {
        self.broken.is_none() && self.extensions.get(extension) != Some(&Value::Bool(false))
    }

    pub fn of<T: DeserializeOwned + Default>(&self, extension: &str) -> anyhow::Result<T> {
        match self.extensions.get(extension) {
            None | Some(Value::Null | Value::Bool(true)) => Ok(T::default()),
            Some(value) => Ok(T::deserialize(value)?),
        }
    }

    /// What is wrong with the file, given the names that it may have.
    pub fn problems(&self, known: impl Iterator<Item = &'static str>) -> Vec<String> {
        let known: Vec<&str> = known.collect();
        let unknown = self.extensions.keys().filter(|name| !known.contains(&name.as_str()));
        let unknown = unknown.map(|name| match name.as_str() {
            "monitor" => "config.yaml: monitor is now part of triggers, with settings of its own".into(),
            _ => format!("config.yaml: there is no extension {name}; there is {}", known.join(", ")),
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
        let (found, problems) = extension::load(&Settings::load_from(file.path()), true);
        (found.iter().map(|one| one.name()).collect(), problems)
    }

    #[test]
    fn extensions_are_on_unless_turned_off() {
        for on in ["", "# nothing yet", "extensions:", "extensions: {triggers: true}", "extensions: {triggers: {every: 5}}"] {
            assert_eq!(loaded(on), (vec!["agents", "triggers"], vec![]), "{on}");
        }
        assert_eq!(loaded("extensions: {triggers: false}"), (vec!["agents"], vec![]));
        assert!(extension::load(&Settings::load_from(Path::new("/no/such/file")), true).1.is_empty());
    }

    #[test]
    fn secrets_are_plain_only_if_asked() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (text, secrets) in [("", Secrets::Keychain), ("secrets: plain", Secrets::Plain), ("secrets: plan", Secrets::Keychain)] {
            std::fs::write(file.path(), text).unwrap();
            assert_eq!(Settings::load_from(file.path()).secrets, secrets, "{text}");
        }
    }

    #[test]
    fn a_mistake_is_named_and_stays_where_it_is() {
        for (text, on, said) in [
            ("extensions: {triggers: {evry: 5}}", vec!["agents"], "evry"),
            ("extensions: {triggers: {every: 0}}", vec!["agents"], "1 or more"),
            ("extensions: {trigers: {every: 5}}", vec!["agents", "triggers"], "no extension trigers"),
            ("extensions: {monitor: {every: 5}}", vec!["agents", "triggers"], "now part of triggers"),
            ("secrets: none", vec![], "All extensions are off"),
            ("extension: {}", vec![], "All extensions are off"),
        ] {
            let (found, problems) = loaded(text);
            assert_eq!(found, on, "{text}");
            assert!(problems.len() == 1 && problems[0].contains(said), "{text}: {problems:?}");
        }
    }
}
