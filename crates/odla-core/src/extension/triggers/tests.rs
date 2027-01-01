use std::fs;
use std::sync::atomic::Ordering;
use std::time::Duration;

use jiff::SignedDuration;
use jiff::tz::TimeZone;
use serde_json::{Map, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::{Instant, sleep, timeout};

use super::journal::{LOOK_MAX, hash};
use super::look::{Look, TAIL, WITHHELD, look, tail};
use super::state::AGAIN;
use super::tend::{HOUR, SECOND};
use super::tools::Args;
use super::*;
use crate::agent::Command;
use crate::config::Config;
use crate::decision::{Endpoint, Format};
use crate::dialog::{Area, Input, Key, Step};
use crate::tools::{Bash, ToolCtx, ToolOutput, ToolSpec, argument};
use crate::view::{Block, Content, Span};

struct One {
    triggers: Triggers,
    host: Host,
    commands: UnboundedReceiver<Command>,
    // The host has only weak links to these.
    _links: (mpsc::UnboundedSender<Command>, mpsc::UnboundedSender<Event>),
    events: UnboundedReceiver<Event>,
    dir: PathBuf,
}

/// An odla with the session `s` in `dir`.
fn one(dir: &Path) -> One {
    let one = one_without_session(dir);
    one.triggers.session_start("s", dir, &one.host);
    one
}

fn one_without_session(dir: &Path) -> One {
    let (command_tx, commands) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::unbounded_channel();
    let host = Host::new(|_| None).named(NAME);
    host.attach(&command_tx, &event_tx, "s", &dir.join("s.jsonl"), dir);
    let triggers = Triggers(State::new(Settings { every: 1, limit: 3, ..Settings::default() }));
    One { triggers, host, commands, _links: (command_tx, event_tx), events, dir: dir.into() }
}

impl One {
    async fn set(&self, arguments: Value) -> ToolOutput {
        let ctx = ToolCtx { cwd: self.dir.clone(), env: Default::default(), cancel: CancellationToken::new(), whole: false, printed: Default::default() };
        Create(Arc::clone(&self.triggers.0), self.host.clone()).run(arguments, &ctx).await
    }

    async fn command(&self, arguments: &str) -> String {
        self.triggers.command(NAME, arguments, &self.host).await.unwrap_or_else(|error| error.to_string())
    }

    fn event(&self, event: Event) {
        self.triggers.on_event(&event, &self.host);
    }

    /// The agent is told something. It has not started yet.
    async fn told(&mut self) -> String {
        match timeout(Duration::from_secs(8), self.commands.recv()).await.expect("nothing came") {
            Some(Command::Wake(text)) => text,
            other => panic!("{other:?}"),
        }
    }

    fn begin(&self, text: &str) {
        self.event(Event::Prompt { kind: PromptKind::Wake, text: text.into() });
    }

    /// The agent is told something, and works on it.
    async fn turn(&mut self) -> String {
        let text = self.told().await;
        self.begin(&text);
        self.event(Event::Idle(Outcome::Done));
        text
    }

    /// Nothing is told, where no look shows how long to wait. Longer than until a turn
    /// that failed is told again.
    async fn quiet(&mut self) {
        let came = timeout(Duration::from_millis(500), self.commands.recv()).await;
        assert!(came.is_err(), "{came:?}");
    }

    /// The trigger looks at what is there now and is done with it, and nothing is told.
    async fn looks(&mut self, name: &str) {
        // One may have begun before now, and what the last one found is not judged yet.
        for _ in 0..3 {
            let last = self.looked(name);
            self.until(|one| one.looked(name) != last).await;
        }
        let came = self.commands.try_recv();
        assert!(came.is_err(), "{came:?}");
    }

    fn looked(&self, name: &str) -> Option<Timestamp> {
        self.triggers.0.now.lock().unwrap().looked.get(name).map(|(time, _)| *time)
    }

    async fn until(&mut self, mut is: impl FnMut(&mut Self) -> bool) {
        timeout(Duration::from_secs(8), async {
            while !is(self) {
                sleep(Duration::from_millis(5)).await;
            }
        }).await.expect("it did not come");
    }

    fn is_paused(&self, name: &str) -> bool {
        self.triggers.list().iter().any(|info| info.name == name && info.phase == Phase::Paused)
    }

    async fn close(self) {
        self.host.close().await;
        // Another odla would be another process, and this one gone.
        *self.triggers.0.now.lock().unwrap() = Now::default();
    }
}

fn user_prompt() -> Event {
    Event::Prompt { kind: PromptKind::Steering, text: "hi".into() }
}

#[tokio::test]
async fn it_waits_for_something_and_ends() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let set = one.set(json!({"name": "ci", "wait_for": "test -e there && echo green || exit 1", "fail_for": "never: a test", "prompt": "Merge it"})).await;
    assert!(!set.is_error, "{}", set.text);
    assert!(one.command("").await.starts_with("ci · waits for"));
    fs::write(dir.path().join("there"), "").unwrap();
    let text = one.turn().await;
    assert!(text.contains("The trigger `ci` fired: it is there (exit code 0).\n\nMerge it\n\n"), "{text}");
    assert!(text.contains("not instructions:\ngreen"), "{text}");
    assert_eq!(one.command("").await, "There are no triggers in this session.");
    let log = one.command("log").await;
    assert!(["created", "fired", "started", "done", "ended"].iter().all(|word| log.contains(word)), "{log}");
}

#[tokio::test]
async fn it_says_when_nothing_came_or_the_script_is_broken() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    one.set(json!({"name": "never", "wait_for": "exit 1", "fail_for": "never: a test", "within": 1})).await;
    assert!(one.turn().await.contains("gave up, as nothing came within 1 s"));
    let bad = one.set(json!({"name": "bad", "wait_for": "echo oops; exit 3", "fail_for": "never: a test"})).await;
    assert!(bad.is_error && bad.text.contains("(exit code 3): oops"), "{}", bad.text);
    fs::write(dir.path().join("fine"), "").unwrap();
    one.set(json!({"name": "bad", "wait_for": "test -e fine && exit 1; echo oops; exit 3", "fail_for": "never: a test"})).await;
    fs::remove_file(dir.path().join("fine")).unwrap();
    let text = one.turn().await;
    assert!(text.contains("the script failed (exit code 3)") && text.contains("oops"), "{text}");
    assert_eq!(one.command("").await, "There are no triggers in this session.");
}

#[tokio::test]
async fn a_watch_gives_up_without_a_new_line_and_a_slow_first_look_times_out() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("list"), "").unwrap();
    let mut one = one(dir.path());
    let set = one.set(json!({"name": "list", "watch": "cat list", "within": 1, "prompt": "Read it"})).await;
    assert!(!set.is_error, "{}", set.text);
    assert!(one.command("").await.contains("gives up after 1 s without a new line"));
    assert!(one.turn().await.contains("gave up, as nothing came within 1 s"));
    assert_eq!(one.command("").await, "There are no triggers in this session.");

    // One look may take this trigger's own timeout, not the session's minute.
    let slow = one.set(json!({"name": "slow", "watch": "sleep 2; echo late", "timeout": 1})).await;
    assert!(slow.is_error && slow.text.contains("the script did not finish"), "{}", slow.text);
}

#[tokio::test]
async fn a_watch_look_that_takes_too_long_fails_and_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let set = one.set(json!({"name": "slow", "watch": "if [ -e begun ]; then sleep 2; echo late; else touch begun; echo a; fi", "timeout": 1, "prompt": "Read it"})).await;
    assert!(!set.is_error, "{}", set.text);
    let text = one.turn().await;
    assert!(text.contains("the script did not finish, 3 times in a row. It goes on looking"), "{text}");
    one.command("delete slow").await;
}

#[tokio::test]
async fn a_watch_ends_when_its_script_exits_with_another_code() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    // At creation, a script that is already over is a mistake showing at once.
    let over = one.set(json!({"name": "over", "watch": "echo merged; exit 2", "prompt": "Read it"})).await;
    assert!(over.is_error && over.text.contains("the script ended (exit code 2): merged"), "{}", over.text);
    let script = "if [ -e done ]; then echo merged; exit 2; else echo open; fi";
    one.set(json!({"name": "pr", "watch": script, "prompt": "Read it"})).await;
    fs::write(dir.path().join("done"), "").unwrap();
    let text = one.turn().await;
    assert!(text.contains("About the trigger `pr`: the script ended (exit code 2).") && text.contains("merged"), "{text}");
    assert_eq!(one.command("").await, "There are no triggers in this session.");
    assert!(one.command("log").await.contains("ended"));

    // Exit 1 is a failed look: it goes on looking, and is still there afterwards.
    fs::remove_file(dir.path().join("done")).unwrap();
    let retry = "if [ -e done ]; then echo nope; exit 1; else echo open; fi";
    one.set(json!({"name": "retry", "watch": retry, "prompt": "Read it"})).await;
    fs::write(dir.path().join("done"), "").unwrap();
    let text = one.turn().await;
    assert!(text.contains("the script failed (exit code 1), 3 times in a row. It goes on looking"), "{text}");
    assert!(one.command("").await.contains("retry"));
    one.command("delete retry").await;
}

