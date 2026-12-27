use std::fs;

use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::time::timeout;

use super::*;
use crate::agent::Command;
use crate::view::{Block, Content};

struct One {
    triggers: Triggers,
    host: Host,
    commands: UnboundedReceiver<Command>,
    // The host has only weak links to these.
    _links: (mpsc::UnboundedSender<Command>, mpsc::UnboundedSender<Event>),
    events: UnboundedReceiver<Event>,
    dir: PathBuf,
}

/// An odle with the session `s` in `dir`.
fn one(dir: &Path) -> One {
    let (command_tx, commands) = mpsc::unbounded_channel();
    let (event_tx, events) = mpsc::unbounded_channel();
    let host = Host::new(|_| None).named(NAME);
    host.attach(&command_tx, &event_tx, "s", &dir.join("s.jsonl"));
    let triggers = Triggers(State::new(Settings { every: 1, limit: 3, ..Settings::default() }));
    triggers.session_start("s", dir, &host);
    One { triggers, host, commands, _links: (command_tx, event_tx), events, dir: dir.into() }
}

impl One {
    async fn set(&self, arguments: Value) -> ToolOutput {
        let ctx = ToolCtx { cwd: self.dir.clone(), env: Default::default(), cancel: CancellationToken::new(), whole: false };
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

    async fn quiet(&mut self) {
        let came = timeout(Duration::from_millis(1600), self.commands.recv()).await;
        assert!(came.is_err(), "{came:?}");
    }

    async fn close(self) {
        self.host.close().await;
        // Another odle would be another process, and this one gone.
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
    let set = one.set(json!({"name": "ci", "wait_for": "test -e there && echo green || exit 1", "prompt": "Merge it"})).await;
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
    one.set(json!({"name": "never", "wait_for": "exit 1", "within": 1})).await;
    assert!(one.turn().await.contains("gave up, as nothing came within 1 s"));
    let bad = one.set(json!({"name": "bad", "wait_for": "echo oops; exit 3"})).await;
    assert!(bad.is_error && bad.text.contains("(exit code 3): oops"), "{}", bad.text);
    fs::write(dir.path().join("fine"), "").unwrap();
    one.set(json!({"name": "bad", "wait_for": "test -e fine && exit 1; echo oops; exit 3"})).await;
    fs::remove_file(dir.path().join("fine")).unwrap();
    let text = one.turn().await;
    assert!(text.contains("the script failed (exit code 3)") && text.contains("oops"), "{text}");
    assert_eq!(one.command("").await, "There are no triggers in this session.");
}

#[tokio::test]
async fn the_first_look_shows_what_was_printed() {
    let dir = tempfile::tempdir().unwrap();
    let mut one = one(dir.path());
    let set = one.set(json!({"name": "ci", "wait_for": "echo not logged in >&2; exit 1"})).await;
    assert!(!set.is_error && set.text.contains("not there yet") && set.text.contains("\nnot logged in\n"), "{}", set.text);
    one.quiet().await;
    let list = one.command("").await;
    assert!(list.contains(" · looked ") && list.ends_with(": not logged in"), "{list}");
    let set = one.set(json!({"name": "slow", "wait_for": "sleep 30; exit 1"})).await;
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

    // It is not forgotten when odle ends meanwhile.
    let mut second = one(dir.path());
    let text = second.turn().await;
    assert!(text.contains("your turn for it failed (no network)") && text.contains("Read it"), "{text}");
    second.quiet().await;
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
    one.set(json!({"name": "full", "wait_for": "test -e there", "again": true})).await;
    one.turn().await;
    one.quiet().await;
    fs::remove_file(&there).unwrap();
    sleep(Duration::from_millis(1500)).await;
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
    sleep(Duration::from_secs(2)).await;
    one.quiet().await;
    fs::write(&list, "a\n").unwrap();
    one.quiet().await;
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
    second.triggers.session_start("replaced", dir.path(), &second.host);
    let notes = std::iter::from_fn(|| second.events.try_recv().ok()).filter(|event| matches!(event, Event::Note(_)));
    assert_eq!(notes.count(), 1);
    assert!(second.command("").await.contains("and runs them") && second.command("run list").await.contains("Another odle"));
    assert!(second.set(json!({"name": "x", "at": "+1s", "prompt": "y"})).await.is_error);
    assert!(second.commands.try_recv().is_err());

    first.close().await;
    sleep(Duration::from_millis(1500)).await;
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
    assert!(rest.contains("odle ended while") && !text.contains("odle ended while"), "{rest}");
    third.quiet().await;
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
    one.triggers.session_start("s", dir.path(), &one.host);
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
    one.quiet().await;
    assert_eq!(fs::read_to_string(dir.path().join("got")).unwrap(), "b");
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
    one.set(json!({"name": "loop", "watch": "date +%s%N"})).await;
    for _ in 0..3 {
        one.turn().await;
    }
    one.quiet().await;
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

#[test]
fn mistakes_in_the_arguments_are_named() {
    for (arguments, said) in [
        (json!({"name": "a"}), "give one of"),
        (json!({"name": "a", "at": "+1m", "watch": "ls"}), "give one of"),
        (json!({"name": "a", "at": "+1m"}), "say what to do"),
        (json!({"name": "a", "at": "+1m", "prompt": "x", "every": 5}), "cron"),
        (json!({"name": "a", "watch": "ls", "within": 5}), "are for `wait_for`"),
        (json!({"name": "a", "watch": "ls", "prompt": "x", "run": "y"}), "only one of"),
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
    one.set(json!({"name": "ci", "wait_for": "cat state; test -e there", "prompt": "Merge\n  it"})).await;
    one.set(json!({"name": "new", "watch": "cat list || true"})).await;
    fs::write(dir.path().join("state"), "2 of 5").unwrap();
    sleep(Duration::from_millis(1600)).await;
    assert_eq!(panel(&mut one).unwrap(), ["• ci  waiting · 2 of 5 · Merge it", "• new  watching · cat list || true"]);
    sleep(Duration::from_millis(1600)).await;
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
