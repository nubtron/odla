//! Pasting an image: terminals pass on only text.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

/// Writes the clipboard's image as PNG to `$1`, for macOS, Wayland, X11 and WSL.
/// The last is the way pi does it.
const SAVE: &str = r#"
if command -v osascript; then
    osascript - "$1" <<'END'
on run arguments
    set image to the clipboard as «class PNGf»
    set target to open for access POSIX file (item 1 of arguments) with write permission
    write image to target
    close access target
end run
END
    exit
fi
wl-paste --type image/png > "$1" && [ -s "$1" ] && exit
xclip -selection clipboard -t image/png -o > "$1" && [ -s "$1" ] && exit
path=$(wslpath -w "$1") && powershell.exe -NoProfile -Command "
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
\$image = [System.Windows.Forms.Clipboard]::GetImage()
if (\$image) { \$image.Save('$path', [System.Drawing.Imaging.ImageFormat]::Png) }"
"#;

/// Save the clipboard's image to a new file. `None` when there is none.
pub async fn image() -> anyhow::Result<Option<PathBuf>> {
    let file = tempfile::Builder::new().prefix("odle-paste-").suffix(".png").tempfile()?;
    save(file.path()).await?;
    if file.as_file().metadata()?.len() == 0 {
        return Ok(None);
    }
    Ok(Some(file.keep()?.1))
}

async fn save(path: &Path) -> anyhow::Result<()> {
    let mut command = tokio::process::Command::new("sh");
    command.args(["-c", SAVE, "sh"]).arg(path).kill_on_drop(true);
    command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    // It fails when there is no image, and leaves the file empty.
    tokio::time::timeout(Duration::from_secs(5), command.status()).await??;
    Ok(())
}
