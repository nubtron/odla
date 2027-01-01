//! Messages between the odlas of a user, and agents that one starts.

use std::os::unix::fs::PermissionsExt;

use serde_json::{Value, json};

use super::*;
use builds::Reloads;
use panes::{WAIT, go, has, records, shows_words};
use tmux::{MAIN, Tmux};

const REPORTS: &str = "The agent you started";

fn sockets(tmux: &Tmux) -> Vec<String> {
    let entries = std::fs::read_dir(tmux.home.path("home/run")).into_iter().flatten();
    let mut names: Vec<_> = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
    names.sort();
    names
}

/// Wait until so many can be reached.
#[track_caller]
fn listen(tmux: &Tmux, count: usize) {
    tmux.until(&format!("{count} listen"), || sockets(tmux).len() == count);
}

fn two(tmux: &Tmux) -> String {
    std::fs::create_dir(tmux.home.path("two")).unwrap();
    let other = tmux.open("two", &[]);
    listen(tmux, 2);
    tmux.status(&other, "ready");
    other
}

/// Wait until `/agents` has this about the agent in a pane.
#[track_caller]
fn lists(tmux: &Tmux, pane: &str, want: &str) {
    let all = || -> Vec<String> {
        let text = tmux.text(MAIN);
        let rows = text.lines().map(|line| line.split(" · ").map(str::trim).collect::<Vec<_>>());
        rows.filter(|row| row[0] == pane).filter_map(|row| row.get(2).map(|status| (*status).to_owned())).collect()
    };
    tmux.until(&format!("{pane} is listed as {want}"), || {
        let before = all().len();
        tmux.say(MAIN, "/agents");
        tmux.until("a list", || all().len() > before);
        all().last().unwrap() == want
    });
}

#[test]
fn a_message_wakes_another() {
    let tmux = Tmux::new("");
    let other = two(&tmux);
    assert_eq!(std::fs::metadata(tmux.home.path("home/run")).unwrap().permissions().mode() & 0o777, 0o700);
    tmux.say(&other, "hello there");
    tmux.replied(&other, 1);
    tmux.say(MAIN, "/agents");
    tmux.shows(MAIN, &[(&format!("idle · {} · last asked: hello there", tmux.home.path("two").display()), 1)]);
    tmux.say(MAIN, &format!("lua:print(agent_send(\"{other}\", \"ping from one\"))"));
    tmux.shows(&other, &[("ping from one", 1), ("not from the user (pane %0, session ", 1), ("LAST-LINE", 2)]);
    // For the call, and as printed.
    tmux.shows(MAIN, &[("  Delivered.", 2)]);
    tmux.replied(MAIN, 1);
    tmux.say(MAIN, "lua:print(pcall(agent_send, \"%77\", \"x\"))");
    tmux.shows(MAIN, &[("no open agent has the address `%77`", 2)]);
    tmux.status(&other, "ready");
    tmux.keys(&other, &["C-d"]);
    listen(&tmux, 1);
}

#[test]
fn a_message_waits_for_one_that_works() {
    let tmux = Tmux::new("");
    let other = two(&tmux);
    for (at, (more, answer)) in [("", "Delivered. It is working"), (", {delivery = \"followUp\"}", "gets it once that is done")].into_iter().enumerate() {
        tmux.home.mock.hold("slow");
        tmux.say(&other, "slow one");
        tmux.status(&other, "working");
        tmux.say(MAIN, &format!("lua:print(agent_send(\"{other}\", \"for later {at}\"{more}))"));
        tmux.shows(MAIN, &[(answer, 2)]);
        tmux.shows(&other, &[(&format!("for later {at}"), 0)]);
        tmux.home.mock.release("slow");
        tmux.shows(&other, &[(&format!("for later {at}"), 1)]);
        tmux.replied(&other, at + 1);
        tmux.replied(MAIN, at + 1);
    }
}