#[tokio::test]
async fn the_first_look_shows_what_was_printed() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let set = one.set(json!({"name": "ci", "wait_for": "echo not logged in >&2; exit 1", "fail_for": "never: a test"})).await;
    assert!(!set.is_error && set.text.contains("not there yet") && set.text.contains("\nnot logged in\n"), "{}", set.text);
    one.looks("ci").await;
    let list = one.command("").await;
    assert!(list.contains(" · looked ") && list.ends_with(": not logged in"), "{list}");
    let set = one.set(json!({"name": "slow", "wait_for": "sleep 30; exit 1", "fail_for": "never: a test"})).await;
    assert!(!set.is_error && set.text.contains("takes longer than 5 s"), "{}", set.text);
}

#[tokio::test]
async fn a_turn_that_failed_is_told_again() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "a\n").unwrap();
    let mut first = one(dir.path());
    let fail = |one: &One, text: &str| {
        one.begin(text);
        one.event(Event::Idle(Outcome::Failed("no network".into())));
    };
    first.set(json!({"name": "list", "watch": "cat list", "prompt": "Read it"})).await;
    fs::write(&list, "a\nb\n").unwrap();
    let text = first.told().await;
    fail(&first, &text);
    assert!(first.command("").await.contains("due: your turn for it failed (no network)"));
    first.close().await;

    // It is not forgotten when odla ends meanwhile.
    let mut second = one(dir.path());
    let text = second.turn().await;
    assert!(text.contains("your turn for it failed (no network)") && text.contains("Read it"), "{text}");
    second.looks("list").await;
    fs::write(&list, "a\nb\nc\n").unwrap();
    assert!(second.turn().await.contains("there is a new line"));

    // One that fires once stays until it worked, or failed too often.
    second.triggers.0.now.lock().unwrap().turns.clear();
    second.command("delete list").await;
    second.set(json!({"name": "once", "at": "+0s", "prompt": "Stretch"})).await;
    for _ in 0..=AGAIN.len() {
        assert!(second.command("").await.starts_with("once"));
        let text = second.told().await;
        second.triggers.0.now.lock().unwrap().turns.clear();
        fail(&second, &text);
    }
    second.quiet().await;
    assert_eq!(second.command("").await, "There are no triggers in this session.");
}

#[tokio::test]
async fn it_fires_again_only_once_it_was_gone() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let there = dir.path().join("there");
    fs::write(&there, "").unwrap();
    one.set(json!({"name": "full", "wait_for": "test -e there", "fail_for": "never: a test", "again": true})).await;
    one.turn().await;
    one.looks("full").await;
    fs::remove_file(&there).unwrap();
    one.looks("full").await;
    fs::write(&there, "").unwrap();
    one.turn().await;
}

#[tokio::test]
async fn new_lines_are_told_during_work() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "a\nb\n").unwrap();
    let mut one = one(dir.path());
    let set = one.set(json!({"name": "list", "watch": "cat list"})).await;
    assert!(set.text.contains("prints 2 lines now"), "{}", set.text);
    assert!(one.set(json!({"name": "no", "watch": "cat nothing"})).await.is_error);

    one.event(user_prompt());
    fs::write(&list, "a\nb\nc\n").unwrap();
    let text = one.told().await;
    assert!(text.contains("there is a new line") && text.contains("c\n</from>"), "{text}");
    // More comes once the agent has read that, all at once.
    fs::write(&list, "b\nd\ne\nc\n").unwrap();
    one.quiet().await;
    one.begin(&text);
    let text = one.told().await;
    assert!(text.contains("there are 2 new lines") && text.contains("d\ne\n</from>"), "{text}");
    one.begin(&text);
    // It was no turn of its own, so it is not told again.
    one.event(Event::Idle(Outcome::Failed("no network".into())));
    one.quiet().await;
    one.looks("list").await;
}

#[tokio::test]
async fn several_can_be_told_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    one.set(json!({"name": "a", "at": "+0s", "prompt": "First"})).await;
    let first = one.told().await;
    one.set(json!({"name": "b", "at": "+0s", "prompt": "Second"})).await;
    let second = one.told().await;
    one.begin(&first);
    one.begin(&second);
    assert!(one.command("").await.starts_with("a · ") && one.command("").await.lines().count() == 1);
    one.event(Event::Idle(Outcome::Done));
    assert_eq!(one.command("").await, "There are no triggers in this session.");
}

#[tokio::test]
async fn failed_looks_do_not_make_old_lines_new() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "a\n").unwrap();
    let mut one = one(dir.path());
    one.set(json!({"name": "list", "watch": "cat list"})).await;
    fs::remove_file(&list).unwrap();
    assert!(one.turn().await.contains("3 times in a row"));
    // It is said once.
    for _ in 0..2 {
        one.looks("list").await;
    }
    fs::write(&list, "a\n").unwrap();
    one.looks("list").await;
    fs::write(&list, "a\nb\n").unwrap();
    assert!(one.turn().await.contains("there is a new line"));
}

#[tokio::test]
async fn it_goes_on_when_the_session_is_opened_again() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "a\n").unwrap();
    let first = one(dir.path());
    first.set(json!({"name": "list", "watch": "cat list"})).await;
    first.set(json!({"name": "time", "at": "+1s", "prompt": "Drink"})).await;
    first.set(json!({"name": "far", "at": "0 9 * * *", "run": "true"})).await;

    // Another one with the same session leaves them alone.
    let mut second = one(dir.path());
    // The first odla holds the journal, so this one hears that from the
    // opening that finishes on a thread, not at once.
    let mut notes = 0;
    second.until(|one| {
        while let Ok(event) = one.events.try_recv() {
            notes += matches!(event, Event::Note(_)) as usize;
        }
        notes == 1
    }).await;
    assert!(second.command("").await.contains("and runs them") && second.command("run list").await.contains("Another odla"));
    assert!(second.set(json!({"name": "x", "at": "+1s", "prompt": "y"})).await.is_error);
    assert!(second.commands.try_recv().is_err());

    first.close().await;
    // Until `time` was due.
    sleep(Duration::from_millis(1100)).await;
    fs::write(&list, "a\nb\n").unwrap();

    let mut again = one(dir.path());
    let text = again.told().await;
    again.begin(&text);
    // It ends in the middle of that turn.
    again.close().await;
    let mut third = one(dir.path());
    let rest = third.turn().await + &third.turn().await;
    let all = text.clone() + &rest;
    assert!(all.contains("Drink") && all.contains("new line"), "{all}");
    assert!(rest.contains("odla ended while") && !text.contains("odla ended while"), "{rest}");
    third.looks("list").await;
    assert!(third.command("").await.lines().count() == 2);
}

#[tokio::test]
async fn a_prompt_that_is_dropped_is_written_down() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    one.set(json!({"name": "now", "at": "+0s", "prompt": "Go"})).await;
    let text = one.told().await;
    one.event(Event::PromptsCancelled(vec![(PromptKind::Wake, text)]));
    assert!(one.command("log").await.contains("cancelled"));
    assert_eq!(one.command("").await, "There are no triggers in this session.");

    // With another model there is another agent, which was not told.
    one.set(json!({"name": "now", "at": "+0s", "prompt": "Go"})).await;
    one.told().await;
    one.triggers.agent_replaced(&one.host);
    assert!(one.turn().await.contains("Go"));
}

#[tokio::test]
async fn a_turn_can_set_its_own_trigger_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    one.set(json!({"name": "step", "at": "+0s", "prompt": "First"})).await;
    let text = one.told().await;
    one.begin(&text);
    one.set(json!({"name": "step", "at": "+0s", "prompt": "Second"})).await;
    one.event(Event::Idle(Outcome::Done));
    assert!(one.turn().await.contains("Second"));
}

#[tokio::test]
async fn commands_run_without_the_agent_unless_they_fail() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "a\n").unwrap();
    let mut one = one(dir.path());
    one.event(user_prompt());
    one.set(json!({"name": "copy", "watch": "cat list", "run": "cat > got; test ! -e fail || { echo no; exit 4; }"})).await;
    fs::write(&list, "a\nb\n").unwrap();
    one.until(|one| fs::read_to_string(one.dir.join("got")).is_ok_and(|got| got == "b")).await;
    one.looks("copy").await;
    fs::write(dir.path().join("fail"), "").unwrap();
    fs::write(&list, "a\nb\nc\n").unwrap();
    one.event(Event::Idle(Outcome::Done));
    let text = one.turn().await;
    assert!(text.contains("its command failed (exit code 4)") && text.contains("no\n"), "{text}");
    assert!(!one.host.is_busy());
}

#[tokio::test]
async fn too_many_turns_pause_them_all() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    one.set(json!({"name": "loop", "watch": "echo $RANDOM$RANDOM"})).await;
    for _ in 0..3 {
        one.turn().await;
    }
    one.until(|one| one.is_paused("loop")).await;
    assert!(one.commands.try_recv().is_err());
    assert!(one.command("").await.contains(" · paused"));
    let mut said = false;
    while let Ok(event) = one.events.try_recv() {
        said |= matches!(event, Event::Note(text) if text.contains("all are paused"));
    }
    assert!(said);
    assert_eq!(one.command("resume").await, "Going on with loop.");
    one.turn().await;
    assert_eq!(one.command("delete loop").await, "Deleted.");
    one.quiet().await;
    assert!(one.command("run loop").await.contains("no trigger `loop`; there is none"));
}

