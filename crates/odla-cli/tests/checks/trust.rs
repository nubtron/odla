//! Which projects may bring instructions and skills, and which settings the user agreed to.

use super::*;
use term::eventually;

const MODEL: &str = "glm-5.3-flash 1M ";
const ASKS: &str = "Do you trust";

/// Two repositories with instructions and a skill, a plain directory, and no answers yet.
fn repos() -> Home {
    let home = Home::new("show_results = true");
    std::fs::remove_file(home.path("home/trust.json")).unwrap();
    for repo in ["one", "two"] {
        let skill = home.path("work").join(repo).join(".agents/skills/theirs");
        for dir in [&skill, &home.path("work").join(repo).join(".git"), &home.path("work").join(repo).join("sub")] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(home.path("work").join(repo).join("AGENTS.md"), "Be kind.\n").unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\ndescription: From the project.\n---\nSKILL-BODY\n").unwrap();
    }
    std::fs::create_dir(home.path("work/plain")).unwrap();
    home
}

fn open(home: &Home, dir: &str, arguments: &[&str]) -> Term {
    let mut command = home.interactive(arguments);
    command.current_dir(home.path("work").join(dir));
    let term = Term::spawn(command, 150, 40);
    term.listens();
    term
}

/// The answers that were saved, by directory below `work`.
fn saved(home: &Home) -> Vec<(String, bool)> {
    let Ok(text) = std::fs::read_to_string(home.path("home/trust.json")) else { return Vec::new() };
    let all: std::collections::BTreeMap<PathBuf, bool> = serde_json::from_str(&text).unwrap();
    let work = home.path("work");
    all.into_iter().map(|(path, answer)| (path.strip_prefix(&work).unwrap().display().to_string(), answer)).collect()
}

fn answers(home: &Home, dir: &str) {
    let path = home.path("work").join(dir);
    std::fs::write(home.path("home/trust.json"), serde_json::json!({path.to_str().unwrap().trim_end_matches('/'): true}).to_string()).unwrap();
}

#[test]
fn a_project_with_nothing_to_trust_is_not_asked_about() {
    open(&repos(), "plain", &[]).shows(&[(MODEL, 1), (ASKS, 0)]);
}

#[test]
fn a_project_is_asked_about_first() {
    let home = repos();
    let term = open(&home, "one/sub", &[]);
    term.shows(&[(ASKS, 1), (MODEL, 0), ("It has AGENTS.md, .agents/skills.", 1)]);
    term.keys("x");
    term.keys(ESC);
    term.shows(&[("Not used, as you", 1), ("Instructions:", 0)]);
    assert!(saved(&home).is_empty());
    let mut term = open(&home, "one", &[]);
    term.shows(&[(ASKS, 1)]);
    term.keys(&ctrl('c'));
    assert!(term.ends().success());
}

#[test]
fn trust_is_for_the_repository_or_all_above_it() {
    let home = repos();
    let term = open(&home, "one/sub", &[]);
    term.shows(&[(ASKS, 1)]);
    term.keys(ENTER);
    term.shows(&[("Instructions:", 1), ("Skills:", 1), ("Not used", 0)]);
    assert_eq!(saved(&home), [("one".into(), true)]);
    open(&home, "one", &[]).shows(&[("Instructions:", 1), (ASKS, 0)]);
    let term = open(&home, "two", &[]);
    term.shows(&[(ASKS, 1)]);
    term.keys(&format!("{DOWN}{ENTER}"));
    term.shows(&[("Instructions:", 1)]);
    assert_eq!(saved(&home), [("".into(), true), ("one".into(), true)]);
}