#[test]
fn others_see_what_one_waits_for() {
    let home = Home::new("show_results = true");
    std::fs::remove_file(home.path("home/trust.json")).unwrap();
    std::fs::create_dir(home.path("two")).unwrap();
    std::fs::write(home.path("two/AGENTS.md"), "Project instructions.\n").unwrap();
    let tmux = Tmux::with(home);
    let other = tmux.open("two", &[]);
    tmux.shows(&other, &[("Do you trust", 1)]);
    lists(&tmux, &other, "waiting for a trust decision");
    tmux.say(MAIN, &format!("lua:print(pcall(agent_send, \"{other}\", \"not yet\"))"));
    tmux.shows(MAIN, &[("it is starting and waiting for a trust decision", 2)]);
    tmux.keys(&other, &["Escape"]);
    tmux.status(&other, "ready");
    listen(&tmux, 2);
    lists(&tmux, &other, "idle");
    tmux.say(&other, "/trust");
    tmux.shows(&other, &[("Do you trust", 1)]);
    lists(&tmux, &other, "waiting for a trust decision");
    tmux.keys(&other, &["C-c"]);
    lists(&tmux, &other, "idle");
    // Adding a command after the first start asks for approval, but does not run it.
    tmux.home.settings("show_results = true providers.mine = {vendor='openrouter', api_key_command='echo should-not-run'}");
    let third = tmux.open("two", &["--no-approve"]);
    tmux.shows(&third, &[("Use the new ones", 1)]);
    lists(&tmux, &third, "waiting for approval");
    tmux.keys(&third, &["Enter"]);
    tmux.status(&third, "ready");
    listen(&tmux, 3);
    lists(&tmux, &third, "idle");
    tmux.say(&other, "/model");
    tmux.shows(&other, &[("Use the new ones", 1)]);
    lists(&tmux, &other, "waiting for approval");
    tmux.keys(&other, &["C-c"]);
    lists(&tmux, &other, "idle");
}

#[test]
fn only_a_started_agent_asks_the_user() {
    let tmux = Tmux::new("");
    tmux.say(MAIN, "lua:print(\"askuser is \" .. tostring(ask_user))");
    tmux.shows(MAIN, &[("askuser is nil", 1)]);
    tmux.replied(MAIN, 1);
    tmux.say(MAIN, "lua:print(agent(\"say hello\"))");
    tmux.shows(MAIN, &[("The agent you started (pane %1", 1)]);
    tmux.replied("%1", 1);
    tmux.answered(MAIN, REPORTS);
    tmux.say("%1", "lua:print(ask_user(\"Which color?\"))");
    tmux.shows("%1", &[("Answer:", 1)]);
    lists(&tmux, "%1", "waiting for an answer");
    // The dialog ignores keys that could have been meant for a prompt just sent.
    std::thread::sleep(std::time::Duration::from_millis(650));
    tmux.say("%1", "tangerine");
    tmux.shows("%1", &[("tangerine", 2)]);
    tmux.replied("%1", 2);
    lists(&tmux, "%1", "idle");
    tmux.say("%1", "lua:print(pcall(ask_user, \"One last thing?\"))");
    tmux.shows("%1", &[("Answer:", 1)]);
    std::thread::sleep(std::time::Duration::from_millis(650));
    tmux.keys("%1", &["Escape"]);
    tmux.shows("%1", &[("The user dismissed the question", 2)]);
}

/// With a stand-in for Cargo.
fn reloading() -> Tmux {
    let reloads = Reloads::new("show_results = true");
    let command = reloads.command(&[]);
    Tmux::start(reloads.home, &command)
}

#[test]
fn it_is_reached_after_a_reload() {
    let tmux = reloading();
    let other = two(&tmux);
    let before = sockets(&tmux);
    tmux.say(&other, "hello");
    tmux.replied(&other, 1);
    tmux.say(&other, "/reload");
    tmux.say(MAIN, &format!("lua:for i = 1, 5 do print(agent_send(\"{other}\", \"during \" .. i)) bash(\"sleep 0.1\") end"));
    tmux.shows(&other, &[("Reloaded Odla.", 1)]);
    tmux.replied(MAIN, 1);
    tmux.say(MAIN, &format!("lua:print(agent_send(\"{other}\", \"after it\"))"));
    tmux.shows(&other, &[("after it", 1)]);
    assert_eq!(sockets(&tmux), before);
}

/// For each pane, whether it was reloaded: only that passes the effort as an argument.
fn reloaded(tmux: &Tmux, others: &[String]) -> String {
    let pid = |pane: &str| tmux.x(&["display-message", "-p", "-t", pane, "#{pane_pid}"]);
    let main = String::from_utf8(Command::new("pgrep").args(["-P", &pid(MAIN)]).output().unwrap().stdout).unwrap();
    let pids = [main.trim().to_owned()].into_iter().chain(others.iter().map(|pane| pid(pane)));
    pids.map(|pid| if arguments(&pid).contains("--effort") { '1' } else { '0' }).collect()
}

