//! What a call does on GitHub, as far as its text tells. This is against
//! accidents: a command that is put together from pieces gets past it.

use serde_json::{Map, Value};

use crate::message::ToolCall;
use crate::tools::lua;

#[derive(Debug, PartialEq, Eq)]
pub enum Attempt {
    /// A new repository or a fork.
    Repository,
    /// A pull request by a command.
    Command,
    /// One by a tool, and the repository if that is clear.
    Tool(Option<String>),
}

pub fn attempt(call: &ToolCall, shell_arguments: &[&str]) -> Option<Attempt> {
    let arguments = &call.function.arguments;
    let text = |key: &str| arguments.get(key).and_then(Value::as_str).unwrap_or_default();
    if let Some(attempt) = shell_arguments.iter().find_map(|key| command(text(key))) {
        return Some(attempt);
    }
    match call.function.name.as_str() {
        // The tools that a script calls come here themselves. These do not.
        name if lua::is_name(name) => lua::scripts(arguments)?
            .into_iter()
            .filter(|code| ["execute", "popen"].iter().any(|name| code.contains(name)))
            .find_map(command),
        "mcp" => tool(text("tool"), arguments.get("arguments").and_then(Value::as_object)),
        name => tool(name, Some(arguments)),
    }
}

fn tool(name: &str, arguments: Option<&Map<String, Value>>) -> Option<Attempt> {
    let name: String = name.chars().map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' }).collect();
    let is = |what: &str| name.strip_suffix(what).is_some_and(|before| before.is_empty() || before.ends_with('_'));
    if is("create_repository") || is("fork_repository") {
        return Some(Attempt::Repository);
    }
    if !is("create_pull_request") {
        return None;
    }
    let text = |keys: [&str; 2]| keys.into_iter().find_map(|key| arguments?.get(key)?.as_str());
    let repository = match (text(["owner", "repositoryOwner"]), text(["repo", "repositoryName"])) {
        (Some(owner), Some(repo)) => repository(&format!("{owner}/{repo}")),
        _ => text(["repository", "repo"]).and_then(repository),
    };
    Some(Attempt::Tool(repository))
}

/// `owner/name` in lower case, also from an address on GitHub.
pub fn repository(text: &str) -> Option<String> {
    let text = text.trim().trim_end_matches('/').to_ascii_lowercase();
    let mut name = text.strip_suffix(".git").unwrap_or(&text);
    for start in ["git@github.com:", "ssh://git@github.com/", "https://github.com/", "https://www.github.com/", "http://github.com/"] {
        name = name.strip_prefix(start).unwrap_or(name);
    }
    let part = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c));
    let (owner, repo) = name.split_once('/')?;
    (part(owner) && part(repo)).then(|| name.to_owned())
}

fn command(text: &str) -> Option<Attempt> {
    let text = text.replace("\\\n", " ");
    for part in text.split(['\n', ';', '&', '|']) {
        let words = words(part);
        let after = |program: &str| {
            let at = words.iter().position(|word| word.rsplit('/').next() == Some(program))?;
            Some(&words[at + 1..])
        };
        if let Some(rest) = after("gh") {
            // `new` is the same as `create`.
            let does = |what: &str, how: &[&str]| rest.windows(2).any(|pair| pair[0] == what && how.contains(&pair[1]));
            if does("repo", &["create", "new", "fork"]) {
                return Some(Attempt::Repository);
            }
            if does("pr", &["create", "new"]) {
                return Some(Attempt::Command);
            }
        }
        match after("hub").and_then(<[_]>::first) {
            Some(&"create" | &"fork") => return Some(Attempt::Repository),
            Some(&"pull-request") => return Some(Attempt::Command),
            _ => {}
        }
    }
    api(&words(&text))
}

/// What may be a word in some shell or script, without quotes and the like.
fn words(text: &str) -> Vec<&str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "_-./:@?$".contains(c))).filter(|word| !word.is_empty()).collect()
}

