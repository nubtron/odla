//! The built program in a terminal, against a server that stands in for a provider.
//! Each test has a home, a server and a terminal of its own, so they run side by side.
//! They start in the order of their names, so the modules with slow ones come first.
#![cfg(unix)]

/// These tests wait more than they work, so more fit at once than there are cores. That
/// is only for this program: the unit tests of the crates are not made for it. The test
/// harness has no other way to say so than this variable, which it reads as it starts.
#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
#[cfg_attr(not(target_os = "macos"), unsafe(link_section = ".init_array"))]
static BEFORE_MAIN: extern "C" fn() = {
    extern "C" fn more_threads() {
        if std::env::var_os("RUST_TEST_THREADS").is_none() {
            // SAFETY: before `main` there is no other thread.
            unsafe { std::env::set_var("RUST_TEST_THREADS", "48") };
        }
    }
    more_threads
};

mod acp;
mod agents;
mod builds;
mod chat;
mod extensions;
mod mcp;
mod mcp_server;
mod mock;
mod once;
mod panes;
mod sleep;
mod term;
mod tmux;
mod trust;

use std::path::{Path, PathBuf};
use std::process::Command;

use mock::Mock;
use term::Term;

const ENTER: &str = "\r";
const ESC: &str = "\x1b";
const TAB: &str = "\t";
const UP: &str = "\x1b[A";
const DOWN: &str = "\x1b[B";
const SHIFT_TAB: &str = "\x1b[Z";
const SHIFT_ENTER: &str = "\x1b[13;2u";
const ALT_ENTER: &str = "\x1b\r";
const ALT_UP: &str = "\x1b[1;3A";

/// The key with Ctrl.
fn ctrl(key: char) -> String {
    char::from(key as u8 & 0x1f).into()
}

/// Where the program `name` is, for a script that stands before it.
fn real(name: &str) -> PathBuf {
    let path = std::env::var_os("PATH").unwrap();
    std::env::split_paths(&path).map(|dir| dir.join(name)).find(|path| path.exists()).unwrap_or_else(|| panic!("these tests need {name}"))
}

struct Home {
    dir: tempfile::TempDir,
    mock: Mock,
}

impl Home {
    /// With this in `init.lua`.
    fn new(settings: &str) -> Self {
        // odla refuses settings that others can write, which some umasks let them.
        // SAFETY: it only sets a number, and always to the same one.
        unsafe { libc::umask(0o022) };
        let home = Self { dir: tempfile::tempdir().unwrap(), mock: Mock::start() };
        for dir in ["home", "user", "work", "bin"] {
            std::fs::create_dir(home.path(dir)).unwrap();
        }
        std::fs::write(home.path("home/trust.json"), r#"{"/": true}"#).unwrap();
        home.settings(settings);
        home
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().canonicalize().unwrap().join(name)
    }

    fn settings(&self, settings: &str) {
        std::fs::write(self.path("home/init.lua"), settings).unwrap();
    }

    /// A script that is found in the place of the program `name`.
    fn tool(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let path = self.path("bin").join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Where programs are found: first the scripts of [`Home::tool`].
    fn programs(&self) -> String {
        format!("{}:{}", self.path("bin").display(), std::env::var("PATH").unwrap())
    }

    fn skill(&self, name: &str, about: &str, body: &str) {
        let dir = self.path("work/.agents/skills").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), format!("---\ndescription: {about}\n---\n{body}\n")).unwrap();
    }

    /// Nothing of the environment that would make it behave as for whoever runs the tests.
    fn command(&self, arguments: &[&str]) -> Command {
        self.command_at(Path::new(env!("CARGO_BIN_EXE_odla")), arguments)
    }

    fn command_at(&self, program: &Path, arguments: &[&str]) -> Command {
        let mut command = Command::new(program);
        command.args(arguments).current_dir(self.path("work")).env_clear();
        command.env("LANG", std::env::var_os("LANG").unwrap_or_else(|| "C.UTF-8".into()));
        command.env("PATH", self.programs());
        command.env("TERM", "xterm-256color").env("HOME", self.path("user")).env("ODLA_HOME", self.path("home"));
        command.env("OPENROUTER_API_KEY", "x").env("OPENROUTER_BASE_URL", self.mock.url()).env("SSH_CONNECTION", "test");
        command.env("ODLA_RELOAD_FROM", self.path("none")).env("TMPDIR", self.dir.path());
        command
    }

