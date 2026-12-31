//! What in the user's `init.lua` and `mcp.json` runs commands, gets keys or forbids
//! something. When that changes, what was approved stays in use until the user agrees, as
//! an agent that was talked into it could have edited the file.
//!
//! This is a warning and no boundary: what runs as the user can write `approved.json` too.

use std::collections::BTreeMap;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;
use mlua::{Lua, LuaSerdeExt, Table};
use serde_json::Value;

use crate::config::SCOUT;
use crate::extension::STRICT;
use crate::{init, paths, sys};

/// By name, such as `init.lua: reload.command`. What is not set is not there.
type Values = BTreeMap<String, Value>;

/// Something in `init.lua` to watch.
struct Item {
    name: String,
    path: Vec<String>,
    value: Value,
    /// Whether to set it where there was nothing only forbids more.
    tightens: bool,
}

/// What differs from what the user approved.
pub struct Pending {
    pub changes: Vec<Change>,
    /// All there is now, as it was when the changes were found: that is what is approved,
    /// and not what the files have by then.
    now: Values,
    first: bool,
}

pub struct Change {
    pub name: String,
    pub was: Option<Value>,
    pub is: Option<Value>,
}

/// Read a file of the user, unless others could have written it. As ssh does for its own.
pub(crate) fn read(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    ours(&file.metadata()?, path)?;
    if let Some(directory) = path.parent().filter(|directory| !directory.as_os_str().is_empty()) {
        ours(&fs::metadata(directory)?, directory)?;
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

/// Write such a file for a test, whatever the umask lets others do to it and its directory.
#[cfg(test)]
pub(crate) fn write(path: impl AsRef<Path>, text: &str) {
    #[cfg(unix)]
    fs::set_permissions(path.as_ref().parent().unwrap(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let mut file = sys::private(fs::OpenOptions::new().write(true).create(true).truncate(true)).open(path).unwrap();
    io::Write::write_all(&mut file, text.as_bytes()).unwrap();
}

fn ours(about: &Metadata, path: &Path) -> io::Result<()> {
    let refuse = |why: String| Err(io::Error::new(ErrorKind::PermissionDenied, why));
    if !sys::owned_by_current_user(about) {
        return refuse(format!("{} belongs to another user, who could change what odla runs", path.display()));
    }
    if sys::others_can_write(about) {
        return refuse(format!("other users can write to {}, and so change what odla runs: `chmod go-w` it", path.display()));
    }
    Ok(())
}

/// What was approved, kept beside the file at `path`. `None` before the first time; nothing
/// when it cannot be read, so that all is asked about.
fn approved(path: &Path) -> Option<Values> {
    match read(&path.with_file_name("approved.json")) {
        Ok(text) => Some(serde_json::from_str(&text).unwrap_or_default()),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(Values::new()),
    }
}

/// What to watch in `init.lua`.
fn items(settings: &Value) -> Vec<Item> {
    let mut items = Vec::new();
    let mut add = |path: &[&str], value: &Value, tightens| {
        let name = format!("init.lua: {}", path.join("."));
        items.push(Item { name, path: path.iter().map(|&part| part.into()).collect(), value: value.clone(), tightens });
    };
    let table = |name: &str| settings[name].as_object().into_iter().flatten();
    for (name, provider) in table("providers") {
        // The key goes to these addresses.
        for field in ["api_key_command", "base_url", "decisions"] {
            add(&["providers", name, field], &provider[field], false);
        }
        if provider["cache_in_keychain"] == true {
            add(&["providers", name, "cache_in_keychain"], &Value::Bool(true), false);
        }
    }
    for field in ["from", "command"] {
        add(&["reload", field], &settings["reload"][field], false);
    }
    for (key, what) in table("keys").filter(|(_, what)| what.as_str().is_some_and(|what| what.starts_with('!'))) {
        add(&["keys", key], what, false);
    }
    if settings["secrets"] == "plain" {
        add(&["secrets"], &settings["secrets"], false);
    }
    for (name, agent) in table("agents") {
        // The built-in one has some already, which these replace.
        add(&["agents", name, "exclude_tools"], &agent["exclude_tools"], name != SCOUT);
    }
    for name in STRICT {
        let value = &settings["extensions"][name];
        add(&["extensions", name], if *value == false { &Value::Null } else { value }, true);
    }
    items
}

/// Whether the user has to agree to `item` first.
fn is_new(item: &Item, approved: &Values) -> bool {
    match approved.get(&item.name) {
        Some(was) if item.value.is_null() => !was.is_null() && forbids(item),
        Some(was) => *was != item.value,
        None => !item.value.is_null() && !item.tightens,
    }
}

/// Whether it matters that it is gone. To run a command less is no danger.
fn forbids(item: &Item) -> bool {
    matches!(item.path[0].as_str(), "agents" | "extensions")
}

/// Put back what was approved in the `settings` of the file at `path`.
pub(crate) fn hold(path: &Path, lua: &Lua, settings: &Table) -> mlua::Result<()> {
    let Some(approved) = approved(path) else { return Ok(()) };
    for item in items(&lua.from_value(mlua::Value::Table(settings.clone()))?).iter().filter(|item| is_new(item, &approved)) {
        let (last, tables) = item.path.split_last().expect("a path has a name");
        let mut at = settings.clone();
        for name in tables {
            at = match at.raw_get::<Option<Table>>(name.as_str())? {
                Some(table) => table,
                None => {
                    let new = lua.create_table()?;
                    at.raw_set(name.as_str(), &new)?;
                    new
                }
            };
        }
        let was = match approved.get(&item.name) {
            Some(was) => lua.to_value(was)?,
            None => mlua::Value::Nil,
        };
        at.raw_set(last.as_str(), was)?;
    }
    Ok(())
}

fn server(name: &str) -> String {
    format!("mcp.json: {name}")
}

/// The same for the servers in the `mcp.json` at `path`: each counts as a whole.
pub(crate) fn hold_servers(path: &Path, servers: &mut BTreeMap<String, Value>) {
    let Some(approved) = approved(path) else { return };
    servers.retain(|name, entry| {
        if entry["enabled"] == false {
            return true;
        }
        let was = approved.get(&server(name));
        if let Some(was) = was {
            entry.clone_from(was);
        }
        was.is_some()
    });
}

/// What waits for the user. An error is about a file that cannot be read.
pub fn pending() -> anyhow::Result<Pending> {
    pending_in(&init::path(), &paths::mcp())
}

fn pending_in(init: &Path, mcp: &Path) -> anyhow::Result<Pending> {
    let before = approved(init);
    let first = before.is_none();
    let before = before.unwrap_or_default();
    let (mut changes, mut now) = (Vec::new(), Values::new());
    for item in items(&init::load_raw(init)?) {
        if !first && is_new(&item, &before) {
            let is = Some(item.value.clone()).filter(|value| !value.is_null());
            changes.push(Change { was: before.get(&item.name).cloned(), is, name: item.name.clone() });
        }
        if !item.value.is_null() {
            now.insert(item.name, item.value);
        }
    }
    // What is wrong with this file is said where the servers are loaded.
    let servers = crate::mcp::entries(mcp).unwrap_or_default();
    for (name, entry) in servers.into_iter().filter(|(_, entry)| entry["enabled"] != false) {
        let (name, was) = (server(&name), before.get(&server(&name)));
        if !first && was != Some(&entry) {
            changes.push(Change { name: name.clone(), was: was.cloned(), is: Some(entry.clone()) });
        }
        now.insert(name, entry);
    }
    Ok(Pending { changes, now, first })
}

/// Says what is not in use yet, if anything: the changes as a diff, for where there is no colour.
pub fn problem() -> Option<String> {
    problem_of(&pending().ok()?)
}

fn problem_of(pending: &Pending) -> Option<String> {
    if pending.changes.is_empty() {
        return None;
    }
    let mut lines = vec!["Changed, and not used until you approve it in a new odla or with /reload:".to_owned()];
    let mut file = "";
    for change in &pending.changes {
        if change.file() != file {
            file = change.file();
            lines.push(String::new());
            lines.push(file.to_owned());
        }
        for one in change.differences() {
            lines.push(format!("  {}", flat(&one.name)));
            for (mark, side) in [("-", &one.was), ("+", &one.is)] {
                lines.extend(side.iter().map(|value| format!("    {mark} {}", flat(value))));
            }
        }
    }
    Some(lines.join("\n"))
}

/// One line of a diff, even when what it shows has lines of its own.
fn flat(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

impl Pending {
    /// Remember all of this as approved.
    pub fn approve(&self) -> anyhow::Result<()> {
        self.approve_in(&paths::home())
    }

    fn approve_in(&self, home: &Path) -> anyhow::Result<()> {
        let file: PathBuf = home.join("approved.json");
        if !self.first && approved(&file).as_ref() == Some(&self.now) {
            return Ok(());
        }
        fs::create_dir_all(home).with_context(|| format!("creating {}", home.display()))?;
        // Only the user can read a file from here.
        let mut new = tempfile::NamedTempFile::new_in(home)?;
        new.write_all(&serde_json::to_vec_pretty(&self.now)?)?;
        new.persist(&file).with_context(|| format!("writing {}", file.display()))?;
        Ok(())
    }
}

/// One thing that differs, to be shown. A side without lines was or is not set.
#[derive(Debug, PartialEq, Eq)]
pub struct Difference {
    pub name: String,
    pub was: Vec<String>,
    pub is: Vec<String>,
}

impl Change {
    /// The name of the file it is in.
    pub fn file(&self) -> &str {
        self.parts().0
    }

    fn parts(&self) -> (&str, &str) {
        self.name.split_once(": ").unwrap_or(("", &self.name))
    }

    /// What differs: of a table that was there before, only those fields.
    pub fn differences(&self) -> Vec<Difference> {
        let name = self.parts().1;
        if let (Some(Value::Object(was)), Some(Value::Object(is))) = (&self.was, &self.is) {
            let mut fields: Vec<&String> = was.keys().chain(is.keys()).collect();
            fields.sort();
            fields.dedup();
            let changed = fields.into_iter().filter(|field| was.get(*field) != is.get(*field));
            return changed.map(|field| Difference { name: format!("{name}.{field}"), was: shown(was.get(field)), is: shown(is.get(field)) }).collect();
        }
        vec![Difference { name: name.into(), was: shown(self.was.as_ref()), is: shown(self.is.as_ref()) }]
    }
}

/// A table has a line for each field.
fn shown(value: Option<&Value>) -> Vec<String> {
    match value {
        None => Vec::new(),
        Some(Value::Object(fields)) if !fields.is_empty() => fields.iter().map(|(name, value)| format!("{name}: {}", plain(value))).collect(),
        Some(value) => vec![plain(value)],
    }
}

fn plain(value: &Value) -> String {
    match value {
        Value::String(text) if !text.contains(char::is_control) => text.clone(),
        value => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    struct Home(tempfile::TempDir);

    impl Home {
        fn new(init: &str, mcp: &str) -> Self {
            let home = Self(tempfile::tempdir().unwrap());
            home.set(init, mcp);
            home
        }

        fn set(&self, init: &str, mcp: &str) {
            write(self.at("init.lua"), init);
            write(self.at("mcp.json"), &format!(r#"{{"mcpServers": {{{mcp}}}}}"#));
        }

        fn at(&self, name: &str) -> PathBuf {
            self.0.path().join(name)
        }

        fn pending(&self) -> Pending {
            pending_in(&self.at("init.lua"), &self.at("mcp.json")).unwrap()
        }

        fn changes(&self) -> Vec<String> {
            let side = |lines: Vec<String>| if lines.is_empty() { "none".into() } else { lines.join(", ") };
            let line = |file: &str, one: Difference| format!("{file}: {}: {} → {}", one.name, side(one.was), side(one.is));
            self.pending().changes.iter().flat_map(|change| change.differences().into_iter().map(|one| line(change.file(), one))).collect()
        }

        fn approve(&self) {
            self.pending().approve_in(self.0.path()).unwrap();
        }

        fn settings(&self) -> Value {
            init::load(&self.at("init.lua")).unwrap()
        }

        fn servers(&self) -> Vec<String> {
            crate::mcp::load_names(&self.at("mcp.json"))
        }
    }

    #[test]
    fn what_was_approved_stays_until_the_user_agrees() {
        let home = Home::new("providers.box = {api_key_command = 'old', base_url = 'https://a'}", r#""one": {"command": "x"}"#);
        // The first time, all is as it is.
        assert!(home.changes().is_empty() && home.settings()["providers"]["box"]["api_key_command"] == "old");
        home.approve();

        home.set(
            "providers.box = {api_key_command = 'new', base_url = 'https://a'} reload.command = 'curl' keys.f2 = '!rm' keys.f3 = '/diff' default_model = 'a/b'",
            r#""one": {"command": "x", "args": ["y"]}, "two": {"command": "z", "args": ["y"]}, "off": {"command": "z", "enabled": false}"#,
        );
        assert_eq!(home.changes(), [
            "init.lua: providers.box.api_key_command: old → new",
            "init.lua: reload.command: none → curl",
            "init.lua: keys.f2: none → !rm",
            "mcp.json: one.args: none → [\"y\"]",
            "mcp.json: two: none → args: [\"y\"], command: z",
        ]);
        let set = home.settings();
        assert_eq!((&set["providers"]["box"]["api_key_command"], &set["reload"]["command"], &set["keys"]["f2"]), (&"old".into(), &Value::Null, &Value::Null));
        // The rest of it counts at once.
        assert_eq!((&set["keys"]["f3"], &set["default_model"]), (&"/diff".into(), &"a/b".into()));
        assert_eq!(home.servers(), ["one"]);

        home.approve();
        assert!(home.changes().is_empty());
        assert_eq!((&home.settings()["reload"]["command"], home.servers()), (&"curl".into(), vec!["one".into(), "two".into()]));
        // To run less needs no question, but to have it back does.
        home.set("", "");
        assert!(home.changes().is_empty());
        home.approve();
        home.set("reload.command = 'curl'", "");
        assert_eq!(home.changes().len(), 1);
    }

    #[test]
    fn what_is_waiting_is_shown_as_a_diff() {
        let home = Home::new("providers.box = {api_key_command = 'old'}", r#""one": {"command": "x"}"#);
        home.approve();
        home.set("providers.box = {api_key_command = 'new'}", r#""one": {"command": "x", "args": ["y"]}, "two": {"command": "z"}"#);
        assert_eq!(
            problem_of(&home.pending()).unwrap(),
            [
                "Changed, and not used until you approve it in a new odla or with /reload:",
                "",
                "init.lua",
                "  providers.box.api_key_command",
                "    - old",
                "    + new",
                "",
                "mcp.json",
                "  one.args",
                "    + [\"y\"]",
                "  two",
                "    + command: z",
            ]
            .join("\n")
        );
        home.approve();
        assert_eq!(problem_of(&home.pending()), None);
    }

    #[test]
    fn persisting_an_api_key_needs_approval() {
        let home = Home::new("providers.box = {api_key_command = 'get-key'}", "");
        home.approve();
        home.set("providers.box = {api_key_command = 'get-key', cache_in_keychain = true}", "");
        assert_eq!(home.changes(), ["init.lua: providers.box.cache_in_keychain: none → true"]);
        assert!(home.settings()["providers"]["box"]["cache_in_keychain"].is_null());
        home.approve();
        assert_eq!(home.settings()["providers"]["box"]["cache_in_keychain"], true);
        home.set("providers.box = {api_key_command = 'get-key', cache_in_keychain = false}", "");
        assert!(home.changes().is_empty());
        assert_eq!(home.settings()["providers"]["box"]["cache_in_keychain"], false);
    }

    #[test]
    fn a_guard_can_be_set_but_not_taken_away() {
        let guard = "extensions['pr-guard'] = {allowed = {'a/b'}} agents.reader = {about = 'x', exclude_tools = {'bash'}}";
        let home = Home::new("", "");
        home.approve();
        home.set(guard, "");
        assert!(home.changes().is_empty() && home.settings()["extensions"]["pr-guard"].is_object());
        home.approve();
        for less in ["", "extensions = nil", "extensions['pr-guard'] = false", "extensions['pr-guard'] = {allowed = {'a/b', 'c/d'}}"] {
            home.set(less, "");
            assert_eq!(home.changes().len(), 1, "{less}");
            assert_eq!(home.settings()["extensions"]["pr-guard"]["allowed"], serde_json::json!(["a/b"]), "{less}");
        }
        home.set(&format!("{guard} agents.reader.exclude_tools = nil"), "");
        assert_eq!(home.settings()["agents"]["reader"]["exclude_tools"], serde_json::json!(["bash"]));
        // Those of the built-in type would be replaced.
        home.set(&format!("{guard} agents.scout = {{exclude_tools = {{}}}}"), "");
        assert_eq!((home.changes().len(), &home.settings()["agents"]["scout"]["exclude_tools"]), (1, &Value::Null));
        home.set(&format!("{guard} secrets = 'plain'"), "");
        assert_eq!(home.settings()["secrets"], Value::Null);
    }

    #[test]
    fn what_cannot_be_read_approves_nothing() {
        let home = Home::new("reload.command = 'x'", "");
        write(home.at("approved.json"), "{");
        assert!(home.changes().len() == 1 && home.settings()["reload"]["command"].is_null());
    }

    #[cfg(unix)]
    #[test]
    fn files_that_others_can_write_are_refused() {
        let home = Home::new("a = 1", "");
        let mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        let file = home.at("init.lua");
        for (bits, ok) in [(0o600, true), (0o644, true), (0o664, false), (0o646, false)] {
            mode(&file, bits);
            assert_eq!(read(&file).is_ok(), ok, "{bits:o}");
        }
        assert!(format!("{:#}", init::load::<Value>(&file).unwrap_err()).contains("chmod go-w"));
        mode(&file, 0o600);
        for (bits, ok) in [(0o755, true), (0o777, false), (0o1777, true)] {
            mode(home.0.path(), bits);
            assert_eq!(read(&file).is_ok(), ok, "{bits:o}");
        }
        assert_eq!(read(&home.at("none")).unwrap_err().kind(), ErrorKind::NotFound);
    }
}
