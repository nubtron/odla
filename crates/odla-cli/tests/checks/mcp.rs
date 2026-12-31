//! MCP servers, local and remote, and signing in to them.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

use serde_json::{Value, json};

use super::*;
use mcp_server::{ACCESS, KIND, Remote, get};
use term::eventually;

/// A local server, which this test program plays, with `more` in its settings. The
/// address of the home in its command line tells it from those of other tests.
pub fn local(home: &Home, kind: &str, more: Value) -> Value {
    let me = std::env::current_exe().unwrap();
    let script = format!("{KIND}='{kind}' exec '{}' --exact mcp_server::serves '{}' --nocapture 3>&1 >/dev/null\n", me.display(), home.dir.path().display());
    let path = home.path(&format!("mcp-{kind}.sh"));
    std::fs::write(&path, script).unwrap();
    let mut server = json!({"command": "sh", "args": [path]});
    server.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
    server
}

pub fn servers(home: &Home, servers: Value) {
    // One of the tools has that name, which is not to make the replies slow.
    home.mock.release("slow");
    let path = home.path("home/mcp.json");
    std::fs::write(&path, json!({"mcpServers": servers}).to_string()).unwrap();
    let _ = std::fs::remove_file(home.path("home/approved.json"));
}

/// How many local servers of this home run.
fn running(home: &Home) -> usize {
    let pattern = format!("mcp_server::serves {}", home.dir.path().display());
    let output = Command::new("pgrep").args(["-f", &pattern]).output().unwrap();
    String::from_utf8_lossy(&output.stdout).lines().count()
}

fn tools(settings: &str) -> Home {
    let home = Home::new(settings);
    servers(&home, json!({"my-jira": local(&home, "", json!({"description": "Issues of the team", "toolExposure": {"delete_*": "hidden"}}))}));
    home
}

