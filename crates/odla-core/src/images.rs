//! Images that the model is shown. A conversation has only their names: the files
//! are in [`paths::images`] and are read for each request, as they are large and
//! many sessions are open at once.

use std::ffi::OsString;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;

use base64::prelude::{BASE64_STANDARD, Engine as _};
use rig_core::message::{DocumentSourceKind, ImageMediaType};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::message::{Message, UserContent};
use crate::paths;

/// The longest side in pixels, as in pi: models see no more, and some refuse it.
const MAX_SIDE: u32 = 2000;
/// Some providers take 5 MB, in base64.
const MAX_BYTES: usize = 3_500_000;
/// What a name starts with in a saved message.
const SCHEME: &str = "odla:";
const OLD_SCHEME: &str = "odle:";

/// The kind of image that starts with these bytes, if models can see it.
fn kind(bytes: &[u8]) -> Option<ImageMediaType> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some(ImageMediaType::PNG),
        [0xff, 0xd8, 0xff, ..] => Some(ImageMediaType::JPEG),
        [b'G', b'I', b'F', b'8', ..] => Some(ImageMediaType::GIF),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some(ImageMediaType::WEBP),
        _ => None,
    }
}

pub(crate) async fn is_image(path: &Path) -> io::Result<bool> {
    let mut head = Vec::new();
    tokio::fs::File::open(path).await?.take(12).read_to_end(&mut head).await?;
    Ok(kind(&head).is_some())
}

/// Its longest side in pixels. `None` for WebP, and when it cannot be told.
fn side(bytes: &[u8]) -> Option<u32> {
    let big = |at: usize| Some(u32::from(u16::from_be_bytes(bytes.get(at..at + 2)?.try_into().ok()?)));
    let little = |at: usize| Some(u32::from(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?)));
    let long = |at: usize| Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?));
    match kind(bytes)? {
        ImageMediaType::PNG => Some(long(16)?.max(long(20)?)),
        ImageMediaType::GIF => Some(little(6)?.max(little(8)?)),
        ImageMediaType::JPEG => {
            let mut at = 2;
            loop {
                // The size is in the first "start of frame"; the others are skipped.
                match *bytes.get(at + 1)? {
                    0xff => at += 1,
                    0xc4 | 0xc8 | 0xcc => at += 2 + big(at + 2)? as usize,
                    0xc0..=0xcf => return Some(big(at + 5)?.max(big(at + 7)?)),
                    _ => at += 2 + big(at + 2)? as usize,
                }
            }
        }
        _ => None,
    }
}

/// Keep a copy of the image at `path`, made smaller if it is too large, and
/// return its name. The same image is kept once.
pub(crate) async fn keep(path: &Path) -> io::Result<String> {
    let mut bytes = tokio::fs::read(path).await?;
    let too_long = side(&bytes).is_some_and(|side| side > MAX_SIDE);
    if too_long || bytes.len() > MAX_BYTES {
        let photo = kind(&bytes) == Some(ImageMediaType::JPEG);
        // An image with few pixels must not be made larger.
        let side = side(&bytes).unwrap_or(MAX_SIDE).min(MAX_SIDE);
        bytes = shrink(path, side, if photo { "jpeg" } else { "png" }).await?;
        if bytes.len() > MAX_BYTES {
            bytes = shrink(path, side, "jpeg").await?;
        }
        if bytes.len() > MAX_BYTES {
            return Err(io::Error::other("the image is too large, also when made smaller"));
        }
    }
    let ending = match kind(&bytes) {
        Some(ImageMediaType::PNG) => "png",
        Some(ImageMediaType::JPEG) => "jpg",
        Some(ImageMediaType::GIF) => "gif",
        Some(ImageMediaType::WEBP) => "webp",
        _ => return Err(io::Error::other("this is not an image")),
    };
    let mut hash = DefaultHasher::new();
    bytes.hash(&mut hash);
    let name = format!("{:016x}-{}.{ending}", hash.finish(), bytes.len());
    let directory = paths::images();
    if !directory.join(&name).exists() {
        std::fs::create_dir_all(&directory)?;
        // Only its owner can read it, and it is there whole or not at all.
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        io::Write::write_all(&mut file, &bytes)?;
        file.persist(directory.join(&name))?;
    }
    Ok(name)
}