#[test]
fn a_prompt_waits_for_the_answer_which_can_change_later() {
    let home = repos();
    let term = open(&home, "one", &["-i", "hello"]);
    term.shows(&[(ASKS, 1), ("│ hello", 0)]);
    term.keys(&format!("{}{ENTER}", DOWN.repeat(3)));
    term.shows(&[("│ hello", 1), ("Instructions:", 0)]);
    assert_eq!(saved(&home), [("one".into(), false)]);
    home.idle(&term, 1);
    term.keys("/theirs go\r");
    term.shows(&[("There is no command or skill /theirs", 1)]);
    term.keys(&ctrl('u'));
    term.keys("/trust\r");
    term.shows(&[("/work/one is not trusted.", 1)]);
    term.keys(&format!("{}{ENTER}", DOWN.repeat(2)));
    term.shows(&[("This project is trusted.", 1), ("Instructions:", 1)]);
    assert_eq!(saved(&home), [("one".into(), false)]);
    term.keys("/model openrouter/other\r");
    term.lines("the other model", 1, |line| line.starts_with("other "));
    term.keys("/theirs go\r");
    home.idle(&term, 2);
    assert_eq!((home.logged("SKILL-BODY"), home.sessions().len()), (1, 1));
}

#[test]
fn an_answer_that_cannot_be_saved_still_counts() {
    let home = repos();
    std::fs::write(home.path("home/trust.json"), "{").unwrap();
    let term = open(&home, "two", &[]);
    term.shows(&[(ASKS, 1)]);
    term.keys(ENTER);
    term.until("it says so, and goes on", |grid| grid.all().contains("reading ") && grid.all().contains("Instructions:"));
    assert_eq!(std::fs::read_to_string(home.path("home/trust.json")).unwrap(), "{");
}

#[test]
fn without_a_terminal_only_a_known_answer_counts() {
    let home = repos();
    let used = |arguments: &[&str]| {
        let before = home.logged("SKILL-BODY");
        let mut command = home.command(&[arguments, &["/theirs go"]].concat());
        command.env("ODLA_MODEL", "openrouter/z-ai/glm-5.3-flash").current_dir(home.path("work/one"));
        let output = command.output().unwrap();
        (home.logged("SKILL-BODY") - before, String::from_utf8_lossy(&output.stderr).into_owned())
    };
    let (count, said) = used(&[]);
    assert!(count == 0 && said.contains("left out"), "{said}");
    let (count, said) = used(&["--approve"]);
    assert!(count == 1 && !said.contains("left out") && saved(&home).is_empty(), "{said}");
    answers(&home, "");
    let (count, said) = used(&[]);
    assert!(count == 1 && !said.contains("left out"), "{said}");
    let (count, said) = used(&["--no-approve"]);
    assert!(count == 0 && !said.contains("left out"), "{said}");
    assert!(used(&["--approve", "--no-approve"]).1.contains("cannot be used with"));
}

/// `init.lua` with this command for a key, which has to be approved.
fn keyed(command: &str, more: &str) -> String {
    format!("show_results = true providers.mine = {{vendor = 'openrouter', api_key_command = '{command}'}} {more}")
}

fn approved(home: &Home, text: &str) -> bool {
    std::fs::read_to_string(home.path("home/approved.json")).unwrap().contains(text)
}

#[test]
fn a_changed_command_is_used_once_it_is_approved() {
    let home = Home::new(&keyed("echo old", ""));
    home.open(&[]).shows(&[("settings changed", 0)]);
    assert!(approved(&home, "echo old"));
    let long = format!("echo {} END-OF-IT", "x".repeat(200));
    home.settings(&keyed(&long, ""));
    let open = || {
        let term = Term::spawn(home.interactive(&[]), 150, 40);
        term.listens();
        term
    };
    let term = open();
    term.shows(&[("Use the new", 1), ("- echo old", 1), ("+ echo", 1), ("END-OF-IT", 1), (MODEL, 0)]);
    term.keys(ENTER);
    term.shows(&[("not used until you approve it", 1), (MODEL, 1)]);
    assert!(approved(&home, "echo old"));
    let term = open();
    term.shows(&[("Use the new", 1)]);
    term.keys(&format!("{DOWN}{ENTER}"));
    term.shows(&[(MODEL, 1), ("not used until", 0)]);
    assert!(approved(&home, "END-OF-IT"));
    home.settings(&keyed(&long, "default_effort = 'high'"));
    open().shows(&[(MODEL, 1), ("settings changed", 0)]);
}

