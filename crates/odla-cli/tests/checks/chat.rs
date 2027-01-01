//! The interface.

use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

use super::*;
use crate::term::eventually;

const MODEL: &str = "glm-5.3-flash 1M ";

fn show_results() -> Home {
    Home::new("show_results = true")
}

#[test]
fn the_welcome_stays_until_the_first_prompt() {
    let home = show_results();
    let term = home.open(&[]);
    term.shows(&[(MODEL, 1), ("╱╲╱╲╱", 1), ("╭───╮ ╭───┤", 1), ("✦", 1), ("Ask odla…", 1), ("Recent sessions", 1)]);
    assert!(!term.grid().all().lines().any(|line| !line.is_empty() && line.chars().all(|char| char == '─')));
    term.keys("hello");
    term.shows(&[("› hello", 1), ("Recent sessions", 1)]);
    term.keys(ENTER);
    home.idle(&term, 1);
    term.shows(&[("› hello", 1), ("  Plan", 1), ("Recent sessions", 0)]);
    term.keys("/new\r");
    term.shows(&[("New session.", 1), ("╱╲╱╲╱", 2), ("╭───╮ ╭───┤", 2)]);
    drop(term);
    home.settings("logo = 'small'");
    // The logo is transparent, and the last session is there to go on with.
    home.start(home.interactive(&[]), 90, 30).shows(&[("▀", 0), ("╭───╮ ╭───┤", 1), ("╰─ hello", 1), ("Shortcuts", 1)]);
}

#[test]
fn text_is_wrapped_again_for_a_new_width() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys("usetool\r");
    home.idle(&term, 2);
    let rows = |text: &'static str| move |grid: &term::Grid| grid.rows().lines().filter(|line| line.contains(text)).count() == 2;
    term.resize(38, 24);
    term.shows(&[("✦", 0), ("╱╲╱╲╱", 1), ("╭───╮ ╭───┤", 1)]);
    term.resize(30, 24);
    term.resize(100, 24);
    term.until("wrapped by odla for the new width", rows("wrap when the pane is narrow, with code in it."));
    term.resize(38, 24);
    term.until("at words", |grid| {
        grid.rows().lines().filter(|line| line.starts_with("  ") && line.ends_with("narrow pane")).count() == 2
    });
    term.shows(&[("▸ bash  printf", 1), ("› hello", 1)]);
    term.resize(100, 24);
    term.shows(&[(MODEL, 1), ("LAST-LINE", 2), ("▸ bash  printf", 1), ("▸ lua   print", 1), ("› hello", 1)]);
}

#[test]
fn the_menu_completes_commands_and_skills() {
    let home = show_results();
    home.skill("try-me", "Tries it.", "SKILL-BODY");
    home.skill("try-too", "Another.", "");
    let term = home.open(&[]);
    term.keys("/try");
    term.shows(&[("/try-me ", 1), ("/try-too ", 1)]);
    term.keys(DOWN);
    term.keys(ENTER);
    term.shows(&[("› /try-too", 1), ("Another.", 0)]);
    term.keys(&ctrl('c'));
    term.shows(&[("› /try", 0)]);
    term.keys("/try");
    term.shows(&[("Another.", 1)]);
    term.keys(ESC);
    term.shows(&[("› /try", 1), ("Another.", 0)]);
    term.keys(&ctrl('c'));
    term.shows(&[("› /try", 0)]);
    term.keys("/skills\r");
    term.shows(&[("/try-me  Tries it.", 1)]);
    term.keys("/ry-m\tnow\r");
    home.idle(&term, 1);
    term.shows(&[("› /try-me now", 1), ("SKILL-BODY", 0)]);
    assert_eq!(home.logged("SKILL-BODY"), 1);
}

#[test]
fn prompts_wait_and_come_back_while_it_works() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("slow one\r");
    term.shows(&[("word0 ", 1)]);
    term.keys(&format!("queued next{ALT_ENTER}steer now{ENTER}"));
    term.shows(&[("⏳ queued next", 1), ("⎈ steer now", 1)]);
    term.keys(ALT_UP);
    term.shows(&[("› steer now", 1), ("⎈ steer now", 0), ("⏳ queued next", 1)]);
    term.keys(&ctrl('c'));
    term.keys(SHIFT_TAB);
    term.shows(&[("glm-5.3-flash 1M H ·", 1)]);
    term.keys(&SHIFT_TAB.repeat(2));
    term.shows(&[("glm-5.3-flash 1M Max ·", 1)]);
    term.keys(&SHIFT_TAB.repeat(2));
    term.shows(&[("glm-5.3-flash 1M L ·", 1)]);
    term.keys(ESC);
    term.shows(&[("Stopped.", 1), ("› queued next", 1)]);
    term.keys(&ctrl('c'));
    term.keys(&format!("line one{SHIFT_ENTER}line two{}line three", ctrl('j')));
    term.shows(&[("  line two", 1), ("  line three", 1)]);
}

#[test]
fn a_prompt_can_be_put_aside() {
    let home = show_results();
    let term = home.open(&[]);
    let stash = ctrl('s');
    term.keys(&stash);
    term.shows(&[("There is no prompt to stash", 1)]);
    term.keys(&format!("my draft{SHIFT_ENTER}- line two{stash}"));
    term.shows(&[("› my draft", 0), ("work · prompt stashed", 1)]);
    term.keys(&stash);
    term.shows(&[("› my draft", 1), ("  - line two", 1), ("prompt stashed", 0)]);
    term.keys(&stash);
    term.shows(&[("prompt stashed", 1)]);
    term.keys(&format!("other{stash}"));
    term.shows(&[("already stashed", 1), ("› other", 1), ("prompt stashed", 1)]);
    term.keys(&ctrl('c'));
    term.keys("/effort low\r");
    term.shows(&[("flash 1M L ·", 1), ("› my draft", 1), ("prompt stashed", 0)]);
    term.keys(&format!("{stash}hello\r"));
    term.shows(&[("› hello", 1), ("› my draft", 1), ("prompt stashed", 0)]);
    home.idle(&term, 1);
    // It does not replace a prompt from the tree.
    term.keys(&stash);
    term.shows(&[("prompt stashed", 1)]);
    term.keys("/tree\r");
    term.shows(&[("Session tree", 1), ("prompt stashed", 0)]);
    term.keys(&format!("{UP}{ENTER}"));
    term.shows(&[("Continuing from the session tree", 1), ("› my draft", 0), ("prompt stashed", 1)]);
    term.keys(&ctrl('c'));
    term.keys("/unstash\r");
    term.shows(&[("› my draft", 1), ("prompt stashed", 0)]);
    term.keys(&ctrl('c'));
    term.shows(&[("› my draft", 0)]);
    term.keys("/unstash\r");
    term.shows(&[("There is no stashed prompt", 1)]);
}

