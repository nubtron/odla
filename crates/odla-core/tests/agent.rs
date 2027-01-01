//! The loop against a scripted model.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;
use odla_core::agent::{Agent, CallKind, Command, CompactionModel, Config, Event, Outcome, PromptKind, Why};
use odla_core::decision::DecisionModel;
use odla_core::dialog::{Area, Choices, Input, Key, MouseButton, MouseKind, Shown, Step as DialogStep};
use odla_core::extension::{CommandSpec, Decision, Extension, Host, ModelCall, RunningCall, SessionState, ShownReply, woken};
use odla_core::message::{AssistantContent, AssistantMessage, Message, ToolCall, UserContent};
use odla_core::model::{Delta, Effort, ModelClient, ModelError, Pricing, ReplyTime, Request, Retry, Turn, Usage};
use odla_core::session::{self, Session};
use odla_core::tools::{self, ToolMode};
use odla_core::view::View;

enum Step {
    Say(&'static str),
    Message(Vec<AssistantContent>),
    Call(&'static str, serde_json::Value),
    Calls(Vec<(&'static str, serde_json::Value)>),
    Fail(Retry),
    /// Fails before any reply began, so it may be tried again quickly.
    Quick,
    /// The provider has too much to do, and may ask to wait so many seconds.
    Busy(Option<u64>),
    Overflow,
    /// An empty reply that took this many tokens.
    Empty(u64),
    /// Say this, and report this many tokens of context.
    Fill(&'static str, u64),
    Hang,
    Wait(Arc<tokio::sync::Notify>),
}

struct Script {
    window: u64,
    cache: Option<Duration>,
    steps: Mutex<VecDeque<Step>>,
    requests: Mutex<Vec<Request>>,
}

impl Script {
    fn new(window: u64, steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self { window, cache: None, steps: Mutex::new(steps.into()), requests: Mutex::default() })
    }
}

#[async_trait]
impl ModelClient for Script {
    fn name(&self) -> &str {
        "test/script"
    }

    fn context_window(&self) -> Option<u64> {
        Some(self.window)
    }

    fn price(&self) -> Option<Pricing> {
        Some(Pricing::new(2.0, 10.0))
    }

    fn cache_lifetime(&self) -> Option<Duration> {
        self.cache
    }

    async fn stream(&self, request: Request, on: &mut (dyn FnMut(Delta) + Send)) -> Result<Turn, ModelError> {
        self.requests.lock().unwrap().push(request);
        let step = self.steps.lock().unwrap().pop_front().expect("an unscripted call");
        let mut usage = Usage::new();
        let content = match step {
            Step::Say(text) => {
                on(Delta::Text(text.into()));
                AssistantContent::text(text)
            }
            Step::Message(parts) => {
                for part in &parts {
                    if let AssistantContent::Text(text) = part {
                        on(Delta::Text(text.text.clone()));
                    }
                }
                let message = Message::Assistant(AssistantMessage::new(parts));
                return Ok(Turn { message, usage, time: ReplyTime::Streamed(Duration::ZERO), truncated: false });
            }
            Step::Call(name, arguments) => {
                let function = rig_core::message::ToolFunction::new(name.try_into().unwrap(), arguments);
                AssistantContent::ToolCall(ToolCall::from_wire("call_1", function))
            }
            Step::Calls(calls) => {
                let calls = calls.into_iter().zip(1..).map(|((name, arguments), at)| {
                    let function = rig_core::message::ToolFunction::new(name.try_into().unwrap(), arguments);
                    AssistantContent::ToolCall(ToolCall::from_wire(format!("call_{at}"), function))
                });
                let message = Message::Assistant(AssistantMessage::new(calls.collect()));
                return Ok(Turn { message, usage, time: ReplyTime::Streamed(Duration::ZERO), truncated: false });
            }
            Step::Fail(retry) => return Err(ModelError { retry, ..ModelError::fatal("boom") }),
            Step::Quick => return Err(ModelError { retry: Retry::Soon, quick: true, ..ModelError::fatal("boom") }),
            Step::Busy(wait) => {
                return Err(ModelError { retry: Retry::Busy, wait: wait.map(Duration::from_secs), ..ModelError::fatal("busy") });
            }
            Step::Overflow => return Err(ModelError { overflow: true, ..ModelError::fatal("too long") }),
            Step::Empty(tokens) => {
                let usage = Some(Box::new(usage.input_tokens(tokens)));
                return Err(ModelError { retry: Retry::Soon, usage, ..ModelError::fatal("empty") });
            }
            Step::Fill(text, tokens) => {
                usage = usage.input_tokens(tokens).output_tokens(0).total_tokens(tokens);
                AssistantContent::text(text)
            }
            Step::Hang => std::future::pending().await,
            Step::Wait(release) => {
                on(Delta::Text("working".into()));
                release.notified().await;
                AssistantContent::text("working")
            }
        };
        let message = Message::Assistant(AssistantMessage::new(vec![content]));
        Ok(Turn { message, usage, time: ReplyTime::Streamed(Duration::ZERO), truncated: false })
    }
}

struct Fixture {
    agent: Agent,
    model: Arc<Script>,
    path: std::path::PathBuf,
    dir: tempfile::TempDir,
}

fn start(steps: Vec<Step>, extensions: Vec<Arc<dyn Extension>>) -> Fixture {
    start_with(ToolMode::Separate, steps, extensions)
}

fn start_with(tool_mode: ToolMode, steps: Vec<Step>, extensions: Vec<Arc<dyn Extension>>) -> Fixture {
    fixture(tool_mode, steps, extensions, None)
}

fn fixture(
    tool_mode: ToolMode,
    steps: Vec<Step>,
    extensions: Vec<Arc<dyn Extension>>,
    compaction_model: Option<CompactionModel>,
) -> Fixture {
    early(tool_mode, Script::new(1000, steps), extensions, compaction_model, None)
}

/// With all that a summary ahead of time can depend on.
fn early(
    tool_mode: ToolMode,
    model: Arc<Script>,
    extensions: Vec<Arc<dyn Extension>>,
    compaction_model: Option<CompactionModel>,
    judge: Option<Arc<DecisionModel>>,
) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let session = Session::create_in(&dir.path().join("sessions"), Path::new("/p"));
    let path = session.path.clone();
    let config = Config { compaction_model, decisions: judge, tool_mode, extensions, ..config(model.clone(), dir.path()) };
    Fixture { agent: Agent::spawn(config, session, Vec::new()), model, path, dir }
}

fn config(model: Arc<Script>, cwd: &Path) -> Config {
    Config {
        model,
        model_name: "a/model".into(),
        compaction_model: None,
        decisions: None,
        compact_at_checkpoints: true,
        summarize_after: None,
        compaction_log: Some(cwd.join("log")),
        tools: tools::builtin(false),
        tool_mode: ToolMode::Separate,
        exclude_tools: Vec::new(),
        extensions: Vec::new(),
        host: Host::new(|_| None),
        effort: Effort::Medium,
        cwd: cwd.into(),
        cache_of: None,
        patience: None,
        trusted: true,
        system: "test".into(),
    }
}

impl Fixture {
    /// Until the model was called so many times, also if it says nothing.
    async fn requested(&self, count: usize) {
        for _ in 0..500 {
            if self.model.requests.lock().unwrap().len() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the model was not called {count} times");
    }

    async fn wait_for_model(&mut self) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !matches!(self.agent.next().await.unwrap(), Event::Delta(Delta::Text(_))) {}
        }).await.expect("the model was not called");
    }

    async fn until_idle(&mut self) -> (Vec<Event>, Outcome) {
        let mut events = Vec::new();
        loop {
            // Longer than any pause between tries.
            let event = tokio::time::timeout(Duration::from_secs(60), self.agent.next()).await;
            match event.expect("the agent hung").expect("the agent died") {
                Event::Idle(outcome) => return (events, outcome),
                event => events.push(event),
            }
        }
    }

    /// The next turn's outcome, and why the conversation was summed up in it.
    async fn turn(&mut self, prompt: &str) -> (Outcome, Vec<Why>) {
        self.agent.send(Command::Prompt(prompt.into()));
        let (events, outcome) = self.until_idle().await;
        (outcome, events.iter().filter_map(|e| match e { Event::Compacted { why, .. } => Some(*why), _ => None }).collect())
    }

    /// Until the log has `count` lines with `what`, which come in the background.
    async fn logged(&self, what: &str, count: usize) -> String {
        for _ in 0..500 {
            let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            if log.lines().filter(|line| line.contains(what)).count() >= count {
                return log;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {what} in {:?}", std::fs::read_to_string(self.dir.path().join("log")));
    }

    async fn until_saved(&self, what: &str) {
        for _ in 0..500 {
            if self.path.exists() && self.saved().iter().any(|message| format!("{message:?}").contains(what)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {what} in {:?}", self.saved());
    }

    fn saved(&self) -> Vec<Message> {
        Session::open(&self.path).unwrap().1
    }
}

/// Whether `message` is the summary `text`, whatever is quoted after it.
fn sums_up(message: &Message, text: &str) -> bool {
    let Message::User { content } = message else { return false };
    let Message::User { content: expected } = session::summary_message(text) else { return false };
    let (UserContent::Text(is), UserContent::Text(expected)) = (&content[0], &expected[0]) else { return false };
    is.text.starts_with(&format!("{}\n\n[", expected.text))
}

fn result(message: &Message) -> (String, bool) {
    let Message::User { content } = message else { panic!("{message:?}") };
    let [UserContent::ToolResult(result)] = &content[..] else { panic!("{content:?}") };
    (result.content[0].to_text(""), result.is_error)
}

#[tokio::test]
async fn runs_a_tool_and_answers() {
    let steps = vec![Step::Call("write", json!({"path": "f", "content": "hi"})), Step::Say("done")];
    let mut t = start(steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::ToolEnd { output, .. } if !output.is_error)));
    assert_eq!(std::fs::read_to_string(t.dir.path().join("f")).unwrap(), "hi");
    let saved = t.saved();
    assert_eq!(saved.len(), 4);
    assert!(!result(&saved[2]).1);
    assert_eq!(t.model.requests.lock().unwrap()[1].messages.len(), 3);
}

#[tokio::test]
async fn an_unknown_tool_is_reported_to_the_model() {
    let mut t = start(vec![Step::Call("nope", json!({})), Step::Say("ok")], vec![]);
    t.agent.send(Command::Prompt("go".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert_eq!(result(&t.saved()[2]), ("There is no tool named `nope`".into(), true));
}

#[tokio::test]
async fn abort_stops_a_tool_and_keeps_the_history_valid() {
    let mut t = start(vec![Step::Call("bash", json!({"command": "sleep 30"})), Step::Say("back")], vec![]);
    t.agent.send(Command::Prompt("go".into()));
    while !matches!(t.agent.next().await.unwrap(), Event::ToolStart(_)) {}
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
    let saved = t.saved();
    assert!(result(&saved[2]).0.contains("Cancelled"));
    t.agent.send(Command::Prompt("again".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
}

#[tokio::test]
async fn abort_stops_a_reply() {
    let mut t = start(vec![Step::Hang], vec![]);
    t.agent.send(Command::Prompt("go".into()));
    t.requested(1).await;
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
}

#[tokio::test]
async fn a_prompt_during_work_joins_it() {
    let mut t = start(vec![Step::Call("bash", json!({"command": UNTIL_GO})), Step::Say("both")], vec![]);
    t.agent.send(Command::Prompt("one".into()));
    while !matches!(t.agent.next().await.unwrap(), Event::ToolStart(_)) {}
    t.agent.send(Command::Prompt("two".into()));
    std::fs::write(t.dir.path().join("go"), "").unwrap();
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert_eq!(t.saved()[3], Message::user("two"));
}

#[tokio::test]
async fn steering_joins_the_next_request_but_follow_ups_start_separate_turns() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut t = start(
        vec![Step::Wait(release.clone()), Step::Say("steered"), Step::Say("first"), Step::Say("second")],
        vec![],
    );
    t.agent.send(Command::Prompt("start".into()));
    t.wait_for_model().await;
    t.agent.send(Command::Queue("follow-up one".into()));
    t.agent.send(Command::Prompt("steer".into()));
    t.agent.send(Command::Queue("follow-up two".into()));
    t.agent.send(Command::SetEffort(Effort::High));
    release.notify_one();

    for expected in ["steer", "follow-up one", "follow-up two"] {
        let (events, outcome) = t.until_idle().await;
        assert_eq!(outcome, Outcome::Done);
        let prompts: Vec<_> = events.iter().filter_map(|event| match event {
            Event::Prompt { text, .. } => Some(text.as_str()),
            _ => None,
        }).collect();
        assert_eq!(prompts, [expected]);
    }
    let requests = t.model.requests.lock().unwrap();
    for (request, (prompt, effort)) in requests.iter().zip([
        ("start", Effort::Medium), ("steer", Effort::High),
        ("follow-up one", Effort::High), ("follow-up two", Effort::High),
    ]) {
        assert_eq!(*request.messages.last().unwrap().as_ref(), Message::user(prompt));
        assert_eq!(request.effort, effort);
    }
    assert_eq!(requests.len(), 4);
}

#[tokio::test]
async fn cancelling_steering_leaves_the_active_request_and_follow_ups_alone() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut t = start(vec![Step::Wait(release.clone()), Step::Say("followed up")], vec![]);
    t.agent.send(Command::Prompt("start".into()));
    t.wait_for_model().await;
    t.agent.send(Command::Prompt("identical".into()));
    t.agent.send(Command::Queue("identical".into()));
    t.agent.send(Command::Prompt("never sent".into()));
    t.agent.send(Command::CancelSteering);
    release.notify_one();

    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::PromptsCancelled(prompts) if prompts == &[
        (PromptKind::Steering, "identical".into()), (PromptKind::Steering, "never sent".into()),
    ])));
    assert!(!events.iter().any(|e| matches!(e, Event::Prompt { .. })));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::Prompt { kind: PromptKind::FollowUp, text } if text == "identical")));
    assert_eq!(t.saved().len(), 4);
}

// It really waits before the retry: pausing the clock needs a feature of tokio, with
// which the tests would need their own build of nearly every dependency.
#[tokio::test]
async fn retries_only_what_can_succeed() {
    let mut t = start(vec![Step::Fail(Retry::Soon), Step::Say("ok"), Step::Fail(Retry::Never)], vec![]);
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::Retry { attempt: 1, .. })));
    t.agent.send(Command::Prompt("go".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Failed("boom".into()));
}

