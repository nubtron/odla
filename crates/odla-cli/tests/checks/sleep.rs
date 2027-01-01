//! `/sleep`, `sleep_after` and `odla-ghost`.

use std::time::Duration;

use super::*;
use term::eventually;

/// An odla with one reply, which is what it takes to sleep.
fn talked(settings: &str) -> (Home, Term) {
    let home = Home::new(&format!("show_results = true {settings}"));
    let term = home.start(home.interactive(&[]), 150, 50);
    term.keys("hello\r");
    // The session has the reply before the terminal does.
    term.shows(&[("LAST-LINE", 1)]);
    home.idle(&term, 1);
    (home, term)
}

fn is_ghost(term: &Term) -> bool {
    term.arguments().split(' ').next().unwrap().ends_with("odla-ghost")
}

#[track_caller]
fn sleeps(term: &Term) {
    term.keys("/sleep\r");
    term.shows(&[(" · asleep", 1)]);
    eventually("the ghost waits in its place", || is_ghost(term));
}

/// What a command of the user sees of the files and settings of odla.
fn inherited(term: &Term, seen: usize) -> String {
    term.keys("!!echo files-$(ls /dev/fd | wc -l | tr -d ' ') sparing-$(env | grep -c MallocSpace)\r");
    term.shows(&[("  files-", seen)]);
    term.grid().all().lines().rfind(|line| line.contains("  files-")).unwrap().to_owned()
}

#[test]
fn only_a_session_sleeps() {
    let home = Home::new("");
    let term = home.open(&[]);
    term.keys("/sleep\r");
    term.shows(&[("Not now: ", 1)]);
    assert!(!is_ghost(&term));
}

#[test]
fn a_key_wakes_it() {
    let (home, mut term) = talked("");
    let before = inherited(&term, 1);
    assert!(before.contains(" sparing-0"));
    sleeps(&term);
    term.keys("x");
    term.shows(&[("› x", 1), ("› hello", 1), ("LAST-LINE", 1), ("asleep", 0), ("glm-5.3-flash 1M", 1)]);
    assert!(!is_ghost(&term));
    term.keys("\x7f");
    term.keys("again\r");
    home.idle(&term, 2);
    assert_eq!(inherited(&term, 2), before);
    // Results that were hidden stay so.
    term.keys(&ctrl('o'));
    sleeps(&term);
    term.keys("x");
    term.shows(&[("› x", 1)]);
    term.keys("\x7f");
    term.keys("usetool\r");
    home.idle(&term, 3);
    term.shows(&[("  9", 0)]);
    term.keys(&ctrl('o'));
    term.until("results show again", |grid| grid.all().contains("  9"));
    sleeps(&term);
    term.keys(&ctrl('d'));
    assert!(term.ends().success());
    assert!(term.grid().cursor_shown);
}

