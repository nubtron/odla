//! What odla does with tmux: the status of its pane, work in other panes, and popups.

use base64::Engine;
use serde_json::{Value, json};

use super::*;
use tmux::{MAIN, Tmux};

/// A command waits for this file, next to the directory it is in.
pub const WAIT: &str = "until [ -e ../go ]; do sleep .02; done";

pub fn go(tmux: &Tmux, on: bool) {
    let path = tmux.home.path("go");
    if on { std::fs::write(path, "").unwrap() } else { std::fs::remove_file(path).unwrap() }
}

/// How many commands and agents are kept until they are told.
pub fn records(tmux: &Tmux) -> usize {
    std::fs::read_dir(tmux.home.path("home/jobs")).into_iter().flatten().count()
}

/// Whether a line has these words, however far apart.
pub fn has(text: &str, words: &str) -> bool {
    text.lines().any(|line| line.split_whitespace().collect::<Vec<_>>().join(" ").contains(words))
}

#[track_caller]
pub fn shows_words(tmux: &Tmux, pane: &str, words: &str) {
    tmux.until(&format!("{pane} shows: {words}"), || has(&tmux.text(pane), words));
}

#[test]
fn a_pane_says_how_its_odla_is() {
    let tmux = Tmux::new("");
    let _client = tmux.attach();
    let raw = |want: &str| tmux.until(want, || tmux.option(MAIN, "@pi_agent_status") == want);
    raw("ready");
    tmux.x(&["new-window", "-n", "other", "sh"]);
    tmux.say(MAIN, "hello");
    raw("done-unseen");
    let session = tmux.home.sessions().remove(0);
    assert_eq!(tmux.option(MAIN, "@odla_result"), format!("done {}", session.display()));
    let marker = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(tmux.option(MAIN, "@odla_session_resurrect_v1").trim_end_matches('=')).unwrap();
    let marker: Value = serde_json::from_slice(&marker).unwrap();
    let head: Value = serde_json::from_str(std::fs::read_to_string(&session).unwrap().lines().next().unwrap()).unwrap();
    assert_eq!((&marker["version"], &marker["sessionId"], &marker["cwd"]), (&json!(1), &head["id"], &head["cwd"]));
    assert_eq!(marker["sessionFile"], session.to_str().unwrap());
    tmux.x(&["select-window", "-t", "main"]);
    tmux.say(MAIN, "slow one");
    raw("working");
    tmux.keys(MAIN, &["Escape"]);
    raw("ready");
    assert_eq!(tmux.option(MAIN, "@odla_result"), "");
    tmux.keys(MAIN, &["C-c", "C-c"]);
    tmux.until("the pane is cleared at the end", || {
        let all = tmux.x(&["show-options", "-p", "-t", MAIN]);
        !["odla", "agent"].iter().any(|name| all.contains(name))
    });
}

#[test]
fn a_killed_odla_goes_on_in_its_session() {
    let tmux = Tmux::new("");
    let starts = |runs: usize| tmux.until("odla starts again", || {
        let text = tmux.text(MAIN);
        text.matches("OVER").count() == runs && text.rsplit("OVER").next().unwrap().contains("glm-5.3-flash 1M ")
    });
    tmux.say(MAIN, "hello");
    tmux.replied(MAIN, 1);
    let shell = tmux.x(&["display-message", "-p", "-t", MAIN, "#{pane_pid}"]);
    assert!(Command::new("pkill").args(["-KILL", "-P", &shell]).status().unwrap().success());
    tmux.shows(MAIN, &[("OVER", 1)]);
    tmux.keys(MAIN, &["Enter"]);
    starts(1);
    tmux.say(MAIN, "again");
    tmux.logs("LAST-LINE", 2);
    assert_eq!(tmux.home.sessions().len(), 1);
    tmux.status(MAIN, "ready");
    tmux.keys(MAIN, &["C-c", "C-c"]);
    tmux.shows(MAIN, &[("OVER", 2)]);
    assert_eq!(tmux.option(MAIN, "@odla_session_resurrect_v1"), "");
    tmux.keys(MAIN, &["Enter"]);
    starts(2);
    tmux.say(MAIN, "hello");
    tmux.logs("LAST-LINE", 3);
    assert_eq!(tmux.home.sessions().len(), 2);
}