#[test]
fn a_failed_reply_can_be_asked_for_again() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("/retry\r");
    term.shows(&[("There is nothing to retry.", 1)]);
    term.keys("failonce please\r");
    term.shows(&[("MOCK-FORBIDDEN", 1), ("› failonce please", 1)]);
    home.idle(&term, 0);
    term.keys("/retry\r");
    home.idle(&term, 1);
    term.shows(&[("› failonce please", 1), ("› retry", 0), ("LAST-LINE", 1)]);
    assert_eq!(home.logged("failonce please"), 1);
    term.keys("/retry\r");
    term.shows(&[("There is nothing to retry.", 2)]);
    term.keys("/retry now\r");
    term.shows(&[("Use /retry alone.", 1)]);
}

#[test]
fn thinking_is_shown_when_asked_for() {
    let home = show_results();
    let term = home.open(&[]);
    let toggle = ctrl('t');
    term.keys("ponder\r");
    home.idle(&term, 1);
    term.shows(&[("MOCK-PONDERED", 1), ("First thought", 0), ("Second thought", 0)]);
    term.keys(&format!("a draft{toggle}"));
    term.shows(&[("First thought", 1), ("Second thought", 1), ("› a draft", 1), (" · thinking shown", 1)]);
    let text = term.grid().all();
    let places = ["First thought", "Second thought", "MOCK-PONDERED"].map(|part| text.find(part).unwrap());
    assert!(places.is_sorted(), "above the reply: {text}");
    term.keys(&ctrl('c'));
    term.shows(&[("› a draft", 0)]);
    term.keys("ponder on\r");
    term.shows(&[("more3 ", 1), ("First thought", 2), ("Second thought more0", 1)]);
    term.keys(&toggle);
    term.shows(&[("First thought", 0), ("› ponder", 2), ("thinking shown", 0)]);
    term.lines("its last line, next to the spinner", 1, |line| line.starts_with(['◐', '◓', '◑', '◒']) && line.contains(" · Second thought"));
    term.keys(ESC);
    term.shows(&[("Stopped.", 1)]);
    term.keys(&toggle);
    term.shows(&[("First thought", 2), ("Second thought more0", 1)]);
}

#[test]
fn a_reply_can_be_answered_part_by_part() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("/reply\r");
    term.shows(&[("There is no reply to answer yet", 1)]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys("/reply\r");
    term.shows(&[("▌ Plan", 1), ("▌ This is", 0), ("Enter sends all", 1)]);
    term.keys(&format!("{DOWN}why so long{DOWN}{DOWN}not this{SHIFT_ENTER}one"));
    term.shows(&[("  › why so long", 1), ("▌ • second", 1), ("▌ › not this", 1), ("▌   one", 1)]);
    term.keys(ESC);
    term.shows(&[("Enter sends all", 0), ("why so long", 1), ("  > - second", 1)]);
    term.keys(&ctrl('c'));
    term.shows(&[("why so long", 0)]);
    term.keys("/reply\r");
    term.shows(&[("▌ Plan", 1)]);
    term.keys(&format!("{TAB}{TAB}first answer{TAB}second answer{ENTER}"));
    term.shows(&[("› > - first item", 1), ("  first answer", 1), ("  > - second", 1), ("  second answer", 1), ("Enter sends all", 0)]);
    home.idle(&term, 2);
    assert_eq!(home.logged(r"narrow pane\n\nfirst answer\n\n> - second\n\nsecond answer"), 1);
}

#[test]
fn the_part_to_answer_shows_in_a_small_pane() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys("/reply\r");
    term.shows(&[("▌ Plan", 1)]);
    term.keys(&format!("{DOWN}{DOWN}{DOWN}not this{SHIFT_ENTER}one"));
    term.shows(&[("▌   one", 1)]);
    term.resize(60, 12);
    term.until("the marked part", |grid| grid.screen().contains("▌ • second") && grid.screen().contains("▌   one"));
}

#[test]
fn answers_can_be_dropped() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys(&format!("my draft{}", ctrl('s')));
    term.shows(&[("prompt stashed", 1)]);
    let reply = || {
        term.keys("/reply\r");
        term.shows(&[("▌ Plan", 1)]);
    };
    reply();
    term.keys(&format!("{DOWN}{DOWN}{DOWN}not this"));
    term.shows(&[("▌ › not this", 1)]);
    term.keys(ESC);
    term.shows(&[("Enter sends all", 0), ("  > - second", 0), ("> - second", 1)]);
    term.keys(&ctrl('c'));
    term.keys(&ctrl('s'));
    term.shows(&[("› my draft", 1)]);
    term.keys(&ctrl('c'));
    term.shows(&[("› my draft", 0)]);
    reply();
    term.keys("dropped");
    term.shows(&[("dropped", 1)]);
    term.keys(&ctrl('c'));
    term.shows(&[("▌ Plan", 0), ("dropped", 0)]);
    term.keys("slow one\r");
    term.shows(&[("word0 ", 1)]);
    reply();
    term.keys(&format!("meanwhile{ALT_ENTER}"));
    term.shows(&[("⏳ > # Plan", 1), ("meanwhile", 1)]);
}

#[test]
fn the_user_runs_commands() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("!echo to-the-model; exit 3\r");
    term.shows(&[("› ! echo to-the-model", 1), ("  to-the-model", 1), ("exit status: 3", 1), ("  Running", 0)]);
    term.keys("!!echo not-to-the-model\r");
    term.shows(&[("› !! echo not-to-the-model", 1), ("  not-to-the-model", 1)]);
    assert_eq!((home.logged("<command-run-by-user>"), home.logged("not-to-the-model")), (1, 0));
    term.keys("!sleep 61\r");
    term.shows(&[("  Running", 1)]);
    term.keys("!other\r");
    term.shows(&[("Another command is running", 1), ("› !other", 1)]);
    term.keys(&ctrl('c'));
    term.keys("hello\r");
    term.shows(&[("⎈ hello", 1)]);
    term.keys(ESC);
    term.shows(&[("[Cancelled]", 1), ("› hello", 1), ("⎈ hello", 0)]);
    home.idle(&term, 1);
}