#[test]
fn pasted_lines_wake_it_and_are_not_sent() {
    let (home, term) = talked("");
    sleeps(&term);
    term.paste("one\ntwo\nthree");
    term.shows(&[("› one", 1), ("  three", 1)]);
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(home.logged(r#""role":"user""#), 1);
}

#[test]
fn it_wraps_again_for_a_new_size_and_sleeps_on() {
    let (_home, term) = talked("");
    sleeps(&term);
    term.resize(70, 40);
    term.until("wrapped by odla", |grid| grid.rows().lines().any(|line| line.trim_end().ends_with("pane is")));
    eventually("it sleeps again", || is_ghost(&term));
    term.shows(&[("› hello", 1), ("LAST-LINE", 1), ("asleep", 1)]);
    term.keys("x");
    term.shows(&[("› x", 1), ("asleep", 0)]);
}

#[test]
fn the_session_stays_locked() {
    let (home, mut term) = talked("");
    let session = home.sessions()[0].to_str().unwrap().to_owned();
    let other = || Term::spawn(home.interactive(&["--session", &session]), 150, 50);
    sleeps(&term);
    other().shows_at_the_end("Another odla has this session open");
    term.keys("x");
    term.shows(&[("› x", 1)]);
    other().shows_at_the_end("Another odla has this session open");
    term.keys(&format!("\x7f{}", ctrl('d')));
    term.ends();
    other().shows(&[("glm-5.3-flash 1M", 1)]);
}

#[test]
fn keys_typed_while_falling_asleep_are_not_lost() {
    let (_home, term) = talked("");
    term.keys("/sleep\r");
    term.shows(&[(" · asleep", 1)]);
    // Typed while it is falling asleep and while the ghost waits: keys read
    // there must not be lost when odla is replaced by the ghost.
    for typed in "asleep-keys-stay".chars() {
        term.keys(&typed.to_string());
        std::thread::sleep(Duration::from_millis(1));
    }
    term.shows(&[("› asleep-keys-stay", 1)]);
}

#[test]
fn it_sleeps_by_itself_also_with_a_draft() {
    let (_home, term) = talked("sleep_after = 0.01");
    eventually("it sleeps", || is_ghost(&term));
    term.keys("draft-marker-xyz");
    term.shows(&[("› draft-marker-xyz", 1)]);
    eventually("it sleeps again", || is_ghost(&term));
    assert!(!term.arguments().contains("draft-marker-xyz"));
    term.keys("y");
    term.shows(&[("› draft-marker-xyzy", 1)]);
}

#[test]
fn an_empty_session_does_not_sleep_by_itself() {
    let home = Home::new("sleep_after = 0.01");
    let term = home.open(&[]);
    std::thread::sleep(Duration::from_secs(1));
    assert!(!is_ghost(&term));
}

#[test]
fn it_does_not_sleep_with_a_trigger() {
    let (home, term) = talked("");
    term.keys("lua:trigger(\"later\", {at = \"+1h\", run = \"true\"})\r");
    home.idle(&term, 2);
    term.keys("/sleep\r");
    term.shows(&[("Not now: an extension waits", 1)]);
    term.keys("/triggers delete later\r");
    term.shows(&[("• later", 0)]);
    sleeps(&term);
}

#[test]
fn a_mistake_in_the_settings_does_not_end_it() {
    let (home, term) = talked("");
    sleeps(&term);
    home.settings("x = = 1");
    term.keys("x");
    term.shows(&[("› x", 1), ("built-in settings instead", 1), ("› hello", 1), ("LAST-LINE", 1)]);
    term.keys("\x7f");
    term.keys("again\r");
    home.idle(&term, 2);
}

#[test]
fn keys_of_servers_are_kept() {
    let home = Home::new("show_results = true");
    // More together than one pipe of 4096 bytes holds.
    let key = format!("!echo run >> {}; printf 'x%.0s' $(seq 3000)", home.path("runs").display());
    mcp::servers(&home, serde_json::json!({"sig": mcp::local(&home, "", serde_json::json!({"env": {"KEY": key, "KEY2": format!("{key} ")}}))}));
    // Not through a broker, so the keys are this odla's own.
    let mut command = home.interactive(&[]);
    command.env("ODLA_NO_MCP_BROKER", "1");
    let term = home.start(command, 150, 50);
    let call = "lua:print(mcp.sig.search_issues{text = \"keyed\"}.data.found[1])\r";
    let runs = || std::fs::read_to_string(home.path("runs")).unwrap().lines().count();
    term.keys(call);
    home.idle(&term, 1);
    term.lines("the answer", 1, |line| line.trim_end() == "  keyed");
    assert_eq!(runs(), 2);
    sleeps(&term);
    term.keys("x");
    term.shows(&[("› x", 1)]);
    term.keys("\x7f");
    term.keys(call);
    home.idle(&term, 2);
    term.lines("both answers", 2, |line| line.trim_end() == "  keyed");
    assert_eq!(runs(), 2);
}