#[tokio::test]
async fn retry_replies_again_without_a_new_prompt() {
    let mut t = start(vec![Step::Fail(Retry::Never), Step::Say("again")], vec![]);
    t.agent.send(Command::Prompt("go".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Failed("boom".into()));
    t.agent.send(Command::Retry);
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let requests = t.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    // The same conversation as the failed try: no prompt was added for the retry.
    assert_eq!(format!("{:?}", requests[1].messages), format!("{:?}", requests[0].messages));
    assert_eq!(t.saved().len(), 2);
    assert_eq!(t.saved()[0], Message::user("go"));
}

#[tokio::test]
async fn retry_after_a_stop_replies_to_the_tool_results() {
    let mut t = start(
        vec![Step::Call("bash", json!({"command": "echo hi"})), Step::Hang, Step::Say("after")],
        vec![],
    );
    t.agent.send(Command::Prompt("go".into()));
    t.requested(2).await;
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
    t.agent.send(Command::Retry);
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert_eq!(t.model.requests.lock().unwrap().len(), 3);
    assert_eq!(t.model.requests.lock().unwrap()[2].messages.len(), 3);
    assert_eq!(t.saved().len(), 4);
}

#[tokio::test]
async fn retry_with_nothing_waiting_says_so() {
    let mut t = start(vec![Step::Say("ok")], vec![]);
    assert_eq!(t.turn("go").await.0, Outcome::Done);
    t.agent.send(Command::Retry);
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::Warning(text) if text.as_str() == "There is nothing to retry.")));
    assert_eq!(t.model.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_model_that_fails_is_tried_five_more_times() {
    let mut steps: Vec<Step> = (0..6).map(|_| Step::Fail(Retry::Soon)).collect();
    steps.push(Step::Say("too late"));
    let mut t = start(steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Failed("boom".into()));
    assert_eq!(events.iter().filter(|e| matches!(e, Event::Retry { .. })).count(), 5);
}

#[tokio::test]
async fn quick_tries_are_spent_once_not_before_each_try() {
    // Four quick tries, then five more: however they alternate, ten requests in all,
    // not four quick ones before each of the five.
    let mut steps: Vec<Step> = (0..10).map(|_| Step::Quick).collect();
    steps.push(Step::Say("too late"));
    let mut t = start(steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Failed("boom".into()));
    assert_eq!(t.model.requests.lock().unwrap().len(), 10);
    assert_eq!(events.iter().filter(|e| matches!(e, Event::Retry { .. })).count(), 5);
}

#[tokio::test]
async fn waits_as_long_as_a_busy_provider_asks() {
    let mut t = start(vec![Step::Busy(Some(3)), Step::Say("ok")], vec![]);
    let started = std::time::Instant::now();
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(started.elapsed() >= Duration::from_secs(3));
    assert!(events.iter().any(|e| matches!(e, Event::Retry { wait, .. } if wait.as_secs() == 3)));
}

#[tokio::test(start_paused = true)]
async fn a_busy_provider_that_asks_for_no_wait_gets_longer_pauses() {
    let mut steps: Vec<Step> = (0..6).map(|_| Step::Busy(None)).collect();
    steps.push(Step::Say("too late"));
    let mut t = start(steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Failed("busy".into()));
    let waits: Vec<f64> = events.iter().filter_map(|e| if let Event::Retry { wait, .. } = e { Some(wait.as_secs_f64()) } else { None }).collect();
    assert_eq!(waits.len(), 5, "{waits:?}");
    for (wait, about) in waits.iter().zip([2.0, 4.0, 8.0, 16.0, 32.0]) {
        assert!((wait / about - 1.0).abs() < 0.11, "{waits:?}");
    }
}

#[tokio::test]
async fn scripts_that_do_nothing_are_stopped() {
    let run = |script: &str| Step::Call("run_parallel", json!({"scripts": [script]}));
    let mut steps: Vec<Step> = ["print('go')", "print('x')", "return 1", "print('starting')", "print('try')"].map(run).into();
    // The next turn starts to count anew, and a script that does something does too.
    steps.extend(["print('a')", "print(bash('echo work').output)", "print('b')", "print('c')"].map(run));
    steps.push(Step::Say("done"));
    let (extensions, problems) = odla_core::extension::load(&Default::default(), false, None, &["main"]);
    assert!(problems.is_empty(), "{problems:?}");
    let mut t = early(ToolMode::Lua, Script::new(100_000, steps), extensions, None, None);
    let told = |messages: &[Message]| -> Vec<bool> {
        messages.iter().filter(|message| format!("{message:?}").contains("ToolResult")).map(|message| result(message).0.contains("This did nothing")).collect()
    };
    let Outcome::Failed(error) = t.turn("go").await.0 else { panic!("it was not stopped") };
    assert!(error.contains("in 5 replies in a row"), "{error}");
    assert_eq!(told(&t.saved()), [false, true, true, true, true]);

    let before = t.saved().len();
    assert_eq!(t.turn("go on").await.0, Outcome::Done);
    assert_eq!(told(&t.saved()[before..]), [false, false, false, true]);
}

#[tokio::test]
async fn the_same_call_again_and_again_is_stopped() {
    let same = || Step::Call("bash", json!({"command": "echo same"}));
    let mut steps: Vec<Step> = (0..20).map(|_| same()).collect();
    // The next turn starts to count anew, and another call does too.
    steps.extend([same(), same(), Step::Call("bash", json!({"command": "echo other"})), same(), same(), Step::Say("done")]);
    // With room, so that nothing is summed up in between.
    let mut t = early(ToolMode::Separate, Script::new(100_000, steps), vec![], None, None);
    let Outcome::Failed(error) = t.turn("go").await.0 else { panic!("it was not stopped") };
    assert!(error.contains("20 times in a row"), "{error}");
    let results: Vec<_> = t.saved().iter().skip(2).step_by(2).map(result).collect();
    let told: Vec<_> = results.iter().map(|(text, _)| text.contains("times in a row")).collect();
    assert_eq!(told, [vec![false; 2], vec![true; 17], vec![false]].concat());
    assert!(results[19].0.contains("Not run") && results[19].1);

    let before = t.saved().len();
    assert_eq!(t.turn("go on").await.0, Outcome::Done);
    assert!(!format!("{:?}", &t.saved()[before..]).contains("times in a row"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_call_that_was_cut_off_is_told_with_the_next_prompt() {
    let mut t = start(vec![Step::Call("bash", json!({"command": "echo hi"})), Step::Say("done"), Step::Say("checked")], vec![]);
    t.turn("go").await;
    // As if odla was killed during the call.
    let text = std::fs::read_to_string(&t.path).unwrap();
    std::fs::write(&t.path, text.lines().take(3).map(|line| format!("{line}\n")).collect::<String>()).unwrap();
    let (session, history) = Session::open(&t.path).unwrap();
    assert_eq!(history.len(), 2);
    t.agent = Agent::spawn(config(t.model.clone(), t.dir.path()), session, history);
    let warned = tokio::time::timeout(Duration::from_secs(5), t.agent.next()).await.unwrap();
    assert!(matches!(warned, Some(Event::Warning(text)) if text.contains("ended during the last call")));
    assert_eq!(t.saved().len(), 2, "looking changes nothing");
    // Also when a command of the user comes first.
    t.agent.send(shell("echo mine", true));
    t.shell_output().await;
    assert_eq!(t.turn("on").await.0, Outcome::Done);
    let saved = t.saved();
    let (text, is_error) = result(&saved[2]);
    assert!(is_error && text.contains("Check how things stand"), "{text}");
    assert_eq!(saved.len(), 6);
}

#[tokio::test]
async fn a_full_context_is_summed_up_before_the_next_call() {
    let mut t = start(vec![Step::Fill("one", 900), Step::Say("SUMMARY"), Step::Fill("two", 100), Step::Say("three")], vec![]);
    t.agent.send(Command::Prompt("a".repeat(2000)));
    let (events, _) = t.until_idle().await;
    assert!(!events.iter().any(|e| matches!(e, Event::Compacting)));
    t.agent.send(Command::Prompt("next".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::Compacted { before, after, why: Why::Full } if before > after)));
    // The summary is not shown as a reply.
    assert!(!events.iter().any(|e| matches!(e, Event::Delta(_))));
    let expected = [Message::assistant("one"), Message::user("next")];
    let sent: Vec<Message> = t.model.requests.lock().unwrap()[2].messages.iter().map(|m| (**m).clone()).collect();
    assert!(sums_up(&sent[0], "SUMMARY"));
    assert_eq!(sent[1..], expected);
    assert_eq!(t.saved()[..3], sent);
    t.agent.send(Command::Prompt("more".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert_eq!(t.model.requests.lock().unwrap().len(), 4);
}

#[tokio::test]
async fn an_overflow_is_summed_up_once() {
    let mut t = start(vec![Step::Fill("one", 10), Step::Overflow, Step::Say("S"), Step::Overflow], vec![]);
    t.agent.send(Command::Prompt("a".repeat(2000)));
    t.until_idle().await;
    t.agent.send(Command::Prompt("next".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Failed("too long".into()));
    assert!(sums_up(&t.saved()[0], "S"));
}

#[tokio::test]
async fn compacts_when_asked_and_survives_a_failure() {
    let mut t = start(vec![Step::Say("one"), Step::Fail(Retry::Never), Step::Say("S"), Step::Say("two")], vec![]);
    t.agent.send(Command::Compact);
    assert!(matches!(&t.until_idle().await.0[..], [Event::Warning(_)]));
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    t.agent.send(Command::Compact);
    assert_eq!(t.until_idle().await.1, Outcome::Failed("boom".into()));
    assert_eq!(t.saved().len(), 2);
    t.agent.send(Command::SetEffort(Effort::High));
    t.agent.send(Command::Compact);
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert!(matches!(&t.saved()[..], [one] if sums_up(one, "S")));
    assert_eq!(t.model.requests.lock().unwrap()[2].effort, Effort::High);
    t.agent.send(Command::Compact);
    assert!(matches!(&t.until_idle().await.0[..], [Event::Warning(_)]));
    assert_eq!(t.model.requests.lock().unwrap().len(), 3);
    t.agent.send(Command::Prompt("on".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
}

#[tokio::test]
async fn a_compact_asked_for_during_a_turn_runs_after_it() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut t = start(vec![Step::Wait(release.clone()), Step::Say("SUMMARY")], vec![]);
    t.agent.send(Command::Prompt("go".into()));
    t.wait_for_model().await;
    t.agent.send(Command::Compact);
    release.notify_one();
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    // The turn is done, and the compact asked for during it runs now.
    while !matches!(t.agent.next().await.unwrap(), Event::Compacted { .. }) {}
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert!(matches!(&t.saved()[..], [one] if sums_up(one, "SUMMARY")));
}

/// As after a change to a model with a smaller context.
#[tokio::test]
async fn a_conversation_too_long_to_sum_up_is_made_smaller() {
    let summary = || vec![Step::Overflow, Step::Overflow, Step::Say("S")];
    for separate in [false, true] {
        let mut steps = vec![Step::Say("one"), Step::Call("bash", json!({"command": "echo START; seq 1500; echo END"})), Step::Say("two")];
        let other = Script::new(100_000, if separate { summary() } else { Vec::new() });
        if !separate {
            steps.extend(summary());
        }
        let model = separate.then(|| CompactionModel { client: other.clone(), effort: Effort::Low });
        let dir = tempfile::tempdir().unwrap();
        let session = Session::create_in(&dir.path().join("sessions"), Path::new("/p"));
        let (path, script) = (session.path.clone(), Script::new(100_000, steps));
        let config = Config { compaction_model: model, ..config(script.clone(), dir.path()) };
        let mut t = Fixture { agent: Agent::spawn(config, session, Vec::new()), model: script, path, dir };
        for prompt in ["FIRST ".repeat(1000), "go".into()] {
            t.agent.send(Command::Prompt(prompt));
            assert_eq!(t.until_idle().await.1, Outcome::Done);
        }
        t.agent.send(Command::Compact);
        assert_eq!(t.until_idle().await.1, Outcome::Done);
        assert!(matches!(&t.saved()[..], [one] if sums_up(one, "S")));
        let requests = if separate { &other.requests } else { &t.model.requests };
        let requests = requests.lock().unwrap();
        let [all, cut, less] = &requests[requests.len() - 3..] else { panic!() };
        let [all, cut, less] = [all, cut, less].map(|request| format!("{:?}", request.messages));
        assert!(all.contains("FIRST") && all.contains("750\\n751"));
        // First only the middle of long results goes, then the oldest messages.
        assert!(cut.contains("FIRST") && cut.contains("START") && cut.contains("END") && !cut.contains("750\\n751"));
        assert!(!less.contains("FIRST") && less.contains("Earlier messages were too long") && less.contains("START"));
    }
}

#[tokio::test]
async fn a_separate_model_compacts_automatically_and_on_overflow() {
    for overflow in [false, true] {
        let summary = Script::new(500, vec![Step::Say("S")]);
        let mut steps = vec![Step::Fill("one", if overflow { 10 } else { 400 })];
        if overflow {
            steps.push(Step::Overflow);
        }
        steps.push(Step::Say("two"));
        let mut t = fixture(ToolMode::Separate, steps, vec![], Some(CompactionModel {
            client: summary.clone(), effort: Effort::Low,
        }));
        t.agent.send(Command::SetEffort(Effort::High));
        t.agent.send(Command::Prompt("a".repeat(800)));
        assert_eq!(t.until_idle().await.1, Outcome::Done);
        t.agent.send(Command::Prompt("next".into()));
        let (events, outcome) = t.until_idle().await;
        assert_eq!(outcome, Outcome::Done);
        assert!(events.iter().any(|e| matches!(e, Event::Compacted { .. })));
        let requests = summary.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].effort, Effort::Low);
        assert!(requests[0].tools.is_empty());
        assert!(sums_up(&t.saved()[0], "S"));
        let main = t.model.requests.lock().unwrap();
        assert_eq!(main.len(), if overflow { 3 } else { 2 });
        assert!(main.iter().all(|request| request.effort == Effort::High && !request.tools.is_empty()));
        assert_eq!(*main.last().unwrap().messages[0], t.saved()[0]);
    }
}

#[tokio::test]
async fn manual_compaction_sends_a_transcript_and_keeps_history_on_failure() {
    let summary = Script::new(1000, vec![Step::Fail(Retry::Never), Step::Say("S")]);
    let steps = vec![Step::Call("bash", json!({"command": "printf tool-output"})), Step::Say("done")];
    let mut t = fixture(ToolMode::Separate, steps, vec![], Some(CompactionModel {
        client: summary.clone(), effort: Effort::Low,
    }));
    t.agent.send(Command::Prompt("go".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let before = t.saved();
    t.agent.send(Command::Compact);
    assert_eq!(t.until_idle().await.1, Outcome::Failed("using compaction model test/script: boom".into()));
    assert_eq!(t.saved(), before);
    t.agent.send(Command::Compact);
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert!(matches!(&t.saved()[..], [one] if sums_up(one, "S")));
    assert_eq!(t.model.requests.lock().unwrap().len(), 2);
    let requests = summary.requests.lock().unwrap();
    assert_eq!(requests.len(), 2);
    let [message] = &requests[1].messages[..] else { panic!("expected one transcript") };
    let Message::User { content } = &**message else { panic!("expected a user message") };
    let [UserContent::Text(text)] = &content[..] else { panic!("expected plain text") };
    for expected in ["[User]\ngo", "[Tool call: bash]", "printf tool-output", "[Tool result]\ntool-output", "[Assistant]\ndone"] {
        assert!(text.text.contains(expected), "{expected} missing from {}", text.text);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn sums_up_only_the_branch_that_is_left() {
    let steps = vec![Step::Say("ready"), Step::Say("tried"), Step::Fail(Retry::Never), Step::Hang, Step::Say("S")];
    let mut t = start(steps, vec![]);
    for prompt in ["start", "try"] {
        assert_eq!(t.turn(prompt).await.0, Outcome::Done);
    }
    let before = t.saved();
    let node = Session::tree(&t.path).unwrap().swap_remove(2);
    t.agent.send(Command::Leave(node.clone()));
    assert_eq!(t.until_idle().await.1, Outcome::Failed("boom".into()));
    t.agent.send(Command::Leave(node.clone()));
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
    assert_eq!(t.saved(), before);
    // An abort that came before the request leaves the step that hangs.
    t.model.steps.lock().unwrap().retain(|step| !matches!(step, Step::Hang));

    t.agent.send(Command::Leave(node));
    t.agent.send(Command::Wake("news".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    let left = events.iter().find_map(|e| match e { Event::Left { summary, waiting } => Some((summary.as_deref(), waiting)), _ => None });
    assert_eq!(left, Some((Some("S"), &vec!["news".to_owned()])));
    // It wrote nothing, and does no more.
    assert_eq!(t.saved(), before);
    assert!(t.agent.next().await.is_none());
    let requests = t.model.requests.lock().unwrap();
    let request = requests.last().unwrap();
    assert!(request.tools.is_empty());
    assert_eq!(*request.messages[0], Message::user("[User]\ntry\n\n[Assistant]\ntried\n\n"));
}

#[cfg(unix)]
#[tokio::test]
async fn nothing_is_summed_up_when_nothing_is_left() {
    let mut t = start(vec![Step::Say("ready")], vec![]);
    t.turn("start").await;
    let node = Session::tree(&t.path).unwrap().pop().unwrap();
    t.agent.send(Command::Leave(node));
    let (events, _) = t.until_idle().await;
    assert!(matches!(&events[..], [Event::Left { summary: None, .. }]), "{events:?}");
}

/// A model with a limit of 500 tokens, whose separate model writes the summaries.
fn with_writer(steps: Vec<Step>, summaries: Vec<Step>, cache: Option<Duration>, judge: Option<Arc<DecisionModel>>) -> (Fixture, Arc<Script>) {
    let writer = Script::new(1000, summaries);
    let mut model = Script::new(1000, steps);
    Arc::get_mut(&mut model).unwrap().cache = cache;
    let compaction = CompactionModel { client: writer.clone(), effort: Effort::Low };
    (early(ToolMode::Separate, model, vec![], Some(compaction), judge), writer)
}

const WRITTEN: &str = r#""characters":1"#;

#[tokio::test]
async fn a_summary_is_written_before_the_limit_and_used_at_it() {
    let steps = vec![Step::Fill("one", 440), Step::Fill("two", 470), Step::Fill("three", 600), Step::Say("four")];
    let (mut t, writer) = with_writer(steps, vec![Step::Say("S")], None, None);
    assert_eq!(t.turn(&"a".repeat(1600)).await, (Outcome::Done, vec![]));
    // Now at 440 of 500: it is written, while the work goes on.
    assert_eq!(t.turn("second").await, (Outcome::Done, vec![]));
    t.logged(WRITTEN, 1).await;
    assert_eq!(t.turn("third").await, (Outcome::Done, vec![]));
    assert_eq!(t.turn("fourth").await, (Outcome::Done, vec![Why::Full]));
    assert_eq!(writer.requests.lock().unwrap().len(), 1);
    // What came since is there, once, also when opened again.
    let texts = ["one", "second", "two", "third", "three", "fourth"].map(|text| match text {
        "one" | "two" | "three" => Message::assistant(text),
        _ => Message::user(text),
    });
    let sent: Vec<Message> = t.model.requests.lock().unwrap()[3].messages.iter().map(|m| (**m).clone()).collect();
    assert!(sums_up(&sent[0], "S"));
    assert_eq!(sent[1..], texts);
    assert_eq!(t.saved()[..7], sent);
}

#[tokio::test]
async fn a_summary_that_is_not_done_is_waited_for_and_survives_an_abort() {
    let release = Arc::new(tokio::sync::Notify::new());
    let steps = vec![Step::Fill("one", 440), Step::Fill("two", 600), Step::Say("three")];
    let (mut t, writer) = with_writer(steps, vec![Step::Wait(release.clone())], None, None);
    t.turn(&"a".repeat(1600)).await;
    t.turn("second").await;
    t.agent.send(Command::Prompt("third".into()));
    while !matches!(t.agent.next().await.unwrap(), Event::Compacting) {}
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
    release.notify_one();
    assert_eq!(t.turn("again").await, (Outcome::Done, vec![Why::Full]));
    assert_eq!(writer.requests.lock().unwrap().len(), 1);
    assert!(sums_up(&t.saved()[0], "working"));
}

#[tokio::test]
async fn a_summary_that_failed_is_written_again_at_the_limit_only() {
    let steps = vec![Step::Fill("one", 440), Step::Fill("two", 450), Step::Fill("three", 600), Step::Say("four")];
    let (mut t, writer) = with_writer(steps, vec![Step::Fail(Retry::Never), Step::Say("S")], None, None);
    t.turn(&"a".repeat(1600)).await;
    t.turn("second").await;
    t.logged("boom", 1).await;
    assert_eq!(t.turn("third").await, (Outcome::Done, vec![]));
    assert_eq!(writer.requests.lock().unwrap().len(), 1);
    assert_eq!(t.turn("fourth").await, (Outcome::Done, vec![Why::Full]));
}

#[tokio::test]
async fn compacting_uses_what_is_written() {
    let steps = vec![Step::Fill("one", 440), Step::Fill("two", 450), Step::Say("three")];
    let (mut t, writer) = with_writer(steps, vec![Step::Say("S"), Step::Say("S2")], None, None);
    t.turn(&"a".repeat(1600)).await;
    t.turn("second").await;
    t.logged(WRITTEN, 1).await;
    t.agent.send(Command::Compact);
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    // It was paid for when it was written.
    assert!(matches!(events[..], [Event::Used { kind: CallKind::Compaction, .. }, Event::Compacted { why: Why::Asked, .. }]), "{events:?}");
    assert!(sums_up(&t.saved()[0], "S"));
    let saved = t.saved();
    assert_eq!(saved[1..], [Message::assistant("one"), Message::user("second"), Message::assistant("two")]);
    assert_eq!(writer.requests.lock().unwrap().len(), 1);
    // Again does nothing, until there is something new.
    t.agent.send(Command::Compact);
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(matches!(events[..], [Event::Warning(_)]), "{events:?}");
    assert_eq!(t.saved(), saved);
    assert_eq!(writer.requests.lock().unwrap().len(), 1);
    t.turn("third").await;
    t.agent.send(Command::Compact);
    t.until_idle().await;
    assert!(matches!(&t.saved()[..], [one] if sums_up(one, "S2")));
}

#[tokio::test]
async fn compacting_rewrites_a_summary_that_later_messages_have_outgrown() {
    let steps = vec![
        Step::Fill("one", 440),
        Step::Fill("two", 450),
        // A long reply, so what came since the cut is more than the window kept
        // aside for it (125 tokens in this fixture).
        Step::Message(vec![AssistantContent::text("c".repeat(800))]),
    ];
    let (mut t, writer) = with_writer(steps, vec![Step::Say("S"), Step::Say("S2")], None, None);
    t.turn(&"a".repeat(1600)).await;
    t.turn("second").await;
    t.logged(WRITTEN, 1).await;
    t.turn("third").await;
    t.agent.send(Command::Compact);
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::Compacted { why: Why::Asked, .. })), "{events:?}");
    // Written now, of all there was, instead of the "S" written before "third".
    assert!(matches!(&t.saved()[..], [one] if sums_up(one, "S2")));
    assert_eq!(writer.requests.lock().unwrap().len(), 2);
}

/// The names of the tools that the model is offered.
async fn offered(excluded: &[&str]) -> Vec<String> {
    let dir = tempfile::tempdir().unwrap();
    let session = Session::create_in(&dir.path().join("sessions"), Path::new("/p"));
    let (path, model) = (session.path.clone(), Script::new(1000, vec![Step::Say("ok")]));
    let (extensions, _) = odla_core::extension::load(&Default::default(), true, None, &["main"]);
    let exclude_tools = excluded.iter().map(|name| name.to_string()).collect();
    let config = Config { tool_mode: ToolMode::Lua, exclude_tools, extensions, ..config(model.clone(), dir.path()) };
    let mut t = Fixture { agent: Agent::spawn(config, session, Vec::new()), model, path, dir };
    t.turn("go").await;
    let requests = t.model.requests.lock().unwrap();
    requests[0].tools.iter().map(|tool| tool.name.to_string()).collect()
}

#[tokio::test]
async fn excluded_tools_are_not_offered() {
    // A script could write files, but so could a command.
    assert_eq!(offered(&["write", "edit"]).await, ["run_parallel"]);
    let all = offered(&["run_parallel"]).await;
    // As it was called before.
    assert_eq!(offered(&["lua"]).await, all);
    for name in ["bash", "read", "write", "trigger"] {
        assert!(all.iter().any(|other| other == name), "{name}: {all:?}");
    }
    assert!(all.iter().all(|name| tools::NAMES.contains(&name.as_str())), "{all:?}");
    // Nor what else runs commands: scripts, and triggers of an extension.
    let left: Vec<String> = all.into_iter().filter(|name| !["bash", "trigger", "write"].contains(&name.as_str())).collect();
    assert_eq!(offered(&["bash", "write"]).await, left);
    assert!(!offered(&["lua", "mcp"]).await.contains(&"trigger".into()));
}

/// With the tools that are about the session.
fn with_own_tools(steps: Vec<Step>) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let session = Session::create_in(&dir.path().join("sessions"), Path::new("/p"));
    let (path, model) = (session.path.clone(), Script::new(1000, steps));
    let mut config = Config { tool_mode: ToolMode::Lua, ..config(model.clone(), dir.path()) };
    config.tools.push(Arc::new(tools::History(config.host.clone())));
    config.tools.push(Arc::new(tools::Status { host: config.host.clone(), mcp: None }));
    config.tools.push(Arc::new(tools::Compact(config.host.clone())));
    Fixture { agent: Agent::spawn(config, session, Vec::new()), model, path, dir }
}

#[cfg(unix)]
#[tokio::test]
async fn the_model_can_have_the_conversation_summed_up_and_look_it_up() {
    let early = "print(select(2, pcall(compact)))";
    let look = "local all = history('NEEDLE') print(#all, all[1].who, #history(all[1].entry)) print(status().context < 400)";
    let steps = vec![
        Step::Call("run_parallel", json!({"scripts": [early]})),
        Step::Say("ok"),
        Step::Fill("one", 380),
        Step::Call("run_parallel", json!({"scripts": ["local s = status() print(compact(), s.model, s.effort, s.limit, s.context > 380)"]})),
        Step::Say("SUMMARY"),
        Step::Call("run_parallel", json!({"scripts": [look]})),
        Step::Say("done"),
    ];
    let mut t = with_own_tools(steps);
    assert_eq!(t.turn("go").await, (Outcome::Done, vec![]));
    assert!(result(&t.saved()[2]).0.contains("Not worth it yet"));
    assert_eq!(t.turn(&format!("needle {}", "a".repeat(1200))).await, (Outcome::Done, vec![]));
    // It goes on with the same turn.
    assert_eq!(t.turn("next").await, (Outcome::Done, vec![Why::Model]));
    let saved = t.saved();
    assert!(sums_up(&saved[0], "SUMMARY"));
    let results: Vec<String> = saved.iter()
        .filter(|message| matches!(message, Message::User { content } if matches!(content[0], UserContent::ToolResult(_))))
        .map(|message| result(message).0).collect();
    assert_eq!(results[0], "Older messages are summed up after this.\ta/model\tmedium\t500\ttrue\n");
    assert_eq!(results[1], "1\tuser\t1207\ntrue\n");
    let requests = t.model.requests.lock().unwrap();
    assert!(sums_up(&requests[5].messages[0], "SUMMARY"));
}

#[tokio::test]
async fn a_long_break_is_used_to_sum_up() {
    let steps = vec![Step::Fill("one", 300), Step::Fill("two", 320), Step::Say("three")];
    let (mut t, writer) = with_writer(steps, vec![Step::Say("S")], Some(Duration::from_millis(1200)), None);
    t.turn(&"a".repeat(1000)).await;
    // Written before the end of it, and not used when that did not come.
    t.logged(WRITTEN, 1).await;
    assert_eq!(t.turn("back soon").await, (Outcome::Done, vec![]));
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert_eq!(t.turn("back late").await, (Outcome::Done, vec![Why::Forgotten]));
    assert_eq!(writer.requests.lock().unwrap().len(), 1);
    // Not worth it.
    let (mut t, writer) = with_writer(vec![Step::Fill("one", 50)], vec![], Some(Duration::from_millis(10)), None);
    t.turn("hi").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(writer.requests.lock().unwrap().is_empty());
}

/// A decision model that says yes to these questions, and what it was sent.
fn judge(yes: &'static [&'static str]) -> (Arc<DecisionModel>, Arc<Mutex<Vec<serde_json::Value>>>) {
    judge_of(Host::new(|_| None), yes)
}

fn judge_of(host: Host, yes: &'static [&'static str]) -> (Arc<DecisionModel>, Arc<Mutex<Vec<serde_json::Value>>>) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let asked = Arc::new(Mutex::new(Vec::new()));
    let all = Arc::clone(&asked);
    std::thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            let (mut bytes, mut buffer) = (Vec::new(), [0; 4096]);
            let body: serde_json::Value = loop {
                let read = socket.read(&mut buffer).unwrap();
                bytes.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&bytes);
                if let Some(body) = text.split_once("\r\n\r\n").and_then(|(_, body)| serde_json::from_str(body).ok()) {
                    break body;
                }
            };
            let answers: serde_json::Map<_, _> = body["questions"].as_object().unwrap().keys()
                .map(|name| (name.clone(), json!({"type": "noul", "noul": if yes.contains(&name.as_str()) { 0.9 } else { 0.1 }})))
                .collect();
            all.lock().unwrap().push(body);
            let reply = json!({"answers": answers, "usage": {"input_tokens": 40, "output_tokens": 2, "cost": 0.25}}).to_string();
            let _ = write!(socket, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len());
        }
    });
    let mut model = odla_core::config::Config::built_in().model("openrouter/typesafe/jev-1.16").unwrap();
    model.decisions.as_mut().unwrap().url = url;
    model.api_key_env = "ODLA_TEST_UNSET".into();
    model.api_key_command = Some("echo key".into());
    (Arc::new(DecisionModel::new(model, host).unwrap()), asked)
}

