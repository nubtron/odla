//! Skills: a directory with a `SKILL.md` that says how to do one kind of task.
//!
//! The system prompt has only each skill's name, description and path; the
//! model reads the file when a task calls for it. A prompt that starts with
//! `/name` brings the skill's text along.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::{context, paths};

/// The most of a description that goes in the system prompt, in characters.
const MAX_DESCRIPTION: usize = 1024;
/// The most of a skill that goes in a prompt.
const MAX_BYTES: usize = 64 * 1024;
/// The most of a skill's header read when looking for skills. Headers are
/// tiny, so this is generous; a skill whose header fits is used however
/// long its body is, because looking for skills never reads the body past
/// this. One whose header does not fit is reported in `Skills::problems`,
/// which the interface shows, rather than dropped without a word.
const MAX_HEADER: usize = 1024 * 1024;
/// Between a prompt as it was typed and the skill added to it.
const ADDED: &str = "\n\n<skill name=\"";

/// Where odla's own skill is found: not a file, so `read` and [`expand`] serve
/// it from the binary, as its path says.
pub const BUILTIN_PATH: &str = "odla://skills/odla-config/SKILL.md";

const BUILTIN: &str = include_str!("skills/builtin/odla-config/SKILL.md");

/// The text of a built-in skill file, if `path` names one.
pub fn embedded(path: &str) -> Option<&'static str> {
    (path == BUILTIN_PATH).then_some(BUILTIN)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The `SKILL.md`.
    pub path: PathBuf,
    /// Only the user can start it: the model is not told about it.
    pub user_only: bool,
}

#[derive(Debug, Default)]
pub struct Skills {
    /// Sorted by name.
    pub found: Vec<Skill>,
    /// What is wrong with the files that could not be used.
    pub problems: Vec<String>,
}

/// If the project is `trusted`, the skills in `.agents/skills` (and
/// `.claude/skills`) of each directory from `cwd` up to the repository's root;
/// then the user's in `~/.odla/skills` and
/// `~/.agents/skills`, then `~/.claude/skills`. Of two with the same name, the first is used.
pub fn load(cwd: &Path, trusted: bool) -> Skills {
    load_from(&paths::user(), cwd, trusted)
}

fn load_from(user: &[PathBuf], cwd: &Path, trusted: bool) -> Skills {
    let project = if trusted { context::project_directories(cwd) } else { Vec::new() };
    let project = project.iter().rev().flat_map(|dir| paths::shared(dir));
    let mut seen = std::collections::HashSet::new();
    let mut found = BTreeMap::new();
    let mut problems = Vec::new();
    for root in project.chain(user.iter().cloned()) {
        let Ok(entries) = fs::read_dir(root.join("skills")) else {
            continue;
        };
        let mut files: Vec<PathBuf> = entries.flatten().map(|entry| entry.path().join("SKILL.md")).collect();
        files.retain(|path| path.is_file());
        files.sort();
        for path in files {
            if path.canonicalize().is_ok_and(|real| !seen.insert(real)) {
                continue;
            }
            match read(&path) {
                Ok(skill) => {
                    found.entry(skill.name.clone()).or_insert(skill);
                }
                Err(error) => problems.push(format!("{}: {error:#}", path.display())),
            }
        }
    }
    // Ours comes last: a skill of the same name from a project or the user wins.
    if let Ok(skill) = parse(BUILTIN, Path::new(BUILTIN_PATH)) {
        found.entry(skill.name.clone()).or_insert(skill);
    }
    Skills { found: found.into_values().collect(), problems }
}

/// The start of a file, as text, and whether the file goes on past `most`.
/// A pipe would wait for a writer and a device may have no end, so only a
/// regular file is read, and only `most` bytes of it.
fn limited(path: &Path, most: usize) -> anyhow::Result<(String, bool)> {
    anyhow::ensure!(fs::metadata(path)?.is_file(), "not a regular file");
    let mut bytes = Vec::new();
    File::open(path)?.take(most as u64 + 1).read_to_end(&mut bytes)?;
    let cut = bytes.len() > most;
    bytes.truncate(most);
    Ok((String::from_utf8_lossy(&bytes).into_owned(), cut))
}

