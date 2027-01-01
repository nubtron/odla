//! Keeps a session that works in another worktree from changing its own by mistake.
//!
//! A script with `workspace(dir)` has to call the `write` of that, not the plain one,
//! which starts at the directory of the session. To forget it once leaves half a change
//! in a checkout that others build from. Only relative paths are refused: an absolute
//! one says which checkout is meant.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::{Decision, Extension, Host, Loader};
use crate::message::ToolCall;
use crate::tools::{Tool, argument};

pub(super) const NAME: &str = "worktree-guard";

#[derive(Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {}

/// Off unless it is set.
pub(super) fn load(loader: &Loader) -> anyhow::Result<Option<Arc<dyn Extension>>> {
    if !loader.is_set() {
        return Ok(None);
    }
    let _: Settings = loader.settings()?;
    Ok(Some(Arc::new(WorktreeGuard::default())))
}

/// The other worktree of the same repository that the session last changed a file in.
#[derive(Default)]
struct WorktreeGuard(Mutex<Option<PathBuf>>);

#[async_trait]
impl Extension for WorktreeGuard {
    fn name(&self) -> &'static str { NAME }

    fn session_start(&self, _: &str, _: &Path, _: &Host) {
        *self.0.lock().unwrap() = None;
    }

    async fn tool_call(&self, call: &ToolCall, _: Option<&dyn Tool>, host: &Host) -> Decision {
        if !matches!(call.function.name.as_str(), "write" | "edit") {
            return Decision::Allow;
        }
        let path = argument(&call.function.arguments, "path");
        let Some(cwd) = host.cwd().filter(|_| !path.starts_with("~/")) else { return Decision::Allow };
        let file = cwd.join(path);
        let (Some(own), Some(to)) = (Worktree::of(&cwd), Worktree::of(&file)) else { return Decision::Allow };
        let mut other = self.0.lock().unwrap();
        if to.root != own.root {
            if to.repository == own.repository {
                *other = Some(to.root);
            }
            return Decision::Allow;
        }
        match &*other {
            Some(other) if Path::new(path).is_relative() => Decision::Block(format!(
                "Nothing was changed. The relative path `{path}` is in {}, the checkout this session started in, but you \
                 have been changing files in {}. For that one, call `write` and `edit` of its `workspace(dir)`. If you do \
                 mean this checkout, use the absolute path {}.",
                own.root.display(), other.display(), file.display()
            )),
            _ => Decision::Allow,
        }
    }
}

struct Worktree {
    root: PathBuf,
    /// The Git directory that all worktrees of a repository share.
    repository: PathBuf,
}

impl Worktree {
    /// The one that `path` is in, which need not exist. Reads Git's files, as this is
    /// asked before every change of a file.
    fn of(path: &Path) -> Option<Self> {
        let root = path.ancestors().find(|parent| parent.join(".git").exists())?.canonicalize().ok()?;
        let git = root.join(".git");
        // In a worktree, a file says where its directory is: `<repository>/worktrees/<name>`.
        let git = match std::fs::read_to_string(&git) {
            Ok(text) => root.join(text.strip_prefix("gitdir: ")?.trim_end()),
            Err(_) => git,
        };
        let shared = git.parent().filter(|parent| parent.ends_with("worktrees")).and_then(Path::parent).unwrap_or(&git);
        Some(Self { repository: shared.canonicalize().ok()?, root })
    }
}
