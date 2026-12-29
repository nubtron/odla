//! What is left of a pane after it closed: a directory with files, which the script in
//! the pane and the odla that opened it write. It is named after the session of that
//! odla, the tmux server and the pane, so all of them can find it.

use std::fs::{self, DirBuilder, File};
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::tools::bash::Output;
use crate::tools::{MAX_PRINTED, MAX_WHOLE};
use crate::extension::agents::is_alive;
use crate::paths;

/// How long those of a tmux server that is gone are kept, for their session to be
/// opened again.
const OLD: Duration = Duration::from_secs(30 * 24 * 3600);

pub struct Record {
    dir: PathBuf,
    server: u32,
    /// Without the `%`.
    pane: u32,
}

fn dir() -> PathBuf {
    paths::home().join("jobs")
}

/// The path of the records of `session`, without the server and the pane.
pub fn prefix(session: &str) -> PathBuf {
    let path = dir().join(format!("{session}."));
    // The script may run in another directory.
    std::path::absolute(&path).unwrap_or(path)
}

/// The process of the tmux server this is in.
fn server() -> Option<u32> {
    std::env::var("TMUX").ok()?.rsplit(',').nth(1)?.parse().ok()
}

/// That of `pane` in this tmux, which may not be there.
pub fn of(session: &str, pane: &str) -> Option<Record> {
    let (server, pane) = (server()?, pane.strip_prefix('%')?.parse().ok()?);
    Some(Record { dir: dir().join(format!("{session}.{server}.{pane}")), server, pane })
}

/// All of `session`, also those of another tmux, in the order they were opened in.
pub fn all(session: &str) -> Vec<Record> {
    let mut all: Vec<Record> = read().filter(|(of, _)| of == session).map(|(_, record)| record).collect();
    all.sort_by_key(|record| (record.server, record.pane));
    all
}

/// Each with its session.
fn read() -> impl Iterator<Item = (String, Record)> {
    fs::read_dir(dir()).into_iter().flatten().flatten().filter_map(|entry| {
        let name = entry.file_name().into_string().ok()?;
        let mut parts = name.rsplitn(3, '.');
        let (pane, server) = (parts.next()?.parse().ok()?, parts.next()?.parse().ok()?);
        Some((parts.next()?.to_owned(), Record { dir: entry.path(), server, pane }))
    })
}

/// Make the place for them, and remove those that nobody came back for.
pub fn prepare() -> std::io::Result<()> {
    // Only the user can read what is in it.
    DirBuilder::new().recursive(true).mode(0o700).create(dir())?;
    let is_old = |dir: &Path| {
        let changed = fs::metadata(dir).and_then(|meta| meta.modified());
        changed.is_ok_and(|changed| changed.elapsed().is_ok_and(|age| age > OLD))
    };
    read().filter(|(_, record)| is_old(&record.dir) && !record.has_server()).for_each(|(_, record)| record.remove());
    Ok(())
}

impl Record {
    pub fn pane(&self) -> String {
        format!("%{}", self.pane)
    }

    /// Whether its pane is one of the tmux this is in.
    pub fn is_here(&self) -> bool {
        server() == Some(self.server)
    }

    pub fn has_server(&self) -> bool {
        is_alive(self.server)
    }

    /// Say what runs in the pane. Until then, nothing is told about it.
    pub fn describe(&self, about: &str) -> std::io::Result<()> {
        // The script makes it too, and may be later.
        DirBuilder::new().recursive(true).mode(0o700).create(&self.dir)?;
        fs::write(self.dir.join("about"), about)
    }

    pub fn about(&self) -> Option<String> {
        fs::read_to_string(self.dir.join("about")).ok()
    }

    /// The exit code of a command, once it ended and `output` has all it printed.
    pub fn code(&self) -> Option<i32> {
        fs::read_to_string(self.dir.join("code")).ok()?.trim().parse().ok()
    }

    pub fn has_replied(&self) -> bool {
        self.dir.join("replied").exists()
    }

    /// Does nothing when there is no record.
    pub async fn set_replied(&self, replied: bool) {
        let file = self.dir.join("replied");
        let _ = if replied { tokio::fs::write(file, "").await } else { tokio::fs::remove_file(file).await };
    }

    /// What was printed, as [`Output`] gives it. A `whole` one is for a script.
    pub async fn output(&self, whole: bool) -> anyhow::Result<String> {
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

    pub fn remove(&self) {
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