#[test]
fn a_command_in_a_pane_is_told_when_it_ends() {
    let tmux = Tmux::new("");
    let windows = || tmux.x(&["list-windows", "-F", "#{window_name}"]).replace('\n', " ");
    tmux.say(MAIN, &format!("lua:print(\"opened \" .. pane_run([[echo \"$ONLY_HERE\"; pwd; {WAIT}; exit 3]]), pane_wait)"));
    tmux.until("a window of its own", || windows() == "main main/jobs");
    tmux.replied(MAIN, 1);
    go(&tmux, true);
    let work = tmux.home.path("work");
    let told = format!("ended with exit code 3. Its output:\\n\\nit's here\\n{}", work.display());
    tmux.logs(&told, 1);
    tmux.shows(MAIN, &[(") ended with exit code 3.", 1), (&format!("  {}", work.display()), 1)]);
    assert_eq!((tmux.home.logged("opened %"), tmux.home.logged("\\tnil")), (1, 1));
    tmux.replied(MAIN, 2);
    tmux.until("the window closes", || windows() == "main");
    tmux.until("nothing is left", || records(&tmux) == 0);
    assert_eq!(tmux.home.logged(&told), 1);
}

#[test]
fn all_that_a_command_printed_is_told() {
    let tmux = Tmux::new("");
    std::fs::write(tmux.home.path("loud"), "[ -t 1 ] && printf '\\033[31mfrom the start\\033[0m\\n'; seq 5000; printf '1%%\\r2%%\\r3%%\\n'; kill -9 $$\n").unwrap();
    tmux.say(MAIN, "lua:pane_run('. ../loud')");
    tmux.answered(MAIN, "ended with exit code 137.");
    tmux.logs("Its output:\\n\\nfrom the start\\n1\\n2\\n", 1);
    tmux.logs("\\n4999\\n5000\\n3%\\n<", 1);
    std::fs::write(tmux.home.path("patient"), "trap \"echo caught; exit 7\" INT; echo waits; while :; do sleep .1; done\n").unwrap();
    tmux.say(MAIN, "lua:pane_run('. ../patient')");
    tmux.until("its pane", || tmux.of(MAIN).len() == 1);
    let pane = tmux.of(MAIN).remove(0);
    tmux.shows(&pane, &[("waits", 1)]);
    tmux.keys(&pane, &["C-c"]);
    tmux.shows(MAIN, &[("ended with exit code 7.", 1)]);
    tmux.logs("waits\\n^Ccaught", 1);
}

#[test]
fn a_command_ends_also_when_panes_are_kept_or_closed() {
    let tmux = Tmux::new("");
    tmux.x(&["set-option", "-g", "remain-on-exit", "on"]);
    tmux.say(MAIN, "lua:pane_run(\"echo kept\")");
    tmux.answered(MAIN, "(echo kept) ended with exit code 0.");
    tmux.x(&["set-option", "-g", "remain-on-exit", "off"]);
    tmux.x(&["kill-pane", "-t", &tmux.of(MAIN)[0]]);
    tmux.say(MAIN, "lua:pane_run(\"echo gone; sleep 30\")");
    tmux.answered(MAIN, "echo gone; sleep 30");
    tmux.x(&["kill-pane", "-t", &tmux.of(MAIN)[0]]);
    tmux.until("it is forgotten", || records(&tmux) == 0);
    assert_eq!(tmux.home.logged("Its output:\\n\\ngone"), 0);
}