/// The image with its longest side at most `side`, by a program that the system
/// has: a library for this would be larger than the rest of odla's tools.
async fn shrink(path: &Path, side: u32, format: &str) -> io::Result<Vec<u8>> {
    let directory = tempfile::tempdir()?;
    let out = directory.path().join(format!("image.{format}"));
    let size = side.to_string();
    let mut sips: Vec<OsString> = ["-Z", &size, "-s", "format", format].map(Into::into).into();
    if format == "jpeg" {
        sips.extend(["-s", "formatOptions", "80"].map(Into::into));
    }
    sips.extend([path.into(), "--out".into(), out.clone().into()]);
    // The first frame of one that moves.
    let mut first = path.as_os_str().to_owned();
    first.push("[0]");
    let magick = vec![first, "-resize".into(), format!("{side}x{side}>").into(), "-quality".into(), "80".into(), out.clone().into()];
    for (program, arguments) in [("sips", &sips), ("magick", &magick), ("convert", &magick)] {
        let mut command = Command::new(program);
        command.args(arguments).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true);
        if command.status().await.is_ok_and(|status| status.success())
            && let Ok(bytes) = tokio::fs::read(&out).await
        {
            return Ok(bytes);
        }
    }
    Err(io::Error::other("the image is too large, and neither sips nor ImageMagick could make it smaller"))
}

/// What stands for the image `name` in a message.
pub(crate) fn part(name: &str) -> UserContent {
    UserContent::image_url(format!("{SCHEME}{name}"), None, None)
}

/// Whether `reference` is a kept image, as [`part`] writes it.
pub(crate) fn kept(reference: &str) -> bool {
    reference.starts_with(SCHEME) || reference.starts_with(OLD_SCHEME)
}

/// A `data:` URL for what `reference` stands for: a kept image (`odla:<name>`,
/// as `read` returns for an image), a path to an image file, kept as [`keep`]
/// keeps it, or a `data:`/`http(s):` URL, which is itself.
pub(crate) async fn data_url(reference: &str) -> io::Result<String> {
    if reference.starts_with("data:") || reference.starts_with("http://") || reference.starts_with("https://") {
        return Ok(reference.to_owned());
    }
    let bytes = if let Some(name) = reference.strip_prefix(SCHEME).or_else(|| reference.strip_prefix(OLD_SCHEME)) {
        // A kept name, never a path out of the images directory.
        if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
            return Err(io::Error::other("that is not the name of a kept image"));
        }
        tokio::fs::read(paths::images().join(name)).await?
    } else {
        let name = keep(Path::new(reference)).await?;
        tokio::fs::read(paths::images().join(name)).await?
    };
    let media = match kind(&bytes) {
        Some(ImageMediaType::PNG) => "image/png",
        Some(ImageMediaType::JPEG) => "image/jpeg",
        Some(ImageMediaType::GIF) => "image/gif",
        Some(ImageMediaType::WEBP) => "image/webp",
        _ => return Err(io::Error::other("this is not an image")),
    };
    Ok(format!("data:{media};base64,{}", BASE64_STANDARD.encode(bytes)))
}

/// `message` as it is sent, with its images, or for a model that does not see
/// them, with a note in their place.
pub(crate) fn load(message: Arc<Message>, sees: bool) -> Arc<Message> {
    let Message::User { content } = &*message else { return message };
    if !content.iter().any(|part| matches!(part, UserContent::Image(_))) {
        return message;
    }
    let content = content.iter().map(|part| {
        let UserContent::Image(image) = part else { return part.clone() };
        let DocumentSourceKind::Url(url) = &image.data else { return part.clone() };
        let Some(name) = url.strip_prefix(SCHEME).or_else(|| url.strip_prefix(OLD_SCHEME)) else { return part.clone() };
        if !sees {
            return UserContent::text("[An image is left out, as this model does not see images]");
        }
        match std::fs::read(paths::images().join(name)) {
            Ok(bytes) => UserContent::image_base64(BASE64_STANDARD.encode(&bytes), kind(&bytes), None),
            Err(_) => UserContent::text("[An image is left out, as its file is gone]"),
        }
    });
    Arc::new(Message::User { content: content.collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_is_in_the_header() {
        let png = [&b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR"[..], &[0, 0, 0x10, 0, 0, 0, 0, 9]].concat();
        let gif = b"GIF89a\x05\x00\x00\x01";
        // A comment, then a table that is no frame, then the frame.
        let jpeg = b"\xff\xd8\xff\xfe\0\x04ab\xff\xc4\0\x03x\xff\xc2\0\x11\x08\x03\x20\x04\x00";
        assert_eq!((side(&png), side(gif), side(jpeg)), (Some(4096), Some(256), Some(1024)));
        for torn in [&png[..18], &gif[..7], &jpeg[..15], &jpeg[..3]] {
            assert_eq!(side(torn), None);
        }
        assert_eq!(kind(b"RIFF\0\0\0\0WEBPVP8 "), Some(ImageMediaType::WEBP));
        assert_eq!((kind(b"RIFF"), kind(b"")), (None, None));
    }
}