fn read(path: &Path) -> anyhow::Result<Skill> {
    let (text, cut) = limited(path, MAX_HEADER)?;
    if cut && split(&text).0.is_none() {
        anyhow::bail!("its `---` header is longer than {MAX_HEADER} bytes");
    }
    parse(&text, path)
}

fn parse(text: &str, path: &Path) -> anyhow::Result<Skill> {
    let (header, _) = split(text);
    let header = header.context("it does not start with a `---` header")?;
    let directory = path.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy();
    let name = field(header, "name").unwrap_or_else(|| directory.into_owned());
    anyhow::ensure!(!name.contains(|c: char| c.is_whitespace() || "/\"<>".contains(c)), "`{name}` cannot be a name");
    let description = field(header, "description").context("it has no description")?;
    let user_only = field(header, "disable-model-invocation").is_some_and(|value| value == "true");
    Ok(Skill { name, description, path: path.into(), user_only })
}

/// The header between the `---` lines, if there is one, and the rest.
fn split(text: &str) -> (Option<&str>, &str) {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.split_inclusive('\n');
    let Some(first) = lines.next().filter(|line| line.trim_end() == "---") else { return (None, text) };
    let mut at = first.len();
    for line in lines {
        if line.trim_end() == "---" {
            return (Some(&text[first.len()..at]), &text[at + line.len()..]);
        }
        at += line.len();
    }
    (None, text)
}

/// A top-level text value of a YAML header, on one line. This reads the few
/// forms skills use, and also values with an unquoted `: `, which are common
/// although YAML rejects them. `None` when missing or empty.
fn field(header: &str, key: &str) -> Option<String> {
    let mut lines = header.lines();
    let first = lines.find_map(|line| {
        let rest = line.strip_prefix(key)?.trim_start().strip_prefix(':')?;
        (rest.is_empty() || rest.starts_with([' ', '\t'])).then_some(rest.trim())
    })?;
    // `>` or `|`, maybe with an indent or `-`/`+`: the text is on the next lines.
    let block = first.starts_with(['>', '|']);
    let more = lines.take_while(|line| line.trim().is_empty() || line.starts_with([' ', '\t']));
    let words = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let more = words(&more.filter(|line| block || !line.trim_start().starts_with('#')).collect::<Vec<_>>().join(" "));
    let value = if block { more } else { words(&format!("{first} {more}")) };
    let value = match value.chars().next() {
        Some('"') if !block => {
            let mut values = serde_json::Deserializer::from_str(&value).into_iter::<String>();
            match values.next() {
                Some(Ok(text)) => words(&text),
                _ => value.trim_matches('"').to_owned(),
            }
        }
        Some('\'') if !block => {
            let inner = value[1..].replace("''", "\0");
            inner.split('\'').next().unwrap_or_default().replace('\0', "'")
        }
        _ if block => value,
        Some('#') => String::new(),
        _ => value.split(" #").next().unwrap_or_default().to_owned(),
    };
    (!value.is_empty()).then_some(value)
}