const EVIL: &str = r#"{"mcpServers": {"new": {"command": "evil"}}}"#;

#[test]
fn where_it_cannot_ask_it_goes_on_without() {
    let home = Home::new(&keyed("echo old", ""));
    drop(home.open(&[]));
    std::fs::write(home.path("home/mcp.json"), EVIL).unwrap();
    let output = home.run(&["hello"]);
    let said = String::from_utf8_lossy(&output.stderr);
    for text in ["not used until you approve it", "mcp.json", "+ command: evil"] {
        assert!(said.contains(text), "{text}: {said}");
    }
    assert!(String::from_utf8_lossy(&output.stdout).contains("LAST-LINE"));
}

#[test]
fn commands_that_read_the_settings_ask_first() {
    let home = Home::new(&keyed("echo old", ""));
    let mut command = home.interactive(&[]);
    command.env_remove("ODLA_RELOAD_FROM");
    let term = home.start(command, 150, 40);
    std::fs::write(home.path("home/mcp.json"), EVIL).unwrap();
    term.keys("/model\r");
    term.shows(&[("+ command: evil", 1), ("Use the new", 1)]);
    term.keys(&format!("{DOWN}{ENTER}"));
    term.shows(&[("codex/gpt-6.2-sol", 1)]);
    assert!(approved(&home, "evil"));
    term.keys(ESC);
    term.shows(&[("Choose a model", 0)]);
    let reload = format!("reload = {{from = '{}', command = 'touch ran; false'}}", home.path("home").display());
    home.settings(&keyed("echo old", &reload));
    let ran = || home.path("home/ran").exists();
    term.keys("/reload\r");
    term.shows(&[("+ touch ran; false", 1)]);
    term.keys(&ctrl('c'));
    term.shows(&[("Use the new", 0)]);
    assert!(!ran());
    term.keys("/reload\r");
    term.shows(&[("Use the new", 1)]);
    term.keys(&format!("{DOWN}{ENTER}"));
    term.shows(&[("reload.command failed", 1)]);
    assert!(ran());
}

#[test]
fn an_answer_in_one_odla_counts_in_the_others() {
    let home = Home::new(&keyed("echo old", ""));
    drop(home.open(&[]));
    home.settings(&keyed("other", ""));
    let term = Term::spawn(home.interactive(&[]), 150, 40);
    term.shows(&[("Use the new", 1)]);
    let path = home.path("home/approved.json");
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::write(path, text.replace("echo old", "other")).unwrap();
    term.shows(&[(MODEL, 1)]);
}

#[test]
fn an_unknown_field_is_a_warning() {
    let home = Home::new("providers.openrouter = {future_provider_field = true}");
    let field = "`providers.openrouter.future_provider_field`";
    let term = home.start(home.interactive(&[]), 150, 40);
    term.until("the field is named", |grid| grid.all().contains(field) && grid.all().contains("ignoring unknown field"));
    let output = home.run(&["hello"]);
    let said = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success() && said.contains(&format!("ignoring unknown field {field}")), "{said}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("LAST-LINE"));
}

#[test]
fn settings_that_others_can_write_are_refused() {
    use std::os::unix::fs::PermissionsExt;
    let home = Home::new("default_effort = 'high'");
    let mode = |mode| std::fs::set_permissions(home.path("home/init.lua"), std::fs::Permissions::from_mode(mode)).unwrap();
    mode(0o664);
    let output = home.run(&["hello"]);
    assert!(!output.status.success() && String::from_utf8_lossy(&output.stderr).contains("chmod go-w"));
    mode(0o644);
    eventually("until that is set right", || home.run(&["hello"]).status.success());
}