/// Three more, which are ready.
fn three(tmux: &Tmux) -> [String; 3] {
    std::fs::create_dir(tmux.home.path("two")).unwrap();
    let others = std::array::from_fn(|_| tmux.open("two", &[]));
    listen(tmux, 4);
    others.iter().for_each(|pane| tmux.status(pane, "ready"));
    others
}

#[test]
fn all_reload_but_one_with_a_draft() {
    let tmux = reloading();
    let others = three(&tmux);
    let [hello, draft, stash] = &others;
    tmux.say(hello, "hello");
    tmux.replied(hello, 1);
    tmux.x(&["send-keys", "-t", draft, "-l", "a draft"]);
    tmux.x(&["send-keys", "-t", stash, "-l", "stashed one"]);
    tmux.keys(stash, &["C-s"]);
    tmux.shows(stash, &[("prompt stashed", 1)]);
    tmux.shows(draft, &[("› a draft", 1)]);
    tmux.say(MAIN, "/reload-quick all");
    tmux.until("the free ones reload at once", || reloaded(&tmux, &others) == "1101");
    // Only the one that was asked says so.
    tmux.shows(MAIN, &[("Reloaded Odla.", 1)]);
    tmux.shows(hello, &[("Reloaded Odla.", 0), ("LAST-LINE", 1)]);
    assert!(arguments(&tmux.x(&["display-message", "-p", "-t", hello, "#{pane_pid}"])).contains(&format!("--session {}/", tmux.home.path("home").display())));
    tmux.shows(draft, &[("once it is free", 1)]);
    tmux.shows(stash, &[("stashed one", 1)]);
    // Longer than one that is free waits.
    std::thread::sleep(std::time::Duration::from_millis(1300));
    assert_eq!(reloaded(&tmux, &others), "1101");
    tmux.shows(draft, &[("› a draft", 1)]);
    tmux.keys(draft, &["C-c"]);
    tmux.until("the draft is gone", || reloaded(&tmux, &others) == "1111");
}

#[test]
fn all_reload_once_their_work_is_done() {
    let tmux = reloading();
    let others = three(&tmux);
    let [trigger, slow, _] = &others;
    tmux.say(trigger, "lua:trigger(\"go\", {wait_for = \"test -e go || exit 1\", fail_for = \"never: a peer creates the file\", every = 1})");
    tmux.replied(trigger, 1);
    tmux.say(slow, "slow one");
    tmux.status(slow, "working");
    tmux.say(MAIN, "/reload-quick all");
    tmux.until("the free ones reload at once", || reloaded(&tmux, &others) == "1101");
    tmux.shows(slow, &[("once it is free", 1)]);
    std::fs::write(tmux.home.path("two/go"), "").unwrap();
    tmux.shows(trigger, &[("The trigger `go` fired", 1)]);
    tmux.home.mock.release("slow");
    tmux.until("the work is done", || reloaded(&tmux, &others) == "1111");
    assert_eq!(tmux.home.logged("word199"), 1);
    // One build for all.
    let builds = || std::fs::read_to_string(tmux.home.path("builds")).unwrap();
    assert_eq!((builds().lines().count(), builds().matches("--profile quick").count()), (1, 1));
    tmux.say(MAIN, "/reload all");
    tmux.until("a full build", || builds().matches("--profile release").count() == 1);
}

#[test]
fn one_that_sleeps_reloads_with_the_others() {
    let tmux = reloading();
    let other = two(&tmux);
    let arguments = || arguments(&tmux.x(&["display-message", "-p", "-t", &other, "#{pane_pid}"]));
    tmux.say(&other, "hello");
    tmux.replied(&other, 1);
    tmux.say(&other, "/sleep");
    tmux.shows(&other, &[(" · asleep", 1)]);
    tmux.until("the ghost waits in its place", || arguments().split(' ').next().unwrap().ends_with("odla-ghost"));
    tmux.say(MAIN, "/reload-quick all");
    tmux.until("it is reloaded", || arguments().contains(" --by-other"));
    tmux.shows(&other, &[("Reloaded Odla.", 0), ("asleep", 0), ("LAST-LINE", 1)]);
}