#[test]
fn a_stop_does_not_end_a_command_in_a_pane() {
    let tmux = Tmux::new("");
    tmux.say(MAIN, "lua:pane_run(\"sleep 20\") bash(\"sleep 20\")");
    tmux.shows(MAIN, &[("├ bash  sleep 20", 1)]);
    tmux.keys(MAIN, &["Escape"]);
    tmux.status(MAIN, "ready");
    assert_eq!(tmux.of(MAIN).len(), 1);
    // More open next to a pane of the user, which keeps its place.
    let side = tmux.x(&["split-window", "-d", "-h", "-f", "-l", "20", "-P", "-F", "#{pane_id}", "-t", &tmux.of(MAIN)[0], "sleep 60"]);
    let place = || tmux.x(&["display-message", "-p", "-t", &side, "#{pane_left} #{pane_top} #{pane_width} #{pane_height}"]);
    let windows = || tmux.x(&["list-windows"]).lines().count();
    let before = (place(), windows());
    tmux.say(MAIN, "lua:pane_run(\"sleep 21\") pane_run(\"sleep 22\")");
    tmux.until("all three", || tmux.of(MAIN).len() == 3);
    tmux.replied(MAIN, 1);
    assert_eq!((place(), windows()), before);
}

#[test]
fn a_command_is_told_once_the_session_is_open_again() {
    let tmux = Tmux::new("");
    tmux.say(MAIN, &format!("lua:pane_run(\"{WAIT}; echo late; touch ../ended\")"));
    tmux.replied(MAIN, 1);
    tmux.keys(MAIN, &["C-c", "C-c"]);
    tmux.shows(MAIN, &[("OVER", 1)]);
    go(&tmux, true);
    tmux.until("it ends", || tmux.home.path("ended").exists() && tmux.of(MAIN).is_empty());
    assert_eq!(tmux.home.logged("Its output:\\n\\nlate"), 0);
    std::fs::write(tmux.home.path("more"), "-c").unwrap();
    tmux.keys(MAIN, &["Enter"]);
    tmux.logs("Its output:\\n\\nlate", 1);
}

#[test]
fn without_a_session_that_goes_on_one_waits() {
    let tmux = Tmux::new("");
    tmux.once("lua:local a, b = table.unpack(parallel({pane_run, \"sleep 30\"}, {pane_run, \"echo second\"})) print(\"two\", pane_wait(b).output) print(pcall(pane_wait, a, {timeout = 1})) bash(\"tmux kill-pane -t \" .. a) print(pcall(pane_wait, a))");
    for text in ["two\\tsecond", "[Still running in %", "was closed"] {
        assert_eq!(tmux.home.logged(text), 1, "{text}");
    }
    tmux.once("lua:print(\"reply\", pane_wait(agent(\"hello\")).output)");
    assert_eq!(tmux.home.logged("\"reply\\t# Plan"), 1);
    let left = std::fs::read_dir(tmux.home.dir.path()).unwrap().filter(|entry| entry.as_ref().unwrap().file_name().to_string_lossy().starts_with("odla-pane-"));
    assert_eq!(left.count(), 0);
}

#[test]
fn a_session_is_copied_to_a_pane() {
    let tmux = Tmux::new("");
    let panes = || tmux.x(&["list-panes", "-t", "main", "-F", "#{pane_id}"]).lines().count();
    tmux.say(MAIN, "/fork-pane");
    tmux.shows(MAIN, &[("There is nothing in this session yet.", 1)]);
    tmux.say(MAIN, "remember the marmot");
    tmux.replied(MAIN, 1);
    tmux.say(MAIN, "/effort high");
    tmux.keys(MAIN, &["C-o", "C-t", "C-e"]);
    tmux.say(MAIN, "slow one");
    tmux.status(MAIN, "working");
    tmux.say(MAIN, "/fork-pane");
    tmux.until("a pane in the same window", || panes() == 2);
    // The keys go there.
    let new = tmux.x(&["display-message", "-p", "-t", "main", "#{pane_id}"]);
    assert_ne!(new, MAIN);
    tmux.shows(&new, &[("This session is a copy of", 1), ("│ remember the marmot", 1)]);
    let pid = tmux.x(&["display-message", "-p", "-t", &new, "#{pane_pid}"]);
    let arguments = String::from_utf8(Command::new("ps").args(["-ww", "-o", "args=", "-p", &pid]).output().unwrap().stdout).unwrap();
    assert!(arguments.contains("--effort high ") && format!("{} ", arguments.trim()).contains("--hide-results --show-thinking --compact "), "{arguments}");
    tmux.status(MAIN, "working");
    assert!(tmux.of(MAIN).is_empty() && tmux.option(&new, "@odla_agent").is_empty());
    tmux.status(&new, "ready");
    tmux.say(&new, "slow in the copy");
    tmux.status(&new, "working");
    tmux.keys(&new, &["Escape"]);
    tmux.status(&new, "ready");
    let with = tmux.home.sessions().iter().filter(|path| std::fs::read_to_string(path).unwrap().contains("in the copy")).count();
    assert_eq!((with, tmux.home.sessions().len(), tmux.count(MAIN, "in the copy")), (1, 2, 0));
    tmux.keys(&new, &["C-d"]);
    tmux.until("the pane closes when it is quit", || panes() == 1);
}