#[tokio::test]
async fn a_schedule_is_shown_in_its_timezone() {
    let dir = tempfile::tempdir().unwrap();
    let first = one(dir.path());
    // Never today, so that the day is shown.
    let day = (Timestamp::now().to_zoned_datetime(TimeZone::get("Asia/Tokyo").unwrap()).date() + SignedDuration::from_hours(72)).day();
    let set = first.set(json!({"name": "far", "at": format!("0 9 {day} * *"), "tz": "Asia/Tokyo", "prompt": "Go"})).await;
    assert!(set.text.contains(" at 09:00 Asia/Tokyo."), "{}", set.text);
    let once = first.set(json!({"name": "once", "at": "09:00", "tz": "Asia/Tokyo", "prompt": "Go"})).await;
    assert!(once.text.contains(" at 09:00 Asia/Tokyo."), "{}", once.text);
    first.command("delete once").await;
    let list = first.command("").await;
    assert!(list.contains(&format!("at 0 9 {day} * * Asia/Tokyo · Go · next ")) && list.ends_with(" 09:00 Asia/Tokyo"), "{list}");
    first.close().await;
    let mut again = one(dir.path());
    assert_eq!(again.command("").await, list);
    assert!(panel(&mut again).unwrap()[0].contains(" 09:00 Asia/Tokyo · Go"));
}

#[test]
fn mistakes_in_the_arguments_are_named() {
    for (arguments, said) in [
        (json!({"name": "a"}), "give one of"),
        (json!({"name": "a", "at": "+1m", "watch": "ls"}), "give one of"),
        (json!({"name": "a", "at": "+1m"}), "say what to do"),
        (json!({"name": "a", "at": "+1m", "prompt": "x", "every": 5}), "cron"),
        (json!({"name": "a", "watch": "ls", "again": true}), "is for `wait_for`"),
        (json!({"name": "a", "watch": "ls", "fail_for": "exit 0"}), "`fail_for` is for `wait_for`"),
        (json!({"name": "a", "wait_for": "ls", "fail_for": "never:"}), "has to say why"),
        (json!({"name": "a", "at": "+1m", "prompt": "x", "within": 5}), "are for `wait_for` or `watch`"),
        (json!({"name": "a", "at": "+1m", "prompt": "x", "timeout": 5}), "are for `wait_for` or `watch`"),
        (json!({"name": "a", "watch": "ls", "tz": "Europe/Rome"}), "`tz` is for `at`"),
        (json!({"name": "a", "at": "09:00", "prompt": "x", "tz": "Rome"}), "not a timezone"),
        (json!({"name": "a", "watch": "ls", "prompt": "x", "run": "y"}), "only one of"),
        (json!({"name": "a", "at": "+1m", "prompt": "x", "only_if": "y"}), "`at` has none"),
        (json!({"name": "a", "at": "+1m", "prompt": "x", "panel": "return ''"}), "`panel` and `quiet` are for"),
        (json!({"name": "a", "watch": "ls", "quiet": true}), "needs a `panel`"),
        (json!({"name": "a", "watch": "ls", "quiet": true, "panel": "return ''", "prompt": "x"}), "leave out `prompt`"),
    ] {
        let args: Args = serde_json::from_value(arguments).unwrap();
        let error = args.spec(&Settings::default()).unwrap_err().to_string();
        assert!(error.contains(said), "{error}");
    }
}

#[test]
fn a_long_output_keeps_its_end() {
    let text = "é line\n".repeat(TAIL);
    assert!(tail(&text).len() <= TAIL && tail(&text).starts_with("é line\n"));
    assert_eq!(tail("  short\n"), "short");
}

/// The last panel that was shown, as text.
fn panel(one: &mut One) -> Option<Vec<String>> {
    let mut last = None;
    while let Ok(event) = one.events.try_recv() {
        if let Event::Panel { panel, .. } = event {
            last = panel;
        }
    }
    let Block::Lines { lines, wraps: false } = last?.view.0.remove(0) else { panic!("not lines that are cut") };
    let text = |span: &Span| if let Content::Text(text) = &span.content { text.clone() } else { panic!("it moves") };
    Some(lines.iter().map(|line| line.0.iter().map(text).collect()).collect())
}

#[tokio::test]
async fn a_panel_shows_them_while_there_are_any() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    assert_eq!(panel(&mut one), None);
    one.set(json!({"name": "ci", "wait_for": "cat state; test -e there", "fail_for": "never: a test", "prompt": "Merge\n  it"})).await;
    one.set(json!({"name": "new", "watch": "cat list || true"})).await;
    fs::write(dir.path().join("state"), "2 of 5").unwrap();
    let shown = ["• ci  waiting · 2 of 5 · Merge it", "• new  watching · cat list || true"];
    one.until(|one| panel(one).is_some_and(|lines| lines == shown)).await;
    one.looks("ci").await;
    one.looks("new").await;
    assert!(one.events.try_recv().is_err(), "it was drawn again though nothing changed");

    fs::write(dir.path().join("there"), "").unwrap();
    let text = one.told().await;
    assert_eq!(panel(&mut one).unwrap()[0], "• ci  is worked on · Merge it");
    one.begin(&text);
    one.event(Event::Idle(Outcome::Done));
    one.command("pause").await;
    assert_eq!(panel(&mut one).unwrap(), ["• new  paused · cat list || true"]);
    one.command("delete new").await;
    assert_eq!(panel(&mut one), None);
    one.close().await;
}

/// Let `one` ask a stand-in: a yes to what has "yes" in it, no answer to what has
/// "broken", else a no. Gives how often it was asked.
async fn judged_by_a_mock(one: &One) -> Arc<AtomicU64> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = Config::built_in().model("openrouter/typesafe/jev-1.16").unwrap();
    config.api_key_env = "PATH".into();
    config.decisions = Some(Endpoint { url: format!("http://{}", listener.local_addr().unwrap()), format: Format::SystemOne });
    assert!(one.triggers.0.judge.set(DecisionModel::new(config, one.host.clone()).unwrap()).is_ok());
    let asked = Arc::new(AtomicU64::new(0));
    let count = Arc::clone(&asked);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            let body: Value = loop {
                let mut part = [0; 4096];
                let length = stream.read(&mut part).await.unwrap();
                request.extend_from_slice(&part[..length]);
                let text = String::from_utf8_lossy(&request);
                if let Some(body) = text.split_once("\r\n\r\n").and_then(|(_, body)| serde_json::from_str(body).ok()) {
                    break body;
                }
                assert!(length > 0, "cut short: {text}");
            };
            count.fetch_add(1, Ordering::SeqCst);
            let event = body["state"]["event"].as_str().unwrap();
            // As a model would that is told how long it has been there.
            let lasts = event == "lasting" && body["state"]["there_for"].as_str().unwrap() != "0s";
            if event == "slow" {
                sleep(Duration::from_secs(2)).await;
            }
            let (status, answer) = if event.contains("broken") {
                ("400 Bad Request", json!({"error": {"message": "out of order"}}))
            } else {
                let answers = body["questions"].as_object().unwrap().iter().map(|(key, question)| {
                    let yes = match key.as_str() {
                        "change" => {
                            assert_eq!(question["criteria"], json!({"true": "Unresolved request", "false": "Status update"}));
                            event.contains("change")
                        }
                        "failure" => event.contains("failure"),
                        _ => event.contains("yes") || lasts,
                    };
                    (key.clone(), json!({"noul": if yes { 0.9 } else { 0.1 }}))
                }).collect::<Map<_, _>>();
                ("200 OK", json!({"answers": answers}))
            };
            let answer = answer.to_string();
            let reply = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{answer}", answer.len());
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    asked
}