#[test]
fn a_task_is_claimed_by_one() {
    let home = Home::new("");
    home.settings(&format!("show_results = true {}", home.decisions("the-key")));
    let tmux = Tmux::with(home);
    let other = two(&tmux);
    let claim = |pane: &str, task: &str| tmux.say(pane, &format!("lua:print(pcall(claim, {{task = \"{task}\"}}))"));
    let trigger = |pane: &str, name: &str| tmux.say(pane, &format!("lua:print(pcall(trigger, \"{name}\", {{at = \"+90m\", prompt = \"Look\", claim = \"yes, watch it\"}}))"));
    claim(&other, "Port the parser");
    tmux.shows(&other, &[("Claimed.", 2)]);
    tmux.replied(&other, 1);

    // The mock says that what has a "yes" is the same.
    claim(MAIN, "yes, the parser");
    tmux.shows(MAIN, &[("Not claimed, as another session has it:", 2), (&format!("- Port the parser: pane {other}, session "), 2)]);
    tmux.replied(MAIN, 1);
    trigger(MAIN, "ci");
    tmux.shows(MAIN, &[("the trigger was not set", 2), ("• ci ", 0)]);
    tmux.replied(MAIN, 2);

    // It is kept over a sleep.
    tmux.say(&other, "/sleep");
    tmux.shows(&other, &[(" · asleep", 1)]);
    tmux.say(MAIN, "/agents");
    tmux.shows(MAIN, &[("· claimed: Port the parser", 1)]);
    tmux.keys(&other, &["Space"]);
    tmux.shows(&other, &[(" · asleep", 0)]);
    tmux.keys(&other, &["BSpace"]);
    tmux.say(&other, "/claim release");
    tmux.shows(&other, &[("Released: Port the parser", 1)]);

    trigger(MAIN, "ci");
    tmux.shows(MAIN, &[("The trigger `ci` is set.", 2)]);
    tmux.replied(MAIN, 3);
    claim(&other, "another thing, yes");
    tmux.shows(&other, &[("- yes, watch it (trigger `ci`): pane %0, session ", 2)]);
    tmux.replied(&other, 2);
    tmux.say(MAIN, "/triggers delete ci");
    tmux.shows(MAIN, &[("• ci ", 0)]);
    claim(&other, "another thing, yes");
    tmux.shows(&other, &[("Claimed.", 4)]);
}

fn arguments(pid: &str) -> String {
    String::from_utf8_lossy(&Command::new("ps").args(["-ww", "-o", "args=", "-p", pid]).output().unwrap().stdout).into_owned()
}

#[test]
fn a_child_reports_and_asks() {
    let tmux = reloading();
    tmux.say(MAIN, "lua:print(agent(\"say hello\"))");
    tmux.shows(MAIN, &[("The agent you started (pane %1, session ", 1)]);
    tmux.answered(MAIN, REPORTS);
    tmux.until("it counts as collected", || !tmux.option("%1", "@odla_seen").is_empty());
    let result = tmux.option("%1", "@odla_result");
    assert!(!result.is_empty());
    tmux.say("%1", "/reload");
    tmux.shows("%1", &[("Reloaded Odla.", 1)]);
    assert_eq!(tmux.option("%1", "@odla_result"), result);
    tmux.say("%1", "lua:print(agent_send(\"parent\", \"a question\"))");
    tmux.shows(MAIN, &[("a question", 1), ("The agent you started (pane %1", 2)]);
}

#[test]
fn a_closed_agent_is_opened_again() {
    let tmux = Tmux::new("");
    tmux.say(MAIN, "lua:agent(\"say hello\")");
    tmux.shows(MAIN, &[("The agent you started (pane %1", 1)]);
    tmux.answered(MAIN, REPORTS);
    tmux.say(MAIN, "lua:agent_send(\"%1\", \"a follow-up\")");
    tmux.shows(MAIN, &[("The agent you started (pane %1", 2), ("MOCK-ANSWER", 1)]);
    tmux.shows("%1", &[("Your last reply goes to it by itself", 1)]);
    tmux.status(MAIN, "ready");
    let text = tmux.text(MAIN);
    let id = text.split_once("(pane %1, session ").unwrap().1.split_once(',').unwrap().0;
    tmux.x(&["kill-pane", "-t", "%1"]);
    tmux.say(MAIN, &format!("lua:parallel({{agent_send, \"{id}\", \"are you back\"}}, {{agent_send, \"{id}\", \"and still there\"}})"));
    tmux.until("one is opened", || tmux.of(MAIN) == ["%2"]);
    // With all it knew, for the one that started it.
    tmux.shows("%2", &[("are you back", 1), ("say hello", 1), ("a follow-up", 1), ("A message from the agent that started you", 3)]);
    tmux.until("its reply", || tmux.count(MAIN, &format!("The agent you started (pane %2, session {id}")) > 0);
    assert_eq!(tmux.of(MAIN), ["%2"]);
    tmux.status("%2", "ready");
    tmux.say(MAIN, "lua:print(pcall(agent_send, \"%1\", \"x\"))");
    tmux.shows(MAIN, &[("Use the session ID", 2)]);
}