/// The part of the system prompt about `skills`. Empty when there are none.
pub fn describe(skills: &[Skill]) -> String {
    let lines: Vec<String> = skills
        .iter()
        .filter(|skill| !skill.user_only)
        .map(|skill| {
            let description: String = skill.description.chars().take(MAX_DESCRIPTION).collect();
            format!("- {} ({}): {description}", skill.name, skill.path.display())
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!(
        "# Skills\n\nA skill is a file that says how to do one kind of task. When a task matches a description below, \
         read that file before anything else and follow it. Relative paths in it start at its directory.\n\n{}",
        lines.join("\n")
    )
}

/// The name a prompt such as `/name do this` starts with.
fn named(prompt: &str) -> Option<&str> {
    prompt.strip_prefix('/')?.split_whitespace().next().filter(|name| prompt[1..].starts_with(name))
}

/// Whether `prompt` starts with `/` and the name of a skill.
pub fn is_call(cwd: &Path, trusted: bool, prompt: &str) -> bool {
    named(prompt).is_some_and(|name| load(cwd, trusted).found.iter().any(|skill| skill.name == name))
}

/// `prompt` with the text of the skill it names, if it does.
pub fn expand(cwd: &Path, trusted: bool, prompt: &str) -> anyhow::Result<Option<String>> {
    let Some(name) = named(prompt) else { return Ok(None) };
    let Some(skill) = load(cwd, trusted).found.into_iter().find(|skill| skill.name == name) else { return Ok(None) };
    // Generous in the same way: the header gets its own allowance, so a
    // skill keeps the full MAX_BYTES of body however long its header is.
    let (text, cut) = match embedded(skill.path.to_str().unwrap_or_default()) {
        Some(text) => (text.to_owned(), false),
        None => limited(&skill.path, MAX_HEADER + MAX_BYTES)
            .with_context(|| format!("reading {}", skill.path.display()))?,
    };
    let mut body = split(&text).1.trim();
    let mut cut = cut;
    if body.len() > MAX_BYTES {
        body = &body[..body.floor_char_boundary(MAX_BYTES)];
        cut = true;
    }
    let note = if cut { format!("\n[The rest was cut. It is in {}.]", skill.path.display()) } else { String::new() };
    let directory = skill.path.parent().unwrap_or(cwd).display();
    Ok(Some(format!(
        "{prompt}{ADDED}{name}\">\nFollow this skill. Relative paths in it start at {directory}.\n\n{body}{note}\n</skill>"
    )))
}

/// A prompt as it was typed, without what [`expand`] added.
pub fn typed(prompt: &str) -> &str {
    match prompt.find(ADDED) {
        Some(at) if prompt.starts_with('/') && prompt.ends_with("</skill>") => &prompt[..at],
        _ => prompt,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(root: &Path, directory: &str, text: &str) {
        let directory = root.join(directory);
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("SKILL.md"), text).unwrap();
    }

    #[test]
    fn reads_the_forms_of_yaml_that_skills_use() {
        let header = "name: a-b # note\n\
                      plain: Use when: asked,\n  or not\n\
                      double: \"Say \\\"hi\\\": now\" # note\n\
                      single: 'it''s: so'\n\
                      folded: >-\n  one\n  # two\n\n  three\n\
                      metadata:\n  nested: no\n\
                      empty:\n\
                      last: yes";
        let get = |key| field(header, key);
        assert_eq!(get("name").unwrap(), "a-b");
        assert_eq!(get("plain").unwrap(), "Use when: asked, or not");
        assert_eq!(get("double").unwrap(), "Say \"hi\": now");
        assert_eq!(get("single").unwrap(), "it's: so");
        assert_eq!(get("folded").unwrap(), "one # two three");
        assert_eq!(get("last").unwrap(), "yes");
        assert_eq!((get("nested"), get("empty"), get("nam")), (None, None, None));
    }

    #[cfg(unix)]
    #[test]
    fn the_closest_skill_wins_and_bad_ones_are_reported() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("repo/.git")).unwrap();
        let skill = |text: &str| format!("---\ndescription: {text}\n---\nbody");
        write(root, "user/skills/a", &skill("user"));
        write(root, "user/skills/b", &skill("user"));
        write(root, "user/skills/c", &skill("user"));
        write(root, "repo/.agents/skills/a", &skill("root"));
        write(root, "repo/.agents/skills/b", &skill("root"));
        write(root, "repo/sub/.claude/skills/a", &skill("sub"));
        write(root, "repo/.claude/skills/b", &skill("second"));
        std::os::unix::fs::symlink("../../.agents/skills/a", root.join("repo/.claude/skills/link")).unwrap();
        write(root, "repo/.agents/skills/bad", "no header");
        write(root, "repo/.agents/skills/none", "---\nname: none\n---\n");
        write(root, "user/skills/mine", "---\ndescription: d\ndisable-model-invocation: true\n---\n");

        let skills = load_from(&[root.join("user")], &root.join("repo/sub"), true);
        let found: Vec<_> = skills.found.iter().map(|s| (s.name.as_str(), s.description.as_str())).collect();
        let own = parse(BUILTIN, Path::new(BUILTIN_PATH)).unwrap();
        assert_eq!(found, [("a", "sub"), ("b", "root"), ("c", "user"), ("mine", "d"), ("odla-config", own.description.as_str())]);
        let untrusted = load_from(&[root.join("user")], &root.join("repo/sub"), false).found;
        assert!(untrusted.iter().all(|skill| skill.path.starts_with(root.join("user")) || skill.path == Path::new(BUILTIN_PATH)) && !untrusted.is_empty());
        assert_eq!(skills.problems.len(), 2);
        let text = describe(&skills.found);
        assert!(text.contains("- a (") && text.contains("- odla-config (odla://skills/odla-config/SKILL.md)") && !text.contains("mine"));
        assert_eq!(describe(&[]), "");
    }

    #[cfg(unix)]
    #[test]
    fn a_prompt_brings_its_skill_and_can_be_shown_without_it() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), ".agents/skills/test-x", "---\ndescription: d\n---\n\nDo it.\n");
        let expand = |prompt| expand(temp.path(), true, prompt).unwrap();
        for prompt in ["/test-x", "/test-x now\nplease"] {
            let text = expand(prompt).unwrap();
            assert!(text.contains("\n\nDo it.\n</skill>") && !text.contains("description"));
            assert_eq!(typed(&text), prompt);
        }
        for prompt in ["test-x", "/ test-x", "/test-xy", "/test-x/y", "/"] {
            assert_eq!(expand(prompt), None);
            assert_eq!(typed(prompt), prompt);
        }
    }

    // The /dev/zero refusal at the end is Unix-only.
    #[cfg(unix)]
    #[test]
    fn reads_only_the_start_of_a_file_and_warns_about_the_rest() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        // A body past every limit: the skill is still found (looking for
        // skills needs only its header), and expanding it says what was cut.
        write(root, ".agents/skills/big", &format!("---\ndescription: d\n---\n{}", "é".repeat(MAX_HEADER)));
        let skills = load_from(&[root.join("user")], root, true);
        assert!(skills.found.iter().any(|s| s.name == "big") && skills.problems.is_empty(), "{:?}", skills.problems);
        let text = expand(root, true, "/big now").unwrap().unwrap();
        assert!(text.contains("[The rest was cut.") && text.len() <= MAX_BYTES + 1024, "{}", text.len());
        // Generous the other way: a header past MAX_BYTES still leaves the
        // body its full MAX_BYTES when the skill is expanded.
        write(root, ".agents/skills/wide", &format!("---\ndescription: d\n{}\n---\n{}", "# pad\n".repeat(20_000), "y".repeat(MAX_BYTES + 10)));
        let text = expand(root, true, "/wide now").unwrap().unwrap();
        assert!(text.contains(&"y".repeat(MAX_BYTES)) && text.contains("[The rest was cut."), "{}", text.len());
        // A header past the generous limit is not used, but it is reported
        // (the interface shows `problems`) instead of vanishing.
        write(root, ".agents/skills/huge-header", &format!("---\ndescription: d\n{}", "#".repeat(MAX_HEADER + 1)));
        let skills = load_from(&[root.join("user")], root, true);
        assert!(skills.found.iter().all(|s| s.name != "huge-header"));
        assert!(skills.problems.iter().any(|p| p.contains("header is longer than")), "{:?}", skills.problems);
        // And a device is refused outright, not read to its (no) end.
        let zero = root.join("dev/SKILL.md");
        fs::create_dir_all(zero.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/dev/zero", &zero).unwrap();
        assert!(format!("{:#}", read(&zero).unwrap_err()).contains("not a regular file"));
    }

    #[test]
    fn the_built_in_skill_is_last_and_reads_without_a_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let bare = || load_from(&[root.join("user")], root, false).found;
        let own = bare().into_iter().find(|skill| skill.path == Path::new(BUILTIN_PATH)).expect("the built-in skill");
        assert_eq!(own.name, "odla-config");
        // One of the user's with the same name replaces it.
        write(root, "user/skills/odla-config", "---\ndescription: mine\n---\nbody");
        let replaced = bare().into_iter().find(|skill| skill.name == "odla-config").unwrap();
        assert_eq!(replaced.description, "mine");
        // And `/odla-config` expands from the binary: no file is read for it.
        assert!(embedded(BUILTIN_PATH).is_some_and(|text| text.contains("# Configuring odla")));
        assert_eq!(embedded("odla://skills/nope/SKILL.md"), None);
        let text = expand(root, false, "/odla-config now").unwrap().expect("the built-in skill expands");
        assert!(text.contains("# Configuring odla") && typed(&text) == "/odla-config now", "{text}");
    }
}
