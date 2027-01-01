use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::fs;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::sync::OwnedMutexGuard;

use crate::extension::hold;
use crate::images;
use crate::skills;

use super::{ui, MAX_BYTES, MAX_LINES, MAX_WHOLE, Tool, ToolCtx, ToolOutput, ToolSpec, parse, argument, in_cwd};
use crate::view::{Line, Style, View};

pub struct Glob;

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    cwd: Option<String>,
}

#[async_trait]
impl Tool for Glob {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "List files by relative pattern, e.g. crates/**/*.rs. Dot names must be explicit. Does not read .gitignore.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string"},
                    "cwd": {"type": "string", "description": "Search here and return paths relative to it"}
                },
                "required": ["pattern"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        in_cwd(arguments, argument(arguments, "pattern")).into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: GlobArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let ctx = ctx.clone();
        match tokio::task::spawn_blocking(move || find(args, &ctx)).await {
            Ok(Ok(output)) => output,
            Ok(Err(error)) => ToolOutput::error(error.to_string()),
            Err(error) => ToolOutput::error(error.to_string()),
        }
    }
}

fn find(args: GlobArgs, ctx: &ToolCtx) -> anyhow::Result<ToolOutput> {
    let root = ctx.resolve(args.cwd.as_deref().unwrap_or(".")).canonicalize()?;
    anyhow::ensure!(root.is_dir(), "{} is not a directory", root.display());
    anyhow::ensure!(Path::new(&args.pattern).is_relative(), "use a relative pattern and set cwd");
    // Forward slashes only: glob treats a backslash as an escape, names
    // are shown (and matched by models) with `/` on every OS, and a
    // canonicalized Windows root carries a `\\?\` prefix glob cannot walk.
    let root = root.to_string_lossy().into_owned();
    let root = root.strip_prefix("\\\\?\\UNC\\").map_or_else(|| root.strip_prefix("\\\\?\\").map(str::to_owned).unwrap_or(root.clone()), |rest| format!("\\{rest}"));

    let root = root.replace(char::from(92u8), "/");
    let pattern = format!("{}/{}", glob::Pattern::escape(&root), args.pattern);
    let options = glob::MatchOptions { require_literal_leading_dot: true, ..glob::MatchOptions::new() };
    let mut files = Vec::new();
    let mut bytes = 0;
    for path in glob::glob_with(&pattern, options)? {
        anyhow::ensure!(!ctx.cancel.is_cancelled(), "Cancelled");
        let path = path?;
        if path.is_file() {
            let flat = path.to_string_lossy().replace(char::from(92u8), "/");
            let name = flat.strip_prefix(&format!("{root}/")).unwrap_or(&flat).to_owned();
            bytes += name.len() + 1;
            anyhow::ensure!(bytes <= MAX_WHOLE, "too many matches; use a narrower pattern");
            files.push(name);
        }
    }
    files.sort_unstable();
    let text = if files.is_empty() { "[No matches]".into() } else { super::fit(files.join("\n"), ctx.whole)? };
    let data = ctx.whole.then(|| Arc::new(files.into()));
    Ok(ToolOutput { data, ..ToolOutput::ok(text) })
}

pub struct Read;

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    offset: Option<usize>,
    limit: Option<usize>,
}