#[test]
fn leaving_the_session_drops_a_copy_not_yet_open() {
    let home = Home::new("show_results = true");
    home.tool("tmux", &format!(
        "#!/bin/bash\nif [[ $1 == display-message && ${{!#}} == *pane_width* ]]; then touch '{0}/copy-made'; until [ -e '{0}/go' ]; do sleep .02; done; fi\nexec '{1}' \"$@\"\n",
        home.path("").display(), real("tmux").display(),
    ));
    let tmux = Tmux::with(home);
    tmux.say(MAIN, "hello");
    tmux.replied(MAIN, 1);
    tmux.say(MAIN, "/fork-pane");
    tmux.until("it reaches tmux", || tmux.home.path("copy-made").exists());
    tmux.say(MAIN, "/new");
    tmux.shows(MAIN, &[("New session.", 1)]);
    go(&tmux, true);
    tmux.until("the copy is gone", || tmux.home.sessions().len() == 1);
    assert_eq!(tmux.x(&["list-panes", "-t", "main"]).lines().count(), 1);
}

#[test]
fn a_popup_shows_the_session() {
    let tmux = Tmux::new("");
    let view = tmux.view();
    tmux.say(MAIN, "hello");
    tmux.replied(MAIN, 1);
    tmux.say(MAIN, "/log");
    view.shows(MAIN, &[(" Session ", 1)]);
    view.keys(MAIN, &["g"]);
    view.shows(MAIN, &[("│› hello", 1)]);
    view.keys(MAIN, &["q"]);
    view.shows(MAIN, &[(" Session ", 0)]);
}

#[test]
fn commands_open_panes_with_a_separate_tool() {
    let tmux = Tmux::new("defaults.tools = 'separate'");
    tmux.say(MAIN, "call:pane_run {\"command\":\"echo apart; exit 4\"}");
    tmux.shows(MAIN, &[("(echo apart; exit 4) ended with exit code 4", 1)]);
}

#[test]
fn panes_can_be_off() {
    for off in ["extensions.tmux = false", "terminal_workspace = 'none'"] {
        let home = Home::new(&format!("show_results = true {off}"));
        home.tool("tmux", &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", home.path("called").display()));
        let command = home.interactive(&[]);
        let tmux = Tmux::raw(home, &command);
        tmux.shows(MAIN, &[("glm-5.3-flash 1M ", 1)]);
        tmux.x(&["set-option", "-p", "-t", MAIN, "@odla_session_resurrect_v1", "previous"]);
        tmux.say(MAIN, "lua:print((not pane_run and not pane_wait and not agent and agents) and bash(\"echo plain-tools-work\").output)");
        tmux.until("the other tools are there", || tmux.text(MAIN).lines().filter(|line| line.trim_end() == "│ plain-tools-work").count() == 2);
        tmux.shows(MAIN, &[("LAST-LINE", 1)]);
        tmux.say(MAIN, "/help");
        tmux.shows(MAIN, &[("completes a name after /", 1), ("/fork-pane", 0)]);
        tmux.keys(MAIN, &["C-d"]);
        tmux.shows(MAIN, &[("OVER", 1)]);
        assert!(!tmux.home.path("called").exists());
        assert_eq!(tmux.option(MAIN, "@odla_session_resurrect_v1"), "previous");
    }
}

#[test]
fn commands_in_panes_are_guarded_too() {
    let tmux = Tmux::new("extensions['pr-guard'] = {allowed = {}}");
    tmux.say(MAIN, "lua:print(pcall(pane_run, \"echo gh pr create\"))");
    tmux.shows(MAIN, &[("Pull requests are opened only with the tool create_pull_request", 2)]);
}
