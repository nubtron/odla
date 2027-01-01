//! `/sleep`, `sleep_after` and `odla-ghost`.

use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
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
fn it_sleeps_by_itself_also_with_a_recap() {
    // Its age is drawn again every second, which is nothing happening.
    let (_home, term) = talked("roles.flash = 'openrouter/z-ai/small' extensions.recap = {after = 1} sleep_after = 0.05");
    term.shows(&[("Recap", 1), (" ago", 1)]);
    eventually("it sleeps", || is_ghost(&term));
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

const QUESTION: &str = "who is there?";
const ANSWER: &str = "odla, asleep";

/// The program the ghost should become, a script at `home/bin/woke`.
fn woke_program(home: &Home, script: &str) -> String {
    home.tool("woke", script);
    home.path("bin/woke").display().to_string()
}

fn echo_program(home: &Home) -> String {
    woke_program(home, "#!/bin/sh\nprintf 'woke:%s\\n' \"$*\"\n")
}

fn start_ghost(socket: &str, program: &str, more: &[&str]) -> (Child, ChildStdin) {
    let mut ghost = Command::new(env!("CARGO_BIN_EXE_odla-ghost"))
        .arg(socket)
        .args([QUESTION, ANSWER])
        .arg(program)
        .args(more)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdin = ghost.stdin.take().unwrap();
    (ghost, stdin)
}

/// A socket for the ghost to be asked on, by the number of its file, inheritable
/// as `sleep` passes it. Keep the listener: dropping it would close the socket.
fn ghost_socket(home: &Home) -> (UnixListener, String) {
    let listener = UnixListener::bind(home.path("ghost.sock")).unwrap();
    // SAFETY: the listener is open. Cleared, or exec into the ghost would close it.
    assert_eq!(unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_SETFD, 0) }, 0);
    let socket = listener.as_raw_fd().to_string();
    (listener, socket)
}

fn ask(socket: &Path, text: &str) -> UnixStream {
    let mut caller = UnixStream::connect(socket).unwrap();
    caller.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    caller.write_all(text.as_bytes()).unwrap();
    caller
}

#[test]
fn a_key_wakes_the_ghost_into_the_program() {
    let home = Home::new("");
    let program = echo_program(&home);
    let (ghost, mut stdin) = start_ghost("none", &program, &["hello"]);
    stdin.write_all(b"x").unwrap();
    let out = ghost.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "woke:hello\n");
}

#[test]
fn the_ghost_says_so_when_it_cannot_become_the_program() {
    let home = Home::new("");
    let missing = home.path("no-program").display().to_string();
    let (ghost, mut stdin) = start_ghost("none", &missing, &[]);
    stdin.write_all(b"x").unwrap();
    let out = ghost.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("odla could not wake up:"), "{stderr}");
    assert!(stderr.contains("No such file or directory"), "{stderr}");
}

#[test]
fn the_ghost_answers_who_is_there_itself() {
    let home = Home::new("");
    let (listener, socket) = ghost_socket(&home);
    let program = echo_program(&home);
    let (mut ghost, mut stdin) = start_ghost(&socket, &program, &[]);
    let mut caller = ask(&home.path("ghost.sock"), QUESTION);
    let mut answer = vec![0; ANSWER.len()];
    caller.read_exact(&mut answer).unwrap();
    assert_eq!(answer, ANSWER.as_bytes());
    // It answered and stayed: the key is what wakes it.
    assert!(ghost.try_wait().unwrap().is_none());
    stdin.write_all(b"x").unwrap();
    let out = ghost.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "woke:\n");
    drop(listener);
}

#[test]
fn a_caller_wakes_the_ghost_and_what_it_said_stays() {
    let home = Home::new("");
    let (listener, socket) = ghost_socket(&home);
    let program = woke_program(&home, "#!/bin/sh\nprintf 'args:%s\\n' \"$*\"\nfor a in \"$@\"; do case $a in --caller=*) cat <&${a#--caller=};; esac; done\n");
    let (ghost, _stdin) = start_ghost(&socket, &program, &[]);
    let caller = ask(&home.path("ghost.sock"), "a request for odla");
    caller.shutdown(Shutdown::Write).unwrap();
    let out = ghost.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("args:--caller="), "{stdout}");
    // What the caller said was peeked at, not taken: the program reads it there.
    assert!(stdout.contains("a request for odla"), "{stdout}");
    drop(listener);
}

#[test]
fn a_new_size_wakes_the_ghost_with_it_said() {
    let home = Home::new("");
    let (listener, socket) = ghost_socket(&home);
    let program = echo_program(&home);
    let (ghost, _stdin) = start_ghost(&socket, &program, &[]);
    // Answering first shows the ghost is waiting, handler for a new size and all.
    let mut caller = ask(&home.path("ghost.sock"), QUESTION);
    let mut answer = vec![0; ANSWER.len()];
    caller.read_exact(&mut answer).unwrap();
    // SAFETY: the ghost is running, and SIGWINCH is what a new size sends it.
    assert_eq!(unsafe { libc::kill(i32::try_from(ghost.id()).unwrap(), libc::SIGWINCH) }, 0);
    let out = ghost.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "woke:--resized\n");
    drop(listener);
}

#[test]
fn a_sleep_that_cannot_start_the_ghost_goes_on() {
    let home = Home::new("show_results = true");
    // `sleep` looks for odla-ghost next to the odla it runs, which is this copy:
    // a directory there is there, but cannot be run. Linked beside the built
    // odla, on its file system and with nothing written to it.
    let built = Path::new(env!("CARGO_BIN_EXE_odla"));
    let dir = tempfile::Builder::new().prefix("odla-no-ghost-").tempdir_in(built.parent().unwrap()).unwrap();
    let odla = dir.path().join("odla");
    std::fs::hard_link(built, &odla).unwrap();
    std::fs::create_dir(dir.path().join("odla-ghost")).unwrap();
    let mut term = home.start(home.interactive_at(&odla, &[]), 150, 50);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys("/sleep\r");
    term.shows(&[("Not now: ", 1), ("Permission denied", 1)]);
    assert!(!is_ghost(&term));
    // It goes on as it was: a prompt still gets its reply.
    term.keys("again\r");
    home.idle(&term, 2);
    term.keys(&ctrl('d'));
    assert!(term.ends().success());
}