#[async_trait]
impl Tool for Read {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: format!(
                "Read a text file, or look at an image (PNG, JPEG, GIF or WebP). Returns up to {MAX_LINES} lines or \
                 {} KB of text; use offset and limit for more.",
                MAX_BYTES / 1024
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Relative or absolute path"},
                    "offset": {"type": "integer", "minimum": 1, "description": "First line, counted from 1"},
                    "limit": {"type": "integer", "minimum": 1, "description": "Most lines to return"}
                },
                "required": ["path"]
            }),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        let path = argument(arguments, "path");
        match arguments.get("offset").and_then(Value::as_u64) {
            Some(offset) => format!("{path}:{offset}").into(),
            None => path.into(),
        }
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: ReadArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let first = args.offset.unwrap_or(1).max(1);
        // Odla's own skill is in the binary, at a path that is not a file.
        if args.path.starts_with("odla://") {
            return match skills::embedded(&args.path).or((args.path == ui::GUIDE_PATH).then_some(ui::GUIDE)) {
                Some(text) => {
                    let limit = if ctx.whole { args.limit.unwrap_or(usize::MAX) } else { args.limit.unwrap_or(MAX_LINES).clamp(1, MAX_LINES) };
                    let text: String = text.split_inclusive('\n').skip(first - 1).take(limit.max(1)).collect();
                    ToolOutput::ok(text).shown(View::default())
                }
                None => ToolOutput::error(format!("{}: there is no such built-in file; odla's own skill is {}", args.path, skills::BUILTIN_PATH)),
            };
        }
        let path = existing(ctx.resolve(&args.path));
        // What is wrong with a file that cannot be opened is said below.
        if images::is_image(&path).await.unwrap_or_default() {
            return match images::keep(&path).await {
                // A script decides if it is shown, and can use the file otherwise.
                Ok(name) if ctx.whole => ToolOutput {
                    images: vec![name],
                    data: Some(Arc::new(json!({"path": path}))),
                    ..ToolOutput::ok(format!("[Image {}]", args.path)).shown(View::default())
                },
                Ok(name) => ToolOutput { images: vec![name], ..ToolOutput::ok(format!("[You are shown the image {}]", args.path)).shown(View::default()) },
                Err(error) => ToolOutput::error(format!("{}: {error}", args.path)),
            };
        }
        let text = if ctx.whole { read_whole(&path, first, args.limit).await } else { read(&path, first, args.limit).await };
        match text {
            // The user has the file.
            Ok(text) => ToolOutput::ok(text).shown(View::default()),
            Err(error) => ToolOutput::error(format!("{}: {error}", args.path)),
        }
    }
}

/// macOS names screenshots with a narrow space before AM or PM, which models
/// write as a plain one.
fn existing(path: PathBuf) -> PathBuf {
    let narrow = |path: &Path| Some(PathBuf::from(path.to_str()?.replace(" AM", "\u{202f}AM").replace(" PM", "\u{202f}PM")));
    if path.exists() { path } else { narrow(&path).filter(|path| path.exists()).unwrap_or(path) }
}

/// For a script: no limit but memory, and no notes.
async fn read_whole(path: &Path, first: usize, limit: Option<usize>) -> std::io::Result<String> {
    let mut bytes = Vec::new();
    fs::File::open(path).await?.take(MAX_WHOLE as u64 + 1).read_to_end(&mut bytes).await?;
    if bytes.len() > MAX_WHOLE {
        return Err(std::io::Error::other(format!("larger than {} MB; use bash", MAX_WHOLE / 1024 / 1024)));
    }
    if bytes.contains(&0) {
        return Err(std::io::Error::other("this is a binary file"));
    }
    let text = String::from_utf8_lossy(&bytes);
    if first == 1 && limit.is_none() {
        return Ok(text.into_owned());
    }
    Ok(text.split_inclusive('\n').skip(first - 1).take(limit.unwrap_or(usize::MAX)).collect())
}