/// A request to GitHub's API that changes something.
fn api(words: &[&str]) -> Option<Attempt> {
    let has = |all: &[&str]| words.iter().any(|word| all.contains(word));
    let posts = words.iter().any(|word| word.eq_ignore_ascii_case("-xpost"))
        || words.windows(2).any(|pair| ["-X", "--request", "--method"].contains(&pair[0]) && pair[1].eq_ignore_ascii_case("post"));
    let sends = has(&["gh"]) && has(&["-f", "-F", "--field", "--raw-field", "--input"])
        || has(&["curl"]) && words.iter().any(|word| *word == "-d" || *word == "--json" || word.starts_with("--data"));
    if !posts && !sends {
        return None;
    }
    words.iter().find_map(|word| {
        let word = word.to_ascii_lowercase();
        let path = word.split_once("api.github.com").map_or(word.as_str(), |(_, path)| path);
        let path = path.split('?').next().unwrap_or_default().trim_matches('/');
        match path.split('/').collect::<Vec<_>>()[..] {
            ["user", "repos"] | ["orgs", _, "repos"] | ["repos", _, _, "forks"] | ["createrepository"] => Some(Attempt::Repository),
            ["repos", _, _, "pulls"] | ["createpullrequest"] => Some(Attempt::Command),
            _ => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::message::ToolFunction;

    fn of(name: &str, arguments: Value) -> Option<Attempt> {
        let shell_arguments: &[&str] = match name {
            "bash" => &["command"],
            "trigger" => &["run", "wait_for", "watch"],
            _ => &[],
        };
        attempt(&ToolCall::from_wire("1", ToolFunction::new(name.try_into().unwrap(), arguments)), shell_arguments)
    }

    #[test]
    fn commands_that_open_a_pull_request() {
        for text in [
            "gh pr create --fill",
            "gh pr new",
            "cd ../other && /opt/homebrew/bin/gh pr create --repo \"$TARGET\" --fill",
            "GH_REPO=other/project gh pr create",
            "gh --repo other/project pr create",
            "gh pr \\\n  create",
            "sh -c 'gh pr create'",
            "gh api repos/other/project/pulls -f title=test -f head=branch",
            "gh api --method=POST /repos/other/project/pulls",
            "curl -X POST https://api.github.com/repos/other/project/pulls",
            "curl -XPOST https://api.github.com/repos/other/project/pulls",
            "curl https://api.github.com/repos/other/project/pulls --data '{\"title\":\"a; b\"}'",
            "gh api graphql -f query='mutation { createPullRequest(input: {}) }'",
            "hub pull-request -m x",
        ] {
            assert_eq!(command(text), Some(Attempt::Command), "{text}");
        }
    }

    #[test]
    fn commands_that_make_a_repository() {
        for text in [
            "gh repo create other/project --public",
            "gh repo fork other/project --clone=false",
            "gh api orgs/other/repos -f name=project",
            "curl -X POST https://api.github.com/user/repos --data '{}'",
            "gh api repos/other/project/forks -f name=fork",
            "gh api graphql -f query='mutation { createRepository(input: {}) }'",
        ] {
            assert_eq!(command(text), Some(Attempt::Repository), "{text}");
        }
    }

    #[test]
    fn commands_that_only_read_or_do_something_else() {
        for text in [
            "gh pr view 5", "gh pr list; git branch create", "gh repo view other/project", "gh api repos/other/project/pulls",
            "curl https://api.github.com/repos/other/project/pulls?state=open", "gh pr merge 5", "git push", "",
            "gh api repos/other/project/pulls/5/comments -f body=x",
        ] {
            assert_eq!(command(text), None, "{text}");
        }
    }

    #[test]
    fn each_way_to_run_a_command_counts() {
        let text = "gh pr create";
        for (name, arguments) in [
            ("bash", json!({"command": text})),
            ("trigger", json!({"name": "x", "at": "+1s", "run": text})),
            ("trigger", json!({"name": "x", "wait_for": text})),
            ("lua", json!({"code": "os.execute('gh pr create')"})),
            ("run_parallel", json!({"scripts": ["print(1)", "os.execute('gh pr create')"]})),
            ("lua", json!({"code": "print(io.popen[[gh pr create]]:read('a'))"})),
        ] {
            assert_eq!(of(name, arguments.clone()), Some(Attempt::Command), "{name} {arguments}");
        }
        // Its calls are looked at one by one, and this is only a text.
        assert_eq!(of("lua", json!({"code": "write('a.md', 'Use gh pr create')"})), None);
        assert_eq!(of("write", json!({"path": "a.md", "content": text})), None);
    }

    #[test]
    fn tools_also_of_mcp_servers() {
        let to = |name: &str| Some(Attempt::Tool(Some(name.into())));
        assert_eq!(of("create_pull_request", json!({"repository": "Other/Project"})), to("other/project"));
        assert_eq!(of("mcp", json!({"server": "github", "tool": "create_pull_request", "arguments": {"owner": "Other", "repo": "x"}})), to("other/x"));
        assert_eq!(of("mcp", json!({"server": "github", "tool": "github-create-pull-request"})), Some(Attempt::Tool(None)));
        assert_eq!(of("mcp", json!({"server": "github", "tool": "fork_repository"})), Some(Attempt::Repository));
        assert_eq!(of("mcp", json!({"server": "github", "tool": "create_pull_request_review"})), None);
        assert_eq!(of("mcp", json!({"server": "github", "help": "create_pull_request"})), None);
    }

    #[test]
    fn names_of_repositories() {
        for text in ["Nubtron/Odla", "https://github.com/nubtron/odla.git", "git@github.com:nubtron/odla.git"] {
            assert_eq!(repository(text).as_deref(), Some("nubtron/odla"), "{text}");
        }
        for text in ["odla", "a/b/c", "https://gitlab.com/a/b", "a/$b", "/b", ""] {
            assert_eq!(repository(text), None, "{text}");
        }
    }
}