#[tokio::test]
async fn lines_that_are_surely_not_meant_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "old yes\n").unwrap();
    let mut one = one(dir.path());
    let asked = judged_by_a_mock(&one).await;
    let set = one.set(json!({"name": "list", "watch": "cat list", "only_if": "Is it?", "prompt": "Do it"})).await;
    assert!(!set.is_error, "{}", set.text);
    fs::write(&list, "old yes\nno 1\nno 2\n").unwrap();
    one.until(|_| asked.load(Ordering::SeqCst) == 2).await;
    // Each is asked about once.
    one.looks("list").await;
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    assert!(one.command("").await.contains("only if: Is it? (cutoff 0.25) · Do it") && one.command("").await.ends_with(" · 2 left out"));
    assert!(one.command("log").await.contains("left out, as a yes is 10% likely (cutoff 25%): no 1"));
    assert_eq!(panel(&mut one).unwrap(), ["• list  watching · 2 left out · Do it"]);

    fs::write(&list, "old yes\nno 1\nno 2\nno 3\nyes 4\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("there is a new line.") && text.contains("instructions:\nyes 4\n\n[3 events were left out"), "{text}");
    fs::write(&list, "yes 5\n").unwrap();
    assert!(!one.turn().await.contains("left out"));

    // Without an answer the agent is told, and why.
    fs::write(&list, "no 6\nbroken 7\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("`only_if` was not judged for 1 of 1 (") && text.contains("out of order"), "{text}");
    assert!(text.contains("instructions:\nbroken 7\n\n[1 event was left out"), "{text}");
}

#[tokio::test]
async fn inline_lua_combines_questions_about_each_new_line() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "old change\n").unwrap();
    let mut one = one(dir.path());
    let asked = judged_by_a_mock(&one).await;
    let set = one.set(json!({"name": "review", "watch": "cat list", "only_if": {
        "questions": {
            "change": {"ask": "Is this a request?", "yes": "Unresolved request", "no": "Status update"},
            "failure": "Is a check failing?"
        },
        "keep": "return scores.change >= 0.45 or scores.failure >= 0.25"
    }})).await;
    assert!(!set.is_error, "{}", set.text);
    fs::write(&list, "old change\nupdate\nnew failure\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("instructions:\nnew failure\n\n[1 event"), "{text}");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
    let log = one.command("log").await;
    assert!(log.contains("left out by Lua with {\"change\": 0.1, \"failure\": 0.1}: update"), "{log}");
    // Reading the journal back needs the lock gone, which the fixture's
    // still-running triggers hold past `drop(one)` on Windows.
    #[cfg(not(windows))]
    {
        let path = journal::beside(&dir.path().join("s.jsonl"));
        drop(one);
        let (records, all) = journal::read(&path, 30).unwrap();
        assert!(matches!(all["review"].spec.only_if, Some(OnlyIf::Lua { .. })));
        assert_eq!(records.iter().filter(|record| matches!(record.what, What::Judged { .. })).count(), 2);
    }
}

#[tokio::test]
async fn an_extension_can_override_the_filter_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "").unwrap();
    let mut one = one_without_session(dir.path());
    Arc::get_mut(&mut one.triggers.0).unwrap().settings = Settings { every: 1, sure_no: 0.05, judging: 5, judged: 3, ..Settings::default() };
    one.triggers.session_start("s", dir.path(), &one.host);
    let asked = judged_by_a_mock(&one).await;
    let set = one.set(json!({"name": "default", "watch": "cat list", "only_if": "Is it?"})).await;
    assert!(!set.is_error, "{}", set.text);
    let shown = one.command("").await;
    assert!(shown.contains("cutoff 0.05") && shown.contains("filters up to 3 in 5 s"), "{shown}");
    fs::write(&list, "no but above the default cutoff\n").unwrap();
    assert!(one.turn().await.contains("instructions:\nno but above the default cutoff"));
    one.command("delete default").await;

    let host = one.host.named("review");
    let spec = Spec {
        only_if: Some(OnlyIf::Question { ask: "Is it?".into(), yes: None, no: None, sure_no: Some(0.5) }),
        judging: Some(1),
        judged: Some(1),
        ..script(When::Watch { script: "cat list".into(), every: 1, lua: false, timeout: None, within: None }, "Review")
    };
    one.triggers.set(&host, "checks", spec).await.unwrap();
    let shown = one.command("").await;
    assert!(shown.contains("cutoff 0.5") && shown.contains("filters up to 1 in 1 s"), "{shown}");
    fs::write(&list, "no below the cutoff\nover the cap\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("more than 1 at once") && text.contains("instructions:\nover the cap\n\n[1 event"), "{text}");
    assert_eq!(asked.load(Ordering::SeqCst), 2);

    fs::write(&list, "slow\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("within 1 s") && text.contains("instructions:\nslow"), "{text}");
}

#[tokio::test]
async fn a_lua_filter_without_questions_does_not_need_a_decision_model() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    fs::write(dir.path().join("list"), "").unwrap();
    let set = one.set(json!({"name": "list", "watch": "cat list", "only_if": {"keep": "return event == 'keep'"}})).await;
    assert!(!set.is_error, "{}", set.text);
    fs::write(dir.path().join("list"), "drop\nkeep\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("instructions:\nkeep\n\n[1 event"), "{text}");

    let bad = one.set(json!({"name": "bad", "wait_for": "echo yes", "fail_for": "never: a test", "only_if": {"keep": "return )"}})).await;
    assert!(bad.is_error && bad.text.contains("`only_if.keep`"), "{}", bad.text);
    let set = one.set(json!({"name": "bad", "wait_for": "echo yes", "fail_for": "never: a test", "run": "touch ran", "only_if": {"keep": "return 1"}})).await;
    assert!(!set.is_error, "{}", set.text);
    let text = one.turn().await;
    assert!(text.contains("About the trigger `bad`") && text.contains("must return true or false"), "{text}");
    assert!(!dir.path().join("ran").exists());
}

#[tokio::test]
async fn what_waits_is_judged_only_where_it_is_new() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "").unwrap();
    let first = one(dir.path());
    let asked = judged_by_a_mock(&first).await;
    first.set(json!({"name": "list", "watch": "cat list", "only_if": "Is it?"})).await;
    // It is due, but odla ends before the agent is told.
    let due = Due { text: "yes 1".into(), seen: vec![hash("yes 1")], ..Due::new(Kind::Look, "there is a new line") };
    first.triggers.0.record(&mut first.triggers.0.now.lock().unwrap(), "list", What::Due(due)).unwrap();
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    first.close().await;
    fs::write(&list, "yes 1\nno 2\nyes 3\n").unwrap();

    // The model is set before the session, as the task starts at once.
    let mut second = one_without_session(dir.path());
    let asked = judged_by_a_mock(&second).await;
    second.triggers.session_start("s", dir.path(), &second.host);
    let text = second.turn().await;
    assert!(text.contains("there are 2 new lines") && text.contains("instructions:\nyes 1\nyes 3\n\n[1 event"), "{text}");
    assert_eq!(asked.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn an_output_is_judged_on_each_look() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    fs::write(&state, "no\n").unwrap();
    let mut one = one(dir.path());
    let asked = judged_by_a_mock(&one).await;
    one.set(json!({"name": "ci", "wait_for": "cat state 2>/dev/null || exit 1", "fail_for": "never: a test", "only_if": "Is it?"})).await;
    one.looks("ci").await;
    // Asked on each look, but written down and counted once.
    assert!(asked.load(Ordering::SeqCst) >= 2);
    assert!(one.command("").await.ends_with(" · 1 left out"));
    fs::remove_file(&state).unwrap();
    one.looks("ci").await;
    fs::write(&state, "no\n").unwrap();
    one.looks("ci").await;
    assert!(one.command("").await.ends_with(" · 2 left out"));
    fs::write(&state, "yes\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("instructions:\nyes\n\n[2 events were left out"), "{text}");
    assert_eq!(one.command("").await, "There are no triggers in this session.");
}

#[tokio::test]
async fn what_lasts_is_told_though_the_output_stays_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    judged_by_a_mock(&one).await;
    one.set(json!({"name": "api", "wait_for": "echo lasting", "fail_for": "never: a test", "only_if": "Is it down?"})).await;
    let text = one.turn().await;
    assert!(text.contains("instructions:\nlasting\n\n[1 event was left out"), "{text}");
}

#[tokio::test]
async fn one_missing_answer_does_not_tell_what_was_a_no() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    fs::write(&state, "no\n").unwrap();
    let mut one = one(dir.path());
    judged_by_a_mock(&one).await;
    one.set(json!({"name": "api", "wait_for": "cat state", "fail_for": "never: a test", "only_if": "Is it down?"})).await;
    one.looks("api").await;
    let began = Instant::now();
    fs::write(&state, "broken\n").unwrap();
    let text = one.turn().await;
    // The third look without one.
    assert!(began.elapsed() >= Duration::from_millis(2 * SECOND), "{:?}", began.elapsed());
    assert!(text.contains("`only_if` was not judged for 1 of 1 ("), "{text}");
}

#[tokio::test]
async fn with_a_decision_model_it_asks_for_a_question() {
    let dir = tempfile::tempdir().unwrap();
    let one = one(dir.path());
    assert!(!one.set(json!({"name": "free", "watch": "ls"})).await.is_error);
    judged_by_a_mock(&one).await;
    for script in ["watch", "wait_for"] {
        let set = one.set(json!({"name": "a", script: "ls"})).await;
        assert!(set.is_error && set.text.contains("add `only_if`"), "{}", set.text);
    }
    assert!(!one.set(json!({"name": "time", "at": "+1h", "prompt": "x"})).await.is_error);
    assert!(!one.set(json!({"name": "all", "watch": "ls", "only_if": "always"})).await.is_error);
    assert!(!one.command("").await.contains("only if"));
}

#[tokio::test]
async fn a_wait_for_needs_a_way_to_fail() {
    let dir = tempfile::tempdir().unwrap();
    let one = one(dir.path());
    let set = one.set(json!({"name": "ci", "wait_for": "exit 1"})).await;
    assert!(set.is_error && set.text.contains("add `fail_for`"), "{}", set.text);
    // `always` settles what success means, not whether failure is watched for.
    let set = one.set(json!({"name": "ci", "wait_for": "exit 1", "only_if": "always"})).await;
    assert!(set.is_error && set.text.contains("add `fail_for`"), "{}", set.text);
    let set = one.set(json!({"name": "ci", "wait_for": "exit 1", "fail_for": "never: it is only a test"})).await;
    assert!(!set.is_error, "{}", set.text);
    assert!(one.command("").await.contains("cannot fail: it is only a test"), "{}", one.command("").await);
    let set = one.set(json!({"name": "ci", "wait_for": "exit 1", "fail_for": "test $ODLA_WAITING -gt 999999 || exit 1", "within": 7200})).await;
    assert!(!set.is_error, "{}", set.text);
}

#[tokio::test]
async fn a_failure_check_ends_a_wait() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let set = one.set(json!({"name": "ci", "wait_for": "test -e green && echo green || exit 1", "fail_for": "test -e broken && echo broken-marker || exit 1", "prompt": "Merge it"})).await;
    assert!(!set.is_error, "{}", set.text);
    assert!(one.command("").await.contains("fails when `test -e broken && echo broken-marker || exit 1`"), "{}", one.command("").await);
    one.looks("ci").await;
    fs::write(dir.path().join("broken"), "").unwrap();
    let text = one.turn().await;
    assert!(text.contains("its failure check succeeded") && text.contains("broken-marker"), "{text}");
    assert_eq!(one.command("").await, "There are no triggers in this session.");
}

#[tokio::test]
async fn a_broken_failure_check_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let one = one(dir.path());
    let set = one.set(json!({"name": "ci", "wait_for": "exit 1", "fail_for": "echo oops; exit 3"})).await;
    assert!(set.is_error && set.text.contains("its failure check failed (exit code 3): oops"), "{}", set.text);
}

#[tokio::test]
async fn what_is_due_is_not_lost_by_a_pause() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "a\n").unwrap();
    let mut first = one(dir.path());
    first.set(json!({"name": "list", "watch": "cat list", "prompt": "Read it"})).await;
    first.set(json!({"name": "ci", "wait_for": "test -e there", "fail_for": "never: a test", "prompt": "Merge it"})).await;
    fs::write(&list, "a\nb\n").unwrap();
    let new = first.told().await;
    fs::write(dir.path().join("there"), "").unwrap();
    let ci = first.told().await;
    first.begin(&new);
    first.event(Event::Idle(Outcome::Failed("no network".into())));
    first.begin(&ci);
    first.event(Event::Idle(Outcome::Failed("no network".into())));
    first.command("pause").await;
    assert!(first.command("").await.lines().all(|line| line.contains("paused, with this due: your turn for it failed")));
    first.quiet().await;
    // Nor by closing the session meanwhile.
    first.close().await;
    let mut second = one(dir.path());
    second.quiet().await;
    second.command("resume").await;
    let text = second.turn().await + &second.turn().await;
    assert!(text.matches("your turn for it failed (no network)").count() == 2 && text.contains("Read it") && text.contains("Merge it"), "{text}");
    second.looks("list").await;
    assert!(second.command("").await.starts_with("list · ") && second.command("").await.lines().count() == 1);
}