/// Reads line by line, so a huge file is never held in memory.
async fn read(path: &Path, first: usize, limit: Option<usize>) -> std::io::Result<String> {
    let limit = limit.unwrap_or(MAX_LINES).clamp(1, MAX_LINES);
    let mut reader = BufReader::new(fs::File::open(path).await?);
    let mut out = String::new();
    let mut number = 0;
    let mut taken = 0;
    loop {
        // One line may itself be huge, such as minified code.
        let mut line = Vec::new();
        let read = (&mut reader).take(MAX_BYTES as u64 + 1).read_until(b'\n', &mut line).await?;
        if read == 0 {
            break;
        }
        let whole = line.ends_with(b"\n");
        if !whole && read > MAX_BYTES {
            skip_line(&mut reader).await?;
        }
        number += 1;
        if number < first {
            continue;
        }
        if line.contains(&0) {
            return Err(std::io::Error::other("this is a binary file"));
        }
        if taken == limit || out.len() + line.len() > MAX_BYTES {
            if taken == 0 {
                line.truncate(MAX_BYTES);
                out.push_str(&String::from_utf8_lossy(&line));
                out.push_str(&format!("\n[Line {number} is longer than {} KB and was cut. Use bash to see the rest.]", MAX_BYTES / 1024));
            } else {
                out.push_str(&format!("\n[More lines follow. Continue with offset={number}.]"));
            }
            return Ok(out);
        }
        out.push_str(&String::from_utf8_lossy(&line));
        taken += 1;
    }
    if taken == 0 && first > 1 {
        return Err(std::io::Error::other(format!("offset {first} is past the end ({number} lines)")));
    }
    Ok(if out.is_empty() { "[The file is empty.]".into() } else { out })
}

async fn skip_line(reader: &mut (impl AsyncBufReadExt + Unpin)) -> std::io::Result<()> {
    loop {
        let buffer = reader.fill_buf().await?;
        if buffer.is_empty() {
            return Ok(());
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let used = newline.map_or(buffer.len(), |at| at + 1);
        reader.consume(used);
        if newline.is_some() {
            return Ok(());
        }
    }
}

/// The files that calls change now, or wait to change.
static CHANGING: Mutex<Vec<(PathBuf, Weak<tokio::sync::Mutex<()>>)>> = Mutex::new(Vec::new());

/// Wait for the calls before this one that change the file at `path`, and hold up those
/// after it until the result is dropped: of two at the same time, one would undo the other.
async fn alone(path: &Path) -> OwnedMutexGuard<()> {
    // By another name it is still the same file. The end of the path may not be there yet.
    let real = path.ancestors().find_map(|there| Some(there.canonicalize().ok()?.join(path.strip_prefix(there).ok()?)));
    // Joining nothing adds a slash, which does not matter to the comparison.
    let real = real.unwrap_or_else(|| path.to_owned());
    let turn = {
        let mut changing = CHANGING.lock().unwrap();
        changing.retain(|(_, turn)| turn.strong_count() > 0);
        let known = changing.iter().find(|(path, _)| *path == real).and_then(|(_, turn)| turn.upgrade());
        known.unwrap_or_else(|| {
            let turn = Arc::default();
            changing.push((real, Arc::downgrade(&turn)));
            turn
        })
    };
    let _held = hold();
    turn.lock_owned().await
}

pub struct Write;

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for Write {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Create a file or replace all of its content. Missing directories are created. \
                          Use edit to change part of a file."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Relative or absolute path"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        format!("{} ({} lines)", argument(arguments, "path"), argument(arguments, "content").lines().count()).into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: WriteArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let path = ctx.resolve(&args.path);
        let _turn = alone(&path).await;
        let result = async {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).await?;
            }
            fs::write(&path, &args.content).await
        };
        match result.await {
            Ok(()) => ToolOutput::ok(format!("Wrote {} bytes to {}", args.content.len(), args.path)).shown(View::default()),
            Err(error) => ToolOutput::error(format!("{}: {error}", args.path)),
        }
    }
}

pub struct Edit;

#[derive(Deserialize)]
struct EditArgs {
    path: String,
    edits: Vec<Replacement>,
}

#[derive(Deserialize)]
struct Replacement {
    old_text: String,
    new_text: String,
}

