//! Saved pane output and completion state, independent of the terminal adapter.

use std::fs::{self, DirBuilder, File};
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::time::Duration;

use base64::prelude::{BASE64_URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use tempfile::TempDir;
use uuid::Uuid;

use crate::paths;
use crate::tools::bash::Output;
use crate::tools::{MAX_PRINTED, MAX_WHOLE};
use super::TerminalWorkspace;

const OLD: Duration = Duration::from_secs(30 * 24 * 3600);
pub(super) const ENV: &str = "ODLA_PANE_RECORD";

#[derive(Serialize, Deserialize)]
pub(super) struct Description {
    pub(super) instance: String,
    pub(super) pane: String,
    pub(super) about: String,
    pub(super) agent: bool,
}

pub(super) struct Record {
    dir: PathBuf,
    pub(super) description: Description,
}

fn dir() -> std::io::Result<PathBuf> {
    std::path::absolute(paths::home().join("jobs"))
}

fn prefix(session: &str) -> String {
    format!("{}.", BASE64_URL_SAFE_NO_PAD.encode(session))
}

pub(super) fn prepare(session: &str, workspace: &dyn TerminalWorkspace) -> std::io::Result<TempDir> {
    let dir = dir()?;
    DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
    for record in all_with_prefix("") {
        let old = fs::metadata(&record.dir).and_then(|meta| meta.modified())
            .is_ok_and(|changed| changed.elapsed().is_ok_and(|age| age > OLD));
        if old && workspace.instance_running(&record.description.instance) == Some(false) {
            record.remove();
        }
    }
    tempfile::Builder::new().prefix(&format!("{}{}.", prefix(session), Uuid::now_v7())).tempdir_in(dir)
}

pub(super) fn publish(dir: TempDir, description: &Description) -> anyhow::Result<()> {
    fs::write(dir.path().join("pane.json"), serde_json::to_vec(description)?)?;
    let _ = dir.keep();
    Ok(())
}

fn all_with_prefix(prefix: &str) -> Vec<Record> {
    let Ok(dir) = dir() else { return Vec::new() };
    fs::read_dir(dir).into_iter().flatten().flatten().filter_map(|entry| {
        if !entry.file_name().to_str()?.starts_with(prefix) {
            return None;
        }
        let dir = entry.path();
        let description = serde_json::from_slice(&fs::read(dir.join("pane.json")).ok()?).ok()?;
        Some(Record { dir, description })
    }).collect()
}

pub(super) async fn all(session: &str) -> anyhow::Result<Vec<Record>> {
    let prefix = prefix(session);
    Ok(tokio::task::spawn_blocking(move || {
        let mut records = all_with_prefix(&prefix);
        records.sort_by(|a, b| a.dir.cmp(&b.dir));
        records
    }).await?)
}

/// The child can start before the pane ID is registered. Its environment carries
/// the already-created directory and remains valid across an exec or reload.
pub(super) async fn set_replied(replied: bool) {
    let Some(path) = std::env::var_os(ENV).map(PathBuf::from) else { return };
    let Ok(dir) = dir() else { return };
    if path.parent() != Some(dir.as_path()) {
        return;
    }
    let file = path.join("replied");
    let _ = if replied { tokio::fs::write(file, "").await } else { tokio::fs::remove_file(file).await };
}

impl Record {
    pub(super) fn code(&self) -> Option<i32> {
        fs::read_to_string(self.dir.join("code")).ok()?.trim().parse().ok()
    }

    pub(super) fn has_replied(&self) -> bool {
        self.dir.join("replied").exists()
    }

    /// What was printed, as [`Output`] gives it. A `whole` one is for a script.
    pub(super) async fn output(&self, whole: bool) -> anyhow::Result<String> {
        let path = self.dir.join("output");
        let text = tokio::task::spawn_blocking(move || {
            let mut output = Output::new(if whole { MAX_WHOLE } else { MAX_PRINTED });
            let mut file = File::open(path)?;
            let (mut plain, mut chunk) = (Plain::default(), vec![0; 64 * 1024]);
            loop {
                match file.read(&mut chunk)? {
                    0 => break,
                    read => output.push(&plain.next(&chunk[..read]))?,
                }
            }
            output.finish()
        });
        let mut text = text.await??;
        text.truncate(text.trim_end().len());
        Ok(text)
    }

    pub(super) fn remove(&self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// Takes what is only for a terminal out of what was printed, a part at a time.
#[derive(Default)]
struct Plain {
    at: At,
    /// `\r`s that may belong to the end of a line.
    returns: usize,
}

#[derive(Clone, Copy, Default)]
enum At {
    #[default]
    Text,
    Escape,
    /// Such as `ESC ( B`.
    Charset,
    /// Such as a color.
    Control,
    /// Such as a title, up to a BEL or `ESC \`.
    String,
}

impl Plain {
    fn next(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(bytes.len());
        for &byte in bytes {
            self.at = match (self.at, byte) {
                (_, 0x1b) => At::Escape,
                (At::Escape, b'[') => At::Control,
                (At::Escape, b']' | b'P' | b'X' | b'^' | b'_' | b'k') => At::String,
                (At::Escape, b' '..=b'/') => At::Charset,
                (At::Control, b' '..=b'?') => At::Control,
                (At::String, byte) if byte != 0x07 => At::String,
                (At::Text, _) => {
                    self.text(byte, &mut out);
                    At::Text
                }
                _ => At::Text,
            };
        }
        out
    }

    fn text(&mut self, byte: u8, out: &mut Vec<u8>) {
        match byte {
            b'\r' => self.returns += 1,
            0..=8 | 11..=31 | 127 => {}
            _ => {
                if byte != b'\n' && self.returns > 0 {
                    out.push(b'\r');
                }
                self.returns = 0;
                out.push(byte);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_for_a_terminal_is_left_out() {
        let printed = b"\x1b[1;31mred\x1b[0m \xc3\xa9\r\n10%\r\x1b[K20%\r\r\n\x1b]0;title\x07a\x1b]8;;x\x1b\\b\x1b(B\tc\x07\r\n\x1b]5379;end-1\x07";
        let plain = "red é\n10%\r20%\nab\tc\n";
        assert_eq!(String::from_utf8(Plain::default().next(printed)).unwrap(), plain);
        // However it is split.
        let mut parts = Plain::default();
        let out: Vec<u8> = printed.iter().flat_map(|byte| parts.next(&[*byte])).collect();
        assert_eq!(String::from_utf8(out).unwrap(), plain);
    }
}