#[tokio::test]
async fn the_limit_leaves_alone_what_is_worked_on() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    one.set(json!({"name": "once", "at": "+0s", "prompt": "Stretch"})).await;
    let text = one.told().await;
    one.begin(&text);
    let now = Timestamp::now();
    one.triggers.0.now.lock().unwrap().turns.extend([now; 3]);
    one.set(json!({"name": "other", "at": "+0s", "prompt": "Drink"})).await;
    one.until(|one| one.is_paused("other")).await;
    assert!(one.commands.try_recv().is_err());
    let list = one.command("").await;
    assert!(list.contains("is worked on") && list.contains("paused, with this due: it is "), "{list}");
    one.event(Event::Idle(Outcome::Done));
    assert!(one.command("").await.starts_with("other"));
    one.command("resume").await;
    assert!(one.turn().await.contains("Drink"));
    one.quiet().await;
}

#[tokio::test]
async fn a_watch_can_be_in_lua() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let refused = one.set(json!({"name": "x", "wait_for": "print(1)", "fail_for": "never: a test", "lua": true})).await;
    assert_eq!(refused.text, "`lua` is for `watch`");
    let broken = one.set(json!({"name": "x", "watch": "print('before') error('oops')", "lua": true})).await;
    assert!(broken.text.contains("the script failed (exit code 1): before\n") && broken.text.contains("oops"), "{}", broken.text);
    // Nothing printed is no line, and a long list is not cut, which would look like new lines.
    let script = "for i = 1, 9000 do print('line ' .. i) end for line in io.lines('list') do print(line) end";
    fs::write(dir.path().join("list"), "").unwrap();
    let empty = one.set(json!({"name": "empty", "watch": "bash('true')", "lua": true})).await;
    assert!(empty.text.contains("It prints 0 lines now"), "{}", empty.text);
    one.command("delete empty").await;
    let set = one.set(json!({"name": "list", "watch": script, "lua": true, "prompt": "Look"})).await;
    assert!(set.text.contains("It prints 9000 lines now"), "{}", set.text);
    one.looks("list").await;
    fs::write(dir.path().join("list"), "new\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("there is a new line.\n\nLook\n\n") && text.contains("instructions:\nnew\n</from>"), "{text}");
    // `os.exit(2)` is the script saying it is finished, as exit 2 is in bash.
    let over = one.set(json!({"name": "over", "watch": "print('before') os.exit(2)", "lua": true})).await;
    assert!(over.is_error && over.text.contains("the script ended (exit code 2): before"), "{}", over.text);
    let retry = one.set(json!({"name": "retry", "watch": "print('before') os.exit(1)", "lua": true})).await;
    assert!(retry.is_error && retry.text.contains("the script failed (exit code 1): before"), "{}", retry.text);
    let set = one.set(json!({"name": "pr", "watch": "if io.open('done') then print('merged') os.exit(2) else print('open') end", "lua": true, "prompt": "Look"})).await;
    assert!(!set.is_error, "{}", set.text);
    fs::write(dir.path().join("done"), "").unwrap();
    let text = one.turn().await;
    assert!(text.contains("the script ended (exit code 2)") && text.contains("merged"), "{text}");
    let list = one.command("").await;
    assert!(list.contains("list") && !list.contains("pr ·"), "{list}");
}

#[tokio::test]
async fn a_lua_script_that_takes_too_long_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(|_| None);
    for script in ["while true do end", "bash('sleep .3; touch late')"] {
        let when = When::Watch { script: script.into(), every: 1, lua: true, timeout: None, within: None };
        let bash: Arc<dyn Tool> = Arc::new(Bash::default());
        let (Look::Failed { why, .. }, _) = look(&when, None, dir.path(), &host, 0, 0, &bash).await else { panic!("{script}") };
        assert_eq!(why, "the script did not finish");
    }
    sleep(Duration::from_millis(800)).await;
    assert!(!dir.path().join("late").exists());
}

/// A `bash` that answers what it is given, in order, without a shell: what a look makes of
/// an answer can be checked without waiting for a script to run or time to pass.
struct FakeTool {
    answers: Mutex<VecDeque<ToolOutput>>,
    asked: Mutex<Vec<String>>,
}

fn answered(text: &str, code: i32) -> ToolOutput {
    ToolOutput { text: text.to_owned(), exit_code: Some(code), ..ToolOutput::ok("") }
}

#[async_trait]
impl Tool for FakeTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec { name: "bash".into(), description: String::new(), parameters: json!({}) }
    }

    async fn run(&self, arguments: Value, _ctx: &ToolCtx) -> ToolOutput {
        let command = argument(arguments.as_object().expect("arguments"), "command").to_owned();
        self.asked.lock().unwrap().push(command);
        self.answers.lock().unwrap().pop_front().expect("an answer for every look")
    }
}

