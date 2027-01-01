//! Whether a shell command moves a checkout to another branch, as far as its text tells.
//! This is against accidents: a script that does it, or `sh -c`, gets past it.

use std::path::{Path, PathBuf};

use crate::tools::resolve;

/// The directories where `command`, run in `cwd`, leaves the branch that `home` names for
/// the directory. Those that the text does not tell are left out.
pub(super) fn leaves_branch(command: &str, cwd: &Path, home: impl Fn(&Path, &str) -> bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    // One for each subshell, as its `cd` ends with it.
    let mut dirs = vec![real(cwd, ".")];
    for (depth, words) in segments(command) {
        let outer = dirs.last().cloned().flatten();
        dirs.resize(depth + 1, outer);
        let here = &mut dirs[depth];
        let mut words = words.iter().map(String::as_str).skip_while(|word| {
            ["if", "then", "else", "do", "while", "until", "!", "{", "time", "exec", "command", "env"].contains(word) || word.contains('=')
        });
        let program = words.next().unwrap_or_default();
        let words: Vec<&str> = words.collect();
        match program.rsplit('/').next() {
            Some("cd") => *here = here.as_deref().and_then(|here| real(here, words.iter().find(|word| !word.starts_with('-'))?)),
            Some("git") => {
                let Some((dir, words)) = here.as_deref().and_then(|here| git(here, &words)) else { continue };
                if moves(words, &dir, |branch| home(&dir, branch)) {
                    found.push(dir);
                }
            }
            Some("gh") if matches!(words[..], ["pr", "checkout", ..] | ["co", ..]) => found.extend(here.clone()),
            _ => {}
        }
    }
    found
}

/// `None` if there is no such directory, or none yet.
fn real(from: &Path, to: &str) -> Option<PathBuf> {
    resolve(from, to).canonicalize().ok()
}

/// Where Git works, and its words from the subcommand on.
fn git<'a>(here: &Path, mut words: &'a [&'a str]) -> Option<(PathBuf, &'a [&'a str])> {
    let mut dir = here.to_owned();
    loop {
        words = match words {
            ["-C", to, rest @ ..] => {
                dir = real(&dir, to)?;
                rest
            }
            ["-c", _, rest @ ..] => rest,
            [option, rest @ ..] if option.starts_with('-') => rest,
            _ => return Some((dir, words)),
        };
    }
}

fn moves(words: &[&str], dir: &Path, home: impl Fn(&str) -> bool) -> bool {
    let (switch, words) = match words {
        ["switch", words @ ..] => (true, words),
        ["checkout", words @ ..] => (false, words),
        _ => return false,
    };
    // After it are only files.
    if words.contains(&"--") {
        return false;
    }
    let elsewhere = |word: &&str| match word.strip_prefix("--") {
        Some(long) => ["create", "force-create", "detach", "orphan", "track"].contains(&long.split('=').next().unwrap_or(long)),
        None => word.len() > 1 && word.starts_with('-') && word.contains(['b', 'B', 'c', 'C', 'd', 't']),
    };
    if words.iter().any(elsewhere) {
        return true;
    }
    // `-` is the branch before this one.
    let names: Vec<&str> = words.iter().copied().filter(|word| *word == "-" || !word.starts_with('-')).collect();
    match names[..] {
        [] => false,
        [name] => !home(name) && (switch || !dir.join(name).exists()),
        // `git checkout <commit> <files>`
        _ => switch,
    }
}

/// The simple commands of a shell command as words, and how many subshells each is in.
fn segments(text: &str) -> Vec<(usize, Vec<String>)> {
    let (mut found, mut words, mut depth) = (Vec::new(), Vec::new(), 0usize);
    let (mut word, mut quote) = (None::<String>, None);
    // The next word is a file to read or write.
    let mut redirected = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (None | Some('"'), '\\') => match chars.next() {
                None | Some('\n') => {}
                Some(next) => word.get_or_insert_default().push(next),
            },
            (Some(_), _) => word.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, '>' | '<') => {
                // The 2 of `2>` is not a word.
                let before = word.take().filter(|word| !word.chars().all(|c| c.is_ascii_digit()));
                words.extend(before.filter(|_| !redirected));
                redirected = true;
                chars.next_if_eq(&'&');
            }
            (None, '&') if chars.peek() == Some(&'>') => {}
            (None, ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')') => {
                if let Some(word) = word.take()
                    && !std::mem::take(&mut redirected)
                {
                    words.push(word);
                }
                if matches!(c, ' ' | '\t' | '\r') {
                    continue;
                }
                found.push((depth, std::mem::take(&mut words)));
                redirected = false;
                match c {
                    '(' => depth += 1,
                    ')' => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
            (None, _) => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word.filter(|_| !redirected));
    found.push((depth, words));
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `command`, run in `main`, leaves its branch. There is a worktree `slot`.
    fn leaves(command: &str) -> bool {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        for name in ["main/src", "slot"] {
            std::fs::create_dir_all(top.join(name)).unwrap();
        }
        let found = leaves_branch(command, &top.join("main"), |_, branch| branch == "main");
        found.iter().any(|at| at.starts_with(top.join("main")))
    }

    #[test]
    fn commands_that_leave_the_branch() {
        for command in [
            "git switch feat/x",
            "git switch -c feat/x",
            "git switch -",
            "git switch --detach",
            "git checkout feat/x",
            "git checkout -qb feat/x main",
            "git checkout --track=direct origin/x",
            "git checkout feat/x 2>&1 | tail -3",
            "git checkout feat/x >/dev/null",
            "git checkout feat/x &> log",
            "git fetch && git switch \\\n 'feat/x'",
            "if ! git switch feat/x; then exit 1; fi",
            "GIT_PAGER=cat /usr/bin/git -c a.b=c --no-pager switch feat/x",
            "cd src && git switch feat/x",
            "cd ../slot; git -C ../main switch feat/x",
            "(cd ../slot && make); git switch feat/x",
            "gh pr checkout 5",
        ] {
            assert!(leaves(command), "{command}");
        }
    }

    #[test]
    fn commands_that_do_not() {
        for command in [
            "git switch main",
            "git checkout -q main && git merge --no-ff feat/x && git push",
            "git checkout src",
            "git checkout -- gone.rs",
            "git checkout HEAD~1 gone.rs",
            "git status",
            "git worktree add ../new -b feat/x",
            "git commit -m 'never; git switch feat/x'",
            "echo git switch feat/x",
            "cd ../slot && git switch -c feat/x",
            "git -C ../slot checkout feat/x",
            "git worktree add new && cd new && git switch -c feat/x",
            "cd $(scripts/slot.sh take x) && git switch feat/x",
            "cd \"$slot\" && git switch feat/x",
            "",
        ] {
            assert!(!leaves(command), "{command}");
        }
    }
}