#[async_trait]
impl Tool for Edit {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Replace exact text in a file. Each old_text must occur exactly once, and is matched \
                          against the file as it was before the call. Either all edits are applied or none."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Relative or absolute path"},
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": {"type": "string", "description": "Exact text, whitespace included"},
                                "new_text": {"type": "string"}
                            },
                            "required": ["old_text", "new_text"]
                        }
                    }
                },
                "required": ["path", "edits"]
            }),
        }
    }

    fn show(&self, arguments: &Map<String, Value>) -> View {
        argument(arguments, "path").into()
    }

    async fn run(&self, arguments: Value, ctx: &ToolCtx) -> ToolOutput {
        let args: EditArgs = match parse(arguments) {
            Ok(args) => args,
            Err(output) => return output,
        };
        let path = ctx.resolve(&args.path);
        let _turn = alone(&path).await;
        let before = match fs::read_to_string(&path).await {
            Ok(text) => text,
            Err(error) => return ToolOutput::error(format!("{}: {error}", args.path)),
        };
        let after = match apply(&before, &args.edits) {
            Ok(text) => text,
            Err(error) => return ToolOutput::error(format!("{}: nothing was changed. {error}", args.path)),
        };
        match fs::write(&path, after).await {
            Ok(()) => ToolOutput::ok(format!("Applied {} edit(s) to {}", args.edits.len(), args.path)).shown(diff(&args.edits)),
            Err(error) => ToolOutput::error(format!("{}: {error}", args.path)),
        }
    }
}

/// What is taken out and put in.
fn diff(edits: &[Replacement]) -> View {
    let mut lines = Vec::new();
    for edit in edits {
        for (text, sign, style) in [(&edit.old_text, '-', Style::BAD), (&edit.new_text, '+', Style::GOOD)] {
            lines.extend(text.lines().map(|line| Line::styled(format!("{sign} {line}"), style)));
        }
    }
    View::drawing(lines)
}

fn apply(text: &str, edits: &[Replacement]) -> Result<String, String> {
    // Models write "\n"; match and keep a file's "\r\n".
    let crlf = text.contains("\r\n");
    let native = |s: &str| if crlf { s.replace("\r\n", "\n").replace('\n', "\r\n") } else { s.to_owned() };
    let mut found = Vec::with_capacity(edits.len());
    for (index, edit) in edits.iter().enumerate() {
        let number = index + 1;
        let old = native(&edit.old_text);
        if old.is_empty() {
            return Err(format!("edit {number} has an empty old_text"));
        }
        let new = native(&edit.new_text);
        let twice = || format!("edit {number}: old_text occurs more than once; include more context");
        let Some(start) = text.find(&old) else {
            match find_lines(text, &old, &new) {
                Ok(Some(lines)) => found.push(lines),
                Ok(None) => return Err(format!("edit {number}: failed to find expected lines:\n{}", edit.old_text)),
                Err(Twice) => return Err(twice()),
            }
            continue;
        };
        // Search from the next character, so overlapping matches count too.
        let next = start + old.chars().next().map_or(1, char::len_utf8);
        if text[next..].contains(&old) {
            return Err(twice());
        }
        found.push((start, start + old.len(), new));
    }
    found.sort_by_key(|(start, ..)| *start);
    if found.windows(2).any(|pair| pair[0].1 > pair[1].0) {
        return Err("two edits overlap; merge them".into());
    }
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    for (start, end, new) in found {
        out.push_str(&text[at..start]);
        out.push_str(&new);
        at = end;
    }
    out.push_str(&text[at..]);
    Ok(out)
}

struct Twice;