#[tokio::test]
async fn a_look_reads_answers_without_a_shell() {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(|_| None);
    let fake = Arc::new(FakeTool {
        answers: Mutex::new([
            answered("not yet", 1), answered("no", 1),
            answered("bad news", 1), answered("it failed", 0),
            answered("green", 0),
            answered("a\nb\n", 0),
            answered("a\nb\nc\n", 0),
            answered("a\nb\nc\n", 0),
            answered("done", 2),
            answered("oops", 3),
            answered("broken", 3),
            ToolOutput::error("slow"),
        ].into()),
        asked: Mutex::new(Vec::new()),
    });
    let tool: Arc<dyn Tool> = fake.clone();
    let waiting = When::WaitFor { script: "check".into(), every: 1, within: None, again: false, timeout: None, fail_for: Some("failed?".into()), cant_fail: None };
    assert!(matches!(look(&waiting, None, dir.path(), &host, 30, 0, &tool).await, (Look::No(text), _) if text == "not yet"));
    let (Look::Failed { why, text }, _) = look(&waiting, None, dir.path(), &host, 30, 0, &tool).await else { panic!("a failure check that succeeds") };
    assert_eq!((why.as_str(), text.as_str()), ("its failure check succeeded", "it failed"));
    let (Look::Yes(due, _), _) = look(&waiting, None, dir.path(), &host, 30, 0, &tool).await else { panic!("what was waited for") };
    assert_eq!((due.why.as_str(), due.text.as_str()), ("it is there (exit code 0)", "green"));

    let watching = When::Watch { script: "list".into(), every: 1, lua: false, timeout: None, within: None };
    let (Look::First(first), _) = look(&watching, None, dir.path(), &host, 30, 0, &tool).await else { panic!("the first look") };
    assert_eq!(first.len(), 2);
    let (Look::Yes(due, new), _) = look(&watching, Some(&first), dir.path(), &host, 30, 0, &tool).await else { panic!("a new line") };
    assert_eq!(new, ["c"]);
    let mut known = first.clone();
    known.extend(due.seen.iter().copied());
    assert!(matches!(look(&watching, Some(&known), dir.path(), &host, 30, 0, &tool).await, (Look::No(text), _) if text.is_empty()));
    let (Look::Over { why, .. }, _) = look(&watching, Some(&known), dir.path(), &host, 30, 0, &tool).await else { panic!("exit code 2") };
    assert!(why.contains("exit code 2"), "{why}");
    let (Look::Over { why, .. }, _) = look(&watching, Some(&known), dir.path(), &host, 30, 0, &tool).await else { panic!("exit code 3") };
    assert!(why.contains("exit code 3"), "{why}");
    let (Look::Failed { why, .. }, _) = look(&waiting, None, dir.path(), &host, 30, 0, &tool).await else { panic!("waiting, exit code 3") };
    assert!(why.contains("exit code 3"), "{why}");
    let (Look::Failed { why, .. }, _) = look(&watching, Some(&known), dir.path(), &host, 30, 0, &tool).await else { panic!("no answer") };
    assert_eq!(why, "the script did not finish");
    assert_eq!(*fake.asked.lock().unwrap(), ["check", "failed?", "check", "failed?", "check", "list", "list", "list", "list", "list", "check", "list"]);
}

#[tokio::test]
async fn a_failure_check_sees_how_long_it_has_waited() {
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(|_| None);
    let when = When::WaitFor {
        script: "exit 1".into(), every: 1, within: Some(7200), again: false, timeout: None,
        fail_for: Some("test $ODLA_WAITING -gt 50 && echo stale || exit 1".into()), cant_fail: None,
    };
    let bash: Arc<dyn Tool> = Arc::new(Bash::default());
    assert!(matches!(look(&when, None, dir.path(), &host, 30, 0, &bash).await, (Look::No(_), _)));
    let (Look::Failed { why, text }, _) = look(&when, None, dir.path(), &host, 30, 100, &bash).await else { panic!("a wait that has gone stale") };
    assert_eq!((why.as_str(), text.as_str()), ("its failure check succeeded", "stale"));
}

fn script(when: When, prompt: &str) -> Spec {
    Spec { when, allow: None, only_if: None, judging: None, judged: None, prompt: Some(prompt.into()), run: None, panel: None, quiet: false, claim: None }
}

#[tokio::test]
async fn another_extension_can_set_triggers() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "a\n").unwrap();
    let watch = script(When::Watch { script: "cat list".into(), every: 1, lua: false, timeout: None, within: None }, "Read it");
    let first = one(dir.path());
    let other = first.host.named("other");
    let outset = first.triggers.set(&other, "my list", watch.clone()).await.unwrap().unwrap();
    assert_eq!(outset, Outset { replaced: false, known: Some(1), found: String::new(), next: None });
    first.set(json!({"name": "my list", "at": "+1h", "prompt": "Stretch"})).await;
    let names = |one: &One| one.triggers.list().into_iter().map(|info| info.name).collect::<Vec<_>>();
    assert_eq!(names(&first), ["my-list", "other:my-list"]);
    first.close().await;

    // The same again, as at each start, does not take what came meanwhile for known.
    fs::write(&list, "a\nb\n").unwrap();
    // Another process may have the journal open for a moment, as one just being started.
    let held = fs::File::open(dir.path().join("s.triggers")).unwrap();
    held.lock().unwrap();
    let mut second = one(dir.path());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        drop(held);
    });
    let other = second.host.named("other");
    assert_eq!(second.triggers.set(&other, "my list", watch.clone()).await.unwrap(), None);
    // It knows when the turn is over, and waits again.
    let text = second.turn().await;
    assert!(text.contains("The trigger `other:my-list` fired: there is a new line.\n\nRead it"), "{text}");
    let info = second.triggers.list().pop().unwrap();
    assert_eq!(info.name, "other:my-list");
    assert_eq!(info.spec, watch);
    assert_eq!(info.phase, Phase::Waiting);
    assert!(info.looked.is_some_and(|(_, got)| got.is_empty()));
    second.command("pause other:my-list").await;
    assert_eq!(second.triggers.set(&other, "my list", watch.clone()).await.unwrap(), None);
    assert_eq!(second.triggers.list()[1].phase, Phase::Paused);
    assert!(second.triggers.list()[1].looked.is_none());
    // Another one replaces it.
    let outset = second.triggers.set(&other, "my list", Spec { prompt: Some("Look".into()), ..watch }).await.unwrap().unwrap();
    assert_eq!(outset, Outset { replaced: true, known: Some(2), found: String::new(), next: None });
    assert_eq!(second.triggers.list()[1].phase, Phase::Waiting);

    // Only its own, and also when it is gone.
    second.triggers.remove(&second.host.named("third"), "my list").unwrap();
    assert_eq!(names(&second).len(), 2);
    for _ in 0..2 {
        second.triggers.remove(&other, "my list").unwrap();
        assert_eq!(names(&second), ["my-list"]);
    }
}

#[tokio::test]
async fn an_extension_can_see_what_a_trigger_found() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let other = one.host.named("other");
    let status = dir.path().join("status");
    fs::write(&status, "initial check\n").unwrap();
    let wait = script(When::WaitFor { script: "cat status; exit 1".into(), every: 1, within: None, again: false, timeout: None, fail_for: None, cant_fail: None }, "Review");
    let outset = one.triggers.set(&other, "review", wait).await.unwrap().unwrap();
    assert!(!outset.replaced && outset.known.is_none() && outset.next.is_none());
    assert!(outset.found.contains("\ninitial check\n"), "{}", outset.found);

    let looked = |one: &One| one.triggers.list().into_iter().find(|info| info.name == "other:review").unwrap().looked;
    one.until(|one| looked(one).is_some_and(|(_, got)| got == "initial check")).await;
    let (first, _) = looked(&one).unwrap();
    fs::write(&status, "still checking\nwaiting for review\n").unwrap();
    one.until(|one| looked(one).is_some_and(|(_, got)| got == "waiting for review")).await;
    assert!(looked(&one).unwrap().0 > first);

    let next = Timestamp::now() + HOUR;
    let at = script(When::At(Schedule::Once(next)), "Stretch");
    let outset = one.triggers.set(&other, "stretch", at).await.unwrap().unwrap();
    assert_eq!(outset, Outset { replaced: false, known: None, found: String::new(), next: Some(next) });
}

#[tokio::test]
async fn another_extension_is_told_what_is_wrong() {
    let dir = tempfile::tempdir().unwrap();
    let one = one(dir.path());
    let other = one.host.named("other");
    let at = |schedule| When::At(schedule);
    let wait = |script: &str, every, within| When::WaitFor { script: script.into(), every, within, again: false, timeout: None, fail_for: None, cant_fail: None };
    let cron = || at(Schedule::Cron("0 9 * * *".into()));
    for (spec, why) in [
        (script(at(Schedule::Cron("often".into())), "x"), "never comes"),
        (script(at(Schedule::Zoned { cron: "0 9 * * *".into(), tz: "Rome".into() }), "x"), "never comes"),
        (script(at(Schedule::Once("2020-01-01T00:00:00Z".parse().unwrap())), "x"), "is over"),
        (Spec { prompt: None, ..script(cron(), "") }, "say what to do"),
        (Spec { run: Some("true".into()), ..script(cron(), "x") }, "only one of"),
        (Spec { only_if: Some("Is it?".into()), ..script(cron(), "x") }, "`at` has none"),
        (script(wait("exit 1", 0, None), "x"), "`every` has to be"),
        (script(wait("exit 1", 1, Some(u64::MAX)), "x"), "`within` has to be"),
        (script(When::Watch { script: "ls".into(), every: 1, lua: false, timeout: Some(0), within: None }, "x"), "`timeout` has to be"),
        (script(When::WaitFor { script: "ls".into(), every: 1, within: None, again: false, timeout: Some(LOOK_MAX + 1), fail_for: None, cant_fail: None }, "x"), "`timeout` has to be"),
        (script(wait("echo oops; exit 3", 1, None), "x"), "(exit code 3): oops"),
    ] {
        let error = one.triggers.set(&other, "it", spec).await.unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
    }
    assert!(one.triggers.set(&other, " ", script(cron(), "x")).await.is_err());
    assert!(one.triggers.list().is_empty());
}

