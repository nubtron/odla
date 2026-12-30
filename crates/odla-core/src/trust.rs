//! Whether the user trusts a project. Its instruction files and skills tell the
//! model what to do, and it runs commands as the user, so they are only used
//! when the user has said so. This does not limit what the tools can do.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::{context, paths};

/// What an answer is about: the repository `cwd` is in, or `cwd` itself.
pub fn root(cwd: &Path) -> PathBuf {
    let root = context::project_directories(cwd)[0];
    root.canonicalize().unwrap_or_else(|_| root.into())
}

/// The project's files that need trust: instructions, and folders of skills.
pub fn files(cwd: &Path) -> Vec<PathBuf> {
    files_from(&paths::user(), cwd)
}

fn files_from(user: &[PathBuf], cwd: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for dir in context::project_directories(cwd) {
        // The user's own are used in any case.
        for path in context::project_files(dir) {
            if path.is_file() && !context::user_files(user).any(|own| context::same(&own, &path)) {
                found.push(path);
            }
        }
        let folders = paths::shared(dir).into_iter().filter(|folder| !user.iter().any(|own| context::same(own, folder)));
        found.extend(folders.map(|folder| folder.join("skills")).filter(|path| path.is_dir()));
    }
    found
}

/// The answer for the closest directory that has one, if any. It goes for
/// everything under that directory, even a repository nested inside a trusted one.
pub fn saved(cwd: &Path) -> anyhow::Result<Option<bool>> {
    saved_in(&paths::trust(), cwd)
}

fn saved_in(file: &Path, cwd: &Path) -> anyhow::Result<Option<bool>> {
    let answers = read(file)?;
    Ok(root(cwd).ancestors().find_map(|dir| answers.get(dir).copied()))
}

/// Remember an answer for `at`: the root of the project in `cwd`, or a
/// directory above it, which then goes for everything under it too,
/// nested repositories included.
pub fn save(cwd: &Path, at: &Path, trusted: bool) -> anyhow::Result<()> {
    save_in(&paths::trust(), cwd, at, trusted)
}

fn save_in(file: &Path, cwd: &Path, at: &Path, trusted: bool) -> anyhow::Result<()> {
    let home = file.parent().context("the file has no directory")?;
    fs::create_dir_all(home).with_context(|| format!("creating {}", home.display()))?;
    // Another odla may be saving an answer too.
    let lock: File = OpenOptions::new().create(true).append(true).open(file.with_extension("lock"))?;
    lock.lock()?;
    let mut answers = read(file)?;
    answers.remove(&root(cwd));
    answers.insert(at.into(), trusted);
    let mut new = tempfile::NamedTempFile::new_in(home)?;
    new.write_all(&serde_json::to_vec_pretty(&answers)?)?;
    new.persist(file).with_context(|| format!("writing {}", file.display()))?;
    Ok(())
}

fn read(file: &Path) -> anyhow::Result<BTreeMap<PathBuf, bool>> {
    match fs::read(file) {
        Ok(bytes) => serde_json::from_slice(&bytes).with_context(|| format!("reading {}", file.display())),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", file.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_closest_answer_counts() {
        let temp = tempfile::tempdir().unwrap();
        let top = temp.path().canonicalize().unwrap();
        let file = top.join("home/trust.json");
        let (one, two) = (top.join("repos/one"), top.join("repos/two"));
        for repo in [&one, &two] {
            fs::create_dir_all(repo.join(".git")).unwrap();
            fs::create_dir_all(repo.join("sub")).unwrap();
        }
        let nested = one.join("tmp/inner");
        fs::create_dir_all(nested.join(".git")).unwrap();
        let saved = |cwd: &Path| saved_in(&file, cwd).unwrap();
        assert_eq!(saved(&one), None);
        save_in(&file, &one.join("sub"), &root(&one.join("sub")), false).unwrap();
        assert_eq!((saved(&one), saved(&one.join("sub")), saved(&two)), (Some(false), Some(false), None));
        // An answer for the directory above replaces the project's own.
        save_in(&file, &one, &top.join("repos"), true).unwrap();
        assert_eq!((saved(&one), saved(&two), saved(&top)), (Some(true), Some(true), None));
        save_in(&file, &two, &two, false).unwrap();
        assert_eq!((saved(&one), saved(&two)), (Some(true), Some(false)));
        // A repository inside a trusted one inherits its answer, until it has its own.
        save_in(&file, &one, &one, true).unwrap();
        assert_eq!((saved(&one), saved(&nested)), (Some(true), Some(true)));
        save_in(&file, &nested, &nested, false).unwrap();
        assert_eq!((saved(&one), saved(&nested)), (Some(true), Some(false)));
        // A link leads to the same answer.
        std::os::unix::fs::symlink(&two, top.join("link")).unwrap();
        assert_eq!(saved(&top.join("link")), Some(false));

        fs::write(&file, "{").unwrap();
        assert!(saved_in(&file, &one).is_err() && save_in(&file, &one, &one, true).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{");
    }

    #[test]
    fn finds_what_needs_trust() {
        let temp = tempfile::tempdir().unwrap();
        let at = |path: &str| temp.path().join(path);
        for dir in ["repo/.git", "repo/sub/.claude/skills", ".agents/skills"] {
            fs::create_dir_all(at(dir)).unwrap();
        }
        let user = [at(".agents")];
        assert_eq!(files_from(&user, &at("repo")), [] as [PathBuf; 0]);
        fs::write(at("repo/CLAUDE.md"), "x").unwrap();
        assert_eq!(files_from(&user, &at("repo/sub")), [at("repo/CLAUDE.md"), at("repo/sub/.claude/skills")]);
        // The user's own do not, also when odla runs where they are.
        fs::write(at(".agents/AGENTS.md"), "x").unwrap();
        assert!(files_from(&user, temp.path()).is_empty() && files_from(&user, &at(".agents")).is_empty());
    }
}
