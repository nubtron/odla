//! Keeps a session that works in another worktree from changing its own by mistake.
//!
//! A script with `workspace(dir)` has to call the `write` of that, not the plain one,
//! which starts at the directory of the session. To forget it once leaves half a change
//! in a checkout that others build from. Only relative paths are refused: an absolute
//! one says which checkout is meant.
//!
//! The checkouts in `protect` are not for work at all: nothing is written there, and they
//! stay on their default branch.

mod command;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::{Decision, Extension, Host, Loader};
use crate::message::ToolCall;
use crate::tools::{Tool, argument, resolve};

pub(super) const NAME: &str = "worktree-guard";

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
struct Settings {
    /// Checkouts that are not worked in. Their other worktrees are.
    protect: Vec<PathBuf>,
    /// What the model is told to do instead.
    instead: Option<String>,
}

/// Off unless it is set.
pub(super) fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    if !loader.is_set() {
        return Ok(None);
    }
    let Settings { mut protect, instead } = loader.settings()?;
    for path in &mut protect {
        if let (Ok(rest), Some(home)) = (path.strip_prefix("~"), crate::sys::home_dir()) {
            *path = home.join(rest);
        }
        // Else it would depend on the project that odla runs in.
        anyhow::ensure!(path.is_absolute(), "protect: {} has to start with / or ~/", path.display());
    }
    let instead = instead.unwrap_or_else(|| "Work in another worktree of it, made with `git worktree add`, through `workspace(dir)`.".into());
    Ok(Some(Arc::new(WorktreeGuard { protect, instead, other: Mutex::default() })))
}

struct WorktreeGuard {
    protect: Vec<PathBuf>,
    instead: String,
    /// The other worktree of the same repository that the session last changed a file in.
    other: Mutex<Option<PathBuf>>,
}

impl WorktreeGuard {
    fn protects(&self, worktree: &Worktree) -> bool {
        // Looked up each time, as one may be made, or its drive mounted, later.
        // Without it, the path would stand for a repository further up.
        self.protect.iter().filter(|path| path.exists()).any(|path| Worktree::of(path).is_some_and(|protected| protected.root == worktree.root))
    }

    /// Why a shell command is refused, if it is.
    fn refuse(&self, command: &str, cwd: &Path) -> Option<String> {
        if self.protect.is_empty() {
            return None;
        }
        let home = |dir: &Path, branch: &str| Worktree::of(dir).is_some_and(|worktree| worktree.is_default(branch));
        let left = command::leaves_branch(command, cwd, home);
        let root = left.iter().filter_map(|dir| Worktree::of(dir)).find(|worktree| self.protects(worktree))?.root;
        Some(format!("Nothing was run. The user wants {} to stay on its default branch. {}", root.display(), self.instead))
    }
}

#[async_trait]
impl Extension for WorktreeGuard {
    fn name(&self) -> &'static str { NAME }

    fn session_start(&self, _: &str, _: &Path, _: &Host) {
        *self.other.lock().unwrap() = None;
    }

    async fn tool_call(&self, call: &ToolCall, tool: Option<&dyn Tool>, host: &Host) -> Decision {
        let arguments = &call.function.arguments;
        let Some(cwd) = host.cwd() else { return Decision::Allow };
        let shell = tool.map_or(&[][..], Tool::shell_arguments);
        if !shell.is_empty() {
            let cwd = resolve(&cwd, argument(arguments, "cwd"));
            let refused = shell.iter().find_map(|key| self.refuse(argument(arguments, key), &cwd));
            return refused.map_or(Decision::Allow, Decision::Block);
        }
        if !matches!(call.function.name.as_str(), "write" | "edit") {
            return Decision::Allow;
        }
        let path = argument(arguments, "path");
        let file = resolve(&cwd, path);
        let Some(to) = Worktree::of(&file) else { return Decision::Allow };
        if self.protects(&to) {
            return Decision::Block(format!(
                "Nothing was changed. The user wants no work done in {}, where {} is. {}",
                to.root.display(), file.display(), self.instead
            ));
        }
        let Some(own) = Worktree::of(&cwd) else { return Decision::Allow };
        let mut other = self.other.lock().unwrap();
        if to.root != own.root {
            if to.repository == own.repository {
                *other = Some(to.root);
            }
            return Decision::Allow;
        }
        match &*other {
            Some(other) if Path::new(path).is_relative() && !path.starts_with("~/") => Decision::Block(format!(
                "Nothing was changed. The relative path `{path}` is in {}, the checkout this session started in, but you \
                 have been changing files in {}. For that one, call `write` and `edit` of its `workspace(dir)`. If you do \
                 mean this checkout, use the absolute path {}.",
                own.root.display(), other.display(), file.display()
            )),
            _ => Decision::Allow,
        }
    }
}

pub(super) struct Worktree {
    root: PathBuf,
    /// The Git directory that all worktrees of a repository share.
    pub(super) repository: PathBuf,
}

impl Worktree {
    /// The one that `path` is in, which need not exist. Reads Git's files, as this is
    /// asked before every change of a file.
    pub(super) fn of(path: &Path) -> Option<Self> {
        // First without links and `..`, which can lead out of the directory they are in.
        let real = path.ancestors().find_map(|parent| parent.canonicalize().ok())?;
        let root = real.ancestors().find(|parent| parent.join(".git").exists())?.to_owned();
        let git = root.join(".git");
        // In a worktree, a file says where its directory is: `<repository>/worktrees/<name>`.
        let git = match std::fs::read_to_string(&git) {
            Ok(text) => root.join(text.strip_prefix("gitdir: ")?.trim_end()),
            Err(_) => git,
        };
        let shared = git.parent().filter(|parent| parent.ends_with("worktrees")).and_then(Path::parent).unwrap_or(&git);
        Some(Self { repository: shared.canonicalize().ok()?, root })
    }

    /// Whether `branch` is the one of `origin`, or a usual name if that is not known.
    fn is_default(&self, branch: &str) -> bool {
        match std::fs::read_to_string(self.repository.join("refs/remotes/origin/HEAD")) {
            Ok(text) => text.trim_end().strip_prefix("ref: refs/remotes/origin/") == Some(branch),
            Err(_) => ["main", "master"].contains(&branch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_protected() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(top.join("outer/.git")).unwrap();
        std::fs::create_dir_all(top.join("outer/inner/.git")).unwrap();
        let protects = |protect: &str, file: &str| {
            let guard = WorktreeGuard { protect: vec![top.join(protect)], instead: String::new(), other: Mutex::default() };
            Worktree::of(&top.join(file)).is_some_and(|worktree| guard.protects(&worktree))
        };
        assert!(protects("outer", "outer/new/file"));
        assert!(!protects("outer", "outer/../file"), "outside of it");
        assert!(!protects("outer", "outer/inner/file"), "a repository of its own");
        assert!(!protects("outer/missing", "outer/file"), "not the one around it");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(top.join("outer"), top.join("link")).unwrap();
            assert!(protects("outer", "link/file") && protects("link", "outer/file"));
        }
    }
}