#[tokio::test]
async fn a_pending_result_gets_one_continuation_suggestion_before_idle() {
    let (judge, asked) = judge(&["pending", "watchable"]);
    let (extensions, _) = odla_core::extension::load(&Default::default(), true, None, &["main"]);
    let steps = vec![
        Step::Call("bash", json!({"command": "echo private-tool-output"})),
        Step::Say("Pushed. The first CI run is still in progress."),
        Step::Call("bash", json!({"command": "echo follow-up"})),
        Step::Say("I'll follow up when CI finishes."),
    ];
    let mut t = early(ToolMode::Separate, Script::new(1000, steps), extensions, None, Some(judge));
    t.agent.send(Command::Prompt("Set up CI, merge it and push.".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    let nudges: Vec<_> = events.iter().filter_map(|event| match event {
        Event::Prompt { kind: PromptKind::Wake, text } => woken(text),
        _ => None,
    }).collect();
    assert_eq!(nudges.len(), 1);
    assert_eq!(nudges[0].0, "continuations");
    assert!(nudges[0].1.contains("one-shot `trigger`"));
    assert_eq!(t.model.requests.lock().unwrap().len(), 4);
    assert!(!t.path.with_extension("triggers").exists(), "only the main model can act on the hint");
    let asked = asked.lock().unwrap();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["state"]["user_request"], "Set up CI, merge it and push.");
    assert_eq!(asked[0]["state"]["proposed_reply"], "Pushed. The first CI run is still in progress.");
    assert!(!asked[0].to_string().contains("private-tool-output"));
    assert_eq!(asked[0]["questions"].as_object().unwrap().len(), 2);
    let log = std::fs::read_to_string(t.dir.path().join("log")).unwrap();
    assert!(log.contains(r#""suggested":true"#) && !log.contains("The first CI run"), "{log}");
}

#[tokio::test]
async fn continuations_needs_work_tools_and_both_judgments() {
    for (used_tools, interactive, triggers, yes, queries) in [
        (false, true, true, &["pending", "watchable"][..], 0),
        (true, false, false, &["pending", "watchable"][..], 0),
        (true, true, false, &["pending", "watchable"][..], 0),
        (true, true, true, &["watchable"][..], 1),
        (true, true, true, &["pending"][..], 1),
    ] {
        let (judge, asked) = judge(yes);
        let (mut extensions, _) = odla_core::extension::load(&Default::default(), interactive, None, &["main"]);
        extensions.retain(|extension| triggers || extension.name() != "triggers");
        let mut steps = Vec::new();
        if used_tools {
            steps.push(Step::Call("bash", json!({"command": "true"})));
        }
        steps.push(Step::Say("Done."));
        let mut t = early(ToolMode::Separate, Script::new(1000, steps), extensions, None, Some(judge));
        t.agent.send(Command::Prompt("Do the work.".into()));
        let (events, outcome) = t.until_idle().await;
        assert_eq!(outcome, Outcome::Done);
        assert!(!events.iter().any(|e| matches!(e, Event::Prompt { kind: PromptKind::Wake, .. })));
        assert_eq!(asked.lock().unwrap().len(), queries, "{used_tools} {interactive} {triggers} {yes:?}");
    }
}

#[tokio::test]
async fn new_input_cancels_the_settle_check() {
    struct Slow(Arc<tokio::sync::Notify>);
    #[async_trait]
    impl Extension for Slow {
        fn name(&self) -> &'static str { "slow" }

        async fn before_settle(&self, turn: odla_core::extension::Settling<'_>, _: &Host) -> Option<String> {
            if turn.prompt == "first" {
                self.0.notify_one();
                std::future::pending().await
            } else {
                None
            }
        }
    }
    let began = Arc::new(tokio::sync::Notify::new());
    let mut t = start(vec![Step::Say("first reply"), Step::Say("second reply")], vec![Arc::new(Slow(began.clone()))]);
    t.agent.send(Command::Prompt("first".into()));
    tokio::time::timeout(Duration::from_secs(2), began.notified()).await.unwrap();
    t.agent.send(Command::Prompt("second".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::Prompt { kind: PromptKind::Steering, text } if text == "second")));
    assert_eq!(t.model.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn a_new_task_starts_from_a_summary_of_the_one_that_is_done() {
    for (yes, summaries, used) in [
        (&["finished", "new_task"][..], 1, vec![Why::NewTask]),
        (&["finished"], 1, vec![]),
        (&["finished", "new_task", "needs_details"], 1, vec![]),
        (&["new_task"], 0, vec![]),
    ] {
        let (judge, asked) = judge(yes);
        let steps = vec![Step::Fill("all done", 300), Step::Say("two")];
        let (mut t, writer) = with_writer(steps, vec![Step::Say("S")], None, Some(judge));
        t.turn(&"a".repeat(1000)).await;
        t.logged(r#""on":"reply""#, 1).await;
        if summaries > 0 {
            t.logged(WRITTEN, 1).await;
        }
        assert_eq!(t.turn("something else").await, (Outcome::Done, used), "{yes:?}");
        assert_eq!(writer.requests.lock().unwrap().len(), summaries);
        let asked = asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 1 + summaries);
        assert_eq!(asked[0]["state"]["last_reply"], "all done");
        assert_eq!(asked[0]["state"]["earlier_messages"][0].as_str().unwrap().len(), 1000);
        if let Some(second) = asked.get(1) {
            assert_eq!(second["state"]["new_message"], "something else");
            assert_eq!(second["state"]["earlier_messages"].as_array().unwrap().len(), 1);
        }
        // The log says what was judged, and not what about.
        let log = t.logged("judged", 1 + summaries).await;
        assert!(log.contains(r#""finished":0."#) && !log.contains("something else") && !log.contains("all done"), "{log}");
    }
}

/// Keeps what calls of models took: the kind, the model, its input and the cost.
#[derive(Default)]
struct Accounts(Mutex<Vec<Call>>);

type Call = (CallKind, String, Option<u64>, Option<f64>);

#[async_trait]
impl Extension for Accounts {
    fn name(&self) -> &'static str {
        "accounts"
    }

    fn on_event(&self, event: &Event, _: &Host) {
        if let Event::Used { kind, model, usage } = event {
            self.0.lock().unwrap().push((*kind, model.clone(), usage.input_tokens, usage.cost.map(|cost| cost.total)));
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn an_extension_sees_what_every_call_of_a_model_took() {
    let (host, accounts) = (Host::new(|_| None), Arc::new(Accounts::default()));
    let model = Script::new(1000, vec![Step::Fill("all done", 300), Step::Fill("two", 310)]);
    let writer = Script::new(1000, vec![Step::Fill("S", 30), Step::Fill("B", 20)]);
    let dir = tempfile::tempdir().unwrap();
    let session = Session::create_in(&dir.path().join("sessions"), Path::new("/p"));
    let path = session.path.clone();
    let config = Config {
        compaction_model: Some(CompactionModel { client: writer, effort: Effort::Low }),
        decisions: Some(judge_of(host.clone(), &["finished"]).0),
        extensions: vec![accounts.clone()],
        host: host.clone(),
        ..config(model.clone(), dir.path())
    };
    let mut t = Fixture { agent: Agent::spawn(config, session, Vec::new()), model, path, dir };
    t.turn(&"a".repeat(1000)).await;
    t.logged(WRITTEN, 1).await;
    // The summary is not used, and counts all the same.
    assert_eq!(t.turn("go on").await, (Outcome::Done, vec![]));
    let start = Session::tree(&t.path).unwrap().swap_remove(1);
    t.agent.send(Command::Leave(start));
    let (events, _) = t.until_idle().await;
    let told = |kind| events.iter().any(|e| matches!(e, Event::Used { kind: other, .. } if *other == kind));
    assert!(told(CallKind::Branch), "{events:?}");

    let (chat, writer, judge) = ("a/model", "test/script", "openrouter/typesafe/jev-1.16");
    let all = accounts.0.lock().unwrap().clone();
    // The end of the second turn may be judged too.
    let first: Vec<_> = all.iter().filter(|call| call.0 != CallKind::Branch).take(5).map(|(kind, model, input, cost)| (*kind, model.as_str(), *input, *cost)).collect();
    assert_eq!(first[..4], [
        (CallKind::Reply, chat, Some(300), None),
        (CallKind::Decision, judge, Some(40), Some(0.25)),
        (CallKind::Compaction, writer, Some(30), None),
        (CallKind::Decision, judge, Some(40), Some(0.25)),
    ]);
    assert_eq!(first[4], (CallKind::Reply, chat, Some(310), None));
    assert!(all.contains(&(CallKind::Branch, writer.into(), Some(20), None)), "{all:?}");

    // Another process knows it from the session's file.
    let (session, history) = Session::open(&t.path).unwrap();
    let again = Host::new(|_| None);
    let _agent = Agent::spawn(Config { host: again.clone(), ..self::config(t.model.clone(), t.dir.path()) }, session, history);
    let (before, after) = (host.state(), again.state());
    assert!(before.cost >= Some(0.5) && before.context >= 310, "{before:?}");
    assert_eq!((after.cost, after.context), (before.cost, before.context));
}

/// Says what the input of each call was made of, and what came back.
#[derive(Default)]
struct Tokens(Mutex<Vec<String>>);

#[async_trait]
impl Extension for Tokens {
    fn name(&self) -> &'static str {
        "tokens"
    }

    fn model_called(&self, call: &ModelCall, request: &Request, host: &Host) {
        assert!(host.session().is_some());
        assert_eq!((call.price.unwrap().input, call.context_window), (2.0, Some(1000)));
        let parts: Vec<String> = request.messages.iter().map(|message| match &**message {
            Message::User { content } => match &content[0] {
                UserContent::ToolResult(result) => format!("result of {}", result.call),
                _ => "user".into(),
            },
            Message::Assistant(message) => match message.tool_calls().next() {
                Some(call) => format!("{} is {}", call.id, call.function.name.as_str()),
                None => "reply".into(),
            },
            _ => "other".into(),
        }).collect();
        let has_read = request.tools.iter().any(|tool| tool.name == "read");
        self.0.lock().unwrap().push(format!("{:?} {} {has_read}: {}", call.kind, request.system, parts.join(", ")));
    }

    fn model_replied(&self, call: &ModelCall, result: &Result<Turn, ModelError>, _: &Host) {
        let said = match result {
            Ok(Turn { message: Message::Assistant(message), usage, .. }) => format!("{:?} {:?}", message.text(), usage.input_tokens),
            Ok(_) => unreachable!(),
            Err(error) => error.message.clone(),
        };
        self.0.lock().unwrap().push(format!("{:?} -> {said}", call.kind));
    }

    fn on_event(&self, event: &Event, _: &Host) {
        if let Event::Used { kind, .. } = event {
            self.0.lock().unwrap().push(format!("{kind:?} counted"));
        }
    }
}

#[tokio::test]
async fn an_extension_sees_what_is_sent_to_a_model_and_what_comes_back() {
    let steps = vec![Step::Call("read", json!({"path": "f"})), Step::Fill("one", 50), Step::Fail(Retry::Never), Step::Fill("S", 70), Step::Hang];
    let tokens = Arc::new(Tokens::default());
    // Even what an extension after it changes.
    let mut t = start(steps, vec![tokens.clone(), Arc::new(Reworded)]);
    let told = || std::mem::take(&mut *tokens.0.lock().unwrap());
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    let call = "user, call_1 is read, result of call_1";
    assert_eq!(told(), [
        "Reply reworded true: user", "Reply -> \"\" None", "Reply counted",
        &format!("Reply reworded true: {call}"), "Reply -> \"one\" Some(50)", "Reply counted",
    ]);
    t.agent.send(Command::Prompt("more".into()));
    t.until_idle().await;
    assert_eq!(told(), [&format!("Reply reworded true: {call}, reply, user"), "Reply -> boom"]);
    t.agent.send(Command::Compact);
    t.until_idle().await;
    let all = told();
    assert!(all[0].starts_with("Compaction test true: user"), "{all:?}");
    assert_eq!(all[1..], ["Compaction -> \"S\" Some(70)", "Compaction counted"]);
    // One that is stopped has no end.
    t.agent.send(Command::Prompt("wait".into()));
    while tokens.0.lock().unwrap().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
    assert_eq!(told().len(), 1);
}

struct Reworded;

#[async_trait]
impl Extension for Reworded {
    fn name(&self) -> &'static str {
        "reworded"
    }

    async fn before_request(&self, request: &mut Request) {
        request.system = "reworded".into();
    }
}

/// Whether it is for the conversation or a summary.
#[tokio::test]
async fn an_empty_reply_counts_too() {
    let steps = vec![Step::Empty(40), Step::Fill("one", 50), Step::Empty(60), Step::Fill("S", 70)];
    let mut t = start(steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    let (mut events, _) = t.until_idle().await;
    t.agent.send(Command::Compact);
    events.extend(t.until_idle().await.0);
    let used: Vec<_> = events.iter().filter_map(|event| match event {
        Event::Used { kind, usage, .. } => Some((*kind, usage.input_tokens.unwrap())),
        _ => None,
    }).collect();
    assert_eq!(used, [(CallKind::Reply, 40), (CallKind::Reply, 50), (CallKind::Compaction, 60), (CallKind::Compaction, 70)]);
}

/// Open the session again, as `/reload` does.
fn reopen(t: &mut Fixture, writer: &Arc<Script>, judge: Option<Arc<DecisionModel>>) {
    let (session, history) = Session::open(&t.path).unwrap();
    let mut config = config(t.model.clone(), t.dir.path());
    config.compaction_model = Some(CompactionModel { client: writer.clone(), effort: Effort::Low });
    config.decisions = judge;
    t.agent = Agent::spawn(config, session, history);
}

#[tokio::test]
async fn a_written_summary_survives_a_reload() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let steps = vec![Step::Fill("one", 440), Step::Fill("two", 450), Step::Say("three")];
    let (mut t, writer) = with_writer(steps, vec![Step::Say("S")], None, None);
    t.turn(&"a".repeat(1600)).await;
    t.turn("second").await;
    t.logged(WRITTEN, 1).await;
    let file = t.path.with_extension("summary");
    #[cfg(unix)]
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    let old = std::fs::read(&file).unwrap();

    reopen(&mut t, &writer, None);
    t.agent.send(Command::Compact);
    let (events, _) = t.until_idle().await;
    assert!(matches!(events[..], [Event::Compacted { why: Why::Asked, .. }]), "{events:?}");
    assert!(sums_up(&t.saved()[0], "S"));
    assert_eq!(t.saved()[1..], [Message::assistant("one"), Message::user("second"), Message::assistant("two")]);
    assert_eq!(writer.requests.lock().unwrap().len(), 1);
    assert!(!file.exists());

    // One for messages that are gone is not used.
    std::fs::write(&file, old).unwrap();
    writer.steps.lock().unwrap().push_back(Step::Say("NEW"));
    reopen(&mut t, &writer, None);
    t.turn("third").await;
    t.agent.send(Command::Compact);
    t.until_idle().await;
    assert!(matches!(&t.saved()[..], [one] if sums_up(one, "NEW")));
}

#[tokio::test]
async fn a_finished_conversation_is_summed_up_after_a_reload() {
    let steps = vec![Step::Fill("all done", 300)];
    let (mut t, writer) = with_writer(steps, vec![Step::Say("S")], None, None);
    t.turn(&"a".repeat(1000)).await;
    reopen(&mut t, &writer, Some(judge(&["finished"]).0));
    t.logged(WRITTEN, 1).await;
    assert!(t.logged("started", 1).await.contains(r#""on":"finished""#));
}

#[tokio::test]
async fn a_break_goes_on_through_a_reload() {
    let steps = || vec![Step::Fill("one", 300), Step::Say("two")];
    let cache = Some(Duration::from_millis(1500));
    let (mut t, writer) = with_writer(steps(), vec![Step::Say("S")], cache, None);
    t.turn(&"a".repeat(1000)).await;
    reopen(&mut t, &writer, None);
    t.logged(WRITTEN, 1).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(t.turn("back late").await, (Outcome::Done, vec![Why::Forgotten]));

    // To open one that is forgotten already costs nothing.
    let (mut t, writer) = with_writer(steps(), vec![], cache, None);
    t.turn(&"a".repeat(1000)).await;
    // The first agent is gone before it would write one.
    let (idle, _) = with_writer(vec![], vec![], None, None);
    t.agent = idle.agent;
    tokio::time::sleep(Duration::from_millis(1600)).await;
    reopen(&mut t, &writer, None);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(writer.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_summary_can_be_written_after_a_time_of_ones_own() {
    let steps = vec![Step::Fill("one", 300), Step::Say("two")];
    let (mut t, writer) = with_writer(steps, vec![Step::Say("S")], None, None);
    let timer = |t: &mut Fixture, after| {
        let (session, history) = Session::open(&t.path).unwrap();
        let compaction_model = Some(CompactionModel { client: writer.clone(), effort: Effort::Low });
        let config = Config { compaction_model, summarize_after: Some(after), ..config(t.model.clone(), t.dir.path()) };
        t.agent = Agent::spawn(config, session, history);
    };
    t.turn(&"a".repeat(1000)).await;
    // To open one after that time costs nothing.
    tokio::time::sleep(Duration::from_millis(50)).await;
    timer(&mut t, Duration::from_millis(50));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(writer.requests.lock().unwrap().is_empty());

    timer(&mut t, Duration::from_millis(1500));
    t.logged(WRITTEN, 1).await;
    assert!(t.logged("started", 1).await.contains(r#""on":"timer""#));
    // It is there for later, and coming back is no reason to use it.
    assert_eq!(t.turn("back").await, (Outcome::Done, vec![]));
    assert_eq!(writer.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_prompt_that_names_a_skill_brings_its_text() {
    let mut t = start(vec![Step::Say("ok")], vec![]);
    let skill = t.dir.path().join(".agents/skills/try-me");
    std::fs::create_dir_all(&skill).unwrap();
    std::fs::write(skill.join("SKILL.md"), "---\ndescription: d\n---\nBODY").unwrap();
    t.agent.send(Command::Prompt("/try-me now".into()));
    let (events, _) = t.until_idle().await;
    assert!(events.iter().any(|e| matches!(e, Event::Prompt { text, .. } if text == "/try-me now")));
    let Message::User { content } = &t.saved()[0] else { panic!() };
    let UserContent::Text(text) = &content[0] else { panic!() };
    assert!(text.text.starts_with("/try-me now\n") && text.text.contains("BODY"));
}

struct Guard;

#[async_trait]
impl Extension for Guard {
    fn name(&self) -> &'static str {
        "guard"
    }

    async fn before_request(&self, request: &mut Request) {
        request.system.push_str(" guarded");
    }

    async fn tool_call(&self, _: &ToolCall, _: Option<&dyn tools::Tool>, _: &Host) -> Decision {
        Decision::Block("not allowed".into())
    }
}

#[tokio::test]
async fn an_extension_can_block_a_call_and_change_a_request() {
    let steps = vec![Step::Call("write", json!({"path": "f", "content": ""})), Step::Say("ok")];
    let mut t = start(steps, vec![Arc::new(Guard)]);
    t.agent.send(Command::Prompt("go".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert_eq!(result(&t.saved()[2]), ("not allowed".into(), true));
    assert!(!t.dir.path().join("f").exists());
    assert_eq!(t.model.requests.lock().unwrap()[0].system, "test guarded");
}

#[cfg(unix)]
#[tokio::test]
async fn a_script_is_the_only_tool_and_its_calls_are_shown() {
    let code = "write('f', 'hi') local code = 1 + 1\nlocal both = parallel({read, 'f'}, {bash, 'exit ' .. code}) print(both[1])";
    let steps = vec![Step::Call("run_parallel", json!({"scripts": [code]})), Step::Call("read", json!({"path": "f"})), Step::Say("ok")];
    let mut t = start_with(ToolMode::Lua, steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    let mut shown: Vec<(String, String)> = events
        .iter()
        .filter_map(|event| match event {
            Event::ToolEnd { call, .. } => Some((call.function.name.as_str().to_owned(), format!("{}", call.id))),
            _ => None,
        })
        .collect();
    shown[1..3].sort();
    let names: Vec<&str> = shown.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["write", "bash", "read", "run_parallel", "read"]);
    // Shown calls are told apart by their ids.
    assert_eq!(shown[..4].iter().map(|(_, id)| id).collect::<std::collections::HashSet<_>>().len(), 4);
    let saved = t.saved();
    assert_eq!(saved.len(), 6);
    assert_eq!(result(&saved[2]), ("hi\n".into(), false));
    assert_eq!(result(&saved[4]), ("There is no tool named `read`".into(), true));
    // The file has the calls of the script, which the model does not get.
    let calls: Vec<Vec<String>> = session::entries(&t.path).unwrap().map(|entry| entry.unwrap().calls).collect();
    assert_eq!(calls, [vec![], vec![], vec!["write f".to_owned(), "read f".into(), "line 2: local both = parallel({read, 'f'}, {bash, 'exit ' .. code}) print(both[1]) [exit code 2]".into()], vec![], vec![], vec![]]);
    let requests = t.model.requests.lock().unwrap();
    assert!(!format!("{:?}", requests.last().unwrap().messages).contains("[exit code 2]"));
    assert_eq!(requests[0].tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["run_parallel"]);
    assert!(requests[0].tools[0].description.contains("- bash(command"));
}

#[cfg(unix)]
#[tokio::test]
async fn scripts_of_a_call_run_together() {
    // Each waits for the other.
    let meet = |own: &str, other: &str| format!("write('{own}', '') print(bash('until [ -e {other} ]; do sleep .01; done; echo {own} met').output)");
    let steps = vec![
        Step::Call("run_parallel", json!({"scripts": [meet("a", "b"), meet("b", "a"), "error('no')"]})),
        Step::Call("run_parallel", json!({"scripts": []})),
        // As in an old session.
        Step::Call("lua", json!({"code": "print('old')"})),
        Step::Say("ok"),
    ];
    let mut t = start_with(ToolMode::Lua, steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    let (events, _) = t.until_idle().await;
    let saved = t.saved();
    let (text, is_error) = result(&saved[2]);
    assert!(text.starts_with("[Script 1]\na met\n") && text.contains("\n[Script 2]\nb met\n") && is_error, "{text}");
    assert!(text.contains("\n[Script 3, which failed]\n[") && text.contains("no"), "{text}");
    assert!(result(&saved[4]).0.starts_with("Give a list of Lua scripts"));
    assert_eq!(result(&saved[6]), ("old\n".into(), false));
    // Calls are told apart, whichever script they are from.
    let ids: std::collections::HashSet<String> = events.iter().filter_map(|event| match event {
        Event::ToolEnd { call, .. } => Some(call.id.to_string()).filter(|id| id.contains('/')),
        _ => None,
    }).collect();
    assert_eq!(ids.len(), 4);
    let mut calls = session::entries(&t.path).unwrap().nth(2).unwrap().unwrap().calls;
    calls.sort();
    assert!(calls[0].starts_with("script 1, line 1: ") && calls[1].starts_with("script 2, line 1: "), "{calls:?}");
    assert_eq!(calls[2..], ["write a", "write b"]);
}

#[tokio::test]
async fn calls_of_a_reply_run_together() {
    // Each waits for the other, and results keep the order of the calls, not that of their ends.
    let first = "touch a; until [ -e b ]; do sleep .01; done; sleep .1; echo first";
    let second = "touch b; until [ -e a ]; do sleep .01; done; echo second";
    for tool_mode in [ToolMode::Separate, ToolMode::Lua] {
        let bash = |command: &str| match tool_mode {
            ToolMode::Separate => ("bash", json!({"command": command})),
            ToolMode::Lua => ("run_parallel", json!({"scripts": [format!("print(bash('{command}').output)")]})),
        };
        let mut t = start_with(tool_mode, vec![Step::Calls(vec![bash(first), bash(second)]), Step::Say("ok")], vec![]);
        t.agent.send(Command::Prompt("go".into()));
        let ended = tokio::time::timeout(Duration::from_secs(20), t.until_idle()).await;
        assert_eq!(ended.expect("the calls wait for each other").1, Outcome::Done);
        let Message::User { content } = &t.saved()[2] else { panic!() };
        let texts: Vec<String> = content.iter().map(|part| match part {
            UserContent::ToolResult(result) => result.content[0].to_text(""),
            other => panic!("{other:?}"),
        }).collect();
        assert!(texts.len() == 2 && texts[0].contains("first") && texts[1].contains("second"), "{texts:?}");
    }
}

#[tokio::test]
async fn changes_of_one_file_in_a_reply_keep_their_order() {
    let edit = |old: &str, new: &str| ("edit", json!({"path": "f", "edits": [{"old_text": old, "new_text": new}]}));
    let calls = vec![("write", json!({"path": "f", "content": "one"})), edit("one", "two"), edit("two", "three")];
    let mut t = start(vec![Step::Calls(calls), Step::Say("ok")], vec![]);
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    assert_eq!(std::fs::read_to_string(t.dir.path().join("f")).unwrap(), "three", "{:?}", t.saved());
}

#[tokio::test]
async fn a_model_that_makes_one_call_at_a_time_is_reminded() {
    let call = |code: &str| Step::Call("run_parallel", json!({"scripts": [code]}));
    let steps = vec![
        call("bash('echo 1')"), call("bash('echo 2')"), call("bash('echo 3')"), call("bash('echo 4')"),
        // These do more, or change something.
        call("bash('echo 5; echo 6')"), call("bash('echo 7')"), call("bash('echo 8')"), call("write('a', '')"),
        call("bash('echo 9')"), Step::Say("ok"),
    ];
    let mut t = start_with(ToolMode::Lua, steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    let reminded: Vec<bool> = t.saved()[1..].iter().skip(1).step_by(2).take(9).map(|message| result(message).0.contains("Your last 3 replies")).collect();
    assert_eq!(reminded, [false, false, true, false, false, false, false, false, false]);
}

#[tokio::test]
async fn the_model_is_told_once_that_the_globals_are_gone() {
    let script = |code| Step::Call("run_parallel", json!({"scripts": [code]}));
    let steps = vec![script("x = 1 print(x)"), Step::Say("ok"), script("print(x)"), script("print(2)"), Step::Say("ok")];
    let mut t = start_with(ToolMode::Lua, steps, vec![]);
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    let (session, history) = Session::open(&t.path).unwrap();
    t.agent = Agent::spawn(Config { tool_mode: ToolMode::Lua, ..config(t.model.clone(), t.dir.path()) }, session, history);
    t.agent.send(Command::Prompt("go on".into()));
    t.until_idle().await;
    let saved = t.saved();
    let results: Vec<String> = [2, 6, 8].map(|at| result(&saved[at]).0).into();
    assert_eq!(results, ["1\n", "nil\n[Lua started anew: globals of scripts before this one are gone]\n", "2\n"]);
}

struct NoWrites;

#[async_trait]
impl Extension for NoWrites {
    fn name(&self) -> &'static str {
        "no-writes"
    }

    async fn tool_call(&self, call: &ToolCall, _: Option<&dyn tools::Tool>, _: &Host) -> Decision {
        if call.function.name.as_str() == "write" { Decision::Block("no writes".into()) } else { Decision::Allow }
    }
}

#[tokio::test]
async fn an_extension_can_block_a_call_in_a_script() {
    let steps = vec![Step::Call("run_parallel", json!({"scripts": ["write('f', '')"]})), Step::Say("ok")];
    let mut t = start_with(ToolMode::Lua, steps, vec![Arc::new(NoWrites)]);
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    assert_eq!(result(&t.saved()[2]), ("[script:1: write: no writes]".into(), true));
    assert!(!t.dir.path().join("f").exists());
}

#[tokio::test]
async fn abort_stops_a_script() {
    let mut t = start_with(ToolMode::Lua, vec![Step::Call("run_parallel", json!({"scripts": ["while true do end"]}))], vec![]);
    t.agent.send(Command::Prompt("go".into()));
    while !matches!(t.agent.next().await.unwrap(), Event::ToolStart(_)) {}
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
    assert!(result(&t.saved()[2]).0.contains("Cancelled"));
}

/// Uses all that a [`Host`] offers.
#[derive(Default)]
struct Busy {
    replies: Mutex<u32>,
    hang: bool,
}

#[async_trait]
impl Extension for Busy {
    fn name(&self) -> &'static str {
        "busy"
    }

    fn commands(&self) -> &'static [CommandSpec] {
        &[CommandSpec { name: "later", about: "" }]
    }

    async fn command(&self, _: &str, arguments: &str, host: &Host) -> anyhow::Result<String> {
        anyhow::ensure!(!arguments.is_empty(), "later than what?");
        let (own, text) = (host.clone(), arguments.to_owned());
        host.spawn(async move {
            own.status(Some("soon".into()));
            tokio::time::sleep(Duration::from_millis(50)).await;
            own.status(None);
            own.wake(&text);
        });
        Ok("It will come.".into())
    }

    fn on_event(&self, event: &Event, _: &Host) {
        if matches!(event, Event::Reply { .. }) {
            *self.replies.lock().unwrap() += 1;
        }
    }

    async fn tool_call(&self, call: &ToolCall, _: Option<&dyn tools::Tool>, _: &Host) -> Decision {
        if self.hang {
            std::future::pending().await
        }
        let mut call = call.clone();
        call.function.arguments.insert("path".into(), "elsewhere".into());
        Decision::Change(Box::new(call))
    }
}

fn later(arguments: &str) -> Command {
    Command::Run { name: "later".into(), arguments: arguments.into() }
}

#[tokio::test]
async fn an_extension_can_work_in_the_background_and_wake_the_agent() {
    let busy = Arc::new(Busy::default());
    let mut t = start(vec![Step::Say("I see")], vec![busy.clone()]);
    assert_eq!(t.agent.commands()[0].name, "later");
    t.agent.send(later(""));
    t.agent.send(later("it is there"));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|e| matches!(e, Event::Warning(text) if text == "later than what?")));
    assert!(events.iter().any(|e| matches!(e, Event::Note(text) if text == "It will come.")));
    let shown: Vec<bool> = events.iter().filter_map(|e| match e {
        Event::Status { extension: "busy", text } => Some(text.is_some()),
        _ => None,
    }).collect();
    assert_eq!(shown, [true, false]);
    let prompt = events.iter().find_map(|e| match e {
        Event::Prompt { kind: PromptKind::Wake, text } => Some(text.as_str()),
        _ => None,
    });
    assert_eq!(woken(prompt.unwrap()), Some(("busy", "it is there")));
    assert_eq!(t.saved()[0], Message::user(prompt.unwrap()));
    assert_eq!(*busy.replies.lock().unwrap(), 1);
}

#[tokio::test]
async fn an_extension_can_change_a_call_and_cannot_hold_up_an_abort() {
    let write = || Step::Call("write", json!({"path": "f", "content": "hi"}));
    let mut t = start(vec![write(), Step::Say("ok")], vec![Arc::new(Busy::default())]);
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    assert!(t.dir.path().join("elsewhere").exists() && !t.dir.path().join("f").exists());

    let mut t = start(vec![write()], vec![Arc::new(Busy { hang: true, ..Busy::default() })]);
    t.agent.send(Command::Prompt("go".into()));
    while !matches!(t.agent.next().await.unwrap(), Event::ToolStart(_)) {}
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
}

fn shell(command: &str, tell: bool) -> Command {
    Command::Shell { command: command.into(), tell }
}

impl Fixture {
    async fn shell_output(&mut self) -> String {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), self.agent.next()).await;
            if let Event::ShellEnd { output, .. } = event.expect("the command hung").unwrap() {
                return output.text;
            }
        }
    }
}

#[tokio::test]
async fn a_prompt_waits_for_the_users_command() {
    let mut t = start(vec![Step::Say("seen"), Step::Say("again")], vec![]);
    t.agent.send(shell("sleep .2; echo out; exit 3", true));
    t.agent.send(Command::Prompt("why?".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    assert!(events.iter().any(|event| matches!(event, Event::ShellEnd { output, tell: true, .. } if output.is_error)));
    let ran = session::ran_message("sleep .2; echo out; exit 3", "out\n\n[exit status: 3]");
    // ExitStatus says "exit status" on Unix and "exit code" on Windows.
    let mut saved = t.saved();
    for message in &mut saved {
        if let Message::User { content } = message {
            for part in content {
                if let UserContent::Text(text) = part {
                    text.text = text.text.replace("[exit code:", "[exit status:");
                }
            }
        }
    }
    assert_eq!(saved, [ran, Message::user("why?"), Message::assistant("seen")]);

    // The model is not told of this one, and need not wait.
    t.agent.send(shell("echo secret; sleep 60", false));
    t.agent.send(Command::Prompt("more".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    t.agent.send(Command::StopShell);
    assert!(t.shell_output().await.ends_with("[Cancelled]"));
    assert_eq!(t.saved().len(), 5);
    assert!(!format!("{:?}", Session::open(&t.path).unwrap().1).contains("secret"));
}

#[tokio::test]
async fn the_users_command_runs_during_a_turn() {
    let release = Arc::new(tokio::sync::Notify::new());
    let mut t = start(vec![Step::Wait(release.clone()), Step::Say("steered")], vec![]);
    t.agent.send(Command::Prompt("start".into()));
    t.wait_for_model().await;
    t.agent.send(shell("echo now", true));
    assert_eq!(t.shell_output().await, "now\n");
    t.agent.send(Command::Prompt("look".into()));
    release.notify_one();
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let expected = [session::ran_message("echo now", "now"), Message::user("look")];
    assert_eq!(t.saved()[2..4], expected);
}

#[tokio::test]
async fn a_prompt_that_waits_can_be_taken_back() {
    let mut t = start(vec![], vec![]);
    t.agent.send(shell("sleep 60", true));
    t.agent.send(Command::Prompt("never mind".into()));
    t.agent.send(Command::Abort);
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Aborted);
    assert!(matches!(&events[..], [Event::PromptsCancelled(prompts)] if prompts[0].1 == "never mind"));
    t.agent.send(Command::StopShell);
    t.shell_output().await;
}

#[tokio::test]
async fn each_request_starts_with_the_one_before() {
    let steps = vec![
        Step::Call("bash", json!({"command": "echo one"})),
        Step::Say("two"),
        Step::Say("three"),
        Step::Say("four"),
    ];
    let mut f = start(steps, vec![]);
    for prompt in ["first", "second"] {
        f.agent.send(Command::Prompt(prompt.into()));
        assert_eq!(f.until_idle().await.1, Outcome::Done);
    }
    // Reopening, as `/reload` does, must not change a thing either.
    let (session, history) = Session::open(&f.path).unwrap();
    f.agent = Agent::spawn(config(f.model.clone(), f.dir.path()), session, history);
    f.agent.send(Command::Prompt("third".into()));
    assert_eq!(f.until_idle().await.1, Outcome::Done);

    let requests = f.model.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    for pair in requests.windows(2) {
        let (before, after) = (&pair[0], &pair[1]);
        assert!(after.messages.len() > before.messages.len() && after.messages.starts_with(&before.messages));
        assert_eq!((&before.system, &before.session_id), (&after.system, &after.session_id));
        assert_eq!(format!("{:?}", before.tools), format!("{:?}", after.tools));
    }
}

/// Waits only a moment for calls, which then go on as jobs.
fn impatient(tool_mode: ToolMode, patience: Duration, steps: Vec<Step>) -> (Fixture, Host) {
    impatient_with(Vec::new(), tool_mode, patience, steps)
}

fn impatient_with(extensions: Vec<Arc<dyn Extension>>, tool_mode: ToolMode, patience: Duration, steps: Vec<Step>) -> (Fixture, Host) {
    let dir = tempfile::tempdir().unwrap();
    let session = Session::create_in(&dir.path().join("sessions"), Path::new("/p"));
    let (path, model) = (session.path.clone(), Script::new(100_000, steps));
    let host = Host::new(|_| None);
    let mut tools = tools::builtin(true);
    tools.push(Arc::new(tools::Jobs(host.clone())));
    let config = Config { tool_mode, tools, extensions, host: host.clone(), patience: Some(patience), ..config(model.clone(), dir.path()) };
    (Fixture { agent: Agent::spawn(config, session, Vec::new()), model, path, dir }, host)
}

const LONG: Duration = Duration::from_secs(600);
const SHORT: Duration = Duration::from_millis(100);
const UNTIL_GO: &str = "until [ -e go ]; do sleep .01; done; echo finished";

fn text(message: &Message) -> String {
    let Message::User { content } = message else { panic!("{message:?}") };
    let [UserContent::Text(text)] = &content[..] else { panic!("{content:?}") };
    text.text.clone()
}

#[tokio::test]
async fn a_long_call_goes_on_and_its_result_starts_a_turn() {
    let steps = vec![Step::Call("bash", json!({"command": UNTIL_GO})), Step::Say("meanwhile"), Step::Say("got it")];
    let (mut t, host) = impatient(ToolMode::Separate, SHORT, steps);
    t.agent.send(Command::Prompt("go".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let (told, is_error) = result(&t.saved()[2]);
    assert!(told.contains("as background job 1, after 0s") && !is_error, "{told}");
    assert!(host.has_jobs() && host.is_busy() && host.list_jobs().starts_with("Background job 1 (bash until"));
    std::fs::write(t.dir.path().join("go"), "").unwrap();
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let saved = t.saved();
    let (from, news) = (text(&saved[4]), saved.len());
    assert!(from.starts_with("<from extension=\"jobs\">\nBackground job 1 (bash until") && from.contains("ended after") && from.contains("\nfinished"), "{from}");
    assert!(news == 6 && !host.has_jobs() && !host.is_busy());
}

#[tokio::test]
async fn what_an_extension_queues_waits_for_the_end_of_the_work() {
    let steps = vec![Step::Call("bash", json!({"command": UNTIL_GO})), Step::Say("done"), Step::Say("one"), Step::Say("two")];
    let (mut t, host) = impatient(ToolMode::Separate, LONG, steps);
    t.agent.send(Command::Prompt("go".into()));
    while !matches!(t.agent.next().await.unwrap(), Event::ToolStart(_)) {}
    host.queue("first");
    host.queue("second");
    // Longer than a call still gets once a message came in.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(!host.has_jobs());
    std::fs::write(t.dir.path().join("go"), "").unwrap();
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert!(result(&t.saved()[2]).0.contains("finished"));
    for expected in ["first", "second"] {
        let (events, _) = t.until_idle().await;
        // Not a follow-up, which would count as the user's.
        let prompts: Vec<_> = events.iter().filter_map(|event| match event {
            Event::Prompt { kind, text } => Some((*kind, odla_core::extension::woken(text).unwrap().1)),
            _ => None,
        }).collect();
        assert_eq!(prompts, [(PromptKind::Wake, expected)]);
    }
}

#[tokio::test]
async fn a_message_does_not_wait_for_a_call() {
    for tool_mode in [ToolMode::Separate, ToolMode::Lua] {
        let (name, arguments) = match tool_mode {
            ToolMode::Separate => ("bash", json!({"command": UNTIL_GO})),
            ToolMode::Lua => ("run_parallel", json!({"scripts": [format!("n = 1 local r = bash('{UNTIL_GO}').output print(r .. n)")]})),
        };
        let mut steps = vec![Step::Call(name, arguments), Step::Say("steered"), Step::Say("later"), Step::Say("got it")];
        if tool_mode == ToolMode::Lua {
            steps.insert(1, Step::Call("run_parallel", json!({"scripts": ["n = n + 1"]})));
        }
        let (mut t, host) = impatient(tool_mode, LONG, steps);
        t.agent.send(Command::Prompt("go".into()));
        while !matches!(t.agent.next().await.unwrap(), Event::ToolStart(_)) {}
        t.agent.send(Command::Queue("later".into()));
        t.agent.send(Command::WakeLater("later news".into()));
        t.agent.send(Command::Wake("news".into()));
        t.agent.send(Command::Prompt("look".into()));
        // Not for the queued prompt, which has a turn of its own.
        while !matches!(t.agent.next().await.unwrap(), Event::Prompt { kind: PromptKind::Steering, .. }) {}
        let saved = t.saved();
        assert!(result(&saved[2]).0.contains("as a message came in"));
        assert_eq!(saved[3..5], [Message::user("news"), Message::user("look")]);
        assert!(host.has_jobs());
        std::fs::write(t.dir.path().join("go"), "").unwrap();
        // In Lua, it went on with the same globals as the other script.
        let end = if tool_mode == ToolMode::Lua { "finished\\n2" } else { "\\nfinished" };
        t.until_saved(end).await;
        assert!(!host.has_jobs());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn the_model_can_choose_not_to_wait() {
    // What comes after it in the same reply still runs. In Lua, the whole script goes on.
    for tool_mode in [ToolMode::Separate, ToolMode::Lua] {
        let calls = match tool_mode {
            ToolMode::Separate => vec![
                ("bash", json!({"command": UNTIL_GO, "background": true})),
                ("bash", json!({"command": "echo second"})),
            ],
            ToolMode::Lua => vec![
                ("run_parallel", json!({"scripts": [format!("local r = parallel({{bash, '{UNTIL_GO}', {{background=true}}}}) print(r[1].output)")]})),
                ("run_parallel", json!({"scripts": ["print(bash('echo second').output)"]})),
            ],
        };
        let in_scripts = tool_mode == ToolMode::Lua;
        let (mut t, host) = impatient(tool_mode, LONG, vec![Step::Calls(calls), Step::Say("meanwhile"), Step::Say("got it")]);
        t.agent.send(Command::Prompt("go".into()));
        assert_eq!(t.until_idle().await.1, Outcome::Done);
        let saved = format!("{:?}", t.saved());
        assert!(saved.contains("as background job 1, as you asked") && saved.contains("second\\n") && !saved.contains("Not run"), "{saved}");
        assert!(host.has_jobs());
        std::fs::write(t.dir.path().join("go"), "").unwrap();
        t.until_saved("finished\\n").await;
        assert!(!host.has_jobs());
        // Those of a script that went on are saved with its result.
        let text = std::fs::read_to_string(&t.path).unwrap();
        let with: Vec<&str> = text.lines().filter(|line| line.contains(r#""calls":["line 1: "#)).collect();
        assert_eq!(with.len(), if in_scripts { 2 } else { 0 });
        assert!(!in_scripts || with[1].contains("Background job 1"), "{with:?}");
    }
}

#[tokio::test]
async fn stopping_the_work_leaves_jobs_alone() {
    let steps = vec![
        Step::Call("bash", json!({"command": UNTIL_GO})),
        Step::Hang,
        Step::Say("got it"),
    ];
    let (mut t, host) = impatient(ToolMode::Separate, SHORT, steps);
    t.agent.send(Command::Prompt("go".into()));
    t.requested(2).await;
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
    assert!(host.has_jobs());
    std::fs::write(t.dir.path().join("go"), "").unwrap();
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert!(!host.stop_job(1));
}

#[tokio::test]
async fn jobs_can_be_stopped_and_end_with_the_session() {
    let sleep = || Step::Call("bash", json!({"command": "sleep 60"}));
    // Its result may come along with a reply, or start another turn.
    let steps = vec![sleep(), Step::Call("jobs", json!({"stop": 1})), Step::Say("stopping"), Step::Say("stopped")];
    let (t, host) = impatient(ToolMode::Separate, SHORT, steps);
    t.agent.send(Command::Prompt("go".into()));
    t.until_saved("Background job 1 (bash sleep 60) failed after").await;
    assert!(!host.has_jobs() && !host.stop_job(1));

    let (mut t, host) = impatient(ToolMode::Separate, SHORT, vec![sleep(), Step::Say("on")]);
    t.agent.send(Command::Prompt("go".into()));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert!(host.has_jobs());
    tokio::time::timeout(Duration::from_secs(5), host.close()).await.expect("the job went on");
    assert!(!host.has_jobs());
}

#[cfg(unix)]
#[tokio::test]
async fn what_runs_can_be_read_until_it_ends() {
    let command = format!("echo Open the link; {UNTIL_GO}");
    for tool_mode in [ToolMode::Separate, ToolMode::Lua] {
        let call = match tool_mode {
            ToolMode::Separate => Step::Call("bash", json!({"command": command})),
            ToolMode::Lua => Step::Call("run_parallel", json!({"scripts": [format!("print(bash('{command}').output)")]})),
        };
        let (mut t, host) = impatient(tool_mode, SHORT, vec![call, Step::Say("meanwhile"), Step::Say("got it")]);
        t.agent.send(Command::Prompt("go".into()));
        let (events, outcome) = t.until_idle().await;
        assert_eq!(outcome, Outcome::Done);
        assert!(events.iter().any(|event| matches!(event, Event::BecameJob { job: 1, .. })));
        assert!(!events.iter().any(|event| matches!(event, Event::ToolEnd { .. })));
        let calls = host.calls();
        let started = events.iter().filter_map(|event| match event {
            Event::ToolStart(call) => Some(call.id.to_string()),
            _ => None,
        });
        assert_eq!(calls.iter().map(|call| call.id.clone()).collect::<Vec<_>>(), started.collect::<Vec<_>>());
        assert_eq!(calls.len(), if tool_mode == ToolMode::Lua { 2 } else { 1 });
        assert!(calls.iter().all(|call| call.job == Some(1)));
        let bash = calls.last().unwrap();
        let output = bash.output.as_ref().unwrap();
        assert!(bash.tool == "bash" && bash.about.starts_with("bash echo Open the link") && output.last > bash.since);
        assert_eq!((output.tail.as_str(), output.bytes), ("Open the link\n", 14));
        assert!(host.list_jobs().ends_with("\n  printed 0s ago: Open the link"), "{}", host.list_jobs());
        std::fs::write(t.dir.path().join("go"), "").unwrap();
        let (events, outcome) = t.until_idle().await;
        assert_eq!(outcome, Outcome::Done);
        assert_eq!(events.iter().filter(|event| matches!(event, Event::ToolEnd { .. })).count(), calls.len());
        assert!(host.calls().is_empty());
    }
}

#[tokio::test]
async fn an_extension_can_stop_any_call() {
    // One of a script, which goes on, or a call of the model, also as a job.
    let script = "local ok, why = pcall(bash, 'echo hi; sleep 60') print(ok, why) print(bash('echo on').output)";
    for (tool_mode, patience) in [(ToolMode::Lua, LONG), (ToolMode::Separate, LONG), (ToolMode::Separate, SHORT)] {
        let call = match tool_mode {
            ToolMode::Lua => Step::Call("run_parallel", json!({"scripts": [script]})),
            ToolMode::Separate => Step::Call("bash", json!({"command": "echo hi; sleep 60"})),
        };
        let (t, host) = impatient(tool_mode, patience, vec![call, Step::Say("one"), Step::Say("two")]);
        t.agent.send(Command::Prompt("go".into()));
        let call = loop {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let prints = |call: &RunningCall| call.output.as_ref().is_some_and(|output| output.bytes > 0);
            if let Some(call) = host.calls().into_iter().find(prints).filter(|call| call.job.is_some() == (patience == SHORT)) {
                break call;
            }
        };
        assert!(call.stop("too slow") && !call.stop("again"));
        t.until_saved("too slow").await;
        let saved = format!("{:?}", t.saved());
        assert!(saved.contains("hi\\n\\n[Cancelled]\\n[Stopped by the extension : too slow]"), "{saved}");
        assert_eq!(saved.contains("false") && saved.contains("\\non\\n"), tool_mode == ToolMode::Lua, "{saved}");
        assert!(host.calls().is_empty() && !call.stop("late"));
    }
}

/// Has each call with a path wait until there is a file `go`, as for an approval elsewhere.
struct Elsewhere(std::path::PathBuf);

#[async_trait]
impl Extension for Elsewhere {
    fn name(&self) -> &'static str {
        "elsewhere"
    }

    async fn tool_call(&self, call: &ToolCall, _: Option<&dyn tools::Tool>, host: &Host) -> Decision {
        if call.function.arguments.contains_key("path") {
            let _waiting = host.waiting("approval in #ops");
            while !self.0.join("go").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        Decision::Allow
    }
}

#[tokio::test]
async fn a_job_says_what_it_waits_for() {
    for tool_mode in [ToolMode::Separate, ToolMode::Lua] {
        let there = tempfile::tempdir().unwrap();
        // It goes on after the wait, until there is a file `end`.
        let last = "until [ -e end ]; do sleep .01; done";
        let call = match tool_mode {
            ToolMode::Separate => Step::Call("write", json!({"path": "a", "content": "hi"})),
            ToolMode::Lua => Step::Call("run_parallel", json!({"scripts": [format!("write('a', 'hi') bash('{last}')")]})),
        };
        let steps = vec![call, Step::Say("meanwhile"), Step::Say("got it")];
        let (mut t, host) = impatient_with(vec![Arc::new(Elsewhere(there.path().into()))], tool_mode, SHORT, steps);
        t.agent.send(Command::Prompt("go".into()));
        assert_eq!(t.until_idle().await.1, Outcome::Done);
        let told = result(&t.saved()[2]).0;
        assert!(told.contains("as background job 1, after 0s. It waits for approval in #ops. You get"), "{told}");
        assert!(host.list_jobs().ends_with(", waits for approval in #ops"), "{}", host.list_jobs());
        assert!(!t.dir.path().join("a").exists());
        // The call itself, not the script that it is in.
        assert_eq!(host.held_up().len(), 1);
        std::fs::write(there.path().join("go"), "").unwrap();
        if tool_mode == ToolMode::Lua {
            while !t.dir.path().join("a").exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(host.has_jobs() && !host.list_jobs().contains("waits for"));
            std::fs::write(t.dir.path().join("end"), "").unwrap();
        }
        assert_eq!(t.until_idle().await.1, Outcome::Done);
        assert!(!host.has_jobs() && t.dir.path().join("a").exists());
    }
}

/// Asks before each call with a path, and allows it if the answer is the first choice.
struct Asks;

#[async_trait]
impl Extension for Asks {
    fn name(&self) -> &'static str {
        "asks"
    }

    async fn tool_call(&self, call: &ToolCall, _: Option<&dyn tools::Tool>, host: &Host) -> Decision {
        let Some(about) = call.function.arguments.get("path").and_then(|path| path.as_str()) else { return Decision::Allow };
        match host.ask(about, Choices::buttons(["Yes", "No"]).keys("yn").at(1)).await {
            Some(0) => Decision::Allow,
            answer => Decision::Block(format!("answer: {answer:?}")),
        }
    }
}

/// Opens a dialog by hand before each call with a path, and says how it ended.
struct Opens;

#[async_trait]
impl Extension for Opens {
    fn name(&self) -> &'static str {
        "opens"
    }

    async fn tool_call(&self, call: &ToolCall, _: Option<&dyn tools::Tool>, host: &Host) -> Decision {
        let Some(_about) = call.function.arguments.get("path").and_then(|path| path.as_str()) else { return Decision::Allow };
        match host.dialog().await {
            None => Decision::Block("nobody to ask".into()),
            Some(dialog) if dialog.closed_by_user() => Decision::Block("the user closed it before it was shown".into()),
            Some(mut dialog) => {
                dialog.show("What?");
                Decision::Block(match dialog.next().await {
                    Input::Cancelled => "the user closed it once it was shown".into(),
                    Input::Closed => "there is nobody to ask".into(),
                    _ => "something else".into(),
                })
            }
        }
    }
}

/// Offers `ask_user`, so a call to it can be answered or not.
struct AsksUser;

#[async_trait]
impl Extension for AsksUser {
    fn name(&self) -> &'static str {
        "asks-user"
    }

    fn tools(&self, host: &Host) -> Vec<Arc<dyn tools::Tool>> {
        vec![Arc::new(tools::AskUser(host.clone()))]
    }
}

impl Fixture {
    /// Wait for the next dialog to open, without answering it.
    async fn opening(&mut self) -> u64 {
        loop {
            if let Event::Dialog { id, step: DialogStep::Open } = self.agent.next().await.unwrap() {
                return id;
            }
        }
    }

    /// Wait for the next dialog, and say that it can be shown.
    async fn dialog(&mut self) -> u64 {
        let id = self.opening().await;
        self.agent.send(Command::Dialog { id, input: Input::Resize(Area { width: 80, height: 20 }) });
        id
    }

    fn press(&self, id: u64, key: Key) {
        self.agent.send(Command::Dialog { id, input: Input::Key(key.into()) });
    }
}

#[tokio::test]
async fn an_extension_can_ask_about_a_call() {
    let write = |path| Step::Call("write", json!({"path": path, "content": "hi"}));
    let mut t = start(vec![write("a"), write("b"), write("c"), write("d"), Step::Say("ok")], vec![Arc::new(Asks)]);
    t.agent.send(Command::Prompt("go".into()));
    let first = t.dialog().await;
    t.press(first, Key::Char('y'));
    let second = t.dialog().await;
    // An answer that comes late is not for the next question.
    t.press(first, Key::Char('y'));
    t.press(second, Key::Enter);
    let third = t.dialog().await;
    t.press(third, Key::Esc);
    let fourth = t.dialog().await;
    t.agent.send(Command::Dialog { id: fourth, input: Input::Closed });
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let there = ["a", "b", "c", "d"].map(|name| t.dir.path().join(name).exists());
    assert_eq!(there, [true, false, false, false]);
    assert!(result(&t.saved()[4]).0.contains("answer: Some(1)"));
}

#[tokio::test]
async fn a_user_who_closes_a_dialog_is_told_apart_from_nobody_to_ask() {
    let write = |path| Step::Call("write", json!({"path": path, "content": "hi"}));
    let mut t = start(vec![write("a"), write("b"), write("c"), Step::Say("ok")], vec![Arc::new(Opens)]);
    t.agent.send(Command::Prompt("go".into()));
    // Closed with Ctrl+C before it was drawn.
    let first = t.opening().await;
    t.agent.send(Command::Dialog { id: first, input: Input::Cancelled });
    // Nobody to ask, as in `odla "..."`.
    let second = t.opening().await;
    t.agent.send(Command::Dialog { id: second, input: Input::Closed });
    // Closed with Ctrl+C once drawn.
    let third = t.dialog().await;
    t.agent.send(Command::Dialog { id: third, input: Input::Cancelled });
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let there = ["a", "b", "c"].map(|name| t.dir.path().join(name).exists());
    assert_eq!(there, [false, false, false]);
    let saved = format!("{:?}", t.saved());
    assert!(saved.contains("the user closed it before it was shown"), "{saved}");
    assert!(saved.contains("nobody to ask"), "{saved}");
    assert!(saved.contains("the user closed it once it was shown"), "{saved}");
}

#[tokio::test]
async fn ask_user_says_who_did_not_answer() {
    let ask = || Step::Call("ask_user", json!({"question": "Which?"}));
    let mut t = start(vec![ask(), ask(), ask(), Step::Say("ok")], vec![Arc::new(AsksUser)]);
    t.agent.send(Command::Prompt("go".into()));
    // The user closes it with Ctrl+C before it is drawn.
    let first = t.opening().await;
    t.agent.send(Command::Dialog { id: first, input: Input::Cancelled });
    // There is nobody to ask.
    let second = t.opening().await;
    t.agent.send(Command::Dialog { id: second, input: Input::Closed });
    // The user dismisses it with Esc.
    let third = t.dialog().await;
    t.press(third, Key::Esc);
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let saved = format!("{:?}", t.saved());
    assert!(saved.contains("The user closed the question with Ctrl+C without answering."), "{saved}");
    assert!(saved.contains("There was no answer, as there is nobody to ask here."), "{saved}");
    assert!(saved.contains("The user dismissed the question without answering."), "{saved}");
    assert!(!saved.contains("dismissed the question or is not there to ask"), "{saved}");
}

#[tokio::test]
async fn dialogs_open_one_after_another_and_close_with_the_work() {
    let reads = Step::Call("run_parallel", json!({"scripts": ["parallel({read, 'a'}, {read, 'b'})"]}));
    let (mut t, _host) = impatient_with(vec![Arc::new(Asks)], ToolMode::Lua, LONG, vec![reads]);
    t.agent.send(Command::Prompt("go".into()));
    let first = t.dialog().await;
    t.press(first, Key::Enter);
    let mut closed = false;
    let second = loop {
        match t.agent.next().await.unwrap() {
            Event::Dialog { id, step: DialogStep::Close } if id == first => closed = true,
            Event::Dialog { id, step: DialogStep::Open } => break id,
            _ => {}
        }
    };
    assert!(closed && second != first);
    t.agent.send(Command::Abort);
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Aborted);
    assert!(events.iter().any(|event| matches!(event, Event::Dialog { id, step: DialogStep::Close } if *id == second)));
}

/// Notes what the agent does, as one that tells another program would see it.
#[derive(Default)]
struct Sees(Mutex<Vec<&'static str>>);

impl Extension for Sees {
    fn name(&self) -> &'static str {
        "sees"
    }

    fn on_event(&self, event: &Event, _: &Host) {
        self.0.lock().unwrap().push(match event {
            Event::Prompt { .. } => "prompt",
            Event::Dialog { step: DialogStep::Open, .. } => "open",
            Event::Dialog { step: DialogStep::Close, .. } => "close",
            Event::Idle(_) => "idle",
            _ => return,
        });
    }
}

/// A session with `ui`, for a script and then a reply.
fn with_ui(script: &str) -> Fixture {
    let steps = vec![Step::Call("run_parallel", json!({"scripts": [script]})), Step::Say("ok")];
    impatient_with(vec![Arc::new(Offers)], ToolMode::Lua, SHORT, steps).0
}

struct Offers;

impl Extension for Offers {
    fn name(&self) -> &'static str {
        "offers"
    }

    fn tools(&self, _: &Host) -> Vec<Arc<dyn tools::Tool>> {
        vec![Arc::new(tools::Ui)]
    }
}

#[tokio::test]
async fn a_script_can_be_an_interface() {
    let mut t = with_ui("local ui = dialog('Pick') ui.show{'one', {text = 'two', style = 'dim'}} local key = ui:next()\n\
        local n = ui.choose('which', {'a', 'b', 'c'}, {at = 2}) local text = ui.input('why', {text = 'x'})\n\
        print(key, n, text, ui.width, ui.height, ui.next(0)) ui.close() print(pcall(ui.next))");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.dialog().await;
    // Longer than a call may take before it becomes a job.
    tokio::time::sleep(3 * SHORT).await;
    for key in [Key::Char(' '), Key::Down, Key::Enter, Key::Char('y'), Key::Enter] {
        t.press(id, key);
    }
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    let text = result(&t.saved()[2]).0;
    assert!(text.contains("space\t3\txy\t80\t19\ttimeout") && text.contains("false") && text.contains("the dialog is closed"), "{text}");
    assert!(text.contains("[dialog \"Pick\" 80x19, 1 view, keys: space, choose 3, input, timeout, ended: the script closed it]"), "{text}");
    assert!(!text.contains("one after another"), "{text}");
    // Its steps are no calls: the script itself started before the dialog.
    assert!(!events.iter().any(|event| matches!(event, Event::ToolStart(_))));
    let shown = events.iter().find_map(|event| match event {
        Event::Dialog { step: DialogStep::Show(view), .. } => Some(view.plain()),
        _ => None,
    });
    assert_eq!(shown.unwrap(), "◆ Pick · from the agent's script\none\ntwo");
}

#[tokio::test]
async fn a_kept_panel_stays_until_the_turn_ends() {
    let script = |code: &str| Step::Call("run_parallel", json!({"scripts": [code]}));
    let steps = vec![
        script("panel('a', 'one', {place = 'below'}) panel('a', 'two', {keep = true, place = 'below'}) panel('b', 'x', {keep = true})"),
        script("panel('a', 'three') panel('b') panel('c', 'own')"),
        Step::Say("ok"),
    ];
    let mut t = impatient_with(vec![Arc::new(Offers)], ToolMode::Lua, SHORT, steps).0;
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    let seen: Vec<String> = events.iter().filter_map(|event| match event {
        // A script's own have its number.
        Event::Panel { key, panel, .. } => Some(format!("{} {}", key.trim_start_matches(|c: char| c.is_ascii_digit()), match panel {
            Some(panel) => format!("{:?} {}", panel.place, panel.view.plain()),
            None => "closed".into(),
        })),
        Event::Reply { .. } => Some("reply".into()),
        _ => None,
    }).collect();
    assert_eq!(seen, [
        "reply", "/a Below one", "/a closed", "kept/a Below two", "kept/b Above x",
        "reply", "kept/a Below three", "kept/b closed", "/c Above own", "/c closed",
        "reply", "kept/a closed",
    ]);
}

/// What the guide says to copy has to work.
#[tokio::test]
async fn the_drawing_in_the_guide_lines_up() {
    let mut t = with_ui("ui = dialog() assert(load(read('odla://ui.md'):match('```lua\\r?\\n(local function view.-)```')))()");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.dialog().await;
    let mut frames = Vec::new();
    // Bounded, like `until_idle`: a guide that stops matching must fail here, not hang the suite.
    while frames.len() < 4 {
        let event = tokio::time::timeout(Duration::from_secs(10), t.agent.next()).await.expect("the guide's drawing was not shown");
        if let Event::Dialog { step: DialogStep::Show(view), .. } = event.unwrap() {
            frames.push(view.plain());
        }
    }
    t.press(id, Key::Char('q'));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    for frame in &frames {
        let rows: Vec<Vec<char>> = frame.lines().skip(1).map(|row| row.chars().collect()).collect();
        assert_eq!(rows[0].get(9), Some(&'┌'), "{frame}");
        assert_eq!(rows[0].get(22), Some(&'┐'), "{frame}");
        assert!(rows.iter().any(|row| row.get(9) == Some(&'└') && row.get(22) == Some(&'┘')), "{frame}");
        // The outer box ends higher in later frames, so rows past it have no edge at those columns.
        for row in &rows {
            let left = row.get(9).copied().unwrap_or(' ');
            let right = row.get(22).copied().unwrap_or(' ');
            assert!("┌│└ ".contains(left) && "┐│┘ ".contains(right) && (left == ' ') == (right == ' '), "{frame}");
        }
    }
    assert!(frames[0] != frames[1] && frames[3].contains("inner"));
}

#[tokio::test]
async fn a_command_as_a_script_says_what_to_do() {
    let mut t = with_ui("git status");
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    assert!(result(&t.saved()[2]).0.contains("print(bash("));
}

#[tokio::test]
async fn a_script_gets_mouse_events() {
    let mut t = with_ui("local ui = dialog('Mouse') ui.show{'one', 'two', 'three'} for _ = 1, 4 do local key, button, x, y = ui.next() print(key, button, x, y) end ui.close()");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.dialog().await;
    // Longer than a call may take before it becomes a job, as in the test above.
    tokio::time::sleep(3 * SHORT).await;
    for input in [
        Input::Mouse { kind: MouseKind::Down(MouseButton::Left), x: 2, y: 3 },
        Input::Mouse { kind: MouseKind::Move, x: 3, y: 4 },
        Input::Mouse { kind: MouseKind::Drag(MouseButton::Right), x: 4, y: 5 },
        Input::Mouse { kind: MouseKind::Up(MouseButton::Left), x: 5, y: 6 },
    ] {
        t.agent.send(Command::Dialog { id, input });
    }
    let (_, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    // Lua counts columns and rows from 1, rows below the title, and the button takes the paste text's place.
    let text = result(&t.saved()[2]).0;
    assert!(text.contains("press\tleft\t3\t3"), "{text}");
    assert!(text.contains("move\tnil\t4\t4"), "{text}");
    assert!(text.contains("drag\tright\t5\t5"), "{text}");
    assert!(text.contains("release\tleft\t6\t6"), "{text}");
}

#[tokio::test]
async fn a_script_can_see_what_was_drawn() {
    let mut t = with_ui("local ui = dialog('See') ui.show{'one', 'two'} local s = ui.snapshot() print('snap=' .. s.clipped_rows .. ',' .. s.clipped_cols .. ',' .. s.lines[2] .. ',' .. ui.height) local key, _, _, y = ui.next() print('y=' .. y) key, _, _, _, shown = ui.next() print('next=' .. key .. ',' .. shown.clipped_rows) ui.close()");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.dialog().await;
    tokio::time::sleep(3 * SHORT).await;
    t.agent.send(Command::Dialog { id, input: Input::Shown(Shown { lines: vec!["a title".into(), "that wraps".into(), "one".into(), "two".into()], head: 2, clipped_rows: 2, clipped_cols: 1 }) });
    t.agent.send(Command::Dialog { id, input: Input::Mouse { kind: MouseKind::Down(MouseButton::Left), x: 0, y: 2 } });
    t.press(id, Key::Char('q'));
    let (_, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    let text = result(&t.saved()[2]).0;
    assert!(text.contains("snap=2,1,two,18") && text.contains("y=1\n") && text.contains("next=q,2"), "{text}");
    assert!(text.contains("[dialog \"See\" 80x18, 1 view, keys: press, q, ended: the script closed it, last view 2 lines, clipped 2 rows, 1 cols]"), "{text}");
}

#[tokio::test]
async fn what_a_script_shows_goes_with_it() {
    let mut t = with_ui("panel('a', 'one') panel('b', 'two') panel('a') local ui = dialog() ui.show('x') error('oops')");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.dialog().await;
    let (events, _) = t.until_idle().await;
    assert!(events.iter().any(|event| matches!(event, Event::Dialog { id: of, step: DialogStep::Close } if *of == id)));
    let left: Vec<_> = events.iter().filter_map(|event| match event {
        Event::Panel { key, panel: None, .. } => Some(key.rsplit('/').next().unwrap()),
        _ => None,
    }).collect();
    // `a` may have been closed before the dialog came.
    assert_eq!(left.last(), Some(&"b"));
    let text = result(&t.saved()[2]).0;
    assert!(text.contains("[dialog 80x19, 1 view, ended: the script ended while the dialog was open]"), "{text}");
}

#[tokio::test]
async fn a_parked_dialog_lets_the_model_and_others_go_on() {
    let script = "local ui = dialog('Pick') ui.show('one') print('got ' .. ui.next()) ui.close()";
    let steps = vec![
        Step::Call("run_parallel", json!({"scripts": [script]})),
        Step::Call("run_parallel", json!({"scripts": ["print(pcall(read, 'a'))"]})),
        Step::Say("answered"),
        Step::Say("ok"),
    ];
    let (mut t, host) = impatient_with(vec![Arc::new(Offers), Arc::new(Asks)], ToolMode::Lua, LONG, steps);
    t.agent.send(Command::Prompt("go".into()));
    let first = t.dialog().await;
    while !matches!(t.agent.next().await.unwrap(), Event::Dialog { step: DialogStep::Parkable, .. }) {}
    assert!(host.dialog_in_turn(first));
    t.agent.send(Command::ParkDialog { id: first, parked: true });
    t.agent.send(Command::Prompt("what is one?".into()));
    // The model goes on, and what it does can ask while the first one is aside.
    let second = t.dialog().await;
    assert!(host.has_jobs() && !host.dialog_in_turn(first));
    // It cannot come back over that.
    t.agent.send(Command::ParkDialog { id: first, parked: false });
    t.press(second, Key::Char('y'));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    t.agent.send(Command::ParkDialog { id: first, parked: false });
    t.press(first, Key::Char('q'));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert!(!host.has_jobs());
    let saved = format!("{:?}", t.saved());
    assert!(saved.contains("got q"), "{saved}");
}

#[tokio::test]
async fn a_user_who_closes_a_dialog_gets_no_other() {
    let mut t = with_ui("local ui = dialog() ui.show('x') print(ui.next()) print(pcall(ui.show, 'y')) ui.close() print(pcall(dialog))");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.dialog().await;
    t.agent.send(Command::Dialog { id, input: Input::Cancelled });
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let text = result(&t.saved()[2]).0;
    assert!(text.starts_with("nil") && text.matches("the user closed the dialog").count() == 2, "{text}");
    assert!(text.contains(", ended: the user pressed Ctrl+C"), "{text}");
}

#[tokio::test]
async fn a_user_who_closes_a_dialog_before_it_is_drawn_gets_no_other() {
    let mut t = with_ui("local ok, why = pcall(dialog) print(ok, why) print(pcall(dialog))");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.opening().await;
    t.agent.send(Command::Dialog { id, input: Input::Cancelled });
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let text = result(&t.saved()[2]).0;
    assert!(text.contains("the user closed the dialog with Ctrl+C. Do not open another unless they ask"), "{text}");
    assert!(text.contains("could not open: the user closed the dialog with Ctrl+C"), "{text}");
    assert!(!text.contains("nobody to ask"), "{text}");
}

#[tokio::test]
async fn a_script_gets_no_dialog_where_there_is_nobody_to_ask() {
    let mut t = with_ui("local ok, why = pcall(dialog) print(ok, why) print(pcall(dialog))");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.opening().await;
    t.agent.send(Command::Dialog { id, input: Input::Closed });
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let text = result(&t.saved()[2]).0;
    assert!(text.contains("there is nobody to ask"), "{text}");
    assert!(text.contains("could not open: there is nobody to ask"), "{text}");
    assert!(!text.contains("the user closed the dialog"), "{text}");
}

#[tokio::test]
async fn a_dialog_whose_front_end_goes_away_is_not_a_user_who_closed_it() {
    let mut t = with_ui("local ui = dialog() ui.show('x') print(ui.next()) print(pcall(ui.show, 'y')) ui.close() print(pcall(dialog))");
    t.agent.send(Command::Prompt("go".into()));
    let id = t.dialog().await;
    t.agent.send(Command::Dialog { id, input: Input::Closed });
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    let text = result(&t.saved()[2]).0;
    assert!(text.starts_with("nil"), "{text}");
    assert!(text.contains(", ended: there is nobody to ask"), "{text}");
    assert!(!text.contains("the user closed the dialog"), "{text}");
    assert!(!text.contains("the user pressed Ctrl+C"), "{text}");
}

#[tokio::test]
async fn a_dialog_ends_with_the_turn() {
    let mut t = with_ui("local ui = dialog() ui.show('x') ui.next()");
    t.agent.send(Command::Prompt("go".into()));
    t.dialog().await;
    t.agent.send(Command::Abort);
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Aborted);
    assert!(events.iter().any(|event| matches!(event, Event::Dialog { step: DialogStep::Close, .. })));
}

#[tokio::test]
async fn an_extension_sees_the_dialogs_of_another() {
    let write = |path| Step::Call("write", json!({"path": path, "content": "hi"}));
    let sees = Arc::new(Sees::default());
    let mut t = start(vec![write("a"), write("b")], vec![Arc::new(Asks), sees.clone()]);
    t.agent.send(Command::Prompt("go".into()));
    let first = t.dialog().await;
    assert_eq!(*sees.0.lock().unwrap(), ["prompt", "open"]);
    t.press(first, Key::Char('y'));
    t.dialog().await;
    t.agent.send(Command::Abort);
    assert_eq!(t.until_idle().await.1, Outcome::Aborted);
    assert_eq!(*sees.0.lock().unwrap(), ["prompt", "open", "close", "open", "close", "idle"]);
}

#[tokio::test]
async fn a_call_waits_for_the_user_however_long() {
    let steps = vec![Step::Call("write", json!({"path": "a", "content": "hi"})), Step::Say("ok")];
    let (mut t, host) = impatient_with(vec![Arc::new(Asks)], ToolMode::Separate, SHORT, steps);
    t.agent.send(Command::Prompt("go".into()));
    let id = t.dialog().await;
    tokio::time::sleep(3 * SHORT).await;
    assert!(!host.has_jobs());
    assert_eq!(host.held_up().len(), 1);
    t.press(id, Key::Char('y'));
    assert_eq!(t.until_idle().await.1, Outcome::Done);
    assert!(t.dir.path().join("a").exists());
}

#[tokio::test]
async fn each_tool_says_how_its_calls_look() {
    let t = start(vec![], vec![]);
    let show = |name: &str, arguments| {
        let name = name.try_into().unwrap();
        t.agent.show(&ToolCall::from_wire("1", odla_core::message::ToolFunction::new(name, arguments)))
    };
    assert_eq!(show("bash", json!({"command": "ls", "cwd": "/tmp"})), View::code("sh", "/tmp: ls"));
    assert_eq!(show("read", json!({"path": "a", "offset": 5})), "a:5".into());
    assert_eq!(show("write", json!({"path": "a", "content": "1\n2\n"})), "a (2 lines)".into());
    // Of the other mode, no longer there, and with arguments that make no sense.
    assert_eq!(show("run_parallel", json!({"scripts": [" print(1)\n"]})), View::code("lua", "print(1)"));
    assert_eq!(show("gone", json!({"a": 1})), r#"{"a":1}"#.into());
    assert_eq!(show("edit", json!({"path": 5})), "".into());
}

/// Sets a variable and takes one away, and refuses some commands of the user.
struct Venv;

#[async_trait]
impl Extension for Venv {
    fn name(&self) -> &'static str {
        "venv"
    }

    fn session_start(&self, _: &str, _: &Path, host: &Host) {
        host.set_env([("ODLA_VENV".into(), Some("here".into())), ("HOME".into(), None)].into());
    }

    async fn user_command(&self, command: &str, _: &Host) -> Result<(), String> {
        match command {
            "wait" => std::future::pending().await,
            "rm" => Err("not that".into()),
            _ => Ok(()),
        }
    }
}

const SHOW_ENV: &str = "echo ${ODLA_VENV-none} ${HOME-none}";

#[cfg(unix)]
#[tokio::test]
async fn an_extension_sets_the_environment_of_all_commands() {
    let code = format!("print(bash('{SHOW_ENV}').output) print(io.popen('{SHOW_ENV}'):read('a')) os.execute('{SHOW_ENV}')");
    let mut t = start_with(ToolMode::Lua, vec![Step::Call("run_parallel", json!({"scripts": [code]})), Step::Say("ok")], vec![Arc::new(Venv)]);
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    assert_eq!(result(&t.saved()[2]).0.matches("here none").count(), 3, "{}", result(&t.saved()[2]).0);
    t.agent.send(shell(SHOW_ENV, true));
    assert_eq!(t.shell_output().await.trim(), "here none");
}

#[tokio::test]
async fn an_extension_can_refuse_a_command_of_the_user() {
    let mut t = start(vec![], vec![Arc::new(Venv)]);
    t.agent.send(shell("rm", true));
    assert_eq!(t.shell_output().await, "not that");
    t.agent.send(shell("wait", false));
    t.agent.send(Command::StopShell);
    assert!(t.shell_output().await.contains("Cancelled"));
}

#[tokio::test]
async fn an_extension_sees_the_commands_of_a_script() {
    let code = "print(pcall(os.execute, 'touch a')) print(pcall(io.popen, 'touch b'))";
    let mut t = start_with(ToolMode::Lua, vec![Step::Call("run_parallel", json!({"scripts": [code]})), Step::Say("ok")], vec![Arc::new(NoCommands)]);
    t.agent.send(Command::Prompt("go".into()));
    t.until_idle().await;
    assert!(!t.dir.path().join("a").exists() && !t.dir.path().join("b").exists());
}

struct NoCommands;

#[async_trait]
impl Extension for NoCommands {
    fn name(&self) -> &'static str {
        "no-commands"
    }

    async fn tool_call(&self, call: &ToolCall, _: Option<&dyn tools::Tool>, _: &Host) -> Decision {
        if call.function.name.as_str() == "bash" { Decision::Block("no commands".into()) } else { Decision::Allow }
    }
}

/// Notes each call, and whether a script made it.
#[derive(Default)]
struct Origins(Mutex<Vec<(String, bool, Option<PathBuf>)>>);

#[async_trait]
impl Extension for Origins {
    fn name(&self) -> &'static str {
        "origins"
    }

    async fn tool_call(&self, call: &ToolCall, _: Option<&dyn tools::Tool>, host: &Host) -> Decision {
        self.0.lock().unwrap().push((call.function.name.to_string(), host.in_script(), host.cwd()));
        Decision::Allow
    }
}

#[tokio::test]
async fn an_extension_knows_where_a_call_comes_from() {
    for (tool_mode, step, expected) in [
        (ToolMode::Lua, Step::Call("run_parallel", json!({"scripts": ["bash('true')"]})), vec![("run_parallel", false), ("bash", true)]),
        (ToolMode::Separate, Step::Call("bash", json!({"command": "true"})), vec![("bash", false)]),
    ] {
        let origins = Arc::new(Origins::default());
        let mut t = start_with(tool_mode, vec![step, Step::Say("ok")], vec![origins.clone()]);
        t.agent.send(Command::Prompt("go".into()));
        t.until_idle().await;
        let cwd = Some(t.dir.path().to_path_buf());
        let expected: Vec<_> = expected.into_iter().map(|(tool, in_script)| (tool.to_string(), in_script, cwd.clone())).collect();
        assert_eq!(*origins.0.lock().unwrap(), expected);
    }
}

/// Notes the state at the start, and at each event that changes it.
#[derive(Default)]
struct Watches(Mutex<Vec<(&'static str, SessionState)>>);

#[async_trait]
impl Extension for Watches {
    fn name(&self) -> &'static str {
        "watches"
    }

    fn session_start(&self, _: &str, _: &Path, host: &Host) {
        self.0.lock().unwrap().push(("start", host.state()));
    }

    fn on_event(&self, event: &Event, host: &Host) {
        let what = match event {
            Event::Prompt { .. } => "prompt",
            Event::Reply { .. } => "reply",
            Event::Compacted { .. } => "compacted",
            _ => return,
        };
        self.0.lock().unwrap().push((what, host.state()));
    }
}

#[tokio::test]
async fn an_extension_reads_the_state_without_any_tool_call() {
    let watches = Arc::new(Watches::default());
    let steps = vec![Step::Fill("one", 5000), Step::Say("SUMMARY")];
    let (mut t, host) = impatient_with(vec![watches.clone()], ToolMode::Separate, LONG, steps);
    // Before the agent had a chance to run.
    assert_eq!(host.state().model, "a/model");
    t.turn(&"a".repeat(400)).await;
    t.agent.send(Command::SetEffort(Effort::High));
    t.agent.send(Command::Compact);
    t.until_idle().await;
    assert_eq!(host.state().effort, Effort::High);

    let seen = std::mem::take(&mut *watches.0.lock().unwrap());
    assert_eq!(seen.iter().map(|(what, _)| *what).collect::<Vec<_>>(), ["start", "prompt", "reply", "compacted"]);
    let start = &seen[0].1;
    assert_eq!((start.model.as_str(), start.effort, start.context, start.trusted), ("a/model", Effort::Medium, 0, true));
    assert!(start.limit.is_some_and(|limit| limit < 100_000));
    assert!((100..200).contains(&seen[1].1.context));
    assert_eq!(seen[2].1.context, 5000);
    assert!(seen[3].1.context < 1000);
}

#[tokio::test]
async fn an_agent_that_was_replaced_leaves_the_state_alone() {
    let (t, host) = impatient_with(Vec::new(), ToolMode::Separate, LONG, vec![]);
    let (session, history) = (Session::create_in(t.dir.path(), Path::new("/p")), Vec::new());
    let other = Config { model_name: "b/model".into(), host: host.clone(), ..config(t.model.clone(), t.dir.path()) };
    let mut new = Agent::spawn(other, session, history);
    t.agent.send(Command::SetEffort(Effort::High));
    // Its output shows that the first agent took up the command before it.
    let mut old = t;
    old.agent.send(shell("echo hi", false));
    old.shell_output().await;
    assert_eq!((host.state().model.as_str(), host.state().effort), ("b/model", Effort::Medium));
    new.send(Command::SetEffort(Effort::Low));
    new.send(shell("echo hi", false));
    while !matches!(new.next().await.unwrap(), Event::ShellEnd { .. }) {}
    assert_eq!(host.state().effort, Effort::Low);
}

/// Switches with `/use`.
struct Switches;

#[async_trait]
impl Extension for Switches {
    fn name(&self) -> &'static str {
        "switches"
    }

    fn commands(&self) -> &'static [CommandSpec] {
        &[CommandSpec { name: "use", about: "" }]
    }

    async fn command(&self, _: &str, model: &str, host: &Host) -> anyhow::Result<String> {
        host.set_model(model).await?;
        Ok(format!("now {}", host.state().model))
    }
}

#[tokio::test]
async fn a_command_changes_the_model_and_goes_on_with_the_new_agent() {
    let (mut t, host) = impatient_with(vec![Arc::new(Switches)], ToolMode::Separate, LONG, vec![]);
    let run = || Command::Run { name: "use".into(), arguments: "b/model".into() };
    let wanted = async |t: &mut Fixture| match t.agent.next().await.unwrap() {
        Event::SetModel { name, done } => (name, done),
        event => panic!("{event:?}"),
    };
    // A front end that cannot do it drops the event.
    t.agent.send(run());
    drop(wanted(&mut t).await);
    assert!(matches!(t.agent.next().await, Some(Event::Warning(text)) if text.contains("cannot be changed")));

    t.agent.send(run());
    let (name, done) = wanted(&mut t).await;
    assert_eq!(name, "b/model");
    let session = Session::create_in(t.dir.path(), Path::new("/p"));
    let other = Config { model_name: name, host: host.clone(), ..config(t.model.clone(), t.dir.path()) };
    t.agent = Agent::spawn(other, session, Vec::new());
    done.send(Ok(())).unwrap();
    assert!(matches!(t.agent.next().await, Some(Event::Note(text)) if text == "now b/model"));
}

struct Names;

#[async_trait]
impl Extension for Names {
    fn name(&self) -> &'static str {
        "names"
    }

    fn session_start(&self, _: &str, _: &Path, host: &Host) {
        host.name_session(Some("mine"));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_name_given_at_the_start_is_saved_with_the_first_message() {
    let mut t = start(vec![Step::Say("done")], vec![Arc::new(Names)]);
    t.turn("go").await;
    let list = Session::list_in(&t.dir.path().join("sessions"), Path::new("/p")).unwrap();
    assert_eq!(list[0].title, "mine");
}

/// Adds text only when it can see both parts of the reply.
struct Shows(&'static str, Mutex<Option<(String, PathBuf)>>);

#[async_trait]
impl Extension for Shows {
    fn name(&self) -> &'static str {
        self.0
    }

    fn session_start(&self, _: &str, _: &Path, host: &Host) {
        *self.1.lock().unwrap() = host.session();
    }

    fn show_reply(&self, reply: ShownReply<'_>, host: &Host) -> Option<String> {
        assert_eq!(*self.1.lock().unwrap(), host.session());
        (reply.markdown.contains("#8") && reply.markdown.contains("owner/repo"))
            .then(|| format!("{}{}", reply.markdown, self.0))
    }
}

#[cfg(unix)]
#[tokio::test]
async fn extensions_show_whole_replies_live_and_with_the_right_session_on_replay() {
    let text = "#8 is ready.\n\nIn owner/repo.";
    let (mut t, host) = impatient_with(
        vec![Arc::new(Shows("1", Mutex::default())), Arc::new(Shows("2", Mutex::default()))],
        ToolMode::Separate, LONG,
        vec![Step::Message(vec![AssistantContent::text("#8 is ready."), AssistantContent::text("In owner/repo.")])],
    );
    t.agent.send(Command::Prompt("go".into()));
    let (events, outcome) = t.until_idle().await;
    assert_eq!(outcome, Outcome::Done);
    let [Event::Reply { id, message, .. }] = events.iter().filter(|e| matches!(e, Event::Reply { .. })).collect::<Vec<_>>()[..] else {
        panic!("expected one completed reply")
    };
    let Message::Assistant(reply) = message.as_ref() else { panic!("no reply") };
    assert_eq!(reply.content.len(), 2);
    let shown = ShownReply { markdown: text, id: *id, has_tool_calls: false, replay_before: None };
    let expected = format!("{text}12");
    assert_eq!(t.agent.show_reply(shown).as_deref(), Some(expected.as_str()));
    assert_eq!(t.agent.show_reply(ShownReply { markdown: "#8", ..shown }), None);
    assert_eq!(&t.saved()[1], message.as_ref());

    let (mut saved, _) = Session::open(&t.path).unwrap();
    assert_eq!(saved.ids()[1], *id);
    saved.append(&Message::user("not on the branch that is replayed")).unwrap();
    let tree = Session::tree(&t.path).unwrap();
    let (session, history) = tree[1].select(&t.path).unwrap();
    let other = Session::create_in(t.dir.path(), Path::new("/p"));
    t.agent = Agent::spawn(Config { host: host.clone(), ..config(t.model.clone(), t.dir.path()) }, other, Vec::new());
    host.stop();
    t.agent = Agent::spawn_replaying(
        Config {
            host: host.clone(),
            extensions: vec![Arc::new(Shows("1", Mutex::default())), Arc::new(Shows("2", Mutex::default()))],
            ..config(t.model.clone(), t.dir.path())
        },
        session, history,
        |agent, session, history| {
            assert_eq!(host.session(), Some((session.id.clone(), t.path.clone())));
            assert_eq!(session.ids()[1], *id);
            assert_eq!(history.len(), 2);
            assert_eq!(history[0].as_ref(), &Message::user("go"));
            assert_eq!(history[1].as_ref(), message.as_ref());
            let shown = ShownReply { replay_before: Some(&history[..1]), ..shown };
            assert_eq!(agent.show_reply(shown).as_deref(), Some(expected.as_str()));
        },
    );
}