#[test]
fn the_tree_goes_back_to_a_prompt() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("first path\r");
    home.idle(&term, 1);
    term.keys("/tree\r");
    term.shows(&[("Session tree", 1), ("● Odla:", 1)]);
    term.keys(&format!("{UP}{ENTER}"));
    term.shows(&[("› first path", 1)]);
    term.keys(&ctrl('c'));
    term.keys("other path\r");
    home.idle(&term, 2);
    term.keys("/tree\r");
    term.shows(&[("├─ You: first path", 1), ("└─ You: other path", 1)]);
}

#[test]
fn leaving_says_how_to_resume() {
    let home = show_results();
    let mut term = home.open(&[]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys(&ctrl('c').repeat(2));
    assert!(term.ends().success());
    term.shows(&[("To resume this session:", 1), (MODEL, 0)]);
    assert!(term.grid().cursor_shown);
    let term = home.open(&["-c"]);
    term.shows(&[("› hello", 1), ("LAST-LINE", 1), ("╭───╮ ╭───┤", 0)]);
}

/// The settings and the prompt that runs a command in `bash`: through a script, or as a
/// tool of its own.
fn mode(separate: bool) -> (Home, fn(&str) -> String) {
    if separate {
        (Home::new("show_results = true defaults.tools = 'separate'"), |command| format!("call:bash {{\"command\":\"{command}\"}}\r"))
    } else {
        (show_results(), |command| format!("lua:print(bash([[{command}]]).output)\r"))
    }
}

/// `name`, with tools in scripts and as separate ones.
macro_rules! in_both_modes {
    ($($name:ident: $test:ident,)*) => {
        mod in_scripts { $(#[test] fn $name() { super::$test(false); })* }
        mod as_separate_tools { $(#[test] fn $name() { super::$test(true); })* }
    };
}

in_both_modes! {
    results_can_be_hidden: results,
    a_call_becomes_a_job: jobs,
    compact_view_shows_the_chat: compact,
    models_see_images: images,
    runaway_input_is_stopped: runaway,
}

fn is_result(line: &str) -> bool {
    matches!(line.trim_end(), "  8" | "  9")
}

fn results(separate: bool) {
    let (home, _) = mode(separate);
    // With scripts, the call and what the script printed both show it.
    let each = if separate { 2 } else { 4 };
    let toggle = ctrl('o');
    let term = home.open(&[]);
    term.keys("usetool\r");
    home.idle(&term, 1);
    term.keys("!echo of-the-user\r");
    term.shows(&[("  of-the-user", 1)]);
    term.lines("results", each, is_result);
    term.keys(&format!("a draft{toggle}"));
    term.lines("results", 0, is_result);
    term.shows(&[("▸ bash  printf", 1), ("LAST-LINE", 1), ("› a draft", 1), ("  of-the-user", 1)]);
    term.keys(&ctrl('c'));
    term.shows(&[("› a draft", 0)]);
    term.keys("usetool\r");
    home.idle(&term, 2);
    term.shows(&[("▸ bash  printf", 2), ("  9", 0), ("earlier lines", 0)]);
    term.keys(&toggle);
    term.lines("results", 2 * each, is_result);
    term.shows(&[("▸ bash  printf", 2), ("› usetool", 2)]);
    term.keys("slow one\r");
    term.shows(&[("word0 ", 1)]);
    term.keys(&toggle);
    term.shows(&[("  9", 0), ("word0 ", 1)]);
}

fn jobs(separate: bool) {
    let (home, call) = mode(separate);
    let term = home.start(home.interactive(&[]), 120, 40);
    term.keys(&call("until [ -e go ]; do sleep .02; done; echo job-is-over"));
    term.shows(&[("▸ bash  until", 1)]);
    term.keys("look at this\r");
    home.idle(&term, 1);
    assert_eq!(home.logged("goes on as background job 1, as a message came in"), 1);
    term.shows(&[("/work · ", 1), (" · 1 background job", 1), ("Waiting for background job 1 ·", 1)]);
    term.keys("/jobs\r");
    term.shows(&[("Background job 1 (", 1), ("  printed nothing so far", 1)]);
    std::fs::write(home.path("work/go"), "").unwrap();
    home.idle(&term, 2);
    assert_eq!(home.logged("Background job 1 ("), 1);
    // In the report that wakes it, and in Lua once more for the script that made the call.
    let shown = |line: &str| line.trim_start_matches(['│', ' ']).trim_end() == "job-is-over";
    term.lines("the job's output", if separate { 2 } else { 3 }, shown);
    term.shows(&[(" · 1 background job", 0)]);
    std::fs::remove_file(home.path("work/go")).unwrap();
    term.keys(&call("until [ -e go ]; do sleep .02; done"));
    term.shows(&[("▸ bash  until", 2)]);
    term.keys("and this\r");
    home.idle(&term, 3);
    term.keys("/reload\r");
    term.shows(&[("Reloads when this session is free", 1)]);
    term.keys(ESC);
    term.shows(&[("Reloads when", 0)]);
    term.keys("/jobs ");
    term.shows(&[("/jobs stop", 1), ("Stop a background job", 1)]);
    term.keys(&format!("{TAB}2\r"));
    home.idle(&term, 4);
    assert_eq!(home.logged("failed after"), 1);
}

#[test]
fn each_call_that_runs_has_a_spinner() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("lua:local wait = \"until [ -e go ]; do sleep .02; done\" parallel({bash, wait}, {bash, wait}, {bash, wait})\r");
    term.lines("three spinners", 1, |line| line.chars().take_while(|char| "◐◓◑◒".contains(*char)).count() == 3);
    std::fs::write(home.path("work/go"), "").unwrap();
    home.idle(&term, 1);
}

fn compact(separate: bool) {
    let (home, call) = mode(separate);
    let toggle = ctrl('e');
    // Compact is the default; the other tests start it with --hide-compact.
    let term = home.start(home.command(&["-m", "openrouter/z-ai/glm-5.3-flash"]), 80, 24);
    term.keys("usetool\r");
    home.idle(&term, 1);
    let finished = |line: &str| line.starts_with("▸ bash  until") || line.starts_with("▸ lua   print");
    term.keys(&toggle);
    term.shows(&[("▸ bash  printf", 1), ("LAST-LINE", 1)]);
    term.keys("!echo of-the-user\r");
    term.shows(&[("  of-the-user", 1)]);
    term.keys(&call("until [ -e go ]; do sleep .02; done; echo compact-over"));
    term.shows(&[("▸ bash  until", 1)]);
    term.keys(&format!("a draft{toggle}"));
    term.shows(&[("▸ bash  until", 1), ("› a draft", 1), ("▸ bash  printf", 0), ("› usetool", 1), ("LAST-LINE", 1), ("› ! echo of-the-user", 1), ("  of-the-user", 1)]);
    std::fs::write(home.path("work/go"), "").unwrap();
    home.idle(&term, 2);
    term.shows(&[("LAST-LINE", 2), ("› a draft", 1)]);
    let printed = |line: &str| line.trim_end() == "  compact-over";
    term.lines("what it printed", 0, printed);
    term.lines("the finished call, for a while", 1, finished);
    // The user's own commands stay too, with what they gave.
    term.keys(&ctrl('c'));
    term.shows(&[("› a draft", 0)]);
    term.keys("!!echo compact-ok\r");
    term.shows(&[("› !! echo compact-ok", 1), ("  compact-ok", 1)]);
    // Errors are not hidden: a failed command stays, with what it gave.
    term.keys("!!echo compact-error; exit 3\r");
    term.shows(&[("› !! echo compact-error", 1), ("  compact-error", 1), ("exit status: 3", 1)]);
    term.keys("/effort off\r");
    term.shows(&[("Use /effort minimal", 1)]);
    term.keys(&toggle);
    term.shows(&[("▸ bash  printf", 1), ("› usetool", 1), ("LAST-LINE", 2)]);
    term.lines("what the finished call gave", if separate { 1 } else { 2 }, printed);
    term.keys(&toggle);
    term.keys("/clear\r");
    term.shows(&[("New session. ─", 1)]);
    // Settings to approve stay, whole: the choices under them name the diff.
    home.settings("providers.openrouter = {api_key_command = 'echo compact-key'}");
    term.keys("/model openrouter/z-ai/glm-5.3-flash\r");
    term.shows(&[("Use the new ones", 1), ("Some settings changed since you approved them", 1), ("+ echo compact-key", 1)]);
    // Also while they wait.
    term.keys(&toggle);
    term.keys(&format!("{DOWN}{ENTER}"));
    term.shows(&[("Use the new ones", 0), (MODEL, 1)]);
    term.keys("usetool\r");
    home.idle(&term, 3);
    term.shows(&[("▸ bash  printf", 2)]);
    term.keys(&toggle);
    term.until("what tools gave is hidden", |grid| !grid.all().lines().any(is_result));
}

/// A PNG of one color, not compressed.
fn png(width: u32, height: u32) -> Vec<u8> {
    let crc = |bytes: &[u8]| !bytes.iter().fold(!0u32, |crc, byte| {
        (0..8).fold(crc ^ u32::from(*byte), |crc, _| if crc & 1 == 1 { crc >> 1 ^ 0xedb8_8320 } else { crc >> 1 })
    });
    let rows: Vec<u8> = (0..height).flat_map(|_| std::iter::once(0).chain((0..width * 3).map(|_| 0x80))).collect();
    let mut data = vec![0x78, 0x01];
    let last = rows.chunks(65535).count() - 1;
    for (at, part) in rows.chunks(65535).enumerate() {
        let length = part.len() as u16;
        data.push(u8::from(at == last));
        data.extend(length.to_le_bytes().into_iter().chain((!length).to_le_bytes()));
        data.extend(part);
    }
    let (a, b) = rows.iter().fold((1u32, 0u32), |(a, b), byte| ((a + u32::from(*byte)) % 65521, (a + u32::from(*byte) + b) % 65521));
    data.extend((b << 16 | a).to_be_bytes());
    let size = [&width.to_be_bytes()[..], &height.to_be_bytes(), &[8, 2, 0, 0, 0]].concat();
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    for (kind, data) in [(b"IHDR", size), (b"IDAT", data), (b"IEND", Vec::new())] {
        let body = [&kind[..], &data].concat();
        png.extend([&(data.len() as u32).to_be_bytes()[..], &body, &crc(&body).to_be_bytes()].concat());
    }
    png
}

fn images(separate: bool) {
    let (home, _) = mode(separate);
    let look = |name: &str| if separate { format!("call:read {{\"path\":\"{name}\"}}\r") } else { format!("lua:inspect(read('{name}'))\r") };
    std::fs::write(home.path("work/small.png"), png(30, 20)).unwrap();
    // macOS writes a narrow space before PM.
    std::fs::write(home.path("work/Screenshot at 1.02.03\u{202f}PM.png"), png(40, 40)).unwrap();
    let term = home.open(&[]);
    for replies in 1..=2 {
        term.keys(&look("small.png"));
        home.idle(&term, replies);
    }
    term.shows(&[("SAW 30x20", 2)]);
    assert_eq!(home.logged("iVBOR"), 0);
    assert_eq!(std::fs::read_dir(home.path("home/images")).unwrap().count(), 1);
    term.keys(&look("Screenshot at 1.02.03 PM.png"));
    home.idle(&term, 3);
    term.shows(&[("SAW 40x40", 1)]);
    if !separate {
        term.keys("lua:local all = parallel({read, \"small.png\"}, {read, \"Screenshot at 1.02.03 PM.png\"}) inspect(\"two\", {all[1], all[2]})\r");
        home.idle(&term, 4);
        term.shows(&[("SAW 30x20 40x40", 1)]);
        term.keys("lua:inspect(read(\"small.png\")) error(\"oh no\")\r");
        home.idle(&term, 5);
        term.shows(&[("oh no]", 1), ("SAW 30x20", 4)]);
    }
    drop(term);
    home.settings(if separate { "defaults = {images = false, tools = 'separate'}" } else { "defaults = {images = false}" });
    let term = home.open(&[]);
    term.keys(&look("small.png"));
    term.shows(&[("SAW NOTHING", 1)]);
}

#[test]
fn a_large_image_is_made_smaller() {
    let home = show_results();
    std::fs::write(home.path("work/large.png"), png(3000, 1500)).unwrap();
    std::fs::write(home.path("smaller.png"), png(200, 100)).unwrap();
    // In the place of what macOS has for it, which is tried first.
    home.tool("sips", &format!("#!/bin/sh\necho \"$*\" > '{0}/asked'\nfor out; do :; done\ncp '{0}/smaller.png' \"$out\"\n", home.path("").display()));
    let term = home.open(&[]);
    term.keys("lua:inspect(read('large.png'))\r");
    home.idle(&term, 1);
    term.shows(&[("SAW 200x100", 1)]);
    let asked = std::fs::read_to_string(home.path("asked")).unwrap();
    assert!(asked.starts_with("-Z 2000 "), "{asked}");
}

#[test]
fn an_image_can_be_pasted() {
    let home = show_results();
    std::fs::write(home.path("small.png"), png(30, 20)).unwrap();
    home.tool("osascript", &format!("#!/bin/sh\n[ ! -e '{0}/copied' ] || cp '{0}/small.png' \"$2\"\n", home.path("").display()));
    // Nor are those of Linux to find what is in the clipboard of whoever runs the tests.
    for name in ["wl-paste", "xclip"] {
        home.tool(name, "#!/bin/sh\nexit 1\n");
    }
    let term = home.open(&[]);
    term.keys(&ctrl('v'));
    term.shows(&[("There is no image in the clipboard", 1)]);
    std::fs::write(home.path("copied"), "").unwrap();
    term.keys(&format!("see {}", ctrl('v')));
    term.until("its file", |grid| {
        let text: String = grid.all().split_whitespace().collect();
        text.contains("›see/") && text.contains("odla-paste-") && text.contains(".png")
    });
}

fn runaway(separate: bool) {
    let (home, _) = mode(separate);
    let writes = format!("Tool input: {}", if separate { "bash" } else { "run_parallel" });
    let term = home.open(&[]);
    term.keys("runaway tool input\r");
    term.shows(&[(&writes, 1)]);
    home.mock.release("runaway");
    term.shows(&[("more than 256 KiB of tool arguments", 1), (&writes, 0), ("▸ ", 0), ("LAST-LINE", 0)]);
    home.idle(&term, 0);
    term.keys("/retry\r");
    home.idle(&term, 1);
}

#[test]
fn keys_can_be_set() {
    let home = Home::new(r#"
        keys["f2"] = "/effort low"
        keys["alt+g"] = "!echo from-a-key"
        keys["alt+t"] = "/try-me now"
        keys["ctrl+s"] = false
        keys["enter"] = "newline"
        keys["ctrl+o"] = "submit"
        keys["ctrl+x"] = "sumbit"
    "#);
    home.skill("try-me", "Tries it.", "SKILL-BODY");
    let submit = ctrl('o');
    let term = home.open(&[]);
    term.shows(&[(r#"keys["ctrl+x"]: there is no `sumbit`"#, 1)]);
    term.keys("one\rtwo");
    term.shows(&[("› one", 1), ("  two", 1)]);
    term.keys("\x1bOQ");
    term.shows(&[("flash 1M L ·", 1), ("› one", 1)]);
    term.keys(&ctrl('s'));
    term.keys("\x1bg");
    term.shows(&[("  from-a-key", 1), ("› one", 1), ("prompt stashed", 0)]);
    term.keys(&submit);
    home.idle(&term, 1);
    assert_eq!(home.logged(r"one\ntwo"), 1);
    term.keys("\x1bt");
    home.idle(&term, 2);
    assert_eq!(home.logged("SKILL-BODY"), 1);
    term.keys(&format!("/help{submit}"));
    term.until("/help has the keys as they are", |grid| {
        grid.all().split_whitespace().collect::<Vec<_>>().join(" ").contains("Ctrl+O sends or steers")
    });
    term.keys(&format!("/reply{submit}"));
    term.shows(&[("Ctrl+O sends all", 1)]);
    term.keys(&format!("an answer{submit}"));
    term.shows(&[("  an answer", 1), ("sends all", 0)]);
}

const PICKER: &str = r#"
    selectable_models = {"openrouter/z-ai/glm-5.3-flash", "openrouter/picker-alpha", "openrouter/picker-beta", "odla-picker-unconfigured/unknown"}
    providers.openrouter = {models = {["picker-alpha"] = {context_window = 257000}, ["picker-beta"] = {default_effort = "high"}}}
"#;

#[test]
fn the_effort_is_one_that_the_model_takes() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("/effort ");
    term.shows(&[("/effort minimal", 1), ("/effort low", 1), ("/effort high", 1), ("the level in use", 1)]);
    term.keys(TAB);
    term.shows(&[("› /effort minimal", 1)]);
    term.keys(&ctrl('u'));
    term.keys(&format!("/effort {DOWN}{TAB}{ENTER}"));
    term.shows(&[("glm-5.3-flash 1M L ·", 1)]);
    term.keys("/effort off\r");
    term.shows(&[("Use /effort minimal, low, medium, high, xhigh or max.", 1)]);
}

#[test]
fn models_are_picked_from_the_settings() {
    let home = show_results();
    let term = home.open(&["-e", "low"]);
    term.keys("usetool\r");
    home.idle(&term, 1);
    term.keys("/model\r");
    term.shows(&[("codex/gpt-6.2-sol", 1), ("codex/gpt-6.3-astra", 1), ("codex/gpt-6.1-terra", 1), ("codex/gpt-6-luna", 1), ("codex/gpt-6.1-sol", 0), ("codex/gpt-6.2-astra", 0)]);
    term.keys(ESC);
    term.shows(&[("codex/gpt-6.2-sol", 0)]);
    home.settings(PICKER);
    term.keys("/model\r");
    term.shows(&[("openrouter/picker-alpha 257k", 1), ("openrouter/picker-beta 1M", 1), ("z-ai/glm-5.3-flash 1M", 1), ("codex/gpt-6.2-sol", 0)]);
    term.keys("DOES-NOT-MATCH\r");
    term.shows(&[("No matching models", 1)]);
    term.keys(ESC);
    term.shows(&[("No matching models", 0), ("glm-5.3-flash 1M L ·", 1)]);
    term.keys(&format!("/m{TAB}{DOWN}"));
    term.shows(&[("✓ openrouter/z-ai/glm", 1), ("→   openrouter/picker-alpha", 1)]);
    term.keys(&format!("{UP}pkrbt"));
    term.shows(&[("→   openrouter/picker-beta", 1), ("picker-alpha", 0)]);
    term.keys(ESC);
    term.shows(&[("picker-beta", 0)]);
    term.keys("/model pkrbt\r");
    term.shows(&[("› pkrbt", 1), ("→   openrouter/picker-beta", 1), ("picker-alpha", 0)]);
    term.keys(ESC);
    term.shows(&[("picker-beta", 0)]);
    term.keys(&format!("/mc{TAB}"));
    term.shows(&[("There are no MCP servers in", 1), ("› /mcp", 0)]);
    term.keys(&format!("unsent draft{}PICKER-{DOWN}{ENTER}", ctrl('l')));
    term.shows(&[("picker-beta 1M H ·", 1), ("› unsent draft", 1)]);
    term.keys(&ctrl('c'));
    term.keys("after model switch\r");
    home.idle(&term, 2);
    assert_eq!(home.sessions().len(), 1);
    term.keys("/model openrouter/not-in-picker\r");
    term.shows(&[("not-in-picker 1M M ·", 1)]);
    term.keys(&format!("{}unconfigured\r", ctrl('l')));
    term.shows(&[("set ODLA_PICKER_UNCONFIGURED_API_KEY", 1), ("not-in-picker 1M M ·", 1)]);
}

#[test]
fn a_model_chosen_while_working_goes_on_with_the_work() {
    let home = Home::new(PICKER);
    let term = home.open(&["-e", "low"]);
    term.keys("preview reply\r");
    term.shows(&[("PREVIEW-FIRST", 1), ("PREVIEW-SECOND", 1)]);
    // The picker opens while the reply is still coming, and leaving it stops nothing.
    term.keys("/model\r");
    term.shows(&[("openrouter/picker-beta 1M", 1), ("PREVIEW-FIRST", 1)]);
    term.keys(ESC);
    term.shows(&[("openrouter/picker-beta", 0), ("PREVIEW-FIRST", 1)]);
    term.keys("/model\r");
    term.keys("pkrbt\r");
    term.shows(&[("Switching to openrouter/picker-beta.", 1)]);
    home.mock.release("preview");
    home.idle(&term, 1);
    term.shows(&[("picker-beta 1M H ·", 1), ("LAST-LINE", 1)]);
    // Only the new model's reply is in the session, not the stopped one's.
    assert_eq!(home.logged("PREVIEW-FIRST"), 1);
    // The same by name, while working again.
    home.mock.hold("preview");
    let asked = home.mock.requests().len();
    term.keys("preview reply\r");
    term::eventually("the second reply is asked for", || home.mock.requests().len() > asked);
    term.keys("/model openrouter/picker-alpha\r");
    term.shows(&[("Switching to openrouter/picker-alpha.", 1)]);
    home.mock.release("preview");
    home.idle(&term, 2);
    term.shows(&[("picker-alpha 257k M ·", 1)]);
    drop(term);
    // Without `-m`, as `open` adds one: the session goes on with its last model.
    let term = Term::spawn(home.command(&["--hide-compact", "-c"]), 100, 24);
    term.listens();
    term.shows(&[("picker-alpha 257k M ·", 1)]);
}

#[test]
fn a_new_session_can_start_while_working() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("preview reply\r");
    term.shows(&[("PREVIEW-FIRST", 1)]);
    term.keys("/new\r");
    term.shows(&[("New session once the work stops.", 1), ("New session.", 1)]);
    assert_eq!(home.logged("PREVIEW-FIRST"), 0);
    term.keys("hello\r");
    home.idle(&term, 1);
    assert_eq!(home.sessions().len(), 2);
}

#[test]
fn retry_while_working_replies_again() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("preview reply\r");
    term.shows(&[("PREVIEW-FIRST", 1)]);
    term.keys("/retry\r");
    term.shows(&[("Stopped.", 1)]);
    home.mock.release("preview");
    home.idle(&term, 1);
    term.shows(&[("LAST-LINE", 1)]);
    // Only the retried reply is in the session.
    assert_eq!(home.logged("PREVIEW-FIRST"), 1);
}

#[test]
fn compact_runs_after_the_work_it_was_asked_in() {
    let home = Home::new("show_results = true compaction_model = 'openrouter/odla-compaction-test'");
    let term = home.open(&[]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys("usetool\r");
    home.idle(&term, 2);
    term.keys("preview reply\r");
    term.shows(&[("PREVIEW-FIRST", 1)]);
    term.keys("/compact\r");
    term.shows(&[("Summing up once the work stops.", 1)]);
    home.mock.release("preview");
    home.idle(&term, 3);
    term.shows(&[("Summed up the conversation", 1)]);
    assert_eq!(home.logged("MOCK-COMPACTION-SUMMARY"), 1);
}

#[test]
fn signing_in_waits_for_the_work() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("preview reply\r");
    term.shows(&[("PREVIEW-FIRST", 1)]);
    term.keys("/login\r");
    term.shows(&[("Signing in to ChatGPT once the work stops.", 1), ("PREVIEW-FIRST", 1)]);
    home.mock.release("preview");
    home.idle(&term, 1);
    term.shows(&[("Signing in to ChatGPT", 2)]);
    term.keys(ESC);
}

#[test]
fn the_tree_can_be_used_while_working() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys("preview reply\r");
    term.shows(&[("PREVIEW-FIRST", 1)]);
    term.keys("/tree\r");
    term.shows(&[("Session tree", 1), ("PREVIEW-FIRST", 1)]);
    term.keys(&format!("{UP}{UP}{ENTER}"));
    term.shows(&[("Continuing once the work stops.", 1)]);
    term.until("back at hello, in the editor", |grid| grid.screen().lines().any(|line| line.trim_end() == "› hello"));
    assert_eq!(home.logged("PREVIEW-FIRST"), 0);
    // As well as summing up the branch that is left.
    term.keys(&ctrl('c'));
    let asked = home.mock.requests().len();
    term.keys("preview reply\r");
    term::eventually("the reply is asked for", || home.mock.requests().len() > asked);
    term.keys("/tree\r");
    term.shows(&[("Session tree", 1)]);
    term.keys(&format!("{UP}{UP}{ALT_ENTER}"));
    term.shows(&[("The branch you left was summed up.", 1)]);
    assert_eq!(home.logged("PREVIEW-FIRST"), 0);
    assert_eq!(home.logged("[Summary of a branch"), 1);
}

#[test]
fn a_session_can_be_resumed_while_working() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("hello\r");
    home.idle(&term, 1);
    term.keys("/new\r");
    term.keys("preview reply\r");
    term.shows(&[("PREVIEW-FIRST", 1)]);
    term.keys("/resume\r");
    term.shows(&[("Resume a session", 1)]);
    term.keys(&format!("{DOWN}{ENTER}"));
    term.shows(&[("Resuming once the work stops.", 1)]);
    term.until("the other session is back", |grid| grid.screen().contains("LAST-LINE"));
    assert_eq!(home.logged("PREVIEW-FIRST"), 0);
    term.keys("again\r");
    home.idle(&term, 2);
}

#[test]
fn trust_can_change_while_working() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("preview reply\r");
    term.shows(&[("PREVIEW-FIRST", 1)]);
    term.keys("/trust\r");
    term.shows(&[("is trusted.", 1)]);
    term.keys(&format!("{DOWN}{DOWN}{ENTER}"));
    term.shows(&[("This project is not trusted.", 1)]);
    home.mock.release("preview");
    home.idle(&term, 1);
    term.shows(&[("LAST-LINE", 1)]);
    assert_eq!(home.logged("PREVIEW-FIRST"), 1);
}

#[test]
fn a_session_goes_on_with_its_model() {
    let home = Home::new(PICKER);
    let bare = |arguments: &[&str]| {
        let term = Term::spawn(home.command(&[&["--hide-compact"], arguments].concat()), 100, 24);
        term.listens();
        term
    };
    let term = bare(&["-m", "openrouter/not-in-picker", "-e", "low"]);
    term.keys("with another model\r");
    home.idle(&term, 1);
    drop(term);
    let term = bare(&["-c"]);
    term.lines("its model, effort, context and cost", 1, |line| {
        line.starts_with("not-in-picker 1M L · ") && line.contains("work ") && line.trim_end().ends_with("% $0.25")
    });
    term.keys("/model openrouter/picker-beta\r");
    term.shows(&[("picker-beta 1M H ·", 1)]);
    term.keys("/new\r");
    term.shows(&[("New session.", 1)]);
    term.keys("/resume\r");
    term.shows(&[("Resume a session", 1)]);
    term.keys(ENTER);
    term.shows(&[("not-in-picker 1M L ·", 1)]);
    drop(term);
    home.open(&["-e", "max", "-c"]).shows(&[("glm-5.3-flash 1M Max ·", 1)]);
    let term = bare(&["-m", "openrouter/picker-alpha", "-r"]);
    term.shows(&[("Resume a session", 1)]);
    term.keys(ENTER);
    term.shows(&[("picker-alpha 257k M ·", 1)]);
    drop(term);
    // Without its key, the default is used.
    for path in home.sessions() {
        let log = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, log.replace("openrouter/not-in-picker", "odla-picker-unconfigured/x")).unwrap();
    }
    home.settings(&format!("{PICKER} default_model = 'openrouter/picker-beta'"));
    bare(&["-c"]).shows(&[("Could not go on with odla-picker-unconfigured/x", 1), ("picker-beta 1M H ·", 1)]);
}

/// A home that sums up conversations, and an odla in it that has something to sum up.
fn summing(more: &str, defaults: &str) -> (Home, Term) {
    let home = Home::new("");
    home.settings(&format!(
        "{} {more} compaction_model = 'openrouter/odla-compaction-test' defaults = {{compact_at = 40000 {defaults}}}", home.decisions("the-key"),
    ));
    let term = home.open(&[]);
    for (prompt, replies) in ["hello\r", "usetool\r", "bigtool yes\r"].into_iter().zip(1..) {
        term.keys(prompt);
        home.idle(&term, replies);
    }
    (home, term)
}

fn compactions(home: &Home, text: &str) -> usize {
    std::fs::read_to_string(home.path("home/compactions.jsonl")).unwrap_or_default().lines().filter(|line| line.contains(text)).count()
}

const WRITTEN: &str = r#""characters":"#;

#[test]
fn a_new_task_starts_from_a_summary() {
    let (home, term) = summing("", "");
    term::eventually("a summary is written when a task is done", || compactions(&home, WRITTEN) == 1);
    term.shows(&[("Summed up", 0)]);
    term.keys("now something else\r");
    term.shows(&[("Summed up the conversation for a new task: 20k → ", 1)]);
    assert_eq!(home.logged("MOCK-COMPACTION-SUMMARY"), 1);
    assert_eq!(compactions(&home, "bigtool"), 0);
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(home.path("home/compactions.jsonl")).unwrap().permissions());
    assert_eq!(mode & 0o777, 0o600);
}