#[test]
fn reported_agents_are_closed_later_but_not_the_users() {
    let tmux = Tmux::new("");
    tmux.say(MAIN, "lua:for i = 1, 3 do agent(\"say hello\") end");
    tmux.shows(MAIN, &[(REPORTS, 3)]);
    let all = tmux.of(MAIN);
    assert_eq!(all.len(), 3);
    tmux.answered(MAIN, REPORTS);
    let mine = &all[1];
    tmux.replied(mine, 1);
    tmux.say(mine, "hello from the user");
    tmux.replied(mine, 2);
    tmux.status(MAIN, "ready");
    tmux.say(MAIN, &format!("lua:agent_send(\"{mine}\", \"one more\")"));
    tmux.shows(mine, &[("one more", 1)]);
    tmux.replied(mine, 3);
    tmux.status(MAIN, "ready");
    // As if their replies had been collected long ago.
    for pane in all.iter().filter(|pane| *pane != mine) {
        tmux.x(&["set-option", "-p", "-t", pane, "@odla_seen", "1"]);
    }
    tmux.say(MAIN, "hello again");
    tmux.until("the others are closed", || tmux.of(MAIN) == [mine.as_str()]);
    tmux.status(MAIN, "ready");
    tmux.keys(MAIN, &["C-c", "C-c"]);
    tmux.shows(MAIN, &[("OVER", 1)]);
    assert_eq!(tmux.panes("#{@odla_owner}"), [mine.as_str()]);
}

#[test]
fn messages_can_be_off() {
    let tmux = Tmux::new("extensions.agents = false");
    tmux.say(MAIN, "lua:print(\"is\", agents, agent_send)");
    tmux.replied(MAIN, 1);
    let words: Vec<_> = tmux.text(MAIN).lines().map(|line| line.trim_start_matches(['│', ' ']).split_whitespace().collect::<Vec<_>>().join(" ")).collect();
    assert!(words.contains(&"is nil nil".into()), "{words:?}");
    assert!(sockets(&tmux).is_empty());
}

#[test]
fn an_agent_replies() {
    let tmux = Tmux::new("");
    tmux.say(MAIN, "lua:agent(\"it's your turn\")");
    tmux.shows(MAIN, &[(REPORTS, 1)]);
    tmux.logs("is done. Its reply:\\n\\n# Plan", 1);
    tmux.answered(MAIN, REPORTS);
    let child = tmux.of(MAIN).remove(0);
    tmux.until("its reply was collected", || !tmux.option(&child, "@odla_seen").is_empty());
    tmux.shows(&child, &[("it's your turn", 1)]);
    tmux.say(&child, "lua:print(\"no\", agent, pane_run ~= nil)");
    tmux.until("new work makes it unseen again", || tmux.option(&child, "@odla_seen").is_empty());
    shows_words(&tmux, &child, "no nil true");
}

#[test]
fn an_agent_that_is_quit_is_told_unless_it_had_replied() {
    let tmux = Tmux::new("");
    let called = |name: &str| tmux.panes(&format!("#{{==:#{{@odla_agent}},agent {name}}}"));
    tmux.say(MAIN, "lua:agent(\"slow one\")");
    tmux.until("it starts", || called("slow one").len() == 1);
    tmux.replied(MAIN, 1);
    let child = called("slow one").remove(0);
    let pid = tmux.x(&["display-message", "-p", "-t", &child, "#{pane_pid}"]);
    tmux.status(&child, "working");
    assert!(Command::new("kill").arg(pid).status().unwrap().success());
    tmux.shows(MAIN, &[(&format!("The agent in the pane {child} (slow one) was quit before it had a reply"), 1)]);
    // What it is told has the word that makes it slow, too.
    tmux.home.mock.release("slow");
    tmux.logs("word199", 1);
    tmux.status(MAIN, "ready");
    tmux.say(MAIN, "lua:agent(\"hello again\")");
    tmux.shows(MAIN, &[(REPORTS, 1)]);
    tmux.until("its reply was collected", || !tmux.option(&called("hello again")[0], "@odla_seen").is_empty());
    tmux.status(MAIN, "ready");
    tmux.x(&["kill-pane", "-t", &called("hello again")[0]]);
    tmux.say(MAIN, "lua:pane_run(\"echo then\")");
    tmux.logs("Its output:\\n\\nthen", 1);
    tmux.shows(MAIN, &[("was quit before", 1)]);
    tmux.until("nothing is kept", || records(&tmux) == 0);
}