/// Where the lines of `old` are in `text` when they are not there exactly, and what to put
/// there. As codex does, this ignores whitespace at the end of lines, then also at their
/// start, and then the kind of dashes, quotes and spaces. Lines that `old` and `new` both
/// begin or end with stay as the file has them.
fn find_lines(text: &str, old: &str, new: &str) -> Result<Option<(usize, usize, String)>, Twice> {
    // Blank lines would match any others.
    if old.trim().is_empty() {
        return Ok(None);
    }
    let split = |text: &str| text.split_inclusive('\n').map(str::to_owned).collect::<Vec<_>>();
    let (lines, old_lines, new_lines) = (split(text), split(old), split(new));
    let count = old_lines.len();
    let whole = old.ends_with('\n');
    for key in [|line: &str| line.trim_end().to_owned(), |line: &str| line.trim().to_owned(), plain] {
        let have: Vec<String> = lines.iter().map(|line| key(line)).collect();
        let want: Vec<String> = old_lines.iter().map(|line| key(line)).collect();
        let mut places = have.windows(count).enumerate().filter(|(_, window)| *window == want).map(|(at, _)| at);
        let Some(at) = places.next() else { continue };
        if places.next().is_some() {
            return Err(Twice);
        }
        let last = &lines[at + count - 1];
        if whole && !last.ends_with('\n') {
            return Ok(None);
        }
        let most = count.min(new_lines.len());
        let before = (0..most).take_while(|&i| old_lines[i] == new_lines[i]).count();
        let after = (1..=most - before).take_while(|&i| old_lines[count - i] == new_lines[new_lines.len() - i]).count();
        let place = |line: usize| lines[..line].iter().map(String::len).sum::<usize>();
        let mut start = place(at + before);
        let mut end = place(at + count - after);
        if after == 0 && !whole {
            end -= last.len() - last.trim_end_matches(['\r', '\n']).len();
        }
        let put = new_lines[before..new_lines.len() - after].concat();
        // `old` may begin within a line, after its indentation.
        let bare = |text: &str| text.starts_with(|c: char| !c.is_whitespace());
        if before == 0 && after < count && bare(old) && bare(&put) {
            start += lines[at].len() - lines[at].trim_start().len();
        }
        return Ok(Some((start.min(end), end, put)));
    }
    Ok(None)
}