#[test]
fn a_summary_is_written_before_the_provider_forgets() {
    let (home, term) = summing("compact_at_checkpoints = false", ", cache_minutes = 0.025");
    term::eventually("it is written", || compactions(&home, WRITTEN) == 1);
    assert_eq!(compactions(&home, r#""event":"judged""#), 0);
    std::thread::sleep(std::time::Duration::from_millis(1200));
    term.keys("back again\r");
    term.shows(&[("Summed up the conversation after a long break: 20k → ", 1)]);
}

#[test]
fn a_summary_is_written_after_a_set_time() {
    let (home, _term) = summing("compact_at_checkpoints = false; summarize_after = 0.03; summarize_after_unknown_cache_only = true", "");
    term::eventually("it is written", || compactions(&home, r#""on":"timer""#) == 1 && compactions(&home, WRITTEN) == 1);
}

#[test]
fn a_session_is_open_in_one_odla_at_a_time() {
    let home = show_results();
    let held = home.open(&[]);
    held.keys("hello\r");
    home.idle(&held, 1);
    let id = home.sessions()[0].file_stem().unwrap().to_str().unwrap().to_owned();
    let mut refused = Term::spawn(home.interactive(&["--session", &id]), 80, 24);
    refused.shows_at_the_end("With --fork, you go on in a copy.");
    let copy = format!("This session is a copy of {id}");
    let term = Term::spawn(home.interactive(&["--resume"]), 80, 24);
    term.listens();
    term.shows(&[("Resume a session", 1)]);
    term.keys(ENTER);
    term.shows(&[("Another odla has this session open", 1), ("Fork it", 1)]);
    term.keys(ENTER);
    term.shows(&[("Fork it", 0), ("› hello", 0)]);
    term.keys("/resume\r");
    term.shows(&[("Resume a session", 1)]);
    term.keys(ENTER);
    term.shows(&[("Fork it", 1)]);
    term.keys(&format!("{DOWN}{ENTER}"));
    term.shows(&[("› hello", 1), (&copy, 1)]);
    term.keys("in the fork\r");
    // The fork has the first reply too.
    home.idle(&term, 3);
    assert_eq!(home.logged("in the fork"), 1);
    assert!(!std::fs::read_to_string(&home.sessions()[0]).unwrap().contains("in the fork"));
    let term = home.open(&["--session", &id, "--fork"]);
    term.shows(&[("› hello", 1), (&copy, 1), ("in the fork", 0)]);
}

#[test]
fn the_tree_sums_up_a_branch_that_is_left() {
    let home = show_results();
    let term = home.open(&[]);
    for (prompt, replies) in ["first path\r", "other path\r"].into_iter().zip(1..) {
        term.keys(prompt);
        home.idle(&term, replies);
    }
    // On a busy machine both may be read at once, which counts as one press: then try again.
    eventually("Esc twice opens the tree", || {
        term.keys(ESC);
        std::thread::sleep(Duration::from_millis(120));
        term.keys(ESC);
        let end = Instant::now() + Duration::from_secs(1);
        while Instant::now() < end {
            if term.grid().screen().contains("Session tree") {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    });
    term.keys("FIRST PATH\r");
    // In the conversation, and to edit.
    term.shows(&[("› first path", 2), ("Session tree", 0)]);
    term.keys(&ctrl('c'));
    term.keys("third path\r");
    home.idle(&term, 3);
    term.keys("/tree\r");
    term.shows(&[("Session tree", 1)]);
    term.keys(&format!("other path{ALT_ENTER}"));
    term.shows(&[("The branch you left was summed up.", 1), ("› other path", 2)]);
    assert_eq!(home.logged("[Summary of a branch"), 1);
    term.keys(&ctrl('c'));
    term.keys("/tree\r");
    term.shows(&[("Summary of a branch: # Plan", 1)]);
}

#[test]
fn a_reply_shows_before_it_is_complete() {
    let home = show_results();
    let term = home.open(&[]);
    let both = [("PREVIEW-FIRST", 1), ("PREVIEW-SECOND", 1)];
    term.keys("preview reply\r");
    term.shows(&both);
    assert_eq!(home.logged("PREVIEW-FIRST"), 0);
    home.mock.release("preview");
    home.idle(&term, 1);
    term.shows(&both);
    drop(term);
    home.open(&["-c"]).shows(&both);
}

#[test]
fn retries_of_one_failure_are_shown_once() {
    let home = show_results();
    let term = home.open(&[]);
    term.keys("busytwice please\r");
    home.idle(&term, 1);
    term.shows(&[("429 Too Many Requests: MOCK-BUSY", 1), ("(and 1 more)", 1), ("{\"error\"}", 0)]);
}

#[test]
fn the_status_fits_the_terminal() {
    let home = show_results();
    let term = home.start(home.interactive(&[]), 90, 24);
    term.keys("paced\r");
    home.idle(&term, 1);
    term.lines("the context and the cost", 1, |line| line.starts_with("glm-5.3-flash 1M M · ") && line.trim_end().ends_with("% $0.25"));
    term.keys("/stats\r");
    term.shows(&[("20.1k tokens", 1), ("cache 75%", 1), ("tok/s", 1)]);
    term.keys(&format!("one{0}two{0}three", ctrl('j')));
    term.shows(&[("  three", 1)]);
    term.resize(90, 8);
    term.lines("a short status", 1, |line| line.starts_with("glm-5.3-flash M ") && line.trim_end().ends_with('%'));
    term.resize(90, 5);
    term.resize(90, 30);
    term.shows(&[(MODEL, 1)]);
    term.keys(&ctrl('c'));
    term.shows(&[("  three", 0)]);
    term.keys("/resume\r");
    term.shows(&[("now  paced", 1)]);
    term.keys(ESC);
    term.shows(&[("now  paced", 0)]);
    term.keys("/nope\r");
    term.shows(&[("There is no command or skill /nope", 1)]);
}

/// Not the sign-in itself, which is at OpenAI: a proxy that does not answer keeps it from there.
#[test]
fn a_chatgpt_sign_in_can_be_cancelled_and_says_why_it_failed() {
    let home = Home::new("");
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut command = home.interactive(&[]);
    command.env("HTTPS_PROXY", format!("http://{}", proxy.local_addr().unwrap()));
    let term = home.start(command, 120, 24);
    term.keys("/login now\r");
    term.shows(&[("Use /login alone", 1)]);
    term.keys(&ctrl('u'));
    term.keys("/login\r");
    let mut asked = String::new();
    let held = proxy.accept().unwrap().0;
    BufReader::new(&held).read_line(&mut asked).unwrap();
    assert!(asked.starts_with("CONNECT auth.openai.com:443 "), "{asked}");
    term.shows(&[("Signing in to ChatGPT", 1)]);
    term.keys(ESC);
    term.shows(&[("Not signed in.", 1)]);
    drop(held);
    term.keys("/login\r");
    // It says no itself. Once closed, its port could still be open for a moment in a
    // program that another test starts.
    let mut refused = proxy.accept().unwrap().0;
    BufReader::new(&refused).read_line(&mut asked).unwrap();
    refused.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").unwrap();
    drop(refused);
    term.shows(&[("Signing in to ChatGPT", 2), ("unsuccessful", 1)]);
    // It goes on as before.
    term.keys("hello\r");
    home.idle(&term, 1);
}