    /// The mock's decision model, as a provider `box` with this key.
    fn decisions(&self, key: &str) -> String {
        format!(
            "decision_model = 'box/typesafe/jev-1.16' providers.box = {{api_key_command = 'echo {key}', \
             decisions = {{url = '{}/decisions', format = 'system_one'}}}} ", self.mock.url(),
        )
    }

    /// What `odla "<prompt>"` prints, and how it ends.
    fn run(&self, arguments: &[&str]) -> std::process::Output {
        self.command(arguments).env("ODLA_MODEL", "openrouter/z-ai/glm-5.3-flash").output().unwrap()
    }

    /// What the last tool call of `odla "<prompt>"` returned.
    #[track_caller]
    fn say(&self, prompt: &str) -> String {
        let output = self.run(&[prompt]);
        self.last_result().unwrap_or_else(|| panic!("no tool was called: {output:?}"))
    }

    /// What the last call of a tool in the newest session returned.
    fn last_result(&self) -> Option<String> {
        let log = std::fs::read_to_string(self.sessions().pop()?).unwrap();
        let results = log.lines().filter_map(|line| {
            let line: serde_json::Value = serde_json::from_str(line).unwrap();
            let part = line["message"]["content"].as_array()?.iter().rfind(|part| part["content"].is_array())?.clone();
            Some(part["content"].as_array()?.iter().filter_map(|part| part["text"].as_str()).collect::<String>())
        });
        Some(results.collect::<Vec<_>>().pop()?.trim().to_owned())
    }

    /// The files of the sessions, oldest first: their names start with the time.
    fn sessions(&self) -> Vec<PathBuf> {
        let files = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().map(|entry| entry.unwrap().path());
        let mut all: Vec<_> = files(self.path("home/sessions")).flat_map(files)
            .filter(|path| path.extension().is_some_and(|extension| extension == "jsonl")).collect();
        all.sort_by_key(|path| path.file_name().map(ToOwned::to_owned));
        all
    }

    /// An interactive odla, once it is ready for keys.
    fn open(&self, arguments: &[&str]) -> Term {
        self.start(self.interactive(arguments), 80, 24)
    }

    fn interactive(&self, arguments: &[&str]) -> Command {
        self.interactive_at(Path::new(env!("CARGO_BIN_EXE_odla")), arguments)
    }

    /// As [`Self::interactive`], for the program at `program`: a copy of odla,
    /// whose neighbours can then be arranged as the one by it cannot.
    fn interactive_at(&self, program: &Path, arguments: &[&str]) -> Command {
        self.command_at(program, &[&["-m", "openrouter/z-ai/glm-5.3-flash", "--hide-compact"], arguments].concat())
    }

    fn start(&self, command: Command, width: u16, height: u16) -> Term {
        let term = Term::spawn(command, width, height);
        term.until("odla starts", |grid| grid.screen().contains("glm-5.3-flash 1M "));
        term
    }

    /// The sessions as they were saved.
    fn log(&self) -> String {
        self.sessions().iter().map(|path| std::fs::read_to_string(path).unwrap()).collect()
    }

    /// How many lines of the sessions have this text.
    fn logged(&self, text: &str) -> usize {
        self.log().lines().filter(|line| line.contains(text)).count()
    }

    /// Wait until so many replies are complete and nothing runs.
    #[track_caller]
    fn idle(&self, term: &Term, replies: usize) {
        let replied = || self.log().lines().filter(|line| line.contains("LAST-LINE") && !line.contains(r#""type":"compaction""#)).count() == replies;
        term.until(&format!("{replies} replies"), |_| replied());
        // Only a screen from after that tells.
        term.until("nothing runs", |grid| !grid.screen().lines().any(|line| line.starts_with(['◐', '◓', '◑', '◒'])));
    }
}