#[test]
fn an_agent_can_have_the_conversation() {
    let tmux = Tmux::new("");
    tmux.say(MAIN, "remember the marmot");
    tmux.replied(MAIN, 1);
    tmux.say(MAIN, "lua:print(agent(\"look again\", {fork = true}))");
    tmux.shows(MAIN, &[(REPORTS, 1)]);
    let child = tmux.of(MAIN).remove(0);
    tmux.shows(&child, &[("› remember the marmot", 1), ("You are another agent now", 1), ("› look again", 1)]);
    // Its first request starts like the one in which its parent asked for it, for the cache.
    let all = tmux.home.mock.requests();
    let last = |request: &Value| request["messages"].as_array().unwrap().last().unwrap().clone();
    let fork = all.iter().find(|request| request["messages"].to_string().contains("another agent now")).unwrap();
    let parent = all.iter().find(|request| last(request).to_string().contains("lua:print(agent(")).unwrap();
    let before = parent["messages"].as_array().unwrap().len() - 1;
    assert_eq!(fork["tools"], parent["tools"]);
    assert_eq!(fork["messages"].as_array().unwrap()[..before], parent["messages"].as_array().unwrap()[..before]);
    // The last one has the note and the task too, as prompts in a row are one message.
    assert!(last(fork)["content"][0]["text"].as_str().unwrap().starts_with(last(parent)["content"].as_str().unwrap()));
    assert!(fork["session_id"].is_string() && fork["session_id"] == parent["session_id"]);
    tmux.status(&child, "ready");
    let refused = "you cannot start agents. Do the work";
    tmux.say(&child, "lua:pcall(agent, \"more\")");
    tmux.shows(&child, &[(refused, 1)]);
    tmux.status(&child, "ready");
    tmux.say(&child, "lua:pane_run(\"echo fork=${ODLA_FORK-none}; sleep 20\")");
    tmux.until("what it starts is not taken for one", || tmux.panes("1").iter().any(|pane| tmux.text(pane).lines().any(|line| line == "fork=none")));
    tmux.status(&child, "ready");
    tmux.status(MAIN, "ready");
    let text = tmux.text(MAIN);
    let id = text.split_once(&format!("(pane {child}, session ")).unwrap().1.split_once(',').unwrap().0;
    tmux.x(&["kill-pane", "-t", &child]);
    tmux.say(MAIN, &format!("lua:agent_send('{id}', 'back again')"));
    let again = || tmux.panes("#{==:#{@odla_agent},agent back again}");
    tmux.until("it is opened again", || again().len() == 1);
    let child = again().remove(0);
    tmux.until("it answers", || tmux.count(&child, "back again") > 0 && tmux.text(&child).rsplit("back again").next().unwrap().contains("LAST-LINE"));
    tmux.status(&child, "ready");
    let before = tmux.count(&child, refused);
    tmux.say(&child, "lua:pcall(agent, \"more\")");
    tmux.shows(&child, &[(refused, before + 1)]);
}

/// With a server for scouts, another for all but them, and a note of what each pane tells tmux.
fn scouts() -> Tmux {
    let home = Home::new("roles.scout = 'openrouter/z-ai/small' show_results = true");
    let key = format!("!echo x >> '{}'; echo k", home.path("asked").display());
    mcp::servers(&home, json!({
        "web": mcp::local(&home, "", json!({"excludeAgents": ["main"], "description": "Finds pages", "env": {"KEY": key}})),
        "own": mcp::local(&home, "", json!({"excludeAgents": ["scout"]})),
    }));
    home.tool("tmux", &format!("#!/bin/sh\necho \"$TMUX_PANE $*\" >> '{}'\nexec '{}' \"$@\"\n", home.path("calls").display(), real("tmux").display()));
    // The model of a scout is not that of the environment.
    let mut command = home.interactive(&[]);
    command.env("ODLA_MODEL", "openrouter/z-ai/glm-5.3-flash");
    Tmux::start(home, &command)
}

