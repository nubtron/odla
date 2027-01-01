//! Extensions and their settings.

use std::time::Duration;

use super::*;
use term::eventually;

const QUICK: &str = "show_results = true extensions.triggers = {every = 1} ";

/// An odla in a large terminal, with these settings.
fn open(home: &Home, arguments: &[&str]) -> Term {
    home.start(home.interactive(arguments), 150, 50)
}

fn with(settings: &str) -> (Home, Term) {
    let home = Home::new(&format!("show_results = true roles.flash = 'openrouter/z-ai/small' {settings}"));
    let term = open(&home, &[]);
    (home, term)
}

fn file(home: &Home, name: &str, text: &str) {
    std::fs::write(home.path("work").join(name), text).unwrap();
}

/// How many lines of the triggers' journals have this.
fn journal(home: &Home, text: &str) -> usize {
    home.sessions().iter().filter_map(|path| std::fs::read_to_string(path.with_extension("triggers")).ok())
        .map(|all| all.lines().filter(|line| line.contains(text)).count()).sum()
}

fn has(term: &Term, texts: &[&str]) {
    term.until(&format!("all of {texts:?}"), |grid| texts.iter().all(|text| grid.all().contains(text)));
}

/// Wait until a script has written its process to this file.
fn runs(home: &Home, name: &str) {
    eventually("the script runs", || std::fs::read_to_string(home.path("work").join(name)).is_ok_and(|pid| pid.ends_with('\n')));
}