#[test]
fn a_script_finds_and_calls_tools() {
    let home = tools("");
    let say = |code: &str| home.say(&format!("lua:{code}"));
    assert_eq!(say(r#"print(mcp.help("my-jira", "issues"))"#), "search-issues{text=, [fields=], [limit=]}: Search issues by text.");
    let help = say(r#"print(mcp.help("my_jira", "search_issues"))"#);
    assert!(help.contains("More about it.") && help.lines().any(|line| line.starts_with("Arguments: ") && line.contains(r#""limit""#)), "{help}");
    let hidden = say(r#"print(mcp.help("my-jira"):find("delete"), pcall(mcp.my_jira.delete_all))"#);
    assert_eq!(hidden.lines().next(), Some("nil\tfalse\tmcp: `my-jira` has no tool `delete_all`. It has:"));
    assert_eq!(say(r#"local r = mcp.my_jira.search_issues{text = "a", limit = 2, fields = {}} print(#r.data.found, r.data.given.fields, r)"#), r#"2	{}	{"found":["a","a"],"given":{"fields":{},"limit":2,"text":"a"}}"#);
    assert_eq!(say(r#"local r = parallel({mcp.my_jira.search_issues, text = "a", limit = 2}) print(r[1].data.given.text, r[1].data.given.limit)"#), "a\t2");
}

#[test]
fn a_local_server_ends_with_odla() {
    let home = tools("");
    assert_eq!(home.say(r#"lua:print(mcp.my_jira.search_issues{text = "a"}.data.found[1])"#), "a");
    eventually("the server ends", || running(&home) == 0);
}

#[test]
fn a_remote_server_is_called() {
    let (home, remote) = (Home::new(""), Remote::start());
    servers(&home, json!({"open": {"url": format!("{}/open/mcp", remote.url())}}));
    let say = |code: &str| home.say(&format!("lua:{code}"));
    assert_eq!(say(r#"local t = os.time() local l = {} for i = 1, 8 do l[i] = {mcp.open.slow} end l[9] = {bash, "echo hi"} local r = parallel(l) print(r[8].text, r[9].output, os.time() - t < 4)"#), "done\thi\n\ttrue");
    assert_eq!(say("print(pcall(mcp.open.fail))"), "false\tmcp: it broke");
    assert_eq!(say(r#"local p = mcp.open.picture().text:match("saved to (.*)%]") print(io.open(p):read("a"))"#), "png!");
    let cut = say("mcp.open.fail{big=true}");
    assert!(cut.contains("were cut here"));
    let unknown = say("print(pcall(mcp.nope.x))");
    assert!(unknown.contains("no MCP server `nope`; there is open"), "{unknown}");
}

#[test]
fn servers_are_called_with_a_separate_tool() {
    let home = tools("defaults.tools = 'separate'");
    let call = |tool: &str, arguments: &str| home.say(&format!("call:mcp {{\"server\":\"my-jira\",\"tool\":\"{tool}\",\"arguments\":{arguments}}}"));
    assert_eq!(call("search-issues", r#"{"text":"c"}"#), r#"{"found":["c"],"given":{"text":"c"}}"#);
    assert!(call("fail", r#"{"big":true}"#).contains("were cut here"));
}

#[test]
fn a_server_that_does_not_work_says_why() {
    let home = Home::new("");
    servers(&home, json!({"broken": local(&home, "crash", json!({})), "impatient": local(&home, "", json!({"timeout": 0})), "strict": local(&home, "strict", json!({}))}));
    let broken = home.say("lua:print(pcall(mcp.broken.x))");
    assert!(broken.contains("the database is missing"), "{broken}");
    assert_eq!(home.say("lua:print(pcall(mcp.impatient.slow))"), "false\tmcp: no answer within 0 s; it may still have been done");
    assert_eq!(home.say(r#"lua:print(mcp.strict.search_issues{text = "s"}.data.found[1])"#), "s");
}

#[test]
fn a_key_that_expired_is_read_again() {
    let (home, remote) = (Home::new(""), Remote::start());
    let (url, token) = (format!("{}/dcr/mcp", remote.url()), home.path("token"));
    let read = format!("!cat {}", token.display());
    servers(&home, json!({
        "keyed": local(&home, "", json!({"env": {"KEY": read}})),
        "expiring": {"url": url, "headers": {"Authorization": read}},
        "fixed": {"url": url, "headers": {"Authorization": "!echo Bearer fixed"}},
    }));
    assert_eq!(home.say(r#"lua:print(mcp.fixed.search_issues{text = "b"}.data.found[1])"#), "b");
    std::fs::write(&token, "Bearer old\n").unwrap();
    let code = format!("lua:mcp.keyed.search_issues{{text = 'a'}} bash('echo Bearer fixed > {}') print(mcp.expiring.search_issues{{text = 'b'}}.data.found[1])", token.display());
    assert_eq!(home.say(&code), "b");
}

#[test]
fn an_idle_server_stops_and_starts_again() {
    let home = Home::new("");
    servers(&home, json!({"brief": local(&home, "", json!({"idleMinutes": 0.01}))}));
    std::thread::scope(|scope| {
        let ran = scope.spawn(|| home.say(r#"lua:mcp.brief.search_issues{text = "a"} bash("until [ -e go ]; do sleep .02; done") print(mcp.brief.search_issues{text = "b"}.data.found[1])"#));
        eventually("it runs", || running(&home) > 0);
        eventually("it stops", || running(&home) == 0);
        std::fs::write(home.path("work/go"), "").unwrap();
        assert_eq!(ran.join().unwrap(), "b");
    });
}

#[test]
fn many_tools_are_searched() {
    let home = Home::new("");
    servers(&home, json!({"many": local(&home, "many", json!({}))}));
    home.settings(&home.decisions("the-key"));
    let slow = r#"lua:print(mcp.help("many", "why is it slow, looking at the page"))"#;
    let all = home.say(r#"lua:print(mcp.help("many"))"#);
    let last = all.lines().last().unwrap();
    assert!(last.starts_with("It has 50 tools.") && last.ends_with("logs (3)"), "{all}");
    let logs = home.say(r#"lua:print(mcp.help("many", "logs"))"#);
    assert_eq!(logs.lines().map(|line| line.split('{').next().unwrap()).collect::<Vec<_>>(), ["list_logs", "search_logs", "clear_logs"]);
    let best = home.say(slow);
    assert!(best.starts_with("Those that fit best, of 50:\nstart_trace{}: Records what the page does\n") && best.lines().count() == 11, "{best}");
    let wrong = home.say("lua:print(pcall(mcp.many.serch_log))");
    assert!(wrong.starts_with("false\tmcp: `many` has no tool `serch_log`. The closest are:\nsearch_logs{}: Searches log lines"), "{wrong}");
    home.settings(&home.decisions("wrong"));
    let _ = std::fs::remove_file(home.path("home/approved.json"));
    let words = home.say(slow);
    assert!(words.starts_with("[Searched by words only: asking box/typesafe/jev-1.16: 401 Unauthorized: wrong key"), "{words}");
    assert!(words.contains("\nThose with the most of these words, of 50:\nstart_trace{}: Records what the page does"), "{words}");
}

/// A home with servers to sign in to, and a script in the place of the user's keychain,
/// which gives up while there is a file `locked`.
struct SignIns {
    home: Home,
    remote: Remote,
}

impl SignIns {
    fn new() -> Self {
        let (home, remote) = (Home::new("show_results = true"), Remote::start());
        let dir = home.path("");
        let script = format!(r#"#!/bin/bash
cd '{}'
[ -e locked ] && {{ echo "it is locked" >&2; exit 36; }}
case $1 in
  -i) read -r line; [ -e key ] && exit 45; echo "${{line##* }}" > key;;
  store) cat > key;;
  lookup) cat key 2>/dev/null;;
  *) cat key 2>/dev/null || exit 44;;
esac
"#, dir.display());
        for name in ["security", "secret-tool"] {
            home.tool(name, &script);
        }
        let url = |kind: &str| format!("{}/{kind}/mcp", remote.url());
        let app = json!({"clientId": "app", "clientSecret": "!echo s3cret", "scope": "read"});
        servers(&home, json!({
            "my-jira": local(&home, "", json!({"description": "Issues of the team"})),
            "broken": local(&home, "crash", json!({})),
            "looker": local(&home, "", json!({"excludeAgents": ["main"], "description": "Looks things up"})),
            "open": {"url": url("open")},
            "atlassian": {"url": url("dcr")},
            "far": {"url": url("far")},
            "noapp": {"url": url("own")},
            "slack": {"url": url("own"), "oauth": app},
            "rescued": {"url": url("own"), "oauth": app},
            "stale": {"url": url("stale"), "oauth": app},
        }));
        Self { home, remote }
    }

    fn mcp(&self, arguments: &[&str]) -> String {
        let output = self.home.run(&[&["mcp"], arguments].concat());
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn say(&self, code: &str) -> String {
        self.home.say(&format!("lua:{code}"))
    }

    /// Whether a call to `server` says that the user has to sign in first.
    fn is_signed_out(&self, server: &str) -> bool {
        self.say(&format!("print(pcall(mcp.{server}.fail))")).contains("sign in first")
    }

    /// `odla mcp login`, with a browser called `agent` on this computer: how it ends, and
    /// the page that the browser is left with.
    fn sign_in_with(&self, server: &str, agent: &str) -> (String, String) {
        let mut command = self.home.command(&["mcp", "login", server]);
        let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        let mut page = String::new();
        let mut last = String::new();
        while out.read_line(&mut line).unwrap() > 0 {
            if line.starts_with("http") {
                page = get(&get(line.trim(), agent).expect("the page sends us on"), agent).unwrap_or_else(|page| page);
            }
            last = std::mem::take(&mut line);
        }
        let mut wrong = String::new();
        child.stderr.take().unwrap().read_to_string(&mut wrong).unwrap();
        child.wait().unwrap();
        (if wrong.is_empty() { last.trim().to_owned() } else { wrong.trim().to_owned() }, page)
    }

    fn sign_in(&self, server: &str) -> String {
        self.sign_in_with(server, "browser").0
    }

    fn open(&self) -> Term {
        self.home.start(self.home.interactive(&[]), 200, 40)
    }

    fn saved(&self, server: &str) -> String {
        std::fs::read_to_string(self.home.path("home/mcp-auth").join(server).with_extension("json")).unwrap()
    }
}

#[test]
fn a_browser_signs_in() {
    let all = SignIns::new();
    assert_eq!(all.say("print(pcall(mcp.atlassian.fail))"), "false\tmcp: connecting to `atlassian`: the user has to sign in first: ask them to run /mcp login atlassian");
    assert_eq!(all.sign_in_with("atlassian", "deny").0, "Error: The user said no");
    assert_eq!(all.sign_in_with("atlassian", "browser"), ("Signed in.".into(), "You can close this page and go back to odla.".into()));
    assert_eq!(all.sign_in("slack"), "Signed in.");
    assert_eq!(all.sign_in("far"), "Signed in.");
    let refused = all.sign_in("noapp");
    assert!(refused.contains("takes only apps that it knows") && refused.contains("clientId"), "{refused}");
    // Only the user can read it, and not in plain text.
    let mode = |path: &str| std::fs::metadata(all.home.path(path)).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode("home/mcp-auth"), mode("home/mcp-auth/slack.json")), (0o700, 0o600));
    for server in ["atlassian", "slack"] {
        let saved = all.saved(server);
        assert!(saved.contains(r#""secret":"sealed:"#) && !["access_token", "refresh", "s3cret"].iter().any(|text| saved.contains(text)), "{saved}");
    }
    let list = all.mcp(&[]);
    for (server, tools) in [("my-jira", 5), ("open", 5), ("atlassian", 5), ("slack", 5)] {
        assert!(list.contains(&format!("{server}: {tools} tools\n")), "{list}");
    }
    assert_eq!(all.mcp(&["logout", "atlassian"]), "Signed out.\n");
    assert_eq!(all.mcp(&["logout", "atlassian"]), "There was no sign-in.\n");
}

#[test]
fn access_is_renewed_by_one_odla_at_a_time() {
    let all = SignIns::new();
    let names = ["atlassian", "slack"];
    for name in names {
        assert_eq!(all.sign_in(name), "Signed in.");
    }
    std::thread::sleep(ACCESS);
    let run = |name: &str, at: usize| {
        let code = format!("lua:print(\"FOUND-\" .. mcp.{name}.search_issues{{text = \"{name}-{at}\"}}.data.found[1])");
        all.home.run(&[&code])
    };
    std::thread::scope(|scope| {
        for (name, at) in names.into_iter().flat_map(|name| (1..=3).map(move |at| (name, at))) {
            scope.spawn(move || run(name, at));
        }
    });
    for (name, at) in names.into_iter().flat_map(|name| (1..=3).map(move |at| (name, at))) {
        assert!(all.home.logged(&format!("FOUND-{name}-{at}")) > 0, "{name} {at}");
    }
    let log = all.remote.log();
    assert!(!log.is_empty() && log.iter().all(|entry| *entry == "renewed"), "{log:?}");
}

#[test]
fn a_sign_in_that_goes_stale_is_forgotten() {
    let all = SignIns::new();
    assert_eq!(all.sign_in("stale"), "Signed in.");
    std::thread::sleep(ACCESS);
    assert!(all.is_signed_out("stale"));
    assert!(!all.home.path("home/mcp-auth/stale.json").exists());
    let term = all.open();
    term.keys("/mcp stale\r");
    term.shows(&[("→ Sign in", 1)]);
}

#[test]
fn a_sign_in_needs_its_key_and_its_address() {
    let all = SignIns::new();
    let home = &all.home;
    assert_eq!(all.sign_in("slack"), "Signed in.");
    std::fs::write(home.path("locked"), "").unwrap();
    let locked = all.say("print(pcall(mcp.slack.fail))");
    assert!(locked.contains("the keychain: it is locked"), "{locked}");
    std::fs::remove_file(home.path("locked")).unwrap();
    std::fs::rename(home.path("key"), home.path("kept")).unwrap();
    assert!(all.is_signed_out("slack"));
    std::fs::rename(home.path("kept"), home.path("key")).unwrap();
    assert!(!all.is_signed_out("slack"));
    // It is not sent to another address.
    let path = home.path("home/mcp.json");
    let before = std::fs::read_to_string(&path).unwrap();
    std::fs::write(&path, before.replace("/own/", "/dcr/")).unwrap();
    assert!(all.is_signed_out("slack"));
    std::fs::write(&path, before).unwrap();
    // In plain text only if that is asked for.
    home.settings("secrets = 'plain'");
    assert_eq!(all.sign_in("slack"), "Signed in.");
    assert!(all.saved("slack").contains("access_token"));
    home.settings("");
    assert!(all.is_signed_out("slack"));
    assert_eq!(all.sign_in("slack"), "Signed in.");
    assert!(!all.saved("slack").contains("access_token"));
}

#[test]
fn the_servers_are_listed() {
    let all = SignIns::new();
    assert_eq!(all.sign_in("slack"), "Signed in.");
    let row = |name: &'static str, end: &'static str| move |line: &str| {
        line.trim_start_matches(['→', ' ']).trim_start_matches(['●', '○']).trim_start().starts_with(name) && line.trim_end().ends_with(end)
    };
    let term = all.open();
    term.lines("their number at the start", 1, |line| line.contains("MCP: 9"));
    term.keys("/context\r");
    term.shows(&[("atlassian, broken", 1)]);
    term.keys("/mcp\r");
    term.lines("one to sign in to", 1, row("atlassian ", "dcr/mcp · needs sign-in"));
    term.keys("slack");
    term.lines("one that is signed in", 1, row("slack ", "own/mcp · signed in"));
    term.keys(ESC);
    term.shows(&[("MCP servers  ›", 0)]);
    term.keys("/mcp\r");
    term.shows(&[("MCP servers  ›", 1)]);
    term.keys("looker");
    term.until("one for other agents", |grid| grid.screen().lines().any(|line| line.contains("looker ") && line.trim_end().ends_with(" · not for main")));
    term.keys(ESC);
    term.shows(&[("MCP servers  ›", 0)]);
    term.keys("/mcp\r");
    term.shows(&[("MCP servers  ›", 1)]);
    term.keys("jira");
    term.shows(&[("MCP servers  › jira", 1), ("Issues of the team", 1)]);
    term.keys(ESC);
    term.shows(&[("MCP servers  ›", 0)]);
    term.keys("/mcp\r");
    term.shows(&[("MCP servers  ›", 1)]);
    term.keys(ENTER);
    term.shows(&[("→ Sign in", 1)]);
    term.keys(ESC);
    term.shows(&[("→ Sign in", 0)]);
    term.keys("/mcp slack\r");
    term.shows(&[("→ Sign out", 1)]);
    drop(term);
    // A scout has the one that is not for the main agent.
    let scout = all.home.start(all.home.interactive(&["--agent", "scout"]), 200, 40);
    scout.keys("/mcp\r");
    scout.until("its own", |grid| grid.screen().lines().any(|line| line.contains("looker ") && !line.contains("not for")));
}

#[test]
fn servers_stay_running_until_odla_ends() {
    let all = SignIns::new();
    let mut term = all.open();
    term.keys("lua:print(mcp.open.slow().text, mcp.my_jira.slow().text, pcall(mcp.broken.x))\r");
    all.home.idle(&term, 1);
    term.shows(&[("├ mcp   open.slow", 1)]);
    term.keys("/mcp\r");
    let dot = |line: &str| line.trim_start_matches(['→', ' ']).starts_with('●');
    term.lines("two that run", 2, |line| dot(line) && line.contains("running, 5 tools"));
    term.lines("one that failed", 1, |line| dot(line) && line.contains("broken ") && line.contains("last try failed"));
    term.keys(ESC);
    term.shows(&[("MCP servers  ›", 0)]);
    term.keys(&ctrl('d'));
    term.ends();
    eventually("they end with the interface", || running(&all.home) == 0);
}

#[test]
fn the_interface_signs_in() {
    let all = SignIns::new();
    let term = all.open();
    term.keys("/mcp login atlassian\r");
    term.shows(&[("dcr/authorize", 1)]);
    term.keys(ESC);
    term.shows(&[("Not signed in.", 1)]);
    term.keys("/mcp login atlassian\r");
    term.shows(&[("dcr/authorize", 2)]);
    // The page is one word, over several rows.
    let text = term.grid().all();
    let after = &text[text.rfind(&all.remote.url()).unwrap()..text.rfind("If the browser").unwrap()];
    let page: String = after.split_whitespace().collect();
    term.paste(&get(&page, "browser").unwrap());
    term.shows(&[("Signed in to atlassian.", 1)]);
}

#[test]
fn an_extension_can_answer_a_sign_in() {
    let all = SignIns::new();
    let socket = all.home.path("signin.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut command = all.home.interactive(&[]);
    command.env("ODLA_TEST_SIGN_IN_SOCKET", &socket);
    let term = all.home.start(command, 200, 40);
    term.keys("/mcp login rescued\r");
    let mut stream = listener.accept().unwrap().0;
    let mut page = String::new();
    BufReader::new(stream.try_clone().unwrap()).read_line(&mut page).unwrap();
    let to = get(page.trim(), "browser").unwrap();
    // As one on another computer hands it over: without where that is.
    let path = to.strip_prefix("http://").unwrap().split_once('/').unwrap().1;
    writeln!(stream, "/{path}").unwrap();
    term.shows(&[("Signed in to rescued", 1)]);
}