#[test]
fn a_scout_has_its_own_servers_and_model() {
    let tmux = scouts();
    tmux.say(MAIN, "lua:print(\"mine\", pcall(mcp.web.fail)) print(\"own\", mcp.own.search_issues{text = \"a\"}.data.found[1])");
    tmux.replied(MAIN, 1);
    let text = tmux.text(MAIN);
    assert!(has(&text, "mine false") && has(&text, "there is own") && has(&text, "own a"), "{text}");
    tmux.say(MAIN, "lua:scout([[lua:print(\"found\", mcp.web.search_issues{text = \"b\"}.data.found[1], write, edit, pane_run, scout, pcall(mcp.own.fail))]])");
    tmux.shows(MAIN, &[(REPORTS, 1)]);
    tmux.answered(MAIN, REPORTS);
    let child = tmux.of(MAIN).remove(0);
    let text = tmux.text(&child);
    assert!(has(&text, "found b nil nil nil nil false") && has(&text, "there is web"), "{text}");
    // Its parent would take one that is ready, without a reply, to have nothing to do.
    let calls = std::fs::read_to_string(tmux.home.path("calls")).unwrap();
    let first = calls.lines().filter(|line| line.starts_with(&format!("{child} "))).find_map(|line| line.split_once("@pi_agent_status ")).unwrap().1;
    assert!(first.starts_with("working"), "{first}");
    assert_eq!(tmux.home.sessions().iter().filter(|path| std::fs::read_to_string(path).unwrap().contains("z-ai/small")).count(), 1);
    let result = tmux.option(&child, "@odla_result");
    let id = PathBuf::from(result.split_once(' ').unwrap().1).file_stem().unwrap().to_str().unwrap().to_owned();
    tmux.x(&["kill-pane", "-t", &child]);
    tmux.say(MAIN, &format!("lua:agent_send('{id}', 'back again')"));
    let reports = |want: usize| tmux.until("it reports again", || tmux.text(MAIN).lines().filter(|line| line.contains(REPORTS) && line.contains(&id)).count() == want);
    reports(2);
    let child = tmux.of(MAIN).remove(0);
    assert!(tmux.text(&child).lines().any(|line| line.starts_with("small ")));
    tmux.status(&child, "ready");
    tmux.say(&child, "lua:print(\"again\", mcp.web.search_issues{text = \"d\"}.data.found[1], write)");
    shows_words(&tmux, &child, "again d nil");
}

#[test]
fn scouts_share_a_key() {
    let tmux = scouts();
    // While the one that starts them uses a server, too, all have the same broker.
    tmux.say(MAIN, "lua:mcp.own.search_issues{text = \"a\"}");
    tmux.replied(MAIN, 1);
    tmux.say(MAIN, "lua:local ask = [[lua:print(\"found\", mcp.web.search_issues{text = \"c\"}.data.found[1])]] scout(ask) scout(ask)");
    tmux.shows(MAIN, &[(REPORTS, 2)]);
    assert_eq!(std::fs::read_to_string(tmux.home.path("asked")).unwrap().lines().count(), 1);
}

#[test]
fn an_agent_goes_on_after_its_scouts() {
    let tmux = scouts();
    tmux.say(MAIN, &format!("lua:agent([==[lua:print(\"worker\", agent, scout([[lua:bash(\"{WAIT}\")]]))]==])"));
    tmux.until("the scout starts", || tmux.panes("#{@odla_owner}").len() == 2);
    let worker = tmux.of(MAIN).remove(0);
    tmux.replied(&worker, 1);
    assert_eq!(tmux.count(MAIN, REPORTS), 0);
    go(&tmux, true);
    tmux.shows(MAIN, &[(REPORTS, 1)]);
    tmux.shows(&worker, &[(REPORTS, 1)]);
    shows_words(&tmux, &worker, "worker nil %");
    assert_eq!(tmux.of(&worker).len(), 1);
    // Its scouts are closed with it.
    tmux.answered(MAIN, REPORTS);
    tmux.x(&["kill-pane", "-t", &worker]);
    tmux.say(MAIN, "lua:pane_run('sleep 20')");
    tmux.until("they are closed", || tmux.of(&worker).is_empty());
}

#[test]
fn who_works_is_shown_below_who_started_it() {
    let tmux = scouts();
    tmux.home.mock.hold("slow");
    tmux.say(MAIN, "lua:agent([==[lua:scout(\"slow one\")]==])");
    let line = |start: &str, end: &str| tmux.text(MAIN).lines().any(|line| line.starts_with(start) && line.trim_end().ends_with(end));
    tmux.until("both are shown", || line("└─ agent %", " · lua:scout(\"slow one\")") && line("   └─ scout %", " · slow one")
        && tmux.text(MAIN).lines().any(|line| line.starts_with("   └─ scout %") && line.contains(" working")));
    tmux.home.mock.release("slow");
    tmux.until("until the work is done", || !tmux.text(MAIN).lines().any(|line| line.trim_start().starts_with("└─ ")));
}