/// Wait until the script that wrote its process to this file is gone.
#[track_caller]
fn stops(home: &Home, name: &str) {
    let pid = std::fs::read_to_string(home.path("work").join(name)).unwrap();
    std::fs::remove_file(home.path("work").join(name)).unwrap();
    let pid = pid.trim();
    let alive = |pid: &str| Command::new("kill").args(["-0", pid]).output().unwrap().status.success();
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        assert!(std::time::Instant::now() < end, "the script is stopped: pid {pid} is still there\n{}", ps(pid));
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// How `ps` sees `pid`, for a failure above: a zombie and an orphan tell apart why it lingers.
fn ps(pid: &str) -> String {
    let shown = Command::new("ps").args(["-o", "pid,ppid,pgid,sid,stat,comm,etime", "-p", pid]).output().unwrap();
    format!("{}", String::from_utf8_lossy(&shown.stdout))
}

/// A dialog takes keys only once it has been there a little.
fn settle() {
    std::thread::sleep(Duration::from_millis(650));
}

#[test]
fn a_script_opens_a_dialog() {
    let (home, term) = with("");
    file(&home, "review.lua", r#"
local ui, said = dialog("Review findings"), {}
for i, name in ipairs{"alpha", "beta"} do
  ui.show{{fields = {{"Finding", name}}, title = "No " .. i}, {chart = "line", height = 8, y = "MB", series = {{"release", {8, 9, 7}}}}, {text = "a accept, q quit", style = "dim"}}
  said[i] = ui.next()
end
said[3] = ui.choose("How sure?", {"low", "high"})
said[4] = ui.input("Why?", {label = "Because: "})
ui.close()
panel("build", {chart = "bar", series = {{"done", 3}, {"left", 1}}})
bash("until [ -e go ]; do sleep .02; done")
print("SAID " .. table.concat(said, "-"))
"#);
    term.keys("lua:dofile(\"review.lua\")\r");
    term.shows(&[("Review findings · from the agent's script", 1), ("Finding alpha", 1), ("● release  ↑ MB", 1), ("a accept, q quit", 1)]);
    settle();
    term.keys("a");
    term.shows(&[("Finding beta", 1)]);
    term.keys("s");
    term.shows(&[("How sure?", 1)]);
    term.keys(&format!("{DOWN}{ENTER}"));
    term.shows(&[("Because:", 1)]);
    term.keys("it is\r");
    term.shows(&[("done ██", 1), ("Because:", 0)]);
    file(&home, "go", "");
    has(&term, &["SAID a-s-2-it is"]);
    term.shows(&[("done ██", 0)]);
}

#[test]
fn a_script_draws() {
    let (home, term) = with("");
    file(&home, "draw.lua", r##"
local ui = dialog("Draw")
ui.show{{draw = {
  {box = {x = 1, y = 1, w = 7, h = 3, style = "accent"}},
  {text = {x = 9, y = 2, text = "hé", style = "#ff8800"}},
  {rect = {x = 9, y = 3, w = 2, h = 1, char = "█", back = "#00ff00"}},
  {button = {x = 2, y = 5, label = "go", style = "good"}},
}}}
local key = ui.next()
ui.close()
print("SAID drawn " .. tostring(key))
"##);
    term.keys("lua:dofile(\"draw.lua\")\r");
    term.shows(&[("┌─────┐", 1), ("hé", 1)]);
    settle();
    term.keys(ENTER);
    has(&term, &["SAID drawn enter"]);
}

/// As the guide says to: from the part at the top on, without counting rows.
#[test]
fn a_script_scrolls_by_parts_that_wrap() {
    let (home, term) = with("");
    file(&home, "scroll.lua", r#"
local ui, top = dialog("Scroll"), 1
while true do
  local view = {}
  for i = top, 40 do view[#view + 1] = "part " .. i .. " starts " .. ("word "):rep(30) .. "ends " .. i .. "." end
  view[#view + 1] = "q quits"
  ui.show(view)
  local key = ui.next()
  if key == "down" then top = top + 1 else break end
end
"#);
    term.keys("lua:dofile(\"scroll.lua\")\r");
    term.shows(&[("part 1 starts", 1), ("ends 1.", 1), ("more lines", 1), ("q quits", 1)]);
    settle();
    term.keys("\x1b[B");
    term.shows(&[("part 1 starts", 0), ("part 2 starts", 1), ("ends 2.", 1), ("more lines", 1), ("q quits", 1)]);
    term.keys("q");
    home.idle(&term, 1);
}

#[test]
fn a_script_takes_a_picture_of_its_dialog() {
    let (home, term) = with("");
    file(&home, "picture.lua", r##"
local ui = dialog("Picture")
ui.show{{draw = {{rect = {x = 1, y = 1, w = 4, h = 2, style = "#ff8800"}}}}}
local image = ui.snapshot({image = true}).image
ui.close()
local file = io.open(image.path, "rb")
print("SAID " .. file:read(8):sub(2, 4) .. " " .. tostring(#file:read("a") > 100))
inspect(image)
"##);
    term.keys("lua:dofile(\"picture.lua\")\r");
// The model is sent it too.
    has(&term, &["SAID PNG true", "[Picture of the dialog \"Picture\"]", "SAW "]);
}

#[test]
fn ctrl_c_closes_a_dialog_for_good() {
    let (home, term) = with("");
    term.keys("lua:local ui = dialog(\"Loop\") ui.show{{text = \"x\"}} ui.next() dialog(\"Again\").show{{text = \"y\"}}\r");
    term.shows(&[("Loop · from", 1)]);
    term.keys(&ctrl('c'));
    term.shows(&[("Loop · from", 0)]);
    home.idle(&term, 1);
    term.shows(&[("Again · from", 0)]);
}

#[test]
fn a_dialog_is_put_aside_to_write_to_the_model() {
    let (home, term) = with("");
    // Taller than the terminal, so the prompt has to cover a part.
    file(&home, "tall.lua", r#"
local ui, rows = dialog("Tall"), {}
for i = 1, ui.height - 1 do rows[i] = "row " .. i .. "." end
rows[#rows + 1] = "q quits"
ui.show(rows)
print("SAID " .. ui.next() .. ui.next())
"#);
    term.keys("lua:dofile(\"tall.lua\")\r");
    term.shows(&[("Tall · from the agent's script · Ctrl+G to chat", 1), ("q quits", 1)]);
    settle();
    term.keys("a");
    term.keys(&ctrl('g'));
    term.until("the prompt covers the end", |grid| {
        let screen = grid.screen();
        screen.contains("Ctrl+G goes back") && screen.contains("row 1.") && screen.contains("more lines") && screen.contains("Steer odla") && !screen.contains("q quits")
    });
    // Stopping would lose the answers, so this goes back first.
    term.keys("\x1b");
    term.until("the dialog is back", |grid| grid.screen().contains("q quits") && !grid.screen().contains("Steer odla"));
    term.keys(&ctrl('g'));
    term.until("the prompt is back", |grid| grid.screen().contains("Steer odla"));
    term.keys("what is row 1?\r");
    has(&term, &["LAST-LINE"]);
    term.until("a line is left of it", |grid| grid.screen().contains("Ctrl+G goes back to ◆ Tall") && !grid.screen().contains("row 1."));
    term.keys(&ctrl('g'));
    term.until("the dialog is back again", |grid| grid.screen().contains("q quits"));
    term.keys("q");
    has(&term, &["SAID aq"]);
    term.until("nothing is left of it", |grid| !grid.screen().contains("goes back"));
}

#[test]
fn a_trigger_waits_without_the_model() {
    let (home, term) = with(QUICK);
    term.keys("lua:print(trigger(\"ci\", {wait_for = \"echo look >> looks; test -e there && echo it is green || exit 1\", fail_for = \"never: a file appears or not\", prompt = \"Merge it\"}))\r");
    term.shows(&[("The trigger `ci` is set.", 2), ("• ci  waiting", 1)]);
    home.idle(&term, 1);
    term.keys("/triggers\r");
    term.shows(&[("ci · waits for `echo look", 1)]);
    term.keys("/model flash\r");
    term.shows(&[("small 1M ", 1), ("• ci  waiting", 1)]);
    eventually("it looks more than once", || std::fs::read_to_string(home.path("work/looks")).unwrap().lines().count() > 1);
    home.idle(&term, 1);
    file(&home, "there", "");
    term.shows(&[("The trigger `ci` fired: it is there (exit code 0).", 1), ("• ci  waiting", 0)]);
    term.lines("what to do, and what was printed", 2, |line| line.starts_with("Merge it") || line.starts_with("it is green"));
    home.idle(&term, 2);
    assert_eq!(home.logged("<from extension="), 1);
    term.keys("/triggers log\r");
    has(&term, &[" ci ended"]);
}

#[test]
fn a_trigger_can_fail_or_be_refused() {
    let (home, term) = with(QUICK);
    term.keys("lua:print(trigger(\"broken\", {wait_for = \"test -e green && echo green || exit 1\", fail_for = \"test -e failed && echo it has failed || exit 1\", prompt = \"Look into it\"}))\r");
    term.shows(&[("The trigger `broken` is set.", 2)]);
    home.idle(&term, 1);
    file(&home, "failed", "");
    term.lines("its failure wakes the agent", 1, |line| line.starts_with("it has failed"));
    term.shows(&[("• broken  waiting", 0)]);
    home.idle(&term, 2);
    term.keys("lua:print(trigger(\"bad\", {wait_for = \"echo oops; exit 3\", fail_for = \"never: the check itself fails loudly\"}))\r");
    term.shows(&[("the script failed (exit code 3): oops", 2), ("The trigger `bad`", 0)]);
}

#[test]
fn a_trigger_has_a_time_or_a_command() {
    let (home, term) = with(QUICK);
    term.keys("lua:trigger(\"soon\", {at = \"+1s\", prompt = \"Stretch\"}) trigger(\"copy\", {at = \"+1s\", run = \"touch ran\"})\r");
    term.shows(&[("The trigger `soon` fired: it is ", 1)]);
    term.lines("the prompt", 1, |line| line.starts_with("Stretch"));
    eventually("the command runs", || home.path("work/ran").exists());
    term.shows(&[("he trigger `copy` fired", 0)]);
}

/// Its first look ends at once, as setting a trigger waits for that.
const SLEEPS: &str = "wait_for = \"[ -e looked ] || { touch looked; exit 1; }; echo $$ > pid; exec sleep 60\", fail_for = \"never: it is only a sleep\"";

#[test]
fn a_trigger_can_be_deleted() {
    let (home, term) = with(QUICK);
    term.keys(&format!("lua:trigger(\"long\", {{{SLEEPS}}})\r"));
    term.shows(&[("• long  waiting", 1)]);
    runs(&home, "pid");
    term.keys("/triggers delete lng\r");
    term.shows(&[("There is no trigger `lng`; there is long", 1)]);
    term.keys("/triggers delete long\r");
    term.shows(&[("• long  waiting", 0), ("he trigger `long` fired", 0)]);
    stops(&home, "pid");
}

#[test]
fn triggers_stay_with_their_session() {
    let home = Home::new(QUICK);
    file(&home, "list", "a\n");
    let term = open(&home, &[]);
    term.keys(&format!("lua:print(trigger(\"list\", {{watch = \"cat list\"}})) trigger(\"old\", {{{SLEEPS}}})\r"));
    term.shows(&[("• list  watching", 1), ("• old  waiting", 1)]);
    has(&term, &["It prints 1 line now"]);
    home.idle(&term, 1);
    runs(&home, "pid");
    term.keys("/new\r");
    term.shows(&[("• list  watching", 0), ("• old  waiting", 0)]);
    stops(&home, "pid");
    file(&home, "list", "a\nb\n");
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(journal(&home, r#""event":"due""#), 0);
    drop(term);
    let term = open(&home, &["--session", home.sessions()[0].to_str().unwrap()]);
    term.shows(&[("The trigger `list` fired: there is a new line.", 1), ("• old  waiting", 1)]);
    runs(&home, "pid");
    let mut term = term;
    term.keys(&ctrl('d'));
    term.ends();
    stops(&home, "pid");
}

#[test]
fn triggers_can_be_paused() {
    let home = Home::new(QUICK);
    file(&home, "list", "a\n");
    let term = open(&home, &[]);
    let started = || journal(&home, r#""event":"started""#);
    term.keys("lua:trigger(\"list\", {watch = \"cat list\"})\r");
    term.shows(&[("• list  watching", 1)]);
    home.idle(&term, 1);
    // Also after a reload that fails.
    term.keys("/reload\r");
    term.until("it fails", |grid| !grid.screen().contains("Reloading Odla") && grid.all().contains("none"));
    file(&home, "list", "a\nb\n");
    eventually("it fires", || started() == 1);
    home.idle(&term, 2);
    term.keys("/triggers pause\r");
    term.shows(&[("• list  paused", 1)]);
    file(&home, "list", "a\nb\nc\n");
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(started(), 1);
    term.keys("/triggers resume\r");
    eventually("it goes on", || started() == 2);
}

#[test]
fn only_those_allowed_reach_the_agent() {
    let home = Home::new(QUICK);
    file(&home, "list", "");
    let term = open(&home, &[]);
    term.keys("lua:trigger(\"ops\", {lua = true, watch = \"for line in io.lines([[list]]) do local user, text = line:match([[(%S+) (.*)]]) print(json.encode{user = user, text = text}) end\", allow = \"return event.user == [[me]]\", prompt = \"Do it\"})\r");
    term.shows(&[("• ops  watching", 1)]);
    home.idle(&term, 1);
    file(&home, "list", "you hidden words\n");
    term.shows(&[("• ops  watching · 1 refused", 1), ("fired", 0)]);
    file(&home, "list", "you hidden words\nme open sesame\n");
    term.shows(&[("The trigger `ops` fired: there is a new line.", 1), ("hidden words", 0)]);
    has(&term, &["open sesame"]);
    assert_eq!((journal(&home, r#""event":"refused""#), journal(&home, "hidden words")), (1, 0));
    home.idle(&term, 2);
    term.keys("lua:print(pcall(trigger, \"ops\", {watch = \"cat list\", prompt = \"Do it\"}))\r");
    term.shows(&[("The model wants to change who can reach it", 1), ("Everything", 1)]);
    settle();
    term.keys("n");
    has(&term, &["did not agree to this"]);
}

#[test]
fn a_decision_model_filters_events() {
    let home = Home::new(QUICK);
    file(&home, "list", "");
    let term = open(&home, &[]);
    term.keys("lua:print(pcall(trigger, \"x\", {watch = \"cat list\", only_if = \"Is it?\"}))\r");
    has(&term, &["needs a decision model: no `decision_model` is set"]);
    drop(term);
    home.settings(&format!("show_results = true extensions.triggers = {{every = 1, sure_no = 0.2, judging = 5, judged = 4}} {}", home.decisions("the-key")));
    let _ = std::fs::remove_file(home.path("home/approved.json"));
    let term = open(&home, &[]);
    term.keys("lua:print(pcall(trigger, \"x\", {watch = \"cat list\"}))\r");
    has(&term, &["add `only_if`, a question"]);
    term.shows(&[("• x ", 0)]);
    term.keys("lua:trigger(\"list\", {watch = \"cat list\", only_if = \"Is it?\", prompt = \"Do it\"})\r");
    term.shows(&[("• list  watching", 1)]);
    file(&home, "list", "nope 1\n");
    term.shows(&[("• list  watching · 1 left out", 1), ("fired", 0)]);
    file(&home, "list", "nope 1\nyes 2\n");
    term.shows(&[("The trigger `list` fired: there is a new line.", 1), ("[1 event was left out", 1)]);
    term.lines("what was left out", 0, |line| line.starts_with("nope 1"));
    assert_eq!((journal(&home, r#""event":"judged""#), journal(&home, r#""sure_no":0.2,"#)), (2, 2));
}

#[test]
fn a_trigger_has_a_condition_of_its_own() {
    let home = Home::new("");
    home.settings(&format!("{QUICK} {}", home.decisions("the-key")));
    file(&home, "list", "");
    let term = open(&home, &[]);
    term.keys("lua:trigger(\"review\", {watch = \"cat list\", judging = 2, judged = 3, only_if = {questions = {change = {ask = \"Does it request exact details?\", yes = \"A request\", no = \"An update\"}, failure = \"Does it report a failure?\"}, keep = \"return scores.change >= 0.45 or scores.failure >= 0.25\"}})\r");
    term.shows(&[("• review  watching", 1)]);
    term.keys("/triggers\r");
    has(&term, &["filters up to 3 in 2 s"]);
    file(&home, "list", "nope 3\n");
    term.shows(&[("• review  watching · 1 left out", 1)]);
    file(&home, "list", "nope 3\nyes 4\n");
    term.shows(&[("The trigger `review` fired: there is a new line.", 1)]);
    assert_eq!(journal(&home, r#""scores":{"change":0.1,"failure":0.9}"#), 1);
}

#[test]
fn a_pending_run_gets_a_suggestion() {
    let home = Home::new("");
    home.settings(&home.decisions("the-key"));
    let term = open(&home, &[]);
    term.keys("lua:print(\"MOCK-CI-PENDING\")\r");
    has(&term, &["use a bounded, one-shot"]);
    term.shows(&[("LAST-LINE", 1), ("Before finishing, check", 1)]);
    assert_eq!(journal(&home, ""), 0);
}

const PANEL: &str = r#"
trigger("ci", {wait_for = "cat checks; ! grep -qE 'pending|fail' checks", fail_for = "grep fail checks", prompt = "Say it", panel = [[
  if phase == "there" then return {banner = "good", title = "CI passed", text = "all of them"} end
  if phase == "failed" then return {banner = "bad", title = "CI failed", text = output} end
  local parts = {}
  for bucket, check in output:gmatch("(%S+) ([^\n]+)") do parts[#parts + 1] = {line = {{text = "● ", style = bucket == "pass" and "good" or "warn"}, check}} end
  return parts
]]})
"#;

#[test]
fn a_trigger_has_a_panel() {
    let home = Home::new(QUICK);
    file(&home, "ci.lua", PANEL);
    file(&home, "checks", "pending lint\npending unit\n");
    let mut term = open(&home, &[]);
    term.keys("lua:dofile(\"ci.lua\")\r");
    term.shows(&[("● unit", 1), ("● lint", 1)]);
    home.idle(&term, 1);
    file(&home, "checks", "pass lint\npending unit\npending slow\n");
    term.shows(&[("● slow", 1)]);
    file(&home, "checks", "pass lint\nfail unit\n");
    term.shows(&[("██     CI failed", 1), ("     fail unit", 1), ("• ci  ended", 1)]);
    home.idle(&term, 2);
    term.shows(&[("CI failed", 1)]);
    term.keys(&ctrl('d'));
    term.ends();
    file(&home, "checks", "pending lint\n");
    let term = open(&home, &["-c"]);
    term.shows(&[("CI failed", 1)]);
    term.keys("lua:dofile(\"ci.lua\")\r");
    term.shows(&[("● lint", 1), ("██     CI failed", 0)]);
    home.idle(&term, 3);
    file(&home, "checks", "pass lint\n");
    has(&term, &["CI passed"]);
}

#[test]
fn a_panel_has_the_tools_of_the_session() {
    let home = Home::new(QUICK);
    file(&home, "note", "look");
    file(&home, "tools.lua", r#"
        trigger("tools", {wait_for = "exit 1", fail_for = "never: a test", prompt = "Say it", panel = [[
            local text = read("note"):gsub("\n", "")
            return {fields = {{"note", text .. bash("printf hi").output}}}
        ]]})"#);
    let term = open(&home, &[]);
    term.keys("lua:dofile(\"tools.lua\")\r");
    term.shows(&[("• tools  waiting", 1), ("note lookhi", 1)]);
}

#[test]
fn the_list_of_triggers_says_what_was_found() {
    let home = Home::new(QUICK);
    file(&home, "status", "waiting for checks\n");
    let term = open(&home, &[]);
    term.keys("lua:print(trigger(\"ci\", {wait_for = \"cat status; exit 1\", fail_for = \"never: a status file cannot fail\"}))\r");
    has(&term, &["If this shows a mistake, set it again", "  waiting for checks"]);
    file(&home, "status", "waiting for review\n");
    term.shows(&[("• ci  waiting · waiting for review", 1)]);
    term.keys("/triggers\r");
    has(&term, &["ci · waits for `cat status; exit 1` every 1 s · cannot fail: a status file cannot fail · looked"]);
    term.lines("when it last looked, and what it found", 1, |line| line.contains("looked ") && line.contains(": waiting for review"));
}

#[test]
fn an_old_session_shows_who_spoke() {
    let (home, term) = with(QUICK);
    term.keys("lua:trigger(\"x\", {at = \"+1s\", prompt = \"Say it\"})\r");
    home.idle(&term, 1);
    term.shows(&[("fired: it is", 1)]);
    home.idle(&term, 2);
    drop(term);
    open(&home, &["-c"]).shows(&[("fired: it is", 1), ("<from", 0)]);
}

#[test]
fn an_extension_can_be_off() {
    let (home, term) = with("extensions.triggers = {evry = 1}");
    term.shows(&[("The extension triggers is off", 1)]);
    term.keys("lua:print(\"is\", trigger)\r");
    home.idle(&term, 1);
    term.lines("no trigger", 1, |line| line.starts_with("  is ") && line.trim_end().ends_with(" nil"));
    term.keys("/trig");
    term.shows(&[("/trig", 1), ("List the triggers", 0)]);
    with("extensions.monitor = false").1.shows(&[("monitor is now part of triggers", 1)]);
    with("extensions.triggers = false").1.shows(&[("extension", 0)]);
    assert_eq!(Home::new("").say("lua:print(\"is\", trigger)"), "is\tnil");
}

#[test]
fn a_recap_shows_while_idle() {
    const FIRST: &str = "• first item that is also long";
    let (home, term) = with("extensions.recap = {after = 1}");
    term.keys("lua:print(\"hello recap\")\r");
    home.idle(&term, 1);
    // Once in the reply, and once below the prompt.
    term.shows(&[("Recap", 1), (FIRST, 2)]);
    term.keys("/recap\r");
    term.shows(&[("Recap", 1), (FIRST, 2)]);
    term.keys("lua:bash(\"until [ -e go ]; do sleep .02; done\")\r");
    term.shows(&[("Recap", 0)]);
    file(&home, "go", "");
    term.shows(&[("Recap", 1)]);
}

#[test]
fn a_recap_can_be_off() {
    let (home, term) = with("extensions.recap = {after = 1}");
    term.keys("hello\r");
    home.idle(&term, 1);
    // Not only the heading, which is there while it is being written.
    term.shows(&[("Recap", 1), ("• first item that is also long", 2)]);
    term.keys("/recap off\r");
    term.shows(&[("Recap", 0)]);

    // Also while it is written, and then it does not come after all.
    let (home, term) = with("extensions.recap = {after = 0}");
    home.mock.release("slow");
    term.keys("slow hello\r");
    term.shows(&[("word0 ", 1), ("word199", 1)]);
    term.until("nothing runs", |grid| !grid.screen().lines().any(|line| line.starts_with(['◐', '◓', '◑', '◒'])));
    home.mock.hold("slow");
    term.keys("/recap\r");
    term.shows(&[("Recap", 1)]);
    term.keys("/recap off\r");
    term.shows(&[("Recap", 0)]);
    home.mock.release("slow");
    std::thread::sleep(std::time::Duration::from_millis(300));
    term.shows(&[("Recap", 0)]);
    term.keys("/recap\r");
    term.shows(&[("Recap", 1), ("word0 ", 2)]);

    let term = with("extensions.recap = false").1;
    term.keys("/recap\r");
    term.shows(&[("There is no command or skill /recap.", 1)]);
}

#[test]
fn the_exit_tool_closes_odla() {
    let (home, mut term) = with("");
    term.keys("lua:print(exit())\r");
    assert!(term.ends().success());
    assert_eq!(home.logged("Odla exits after the calls"), 1);
    open(&home, &["-c"]).shows(&[("ended while", 0), ("› lua:print(exit())", 1)]);
    let (home, term) = with("extensions.exit = false");
    term.keys("lua:print(\"is\", exit)\r");
    home.idle(&term, 1);
    term.lines("no exit", 1, |line| line.starts_with("  is ") && line.trim_end().ends_with(" nil"));
}

#[test]
fn a_relative_path_does_not_change_the_checkout_left_for_a_worktree() {
    for (settings, guarded) in [("", false), ("extensions['worktree-guard'] = true", true)] {
        let home = Home::new(&format!("show_results = true {settings}"));
        // What Git makes for a worktree, and another repository.
        let (work, slot, apart) = (home.path("work"), home.path("slot"), home.path("apart"));
        std::fs::create_dir_all(work.join(".git/worktrees/slot")).unwrap();
        std::fs::create_dir_all(apart.join(".git")).unwrap();
        std::fs::create_dir_all(&slot).unwrap();
        std::fs::write(slot.join(".git"), format!("gitdir: {}\n", work.join(".git/worktrees/slot").display())).unwrap();
        let term = open(&home, &[]);
        let read = |path: &str| std::fs::read_to_string(work.join(path)).unwrap_or_default();

        term.keys("lua:workspace('../apart').write('a', 'x') write('a', 'one')\r");
        home.idle(&term, 1);
        assert_eq!(read("a"), "one", "work in another repository does not count");

        term.keys("lua:ws = workspace('../slot') ws.write('new/a', 'two') print(pcall(write, 'a', 'two'))\r");
        home.idle(&term, 2);
        assert_eq!(std::fs::read_to_string(slot.join("new/a")).unwrap(), "two");
        assert_eq!(read("a"), if guarded { "one" } else { "two" });
        assert_eq!(home.logged("Nothing was changed. The relative path") > 0, guarded);

        term.keys(&format!("lua:write('{}', 'three') ws.write('a', 'three')\r", work.join("a").display()));
        home.idle(&term, 3);
        assert_eq!((read("a").as_str(), std::fs::read_to_string(slot.join("a")).unwrap().as_str()), ("three", "three"));
    }
}

#[test]
fn a_protected_checkout_is_not_worked_in() {
    let home = Home::new("show_results = true extensions['worktree-guard'] = {protect = {'~/main'}, instead = 'Take a slot.'}");
    let (main, slot) = (home.path("user/main"), home.path("slot"));
    let git = |args: &[&str]| {
        let mut git = std::process::Command::new("git");
        git.arg("-C").arg(&main).args(["-c", "user.name=a", "-c", "user.email=a@b.c"]).args(args);
        let output = git.output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    std::fs::create_dir_all(&main).unwrap();
    git(&["init", "-q", "-b", "main"]);
    git(&["commit", "-q", "--allow-empty", "-m", "start"]);
    git(&["branch", "other"]);
    git(&["worktree", "add", "-q", "-b", "slot", slot.to_str().unwrap()]);
    let term = open(&home, &[]);

    term.keys("lua:m = workspace('../user/main') print(pcall(m.write, 'a', 'x')) print(pcall(write, '~/main/new/a', 'x'))\r");
    home.idle(&term, 1);
    assert_eq!(home.logged("wants no work done in"), 1);
    assert!(!main.join("a").exists() && !main.join("new").exists());

    term.keys("lua:print(pcall(m.bash, 'git switch other')) print(pcall(bash, 'cd ../user/main && git checkout -b x'))\r");
    home.idle(&term, 2);
    assert_eq!(home.logged("to stay on its default branch. Take a slot."), 1);
    assert_eq!(git(&["branch", "--show-current"]), "main");

    // The worktree is free to use, and so is the way back.
    git(&["switch", "-q", "other"]);
    term.keys("lua:s = workspace('../slot') s.write('a', 'x') s.bash('git switch -c y') m.bash('git switch main')\r");
    home.idle(&term, 3);
    assert!(slot.join("a").exists());
    assert_eq!(git(&["branch", "--show-current"]), "main");
    assert!(git(&["branch", "--list", "y"]).contains('y'));
}

/// A home with a `gh` that only notes what it is asked.
struct Guarded(Home);

impl Guarded {
    fn new(guard: &str) -> Self {
        let home = Home::new(&format!("show_results = true extensions['pr-guard'] = {guard}"));
        let script = format!("#!/bin/sh\necho \"$@\" >> '{}'\necho https://github.test/pull/1\n", home.path("asked").display());
        home.tool("gh", &script);
        Self(home)
    }

    fn open(&self) -> Term {
        open(&self.0, &[])
    }

    fn asked(&self, text: &str) -> usize {
        std::fs::read_to_string(self.0.path("asked")).unwrap_or_default().lines().filter(|line| line.contains(text)).count()
    }

    /// Ask for a pull request where nobody is there to answer.
    fn alone(&self, repository: &str) -> String {
        let output = self.0.run(&[&format!("lua:print({})", pull(repository))]);
        self.0.last_result().unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

fn pull(repository: &str) -> String {
    format!("pcall(create_pull_request, {{repository='{repository}', base='main', head='feat/x', title='Add x', body='line one\\nline two'}})")
}

const ASKS: &str = "not in your list";

#[test]
fn pull_requests_go_only_where_allowed() {
    let guarded = Guarded::new("{allowed = {'me/mine'}}");
    let (home, term) = (&guarded.0, guarded.open());
    term.keys(&format!("lua:print({})\r", pull("me/mine")));
    home.idle(&term, 1);
    term.shows(&[(ASKS, 0)]);
    assert_eq!(guarded.asked("--repo=me/mine"), 1);
    let before = guarded.asked("");
    term.keys("lua:print(pcall(bash, 'gh pr create --fill'))\r");
    home.idle(&term, 2);
    term.keys("lua:print(os.execute('gh repo create me/new'))\r");
    home.idle(&term, 3);
    assert_eq!(guarded.asked(""), before);
    assert_eq!((home.logged("opened only with the tool"), home.logged("does not allow new repositories")), (1, 1));
}

#[test]
fn another_pull_request_is_asked_about() {
    let guarded = Guarded::new("{allowed = {'me/mine'}}");
    let (home, term) = (&guarded.0, guarded.open());
    let ask = || {
        term.keys(&format!("lua:print({})\r", pull("you/yours")));
        term.shows(&[(ASKS, 1)]);
    };
    ask();
    term.shows(&[("│ you/yours", 1), ("─▶", 1)]);
    term.lines("its text", 2, |line| line.trim_end() == "Add x" || line.starts_with("line two"));
    term.resize(29, 30);
    term.shows(&[("─▶", 0), ("feat/x ▶ you/yours", 1)]);
    term.resize(150, 50);
    term.shows(&[("─▶", 1)]);
    settle();
    term.keys(ENTER);
    home.idle(&term, 1);
    assert_eq!(home.logged("The user refused this pull request to you/yours. Do"), 1);
    ask();
    settle();
    term.keys("w");
    term.shows(&[("Why not?", 1)]);
    term.keys("Wrong one\r");
    home.idle(&term, 2);
    assert_eq!(home.logged("to you/yours: Wrong one"), 1);
    ask();
    term.keys(&ctrl('c'));
    home.idle(&term, 3);
    assert_eq!(guarded.asked("--repo=you/yours"), 0);
    ask();
    settle();
    term.keys("y");
    home.idle(&term, 4);
    assert_eq!(guarded.asked("--repo=you/yours"), 1);
    ask();
}

#[test]
fn what_is_typed_when_a_question_opens_does_not_answer_it() {
    let guarded = Guarded::new("{allowed = {}}");
    let term = guarded.open();
    term.keys(&format!("lua:bash(\"until [ -e go ]; do sleep .02; done\") print({})\r", pull("you/yours")));
    term.shows(&[("▸ bash  until", 1)]);
    term.keys("a draft");
    file(&guarded.0, "go", "");
    term.shows(&[(ASKS, 1)]);
    term.keys("y\r");
    std::thread::sleep(Duration::from_millis(300));
    term.shows(&[(ASKS, 1)]);
    assert_eq!(guarded.asked("--repo"), 0);
    settle();
    term.keys("y");
    guarded.0.idle(&term, 1);
    assert_eq!(guarded.asked("--repo"), 1);
    term.shows(&[("› a draft", 1)]);
}

#[test]
fn where_nobody_can_answer_pull_requests_are_refused() {
    let guarded = Guarded::new("{allowed = {'me/mine'}}");
    assert!(guarded.alone("you/yours").contains("is not there to ask"));
    let wrong = Guarded::new("{alowed = {'me/mine'}}");
    assert!(wrong.alone("me/mine").contains("init.lua is wrong"));
    let none = Guarded::new("{allowed = {}}");
    assert!(none.alone("me/mine").contains("allows no pull requests to me/mine"));
    let broken = Guarded::new("= 1");
    assert!(broken.alone("me/mine").contains("unexpected symbol"));
    assert_eq!(guarded.asked("") + wrong.asked("") + none.asked("") + broken.asked(""), 0);
    assert_eq!(Home::new("").say("lua:print(\"is\", create_pull_request)"), "is\tnil");
}
