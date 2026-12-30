//! Instruction files, for the user and for the project.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::paths;

/// The most of one file that is used.
const MAX_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextFile {
    pub path: PathBuf,
    pub text: String,
}

/// User instructions first, then trusted project files, closest last.
pub fn load(cwd: &Path, trusted: bool) -> Vec<ContextFile> {
    load_from(&paths::user(), cwd, trusted)
}

/// The directories from the repository's root down to `cwd`. Outside a
/// repository only `cwd` counts: its parents are not the project.
pub(crate) fn project_directories(cwd: &Path) -> Vec<&Path> {
    let root = cwd.ancestors().find(|dir| dir.join(".git").exists()).unwrap_or(cwd);
    let mut dirs: Vec<&Path> = cwd.ancestors().take_while(|dir| dir.starts_with(root)).collect();
    dirs.reverse();
    dirs
}

pub(crate) fn user_files(user: &[PathBuf]) -> impl Iterator<Item = PathBuf> + '_ {
    user.iter().flat_map(|dir| [dir.join("AGENTS.md"), dir.join("CLAUDE.md")])
}

pub(crate) fn project_files(dir: &Path) -> [PathBuf; 4] {
    let over = dir.join("AGENTS.override.md");
    let agents = if over.is_file() { over } else { dir.join("AGENTS.md") };
    [agents, dir.join("CLAUDE.md"), dir.join(".claude/CLAUDE.md"), dir.join("CLAUDE.local.md")]
}

fn load_from(user: &[PathBuf], cwd: &Path, trusted: bool) -> Vec<ContextFile> {
    let project = if trusted { project_directories(cwd) } else { Vec::new() };
    let mut loaded = std::collections::HashSet::new();
    let mut files = Vec::new();
    for path in user_files(user).chain(project.into_iter().flat_map(project_files)) {
        if let Ok(real) = path.canonicalize()
            && !loaded.contains(&real)
            && let Some(file) = read(&path)
        {
            loaded.insert(real);
            files.push(file);
        }
    }
    // A CLAUDE.md often just imports AGENTS.md. Never load a new file through
    // an import: the list above is also the boundary of what was trusted.
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let mut unique = Vec::<ContextFile>::new();
    for mut file in files {
        let dir = file.path.parent().unwrap();
        file.text = file
            .text
            .split_inclusive('\n')
            .filter(|line| {
                let Some(name) = line.trim().strip_prefix('@') else {
                    return true;
                };
                let path = match (name.strip_prefix("~/"), &home) {
                    (Some(rest), Some(home)) => home.join(rest),
                    _ => dir.join(name),
                };
                !path.canonicalize().is_ok_and(|real| loaded.contains(&real))
            })
            .collect();
        let text = file.text.trim();
        if !text.is_empty() && !unique.iter().any(|other| other.text.trim() == text) {
            unique.push(file);
        }
    }
    unique
}

pub(crate) fn same(a: &Path, b: &Path) -> bool {
    matches!((a.canonicalize(), b.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

fn read(path: &Path) -> Option<ContextFile> {
    // Opening a pipe would wait for a writer, and a device may have no end.
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes).ok()?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.trim().is_empty() {
        return None;
    }
    if text.len() > MAX_BYTES {
        text.truncate(text.floor_char_boundary(MAX_BYTES));
        text.push_str("\n[The rest of this file was cut.]");
    }
    Some(ContextFile { path: path.into(), text })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goes_from_the_user_to_the_closest_directory() {
        let temp = tempfile::tempdir().unwrap();
        let at = |path: &str| temp.path().join(path);
        fs::create_dir_all(at("repo/.git")).unwrap();
        fs::create_dir_all(at("repo/a/b")).unwrap();
        fs::create_dir_all(at("user")).unwrap();
        for path in ["AGENTS.md", "user/AGENTS.md", "repo/AGENTS.md", "repo/CLAUDE.md", "repo/a/b/CLAUDE.md"] {
            fs::write(at(path), path).unwrap();
        }
        let texts = |user: &str, cwd: &str| -> Vec<String> {
            load_from(&[at("none"), at(user)], &at(cwd), true).into_iter().map(|file| file.text).collect()
        };
        assert_eq!(texts("user", "repo/a/b"), ["user/AGENTS.md", "repo/AGENTS.md", "repo/CLAUDE.md", "repo/a/b/CLAUDE.md"]);
        assert_eq!(texts("repo", "repo"), ["repo/AGENTS.md", "repo/CLAUDE.md"]);
        assert!(texts("none", "user/none").is_empty());
        let untrusted = load_from(&[at("user")], &at("repo/a/b"), false);
        assert_eq!(untrusted.iter().map(|file| file.text.as_str()).collect::<Vec<_>>(), ["user/AGENTS.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn keeps_extra_instructions_but_not_imports_links_or_copies() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let at = |path: &str| root.join(path);
        fs::create_dir(at(".claude")).unwrap();
        fs::write(at("AGENTS.md"), "shared").unwrap();
        fs::write(at("CLAUDE.md"), "@AGENTS.md\nextra\n@other.md").unwrap();
        fs::write(at(".claude/CLAUDE.md"), "@../AGENTS.md\n").unwrap();
        fs::write(at("CLAUDE.local.md"), "shared\n").unwrap();
        let texts = || load_from(&[], root, true).into_iter().map(|file| file.text).collect::<Vec<_>>();
        assert_eq!(texts(), ["shared", "extra\n@other.md"]);
        fs::write(at("AGENTS.override.md"), "override").unwrap();
        fs::remove_file(at("CLAUDE.md")).unwrap();
        std::os::unix::fs::symlink("AGENTS.override.md", at("CLAUDE.md")).unwrap();
        assert_eq!(texts(), ["override", "@../AGENTS.md\n", "shared\n"]);
        assert!(load_from(&[], root, false).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn reads_only_the_start_of_a_file_and_no_devices() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("AGENTS.md");
        // The limit falls inside a character.
        fs::write(&path, "é".repeat(MAX_BYTES).replacen('é', "x", 1)).unwrap();
        let text = read(&path).unwrap().text;
        assert!(text.ends_with("é\n[The rest of this file was cut.]") && text.len() < MAX_BYTES + 64);
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/dev/zero", &path).unwrap();
        assert_eq!(read(&path), None);
    }
}