/// A line with plain dashes, quotes and spaces for the typographic ones.
fn plain(line: &str) -> String {
    let plain = |c| match c {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{2018}'..='\u{201b}' => '\'',
        '\u{201c}'..='\u{201f}' => '"',
        '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        other => other,
    };
    line.trim().chars().map(plain).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio_util::sync::CancellationToken;

    fn edit(old: &str, new: &str) -> Replacement {
        Replacement { old_text: old.into(), new_text: new.into() }
    }

    fn ctx(dir: &Path) -> ToolCtx {
        ToolCtx { cwd: dir.into(), env: Default::default(), cancel: CancellationToken::new(), whole: false, printed: Default::default() }
    }

    #[test]
    fn edits_apply_against_the_original() {
        assert_eq!(apply("a b c", &[edit("c", "a"), edit("a", "c")]).unwrap(), "c b a");
    }

    #[test]
    fn ambiguous_missing_and_overlapping_edits_fail() {
        assert!(apply("x x", &[edit("x", "y")]).unwrap_err().contains("more than once"));
        assert!(apply("aaa", &[edit("aa", "b")]).unwrap_err().contains("more than once"));
        assert!(apply("x", &[edit("y", "z")]).unwrap_err().ends_with("expected lines:\ny"));
        assert!(apply("abc", &[edit("ab", ""), edit("bc", "")]).unwrap_err().contains("overlap"));
    }

    #[test]
    fn edits_find_lines_that_differ_in_whitespace_or_punctuation() {
        let to = |text: &str, old: &str, new: &str| apply(text, &[edit(old, new)]).unwrap();
        // At the end of lines; the line that stays keeps its own.
        assert_eq!(to("a  \nb \nc\n", "a\nb\n", "a\nB\n"), "a  \nB\nc\n");
        assert_eq!(to("a \nb\nc", "a\nb", "A\nb"), "A\nb\nc");
        // At their start.
        assert_eq!(to("\tif x {\n\t\ty\n\t}\n", "    if x {\n        y\n    }\n", "    if x {\n\t\tz\n    }\n"), "\tif x {\n\t\tz\n\t}\n");
        // From within a line.
        assert_eq!(to("    f(a) \n    g\n", "f(a)\n    g", "f(b)\n    g"), "    f(b)\n    g\n");
        // Typographic characters.
        assert_eq!(to("it’s – on\nb\n", "it's - on\n", "off\n"), "off\nb\n");
        // Lines put in, and taken out.
        assert_eq!(to("a \nb\n", "a\nb\n", "a\nb\nc\n"), "a \nb\nc\n");
        assert_eq!(to("a \nb\n", "a\nb\n", "x\na\nb\n"), "x\na \nb\n");
        assert_eq!(to("  a \n  b\nc\n", "a\nb\n", ""), "c\n");
        assert_eq!(to("a \r\nb\r\nc\r\n", "a\nb", "a\nB"), "a \r\nB\r\nc\r\n");
        // An exact match comes first, and a loose one has to be the only one too.
        assert_eq!(to("a \nb\na\nb\n", "a\nb\n", "c\n"), "a \nb\nc\n");
        assert!(apply("a \nb\na  \nb\n", &[edit("a\nb", "c")]).unwrap_err().contains("more than once"));
        for (text, old) in [("a\n\n\nb", " \n"), ("a", "a\nb"), ("a \nb", "a\nb\n"), ("xa \nb", "a\nb")] {
            assert!(apply(text, &[edit(old, "c")]).unwrap_err().contains("failed to find"), "{text:?}");
        }
    }

    #[tokio::test]
    async fn a_call_is_held_up_by_another_that_changes_the_file() {
        use crate::{extension::Host, message::{ToolCall, ToolFunction}};
        let (dir, host) = (tempfile::tempdir().unwrap(), Host::new(|_| None));
        let path = dir.path().join("a");
        let first = alone(&path).await;
        let running = host.start_call(&ToolCall::from_wire("1", ToolFunction::new("edit".try_into().unwrap(), json!({}))));
        let second = running.during(alone(&path));
        tokio::pin!(second);
        assert!(futures::poll!(&mut second).is_pending());
        assert_eq!(host.held_up(), ["1"]);
        drop(first);
        let _turn = second.await;
        assert!(host.held_up().is_empty());
    }

    #[test]
    fn keeps_crlf() {
        assert_eq!(apply("a\r\nb\r\n", &[edit("a\nb", "c\nd")]).unwrap(), "c\r\nd\r\n");
    }

    #[tokio::test]
    async fn reads_a_window_and_says_how_to_continue() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), "1\n2\n3\n4\n").unwrap();
        let out = Read.run(json!({"path": "f", "offset": 2, "limit": 2}), &ctx(dir.path())).await;
        // The user does not need to see it.
        assert_eq!(out, ToolOutput::ok("2\n3\n\n[More lines follow. Continue with offset=4.]").shown(View::default()));
        let out = Read.run(json!({"path": "f", "offset": 9}), &ctx(dir.path())).await;
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn reads_odlas_own_skill_from_the_binary() {
        let dir = tempfile::tempdir().unwrap();
        let out = Read.run(json!({"path": skills::BUILTIN_PATH}), &ctx(dir.path())).await;
        assert!(!out.is_error && out.text.contains("# Configuring odla"), "{}", out.text);
        let out = Read.run(json!({"path": "odla://skills/nope/SKILL.md"}), &ctx(dir.path())).await;
        assert!(out.is_error && out.text.contains(skills::BUILTIN_PATH), "{}", out.text);
    }

    #[tokio::test]
    async fn cuts_a_huge_line_and_still_counts_lines() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f"), format!("{}\nend\n", "x".repeat(MAX_BYTES * 3))).unwrap();
        let out = Read.run(json!({"path": "f"}), &ctx(dir.path())).await;
        assert!(out.text.len() < MAX_BYTES + 200, "{}", out.text.len());
        let out = Read.run(json!({"path": "f", "offset": 2}), &ctx(dir.path())).await;
        assert_eq!(out.text, "end\n");
    }

    #[tokio::test]
    async fn write_creates_directories() {
        let dir = tempfile::tempdir().unwrap();
        let out = Write.run(json!({"path": "a/b/c", "content": "hi"}), &ctx(dir.path())).await;
        assert!(!out.is_error, "{}", out.text);
        assert_eq!(std::fs::read_to_string(dir.path().join("a/b/c")).unwrap(), "hi");
    }
}
