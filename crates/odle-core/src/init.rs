//! `~/.odle/init.lua`, the user's settings: [`crate::config`] reads those about
//! models from it, and [`crate::settings`] the others.
//!
//! What the script assigns is a setting, so `local` is for all else. It only says
//! how things are set, and is run again whenever that is asked: it gets no files,
//! commands, `print` or `pcall`, and has to end soon. That prevents accidents; it is no
//! sandbox, as an `api_key_command` or `reload.command` runs in a shell. Never run one of a project.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, anyhow, bail};
use mlua::chunk::ChunkMode;
use mlua::{HookTriggers, Lua, LuaOptions, LuaSerdeExt, StdLib, Table, Value, VmState};
use serde::de::DeserializeOwned;

use crate::{approval, paths};

const MAX_TIME: Duration = Duration::from_secs(2);
const MAX_MEMORY: usize = 32 * 1024 * 1024;
/// Tables that are there from the start, to add to.
const TABLES: [&str; 7] = ["agents", "defaults", "roles", "providers", "extensions", "keys", "reload"];
/// What odla read before.
const OLD: [&str; 2] = ["models.yaml", "config.yaml"];

pub fn path() -> PathBuf {
    paths::home().join("init.lua")
}

/// What the file at `path` sets, as far as the user [approved](approval) it; nothing if
/// there is none.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> anyhow::Result<T> {
    load_with(path, |lua, settings| approval::hold(path, lua, settings))
}

/// The same, also what the user has not approved.
pub(crate) fn load_raw(path: &Path) -> anyhow::Result<serde_json::Value> {
    load_with(path, |_, _| Ok(()))
}

fn load_with<T: DeserializeOwned + Default>(path: &Path, change: impl FnOnce(&Lua, &Table) -> mlua::Result<()>) -> anyhow::Result<T> {
    match approval::read(path) {
        Ok(text) => read_with(&text, change).with_context(|| format!("in {}", path.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if let Some(old) = OLD.iter().map(|name| path.with_file_name(name)).find(|old| old.exists()) {
                bail!("{} is no longer read: move its settings to {}, then remove it", old.display(), path.display());
            }
            Ok(T::default())
        }
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// What the script `text` sets.
pub fn read<T: DeserializeOwned>(text: &str) -> anyhow::Result<T> {
    read_with(text, |_, _| Ok(()))
}

fn read_with<T: DeserializeOwned>(text: &str, change: impl FnOnce(&Lua, &Table) -> mlua::Result<()>) -> anyhow::Result<T> {
    run(text, change).map_err(|error| anyhow!(crate::tools::lua::message(&error)))
}

fn run<T: DeserializeOwned>(text: &str, change: impl FnOnce(&Lua, &Table) -> mlua::Result<()>) -> mlua::Result<T> {
    let lua = Lua::new_with(StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::OS, LuaOptions::default())?;
    lua.set_memory_limit(MAX_MEMORY)?;
    let globals = lua.globals();
    // `pcall` would also catch that the time is over.
    for name in ["load", "loadfile", "dofile", "print", "pcall", "xpcall"] {
        globals.set(name, Value::Nil)?;
    }
    let os = lua.create_table()?;
    os.set("getenv", globals.get::<Table>("os")?.get::<Value>("getenv")?)?;
    globals.set("os", os)?;
    globals.set("extend", lua.create_function(extend)?)?;

    // Lua's own are behind the settings, not among them.
    let settings = lua.create_table()?;
    for name in TABLES {
        settings.set(name, lua.create_table()?)?;
    }
    let behind = lua.create_table()?;
    behind.set("__index", globals)?;
    settings.set_metatable(Some(behind))?;

    let start = Instant::now();
    lua.set_global_hook(HookTriggers::new().every_nth_instruction(10_000), move |_, _| {
        if start.elapsed() > MAX_TIME {
            return Err(mlua::Error::runtime(format!("it still ran after {} seconds", MAX_TIME.as_secs())));
        }
        Ok(VmState::Continue)
    })?;
    lua.load(text).set_name("@init.lua").set_mode(ChunkMode::Text).set_environment(settings.clone()).exec()?;
    change(&lua, &settings)?;
    lua.from_value(Value::Table(settings))
}

/// A copy of `parent` with the fields of `more` over its own.
fn extend(lua: &Lua, (parent, more): (Table, Table)) -> mlua::Result<Table> {
    let new = lua.create_table()?;
    for from in [parent, more] {
        for field in from.pairs::<Value, Value>() {
            let (key, value) = field?;
            new.set(key, value)?;
        }
    }
    Ok(new)
}

/// `init.lua.example` as it is, and with all of its settings in use. What explains
/// them has one space after the `--`; a setting has none, or two and more within a table.
#[cfg(test)]
pub(crate) fn example() -> [String; 2] {
    let text = include_str!("../../../init.lua.example");
    let used = text.lines().map(|line| match line.strip_prefix("--") {
        Some(rest) if !rest.starts_with(' ') || rest.starts_with("  ") => rest,
        _ => line,
    });
    [text.into(), used.collect::<Vec<_>>().join("\n")]
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use serde_json::{Value as Json, json};

    fn error(text: &str) -> String {
        format!("{:#}", read::<Json>(text).unwrap_err())
    }

    #[test]
    fn what_is_assigned_is_set() {
        let set: Json = read(
            "local big = {window = 5, deep = {1, 2}}\n\
             a = extend(big, {name = 'x', window = 6})\n\
             b = big\n\
             for _, name in ipairs {'one', 'two'} do roles[name] = ('p/%s'):format(name) end\n\
             home = os.getenv('ODLE_TEST_UNSET') or 'none'\n",
        )
        .unwrap();
        assert_eq!(set["a"], json!({"window": 6, "deep": [1, 2], "name": "x"}));
        assert_eq!(set["b"], json!({"window": 5, "deep": [1, 2]}));
        assert_eq!((&set["roles"], &set["home"]), (&json!({"one": "p/one", "two": "p/two"}), &json!("none")));
        assert!(set.get("big").is_none() && set.get("string").is_none());
    }

    #[test]
    fn it_only_sets_things_and_ends() {
        for call in ["os.execute('true')", "io.open('x')", "require('x')", "load('x')", "loadfile('x')", "dofile('x')", "print(1)", "pcall(error)"] {
            assert!(error(call).contains("nil value"), "{call}");
        }
        assert!(error("while true do end").contains("still ran after"));
        assert!(error("local t = {} for i = 1, 1e9 do t[i] = ('x'):rep(1000) .. i end").contains("memory"));
    }

    #[test]
    fn a_mistake_says_where_it_is() {
        assert!(error("a = 1\nb = = 2").contains("init.lua:2:"));
        assert!(error("a = 1\nproviders.box.models = {}").contains("init.lua:2:"));
        assert!(error("function helper() end").contains("function"));
    }

    #[test]
    fn the_old_files_are_not_passed_over() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("init.lua");
        assert_eq!(load::<Json>(&path).unwrap(), Json::Null);
        fs::write(temp.path().join("config.yaml"), "secrets: plain").unwrap();
        assert!(load::<Json>(&path).unwrap_err().to_string().contains("config.yaml is no longer read"));
        fs::write(&path, "a = 1").unwrap();
        assert_eq!(load::<Json>(&path).unwrap()["a"], 1);
    }
}