#[test]
fn agents_can_be_stopped_and_waited_for() {
    let tmux = Tmux::new("roles.scout = 'openrouter/z-ai/small'");
    tmux.say(MAIN, "lua:local id = scout([[lua:bash(\"sleep 30\")]]) print(\"started\", id) print(agent_stop(id))");
    tmux.shows(MAIN, &[("Stopped the agent in pane", 2)]);
    tmux.until("its pane closes", || tmux.of(MAIN).is_empty());
    tmux.answered(MAIN, "Stopped the agent in pane");
    tmux.say(MAIN, "lua:local id = scout([[lua:print(\"later\")]]) print(when_done(id, \"WAKE ME NOW\"))");
    tmux.until("it wakes with its prompt", || tmux.text(MAIN).lines().any(|line| line.trim_end() == "◌ WAKE ME NOW"));
}

#[test]
fn the_activity_of_scouts_is_shown() {
    let tmux = Tmux::new("roles.scout = 'openrouter/z-ai/small'");
    tmux.say(MAIN, "lua:scout([[lua:bash(\"tmux wait-for first\")]]) scout([[lua:bash(\"tmux wait-for second\")]])");
    let shown = || tmux.x(&["capture-pane", "-p", "-J", "-t", MAIN]).lines().filter(|line| line.contains("─ scout %") && line.contains(" working") && line.contains("(running a command")).count();
    tmux.until("both", || shown() == 2);
    tmux.replied(MAIN, 1);
    assert_eq!(tmux.count(MAIN, REPORTS), 0);
    tmux.x(&["wait-for", "-S", "first"]);
    tmux.until("only the other", || shown() == 1 && tmux.count(MAIN, REPORTS) == 1);
    tmux.x(&["wait-for", "-S", "second"]);
    tmux.until("none", || shown() == 0 && tmux.count(MAIN, REPORTS) == 2);
    assert_eq!(tmux.home.logged("running a command"), 0);
}

#[test]
fn the_user_adds_types_of_agents() {
    let home = Home::new("show_results = true agents.reviewer = {about = 'Reviews a change.', model = 'openrouter/z-ai/small', prompt = 'You review.', exclude_tools = {'write', 'edit', 'bash'}}");
    mcp::servers(&home, json!({
        "open": mcp::local(&home, "", json!({})),
        "private": mcp::local(&home, "", json!({"excludeAgents": ["reviewer"]})),
        "typo": mcp::local(&home, "", json!({"excludeAgents": ["reviwer"]})),
    }));
    let tmux = Tmux::with(home);
    tmux.shows(MAIN, &[("there is no type of agent `reviwer`", 1)]);
    tmux.say(MAIN, "lua:print(\"kinds\", type(scout), type(reviewer)) reviewer(\"hello\")");
    tmux.shows(MAIN, &[(REPORTS, 1)]);
    shows_words(&tmux, MAIN, "kinds function function");
    let all = tmux.home.mock.requests();
    let own = all.iter().find(|request| request.to_string().contains("You review.")).unwrap();
    let mut names: Vec<_> = own["tools"].as_array().unwrap().iter().filter_map(|tool| tool["function"]["name"].as_str()).collect();
    names.retain(|name| ["write", "edit", "bash", "lua", "run_parallel", "pane_run", "trigger", "agent", "reviewer", "read", "mcp"].contains(name));
    names.sort();
    let tools = own["tools"].to_string();
    assert_eq!((own["model"].as_str(), names, tools.contains("private"), tools.contains("open")), (Some("z-ai/small"), vec!["mcp", "read"], false, true));
    tmux.answered(MAIN, REPORTS);
    std::fs::create_dir(tmux.home.path("elsewhere")).unwrap();
    tmux.say(MAIN, "lua:reviewer(\"look there\", {cwd = \"../elsewhere\"})");
    tmux.shows(MAIN, &[(REPORTS, 2)]);
    let cwd = format!("\"cwd\":\"{}\"", tmux.home.path("elsewhere").display());
    let there = tmux.home.sessions().iter().map(|path| std::fs::read_to_string(path).unwrap()).filter(|text| text.contains(&cwd) && text.contains("look there")).count();
    assert_eq!(there, 1);
    let wrong = |arguments: &[&str]| String::from_utf8_lossy(&tmux.home.run(arguments).stderr).into_owned();
    let (tool, kind) = (wrong(&["--exclude-tools", "bsh", "hi"]), wrong(&["--agent", "nobody", "hi"]));
    assert!(tool.contains("there is no tool `bsh`") && kind.contains("there is no type of agent `nobody`"), "{tool}{kind}");
}