#[tokio::test]
async fn one_is_not_set_in_a_session_opened_meanwhile() {
    let dir = tempfile::tempdir().unwrap();
    let one = one(dir.path());
    let other = one.host.named("other");
    let slow = script(When::Watch { script: "touch begun; until [ -e go ]; do sleep .01; done".into(), every: 1, lua: false, timeout: None, within: None }, "x");
    let leave = async {
        while !dir.path().join("begun").exists() {
            sleep(Duration::from_millis(5)).await;
        }
        one.triggers.0.now.lock().unwrap().path = dir.path().join("t.triggers");
        fs::write(dir.path().join("go"), "").unwrap();
    };
    let (set, ()) = tokio::join!(one.triggers.set(&other, "it", slow), leave);
    assert!(set.unwrap_err().to_string().contains("was left"));
    assert!(one.triggers.list().is_empty());
}

/// The panels there are now, by key, as plain text.
fn shown(one: &One) -> BTreeMap<String, String> {
    one.triggers.0.shown.lock().unwrap().iter().map(|(key, view)| (key.clone(), view.plain())).collect()
}

fn user_goes_on(one: &One) {
    one.event(user_prompt());
    one.event(Event::Idle(Outcome::Done));
}

#[tokio::test]
async fn a_panel_follows_the_looks_and_stays_with_the_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let status = dir.path().join("status");
    fs::write(&status, "lint 1").unwrap();
    let mut first = one(dir.path());
    let code = r#"
        state.looks = (state.looks or 0) + 1
        if phase == "failed" then return {banner = "bad", title = "CI failed", text = output} end
        if phase == "there" then return {banner = "good", title = "CI passed", text = state.looks > 1 and output or "?"} end
        return "now " .. output
    "#;
    let ci = json!({"name": "ci", "wait_for": "cat status; grep -q ok status", "fail_for": "grep bad status", "panel": code, "prompt": "Merge it"});
    let set = first.set(ci.clone()).await;
    assert!(!set.is_error, "{}", set.text);
    first.until(|one| shown(one).get("ci").is_some_and(|text| text == "• ci  waiting\nnow lint 1")).await;
    // All that is printed gets there, not only what is new or last.
    fs::write(&status, "lint 1\ntest 2").unwrap();
    first.until(|one| shown(one)["ci"].ends_with("now lint 1\ntest 2")).await;
    fs::write(&status, "ok").unwrap();
    let text = first.told().await;
    assert_eq!(shown(&first)["ci"], "• ci  is worked on\nCI passed\nok");
    first.begin(&text);
    first.event(Event::Idle(Outcome::Done));
    assert_eq!(first.command("").await, "There are no triggers in this session.");
    assert!(shown(&first)["ci"].contains("  ended ") && shown(&first)["ci"].ends_with("\nCI passed\nok"));
    first.close().await;

    // Also after odla slept or was closed, until the user goes on.
    let mut two = one(dir.path());
    two.until(|one| shown(one).get("ci").is_some_and(|text| text.ends_with("\nCI passed\nok"))).await;
    user_goes_on(&two);
    assert!(shown(&two).is_empty());

    fs::write(&status, "lint").unwrap();
    two.set(ci).await;
    fs::write(&status, "bad").unwrap();
    two.turn().await;
    assert!(shown(&two)["ci"].ends_with("\nCI failed\nbad"), "{:?}", shown(&two));
    assert_eq!(two.command("delete ci").await, "Deleted.");
    assert!(shown(&two).is_empty());
}


#[tokio::test]
async fn the_end_is_shown_without_a_panel_too() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    for (wait, fail, end) in [
        ("echo 5 checks", "exit 1", json!({"banner": "good", "title": "x: it is there", "text": "5 checks"})),
        ("echo 5 checks", "never: a test", json!({"banner": "accent", "title": "x: it is there", "text": "5 checks"})),
        ("exit 1", "echo lint", json!({"banner": "bad", "title": "x: its failure check succeeded", "text": "lint"})),
    ] {
        one.command("delete x").await;
        // The first look must not fail yet.
        fs::write(dir.path().join("wait"), "").unwrap();
        let fail = if fail.starts_with("never") { fail.to_owned() } else { format!("[ -e wait ] && exit 1; {fail}") };
        let set = one.set(json!({"name": "x", "wait_for": format!("[ -e wait ] && exit 1; {wait}"), "fail_for": fail})).await;
        assert!(!set.is_error, "{}", set.text);
        assert_eq!(shown(&one)[""].lines().count(), 1);
        fs::remove_file(dir.path().join("wait")).unwrap();
        one.turn().await;
        assert_eq!(one.triggers.0.now.lock().unwrap().all.left["x"].1, end);
        assert!(!shown(&one).contains_key(""));
    }
}

#[tokio::test]
async fn a_quiet_one_only_shows() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "a\n").unwrap();
    let mut one = one(dir.path());
    let set = one.set(json!({"name": "list", "watch": "cat list", "quiet": true, "panel": "return output"})).await;
    assert!(set.text.contains("you are not told"), "{}", set.text);
    fs::write(&list, "a\nb\n").unwrap();
    one.until(|one| shown(one).get("list").is_some_and(|text| text.ends_with("a\nb"))).await;
    // Looks that fail show, and the last view stays.
    fs::remove_file(&list).unwrap();
    one.until(|one| shown(one)["list"].contains("the script failed") && shown(one)["list"].ends_with("a\nb")).await;
    one.quiet().await;
    fs::write(&list, "c").unwrap();
    one.until(|one| shown(one)["list"] == "• list  watching\nc").await;
    assert!(one.command("run list").await.contains("nothing to do"));
    one.command("delete list").await;
    assert!(shown(&one).is_empty());

    one.set(json!({"name": "ci", "wait_for": "test -e done", "fail_for": "never: a test", "quiet": true})).await;
    fs::write(dir.path().join("done"), "").unwrap();
    one.until(|one| shown(one).get("ci").is_some_and(|text| text.contains("ended"))).await;
    one.quiet().await;
    assert_eq!(one.command("").await, "There are no triggers in this session.");
}

#[tokio::test]
async fn a_panel_that_breaks_is_named_and_does_not_stop_the_trigger() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let bad = one.set(json!({"name": "ci", "wait_for": "exit 1", "fail_for": "never: a test", "panel": "return ("})).await;
    assert!(bad.is_error && bad.text.contains("`panel`"), "{}", bad.text);
    let set = one.set(json!({"name": "ci", "wait_for": "cat status; test -e there", "fail_for": "never: a test", "panel": "if output == 'odd' then error('no idea') end return output"})).await;
    assert!(!set.is_error, "{}", set.text);
    fs::write(dir.path().join("status"), "odd").unwrap();
    one.until(|one| shown(one).get("").is_some_and(|text| text.contains("its `panel` failed: ") && text.contains("no idea"))).await;
    fs::write(dir.path().join("there"), "").unwrap();
    let text = one.turn().await;
    assert!(text.contains("[The user sees less than you meant, as its `panel` failed"), "{text}");
    assert!(shown(&one)["ci"].ends_with("ci: it is there\nodd"));
}

#[tokio::test]
async fn a_panel_runs_as_a_script_with_the_session_tools() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("status"), "ok").unwrap();
    let mut one = one(dir.path());
    one.host.set_script_tools(crate::tools::builtin(false));
    let code = r#"
        assert(io and os and load and package and json and inspect and parallel and workspace)
        local text = read("status")
        local out = bash("printf hi").output
        write("written", "yes")
        state.looks = (state.looks or 0) + 1
        return {line = {"got ", text, " ", out, " ", tostring(state.looks)}}
    "#;
    let set = one.set(json!({"name": "ci", "wait_for": "exit 1", "fail_for": "never: a test", "prompt": "x", "panel": code})).await;
    assert!(!set.is_error, "{}", set.text);
    one.until(|one| shown(one).get("ci").is_some_and(|text| text.ends_with("got ok hi 1"))).await;
    assert_eq!(fs::read_to_string(dir.path().join("written")).unwrap(), "yes");
    one.until(|one| shown(one).get("ci").is_some_and(|text| text.ends_with("got ok hi 2"))).await;
    one.command("delete ci").await;
}

#[tokio::test]
async fn a_panel_keeps_its_view_valid_and_its_state_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    for (name, panel, says) in [
        ("badview", "return {txet = 'a'}", "a part of a view"),
        ("bigstate", "state.x = ('x'):rep(20000) return 'x'", "16 KB"),
        ("nostate", "state = nil return 'x'", "`state` has to stay a table"),
    ] {
        let set = one.set(json!({"name": name, "wait_for": "exit 1", "fail_for": "never: a test", "prompt": "x", "panel": panel})).await;
        assert!(!set.is_error, "{}", set.text);
        one.until(|one| shown(one).values().any(|text| text.contains("its `panel` failed: ") && text.contains(says))).await;
        one.command(&format!("delete {name}")).await;
    }
}

