//! `/reload`, which builds odla again, with a script in the place of Cargo.

use super::*;
use term::eventually;

const RELOADED: &str = "Reloaded Odla.";

/// A home whose `cargo` installs the odla under test, once there is no file `hold-build`.
/// Cargo itself still answers for a bad checkout.
pub struct Reloads {
    pub home: Home,
}

impl Reloads {
    pub fn new(settings: &str) -> Self {
        let home = Home::new(settings);
        let (dir, odla) = (home.path(""), env!("CARGO_BIN_EXE_odla"));
        let script = format!(
            "#!/bin/sh\n[ -f crates/odla-cli/Cargo.toml ] || exec '{}' \"$@\"\nwhile [ -f '{dir}/hold-build' ]; do sleep .02; done\n\
             echo \"$@\" >> '{dir}/builds'\necho '{{\"reason\":\"compiler-artifact\",\"target\":{{\"name\":\"odla\"}},\"executable\":\"{odla}\"}}'\n",
            real("cargo").display(), dir = dir.display(),
        );
        home.tool("cargo", &script);
        Self { home }
    }

    pub fn command(&self, arguments: &[&str]) -> Command {
        let mut command = self.home.interactive(arguments);
        command.env_remove("ODLA_RELOAD_FROM").env("CARGO_NET_OFFLINE", "true");
        // Cargo finds its own things through these.
        command.envs(["CARGO_HOME", "RUSTUP_HOME"].into_iter().filter_map(|name| Some((name, std::env::var_os(name)?))));
        if let Some(user) = std::env::home_dir() {
            command.env("RUSTUP_HOME", std::env::var_os("RUSTUP_HOME").map_or(user.join(".rustup"), PathBuf::from));
        }
        command
    }

    fn open(&self, arguments: &[&str]) -> Term {
        self.home.start(self.command(arguments), 100, 24)
    }

    fn hold(&self, on: bool) {
        let path = self.home.path("hold-build");
        if on { std::fs::write(path, "").unwrap() } else { std::fs::remove_file(path).unwrap() }
    }
}

