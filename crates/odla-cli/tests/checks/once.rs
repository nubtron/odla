//! `odla "<prompt>"`, for tools that need no interface: `decide`, and those about the session.

use std::process::Stdio;

use super::*;

/// Its output for these prompts, a line for each, on stdin.
fn pipe(home: &Home, prompts: &str) -> String {
    let mut command = home.command(&[]);
    command.env("ODLA_MODEL", "openrouter/z-ai/glm-5.3-flash");
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), prompts.as_bytes()).unwrap();
    child.wait().unwrap();
    home.last_result().unwrap()
}

fn deciding(more: &str) -> Home {
    let home = Home::new("");
    home.settings(&(home.decisions("the-key") + more));
    home
}

#[test]
fn decide_answers_questions_of_each_kind() {
    let home = deciding("");
    let say = |code: &str| home.say(&format!("lua:{code}"));
    assert_eq!(say(r#"local r = decide("yes", {a = "Is it?"}) print(r.a > 0.5, decide("nope", {a = "Is it?"}).a)"#), "true\t0.1");
    assert_eq!(say(r#"decide("yes", {a = "Is it?"}) decide("yes", {a = "Is it?"}) print(status().cost)"#), "0.5");
    assert_eq!(say(r#"local r = decide({text = "x"}, {t = {ask = "Whose?", options = {web = "W", none = "N"}}, u = {ask = "How?", levels = {"low", "mid", "high"}}}) print(r.t.choice, r.t.probabilities.web, r.t.confidence, r.u.score, r.u.confidence, r.u.probabilities[1], r.u.probabilities[2])"#), "none\t0.5\t0\t1\t1\t0\t1");
    assert_eq!(say(r#"local r = decide({text = "x"}, {t = {ask = {question = "Whose?", focus = "owner"}, options = {web = {what = "The site", not_for = "Apps"}, none = "Nobody"}}}) print(r.t.choice, r.t.confidence)"#), "none\t0");
    let wrong = say(r#"print(select(2, pcall(decide, "x", {mine = {ask = "a", yes = "b"}})))"#);
    assert!(wrong.contains("question `mine`: say what both"), "{wrong}");
}

#[test]
fn decide_asks_about_many_at_once() {
    let home = deciding("");
    let say = |code: &str| home.say(&format!("lua:{code}"));
    assert_eq!(say(r#"local l = {} for i = 1, 60 do l[i] = i % 3 == 0 and "yes" or "nope" end local n = {} for i, r in ipairs(decide(l, {a = "Is it?"}, {each = true})) do if r.a > 0.5 then n[#n + 1] = i end end print(#n, n[1], n[20])"#), "20\t3\t60");
    assert_eq!(say(r#"local r = parallel({decide, "yes", {a = "b"}}, {bash, "echo hi"}) print(r[1].a, r[2].output)"#), "0.9\thi");
}

#[test]
fn decide_tries_a_busy_server_again_but_not_a_refused_key() {
    let home = deciding("");
    assert_eq!(home.say(r#"lua:print(decide("busy yes", {a = "b"}).a)"#), "0.9");
    let home = Home::new("");
    home.settings(&home.decisions("other-key"));
    assert_eq!(home.say(r#"lua:print(select(2, pcall(decide, "x", {a = "b"})))"#), "decide: asking box/typesafe/jev-1.16: 401 Unauthorized: wrong key");
}

#[test]
fn decide_is_a_tool_of_its_own_or_not_there() {
    assert_eq!(deciding("defaults.tools = 'separate'").say(r#"call:decide {"state":"yes","questions":{"a":"b"}}"#), r#"{"a":0.9}"#);
    assert_eq!(Home::new("").say("lua:print(decide)"), "nil");
}

#[test]
fn appended_text_reaches_the_system_prompt_last() {
    let home = Home::new("");
    std::fs::write(home.path("work/AGENTS.md"), "Be kind.\n").unwrap();
    home.skill("theirs", "SKILL-ABOUT", "SKILL-BODY");
    std::fs::write(home.path("work/role.md"), "You review changes.\n").unwrap();
    let last_system = || {
        let asked = home.mock.requests();
        asked.last().unwrap()["messages"][0]["content"].to_string()
    };
    let run = |arguments: &[&str]| {
        let output = home.run(arguments);
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("SYSTEM-YES"), "{output:?}");
    };
    run(&["--append-system-prompt", "@role.md", "--append-system-prompt", "PLAIN-APPENDED", "system:You review changes."]);
    let system = last_system();
    let (kind, about, appended) = (system.find("Be kind.").unwrap(), system.find("SKILL-ABOUT").unwrap(), system.find("You review changes.").unwrap());
    assert!(kind < about && about < appended, "{system}");
    assert!(system.find("PLAIN-APPENDED").unwrap() > appended, "{system}");
    // The project's own texts stay out without trust; the caller's does not.
    run(&["--no-approve", "--append-system-prompt", "@role.md", "system:You review changes."]);
    let system = last_system();
    assert!(!system.contains("Be kind.") && !system.contains("SKILL-ABOUT") && system.contains("You review changes."), "{system}");
}

#[test]
fn appended_text_reaches_an_agent_type_without_skills() {
    let home = Home::new("agents.reviewer = {about = 'Reviews a change.', prompt = 'You review.', skills = false}");
    home.skill("theirs", "SKILL-ABOUT", "SKILL-BODY");
    let output = home.run(&["--agent", "reviewer", "--append-system-prompt", "STILL-APPENDED", "system:STILL-APPENDED"]);
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("SYSTEM-YES"), "{output:?}");
    let asked = home.mock.requests();
    let system = asked.last().unwrap()["messages"][0]["content"].to_string();
    assert!(system.contains("You review.") && system.contains("STILL-APPENDED") && !system.contains("SKILL-ABOUT"), "{system}");
}

#[test]
fn a_missing_appended_file_stops_before_the_model() {
    let home = Home::new("");
    let output = home.run(&["--append-system-prompt", "@nope.md", "hello"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("nope.md"), "{output:?}");
    assert!(home.mock.requests().is_empty());
}

const ASKING: &str = "roles.flash = 'openrouter/odla-ask-test' ";
const SMALL: &str = "providers.openrouter = {models = {['z-ai/glm-5.3-flash'] = {context_window = 60000}}}";

#[test]
fn history_finds_what_was_said() {
    let home = Home::new("");
    assert_eq!(pipe(&home, "the NEEDLE is here\nlua:local all = history(\"nee\" .. \"dle\") print(#all, all[1].who, history(all[1].entry))"), "1\tuser\tthe NEEDLE is here");
    assert_eq!(home.say(r#"lua:print(#history("some" .. "where else"))"#), "0");
    assert_eq!(pipe(&Home::new("defaults.tools = 'separate'"), "hello\ncall:history {\"what\":2}"), "hello");
}

#[test]
fn ask_has_another_model_answer() {
    let home = Home::new(ASKING);
    assert_eq!(home.say(r#"lua:print(ask("Say it", "one"))"#), "ASKED one");
    assert_eq!(home.say(r#"lua:local r = ask("Say it", {"a", "bad", {b = 1}}, {each = true}) print(r[1], r[2].error ~= nil, r[3])"#), "ASKED a\ttrue\tASKED {\"b\":1}");
    assert_eq!(home.say(r#"lua:local r = parallel({ask, "Say it", "x"}, {bash, "echo hi"}) print(r[1], r[2].output)"#), "ASKED x\thi");
    assert_eq!(home.say(r#"lua:local l = {} for i = 1, 2001 do l[i] = "x" end print(select(2, pcall(ask, "Say it", l, {each = true})))"#), "ask: this takes 2001, but there are 2000 of 2000 replies left until the user's next prompt");
    let home = Home::new(&format!("{ASKING} defaults.tools = 'separate'"));
    assert_eq!(home.say(r#"call:ask {"prompt":"Say it","text":"one"}"#), "ASKED one");
}

#[test]
fn compact_waits_until_it_is_worth_it() {
    let home = Home::new(SMALL);
    // The mock counts no tokens for calls, so it takes real ones.
    let long = "word ".repeat(12000);
    assert_eq!(pipe(&home, &format!("{long}\nlua:local s = status() print(s.model, s.effort, s.context > 11000, s.limit, s.session:match(\"jsonl\"))")), "openrouter/z-ai/glm-5.3-flash\tmedium\ttrue\t43616\tjsonl");
    let early = home.say("lua:print(select(2, pcall(compact)))");
    assert!(early.contains("Not worth it yet"), "{early}");
    assert_eq!(pipe(&home, &format!("{long}\nlua:print(compact())")), "Older messages are summed up after this.");
    assert_eq!(home.logged(r#""type":"compaction""#), 1);
}

/// It ends by itself after a while, should a test fail to stop it.
const SERVER: &str = "(for i in {1..200}; do sleep .1; echo tick; echo tick >> ticks; done) & echo $! > server;";

/// Whether the server still runs, which it stops.
fn runs(home: &Home) -> bool {
    let pid = std::fs::read_to_string(home.path("work/server")).unwrap();
    Command::new("kill").arg(pid.trim()).status().unwrap().success()
}

#[test]
fn a_server_goes_on_after_odla_exits() {
    let home = Home::new("");
    home.say(&format!("lua:bash([==[{SERVER}]==])"));
    assert!(runs(&home));
}

#[test]
fn a_timeout_says_what_goes_on() {
    let home = Home::new("");
    let told = home.say(&format!("lua:print(bash([==[{SERVER} sleep 9]==], {{timeout = 1}}).output)"));
    let pid = std::fs::read_to_string(home.path("work/server")).unwrap();
    assert!(told.lines().any(|line| line.contains("go on in the background: ") && line.contains(pid.trim())), "{told}");
    assert!(runs(&home));
}