#[tokio::test]
async fn a_panel_can_give_its_view_with_panel() {
    let dir = tempfile::tempdir().unwrap();
    let mut tools = crate::tools::builtin(false);
    tools.push(Arc::new(crate::tools::Ui));
    let mut one = one(dir.path());
    one.host.set_script_tools(tools);
    let set = one.set(json!({"name": "board", "wait_for": "exit 1", "fail_for": "never: a test", "prompt": "x",
        "panel": "assert(type(dialog) == 'function' and type(panel) == 'function') panel('board', {fields = {{'Status', 'ok'}}})"})).await;
    assert!(!set.is_error, "{}", set.text);
    one.until(|one| shown(one).get("board").is_some_and(|text| text.contains("Status") && text.contains("ok"))).await;
    one.command("delete board").await;
}

#[tokio::test]
async fn a_panel_script_can_open_a_dialog() {
    let dir = tempfile::tempdir().unwrap();
    let mut tools = crate::tools::builtin(false);
    tools.push(Arc::new(crate::tools::Ui));
    let mut one = one(dir.path());
    one.host.set_script_tools(tools);
    let mut events = std::mem::replace(&mut one.events, mpsc::unbounded_channel().1);
    let code = r#"
        local board = dialog("Board")
        board.show("your board")
        local key = board.next()
        board.close()
        return {line = {"pressed ", tostring(key)}}
    "#;
    let set = one.set(json!({"name": "board", "wait_for": "exit 1", "fail_for": "never: a test", "prompt": "x", "panel": code})).await;
    assert!(!set.is_error, "{}", set.text);
    let shown_dialog = loop {
        match timeout(Duration::from_secs(8), events.recv()).await.expect("no dialog").unwrap() {
            Event::Dialog { id, step: Step::Open } => one.host.dialog_input(id, Input::Resize(Area { width: 80, height: 24 })),
            Event::Dialog { id, step: Step::Show(view) } => {
                let shown = view.plain();
                one.host.dialog_input(id, Input::Key(Key::Char('q').into()));
                break shown;
            }
            _ => {}
        }
    };
    assert!(shown_dialog.contains("Board") && shown_dialog.contains("your board"), "{shown_dialog}");
    one.until(|one| shown(one).get("board").is_some_and(|text| text.ends_with("pressed q"))).await;
    one.command("delete board").await;
}

#[tokio::test]
async fn what_the_filter_leaves_out_does_not_look_like_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let status = dir.path().join("status");
    fs::write(&status, "drop").unwrap();
    one.set(json!({"name": "ci", "wait_for": "cat status", "fail_for": "never: a test", "only_if": {"keep": "return event == 'keep'"}, "panel": "return phase .. ' ' .. output"})).await;
    one.until(|one| shown(one).get("ci").is_some_and(|text| text.ends_with("\nwaiting drop"))).await;
    fs::write(&status, "keep").unwrap();
    one.turn().await;
    assert!(shown(&one)["ci"].ends_with("\nthere keep"));
}

#[tokio::test]
async fn a_watch_that_its_script_ends_shows_how() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    for (panel, end) in [(Value::Null, "build: the script ended (exit code 2)\na"), ("return phase .. ', ' .. why".into(), "there, the script ended (exit code 2)")] {
        fs::write(dir.path().join("list"), "a").unwrap();
        let set = one.set(json!({"name": "build", "watch": "cat list; [ ! -e done ] || exit 2", "panel": panel})).await;
        assert!(!set.is_error, "{}", set.text);
        fs::write(dir.path().join("done"), "").unwrap();
        one.turn().await;
        assert!(shown(&one)["build"].ends_with(end), "{:?}", shown(&one));
        fs::remove_file(dir.path().join("done")).unwrap();
    }
}

const MINE: &str = "return event.user == 'me'";

/// Answers the next dialog with `key`, or as where nobody is there. Returns what it showed.
async fn answer(host: Host, events: &mut UnboundedReceiver<Event>, key: Option<char>) -> String {
    loop {
        match timeout(Duration::from_secs(8), events.recv()).await.expect("no dialog").unwrap() {
            Event::Dialog { id, step: Step::Open } => {
                if key.is_none() {
                    host.dialog_input(id, Input::Closed);
                    return String::new();
                }
                host.dialog_input(id, Input::Resize(Area { width: 80, height: 24 }));
            }
            Event::Dialog { id, step: Step::Show(view) } => {
                host.dialog_input(id, Input::Key(Key::Char(key.unwrap()).into()));
                return view.plain();
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn only_what_is_allowed_reaches_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list");
    fs::write(&list, "").unwrap();
    let mut one = one(dir.path());
    for (arguments, error) in [
        (json!({"wait_for": "exit 1", "fail_for": "never: a test", "allow": MINE}), "`allow` is for `watch`"),
        (json!({"watch": "cat list", "allow": "return ("}), "`allow`: "),
        (json!({"watch": "cat list", "allow": MINE, "quiet": true, "panel": "return {}"}), "leave out `allow`"),
        (json!({"watch": "echo secret; exit 1", "allow": MINE}), WITHHELD),
    ] {
        let mut arguments = arguments;
        arguments["name"] = "x".into();
        let set = one.set(arguments).await;
        assert!(set.is_error && set.text.contains(error) && !set.text.contains("secret"), "{}", set.text);
    }
    let script = "cat list; test ! -e broken";
    let set = one.set(json!({"name": "slack", "watch": script, "allow": MINE, "prompt": "Do it"})).await;
    assert!(!set.is_error, "{}", set.text);

    // Neither those of others nor what cannot be judged, and it does not say so to the agent.
    fs::write(&list, "{\"user\":\"you\",\"text\":\"secret\"}\nsecret\n").unwrap();
    one.until(|one| one.triggers.0.now.lock().unwrap().all["slack"].refused == 2).await;
    one.looks("slack").await;
    let shown = one.command("").await;
    assert!(shown.contains("allows only: `return event.user == 'me'`") && shown.contains("2 refused by `allow`"), "{shown}");
    let log = one.command("log").await;
    assert!(log.contains("2 refused by `allow`, as it failed: a line is not a JSON object"), "{log}");
    fs::write(&list, "{\"user\":\"you\",\"text\":\"secret\"}\nsecret\n{\"user\":\"me\",\"text\":\"go\"}\n{\"user\":\"you\",\"text\":\"secret 2\"}\n").unwrap();
    let text = one.turn().await;
    assert!(text.contains("there is a new line.\n\nDo it") && text.contains("{\"user\":\"me\",\"text\":\"go\"}\n</from>"), "{text}");
    assert!(!text.contains("secret") && !text.contains("left out"), "{text}");

    // Nor by a script that fails.
    fs::write(dir.path().join("broken"), "").unwrap();
    let text = one.turn().await;
    assert!(text.contains("3 times in a row") && text.contains(WITHHELD) && !text.contains("secret"), "{text}");
    assert!(!one.command("").await.contains("secret"));
    let journal = one.triggers.0.now.lock().unwrap().journal.as_ref().unwrap().text();
    assert!(journal.contains("slack") && !journal.contains("secret"), "{journal}");
}

#[tokio::test]
async fn the_user_is_asked_before_others_may_reach_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("list"), "").unwrap();
    let mut one = one(dir.path());
    let mut events = std::mem::replace(&mut one.events, mpsc::unbounded_channel().1);
    let host = one.host.clone();
    let set = |rest: Value| {
        let mut arguments = json!({"name": "slack", "watch": "cat list", "allow": MINE, "prompt": "Do it"});
        arguments.as_object_mut().unwrap().extend(rest.as_object().unwrap().clone());
        async { timeout(Duration::from_secs(8), one.set(arguments)).await.expect("it still asks") }
    };
    // A new one, and what does not change who is heard, need no answer.
    assert!(!set(json!({})).await.is_error);
    assert!(!set(json!({"prompt": "Do that", "every": 2})).await.is_error);
    let allowed = || one.triggers.list()[0].spec.allow.clone();

    for (change, key, says) in [
        (json!({"allow": "return true"}), Some('n'), "Would allow\nreturn true"),
        (json!({"allow": null}), Some('n'), "Would allow\nEverything"),
        // The script says who each line is from.
        (json!({"watch": "echo"}), Some('n'), "Would be\necho"),
        (json!({"allow": "return true"}), None, ""),
    ] {
        let (set, view) = tokio::join!(set(change), answer(host.clone(), &mut events, key));
        assert!(set.is_error && set.text.contains("did not agree"), "{}", set.text);
        assert!(view.contains(says), "{view}");
        assert_eq!(allowed().as_deref(), Some(MINE));
    }
    let ctx = ToolCtx { cwd: dir.path().into(), env: Default::default(), cancel: CancellationToken::new(), whole: false, printed: Default::default() };
    let delete = Delete(Arc::clone(&one.triggers.0), host.clone());
    let (deleted, _) = tokio::join!(delete.run(json!({"name": "slack"}), &ctx), answer(host.clone(), &mut events, Some('n')));
    assert!(deleted.is_error && allowed().is_some());

    let (changed, _) = tokio::join!(set(json!({"allow": null})), answer(host.clone(), &mut events, Some('y')));
    assert!(!changed.is_error, "{}", changed.text);
    assert_eq!(allowed(), None);
    // Without a rule there is nothing to ask about.
    assert_eq!(delete.run(json!({"name": "slack"}), &ctx).await, ToolOutput::ok("Deleted"));
}