#[test]
fn a_reload_goes_on_in_the_same_session() {
    let reloads = Reloads::new("show_results = true");
    let home = &reloads.home;
    let term = reloads.open(&[]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys("/reload-quick ");
    term.shows(&[("/reload-quick all", 1), ("every open session", 1), ("/reload-quick force", 1), ("at once", 1)]);
    term.keys(TAB);
    term.shows(&[("› /reload-quick all", 1)]);
    term.keys(&ctrl('u'));
    term.keys(&format!("/reload-quick {DOWN}{TAB}"));
    term.shows(&[("› /reload-quick force", 1)]);
    term.keys(&ctrl('u'));
    // With the effort and a draft that was put aside.
    term.keys(SHIFT_TAB);
    term.keys(&format!("- my draft{SHIFT_ENTER}line two{}", ctrl('s')));
    term.shows(&[("prompt stashed", 1)]);
    term.keys("/reload-quick\r");
    term.shows(&[(RELOADED, 1), ("› - my draft", 1), ("  line two", 1), ("│ hello", 1)]);
    let arguments = term.arguments();
    let session = home.sessions().pop().unwrap();
    assert!(arguments.contains(&format!("--session {}", session.display())), "{arguments}");
    assert!(arguments.contains("--draft-fd=") && !arguments.contains("my draft"), "{arguments}");
    term.shows(&[("glm-5.3-flash 1M H ·", 1)]);
    term.keys(&ctrl('c'));
    term.keys("after reload\r");
    home.idle(&term, 2);
    assert_eq!(home.sessions().len(), 1);
    let builds = std::fs::read_to_string(home.path("builds")).unwrap();
    assert!(builds.lines().count() == 1 && builds.contains("--profile quick"), "{builds}");
}

#[test]
fn what_is_shown_stays_so_after_a_reload() {
    let reloads = Reloads::new("show_results = true");
    let home = &reloads.home;
    let term = reloads.open(&[]);
    for (at, prompt) in ["usetool\r", "ponder\r"].into_iter().enumerate() {
        term.keys(prompt);
        home.idle(&term, at + 1);
    }
    let reload = |times: usize| {
        term.keys("/reload-quick\r");
        eventually("another odla goes on", || std::fs::read_to_string(home.path("builds")).is_ok_and(|builds| builds.lines().count() == times));
        term.until("it is ready", |grid| !grid.screen().contains("Reloading Odla") && grid.all().contains("glm-5.3-flash 1M ") && grid.all().contains("LAST-LINE"));
        term.listens();
    };
    // Without results, and with thinking.
    term.keys(&format!("{}{}", ctrl('o'), ctrl('t')));
    term.shows(&[("│ 9", 0), ("First thought", 1)]);
    reload(1);
    term.shows(&[(RELOADED, 1), ("│ 9", 0), ("thinking shown", 1)]);
    term.keys("usetool\r");
    home.idle(&term, 3);
    term.shows(&[("├ bash  printf", 2), ("│ 9", 0)]);
    term.keys(&ctrl('t'));
    term.shows(&[("First thought", 0), ("thinking shown", 0)]);
    term.keys(&ctrl('t'));
    term.shows(&[("First thought", 1)]);
    // Compact, where no call of before shows as a recent one.
    term.keys(&ctrl('e'));
    term.shows(&[("LAST-LINE", 3)]);
    reload(2);
    term.shows(&[("LAST-LINE", 3), ("├ bash  printf", 0), ("├ lua   print", 0)]);
    term.keys(&ctrl('e'));
    term.shows(&[("LAST-LINE", 3), ("├ lua   print", 2)]);
}

#[test]
fn a_reload_can_be_cancelled() {
    let reloads = Reloads::new("");
    let term = reloads.open(&[]);
    reloads.hold(true);
    term.keys("/reload-quick\r");
    term.shows(&[("Reloading Odla ·", 1)]);
    term.keys(ESC);
    term.shows(&[("Reload cancelled.", 1), ("Reloading Odla ·", 0)]);
    term.keys("!sleep 30\r");
    term.shows(&[("  Running", 1)]);
    term.keys("/reload-quick force\r");
    term.shows(&[("Reloading Odla ·", 1), ("  Running", 0)]);
    term.keys(ESC);
    term.shows(&[("Reload cancelled.", 2)]);
}

#[test]
fn a_reload_waits_for_a_command_of_the_user() {
    let reloads = Reloads::new("");
    let term = reloads.open(&[]);
    term.keys("!until [ -e go ]; do sleep .02; done\r");
    term.shows(&[("  Running", 1)]);
    term.keys("/reload-quick\r");
    term.shows(&[("Reloads when this session is free", 1), ("Reloading Odla ·", 0)]);
    term.keys(ESC);
    term.shows(&[("Reload cancelled.", 1), ("Reloads when", 0), ("  Running", 1)]);
    term.keys("/reload-quick\r");
    term.shows(&[("Reloads when this session is free", 1)]);
    std::fs::write(reloads.home.path("work/go"), "").unwrap();
    term.shows(&[(RELOADED, 1)]);
}

#[test]
fn a_turn_that_starts_during_the_build_is_not_cut_off() {
    let reloads = Reloads::new("");
    let home = &reloads.home;
    let term = reloads.open(&[]);
    reloads.hold(true);
    // In two parts, or the mock answers this one slowly too.
    term.keys("lua:trigger(\"mid\", {at = \"+1s\", prompt = \"sl\" .. \"ow one\"})\r");
    home.idle(&term, 1);
    term.keys("/reload-quick\r");
    term.shows(&[("Reloading Odla ·", 1)]);
    eventually("the trigger is due", || home.mock.requests().iter().any(|asked| asked.to_string().contains("slow one")) || {
        reloads.home.path("hold-build").exists() && std::fs::remove_file(home.path("hold-build")).is_ok()
    });
    term.shows(&[("New Odla installed · reloads when", 1)]);
    assert!(!term.arguments().contains("--session"));
    home.mock.release("slow");
    term.shows(&[(RELOADED, 1)]);
    assert_eq!(home.logged("word199"), 1);
}

#[test]
fn a_reload_that_fails_changes_nothing() {
    let reloads = Reloads::new("");
    let home = &reloads.home;
    home.mock.release("reload");
    let mut command = reloads.command(&[]);
    command.env("ODLA_RELOAD_FROM", home.path("work"));
    let term = home.start(command, 100, 24);
    term.keys("/reload\r");
    term.shows(&[("Cargo install failed", 1)]);
    term.keys("/help\r");
    term.shows(&[("Enter  sends or steers", 1)]);
    term.keys("please reload Odla\r");
    term.shows(&[("Cargo install failed", 2)]);
    term.keys("please reload Odla without quick\r");
    term.shows(&[("Cargo install failed", 3)]);
    assert!(!term.arguments().contains("--session"));
}

#[test]
fn the_reload_tool_waits_for_the_turn_and_what_is_queued() {
    let reloads = Reloads::new("");
    let home = &reloads.home;
    let term = reloads.open(&[]);
    term.keys("please reload Odla\r");
    term.shows(&[("│ please reload Odla", 1)]);
    term.keys("unsent reload draft");
    term.shows(&[("› unsent reload draft", 1)]);
    home.mock.release("reload");
    term.shows(&[("› unsent reload draft", 1), ("Reload skipped to keep your draft", 1)]);
    home.mock.hold("reload");
    term.keys(&ctrl('c'));
    term.keys(&format!("{SHIFT_TAB}please reload Odla\r"));
    term.shows(&[("│ please reload Odla", 2)]);
    term.keys(&format!("queued before tool reload{ALT_ENTER}"));
    term.shows(&[("⏳ queued before tool reload", 1)]);
    home.mock.release("reload");
    term.shows(&[(RELOADED, 1)]);
    let arguments = term.arguments();
    let session = home.sessions().pop().unwrap();
    assert!(arguments.contains(&format!("--effort high --session {}", session.display())), "{arguments}");
    assert_eq!(home.logged("MOCK-RELOAD-FINAL"), 2);
    let log = home.log();
    assert!(log.lines().skip_while(|line| !line.contains("queued before tool reload")).nth(1).unwrap().contains("LAST-LINE"));
}

#[test]
fn a_command_of_the_user_can_build_it() {
    let reloads = Reloads::new("");
    let home = &reloads.home;
    std::fs::create_dir(home.path("install")).unwrap();
    // As if the settings there are now were approved before.
    let set = |command: &str| {
        home.settings(&format!("reload = {{from = '{}', command = [[{command}]]}}", home.path("install").display()));
        let _ = std::fs::remove_file(home.path("home/approved.json"));
    };
    let term = reloads.open(&[]);
    set("echo MY-BUILD broke >&2; exit 3");
    term.keys("/reload\r");
    term.shows(&[("reload.command failed", 1), ("MY-BUILD broke", 1)]);
    set("echo nothing-here");
    term.keys("/reload\r");
    term.shows(&[("reload.command has to print the path", 1)]);
    set("(echo $BASHPID > held; exec sleep 60) & wait");
    term.keys("/reload\r");
    eventually("the command runs", || std::fs::read_to_string(home.path("install/held")).is_ok_and(|pid| pid.ends_with('\n')));
    let held = std::fs::read_to_string(home.path("install/held")).unwrap();
    term.keys(ESC);
    term.shows(&[("Reload cancelled.", 1)]);
    eventually("Esc stops all of it", || !Command::new("kill").args(["-0", held.trim()]).output().unwrap().status.success());
    let ran = home.path("ran");
    set(&format!("pwd > '{0}'; echo $ODLA_RELOAD >> '{0}'; ln -sf '{1}' mine; echo mine", ran.display(), env!("CARGO_BIN_EXE_odla")));
    term.keys("/reload-quick\r");
    term.shows(&[(RELOADED, 1)]);
    let mine = home.path("install/mine");
    assert!(term.arguments().contains(mine.to_str().unwrap()), "{}", term.arguments());
    assert_eq!(std::fs::read_to_string(ran).unwrap(), format!("{}\nquick\n", home.path("install").display()));
}
