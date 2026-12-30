use anyhow::{anyhow, Context, Result};
use arboard::{Clipboard, ImageData};
use std::borrow::Cow;
use std::path::{Path, PathBuf};

#[cfg(windows)]
#[path = "clipboard/windows.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "clipboard/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "clipboard/linux.rs"]
mod platform;

#[derive(Debug, Clone)]
pub enum ClipboardContent {
    Text(String),
    Image { width: usize, height: usize },
    Empty,
}

/// Reads current Windows clipboard text (truncated cleanly to `max_chars`), or reports if the
/// clipboard currently holds an image.
pub fn clipboard_read(max_chars: usize) -> Result<ClipboardContent> {
    let mut cb = clipboard()?;
    match cb.get_text() {
        Ok(text) => {
            let truncated = truncate_clipboard_text(&text, max_chars);
            if truncated.is_empty() {
                return image_or_empty(&mut cb);
            }
            Ok(ClipboardContent::Text(truncated))
        }
        // Only ContentNotAvailable means "no text here". Occupied /
        // unsupported / conversion failures mean the state is
        // UNKNOWN: reporting Empty invites the planner to overwrite
        // a clipboard it never actually read.
        Err(arboard::Error::ContentNotAvailable) => image_or_empty(&mut cb),
        Err(e) => Err(anyhow!(
            "clipboard read failed ({e}); clipboard contents unknown, not empty"
        )),
    }
}

fn image_or_empty(cb: &mut Clipboard) -> Result<ClipboardContent> {
    match cb.get_image() {
        Ok(img) => Ok(ClipboardContent::Image {
            width: img.width,
            height: img.height,
        }),
        Err(arboard::Error::ContentNotAvailable) => Ok(ClipboardContent::Empty),
        Err(e) => Err(anyhow!(
            "clipboard image read failed ({e}); clipboard contents unknown, not empty"
        )),
    }
}

/// Cap clipboard text for the model, announcing truncation in-band
/// (same marker class as `read_file_preview`): silently cut text
/// reads as the whole clipboard, and a paste-back of the prefix
/// would lose the rest without anyone knowing. Takes cap+1 chars
/// so deciding truncation never counts a huge clipboard.
fn truncate_clipboard_text(text: &str, max_chars: usize) -> String {
    let cap = max_chars.clamp(64, 32_000);
    match text.char_indices().nth(cap) {
        // Byte index of char cap+1: text[..idx] is exactly cap chars.
        Some((idx, _)) => format!(
            "{}\n... [truncated at {cap} chars; clipboard held more]",
            &text[..idx]
        ),
        None => text.to_string(),
    }
}

/// Copies UTF-8 text to the Windows clipboard in <2ms.
pub fn clipboard_write_text(text: &str) -> Result<()> {
    // Bounded like every other model-supplied payload: an unbounded
    // write can wedge the clipboard owner / paste target. Refuse
    // whole rather than silently truncating what gets pasted.
    const MAX_CLIPBOARD_TEXT_BYTES: usize = 16 * 1024 * 1024;
    if text.len() > MAX_CLIPBOARD_TEXT_BYTES {
        return Err(anyhow!(
            "clipboard text is {} bytes, over the {MAX_CLIPBOARD_TEXT_BYTES}-byte cap; nothing copied",
            text.len()
        ));
    }
    let mut cb = clipboard()?;
    cb.set_text(text.to_string())
        .context("failed to write text to the clipboard")
}

/// Copies RGBA8 image bytes directly to the Windows clipboard (ready for instant Ctrl+V paste!).
pub fn clipboard_write_image_rgba(width: usize, height: usize, rgba: Vec<u8>) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(anyhow!("clipboard image dimensions must be non-zero: {width}x{height}"));
    }
    let expected = width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| anyhow!("clipboard image dimensions overflow: {}x{}", width, height))?;
    // Same cap as the image-file path, enforced at this choke point
    // so direct callers cannot hand the OS a 100000x10 frame the
    // file path would have refused.
    if !image_dimensions_within_cap(
        u32::try_from(width).unwrap_or(u32::MAX),
        u32::try_from(height).unwrap_or(u32::MAX),
    ) {
        return Err(anyhow!(
            "clipboard image {width}x{height} is over the clipboard size cap; nothing copied"
        ));
    }
    if rgba.len() != expected {
        return Err(anyhow!(
            "clipboard RGBA buffer size mismatch: got {}, expected {}",
            rgba.len(),
            expected
        ));
    }
    let mut cb = clipboard()?;
    cb.set_image(ImageData {
        width,
        height,
        bytes: Cow::Owned(rgba),
    })
    .context("failed to write image to the clipboard")
}

/// Decodes a PNG or JPEG image file from disk (supports `"Downloads\\file.jpg"` shorthand!) and
/// copies its RGBA pixels directly onto the Windows clipboard (`CF_DIB`), ready for instant
/// `Ctrl+V` pasting into Excalidraw, Figma, Paint, Google Docs, Discord, or WhatsApp!
pub fn clipboard_write_image_file(raw_path: &str) -> Result<(PathBuf, u32, u32)> {
    let p = resolve_user_file_path(raw_path);
    if !p.exists() {
        return Err(anyhow!("image file not found: {}", p.display()));
    }
    // Dimensions before decode: a crafted header claiming
    // 100000x100000 must not allocate its way into an OOM before
    // any cap runs. 64 MP is past any real screenshot/photo paste.
    let (dw, dh) = image::ImageReader::open(&p)
        .and_then(|r| r.with_guessed_format())
        .with_context(|| format!("failed to read image file {}", p.display()))?
        .into_dimensions()
        .with_context(|| format!("failed to read image dimensions {}", p.display()))?;
    if !image_dimensions_within_cap(dw, dh) {
        return Err(anyhow!(
            "image file {} is {dw}x{dh}, over the clipboard size cap",
            p.display()
        ));
    }
    let img = image::open(&p)
        .with_context(|| format!("failed to decode image file {}", p.display()))?
        .to_rgba8();
    let (w, h) = img.dimensions();
    clipboard_write_image_rgba(w as usize, h as usize, img.into_raw())?;
    Ok((p, w, h))
}

/// Places one or more existing file/folder paths on the Windows clipboard in standard `CF_HDROP`
/// format (identical to Ctrl+C in File Explorer), ready for instant `Ctrl+V` file paste into
/// Discord, WhatsApp, Slack, Gmail, File Explorer, or any file-accepting app!
pub fn clipboard_write_files(paths: &[String]) -> Result<Vec<PathBuf>> {
    let resolved = resolve_clipboard_files(paths)?;
    platform::write_files(&resolved)
        // No "clipboard unchanged" claim here: the platform write
        // may have emptied the clipboard before failing.
        .map_err(|e| anyhow!("copied 0 of {} file(s); clipboard write failed: {e:#}", resolved.len()))?;
    Ok(resolved)
}

/// All-or-nothing resolution: a partially resolved set is never placed
/// on the clipboard (a paste would silently deliver an incomplete set
/// while the report named the full request). Every unresolvable path
/// is named at once so the planner fixes them in one retry, and the
/// error states the resolved subset was NOT copied. Duplicates of one
/// file collapse to a single entry, so the returned count is the
/// number of distinct files actually placed.
fn resolve_clipboard_files(paths: &[String]) -> Result<Vec<PathBuf>> {
    if paths.is_empty() {
        return Err(anyhow!(
            "clipboard_copy_files requires at least one file path; copied 0 file(s), clipboard unchanged"
        ));
    }
    // Bound before per-path canonicalize + the O(n^2) dedup scan: a
    // model-supplied list is unbounded, a real file copy is not.
    const MAX_CLIPBOARD_FILES: usize = 512;
    if paths.len() > MAX_CLIPBOARD_FILES {
        return Err(anyhow!(
            "too many files: {} requested, max {MAX_CLIPBOARD_FILES}; copied 0 file(s), clipboard unchanged",
            paths.len()
        ));
    }
    let mut resolved: Vec<PathBuf> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for raw in paths {
        let p = resolve_user_file_path(raw);
        // canonicalize is the existence check too: a path that vanished
        // or cannot be resolved must not slip in via a relative
        // fallback the paste target would resolve differently.
        match std::fs::canonicalize(&p) {
            Ok(abs) => {
                let normalized = strip_extended_length_prefix(&abs);
                if !resolved.contains(&normalized) {
                    resolved.push(normalized);
                }
            }
            Err(_) => missing.push(p.display().to_string()),
        }
    }
    if !missing.is_empty() {
        return Err(anyhow!(
            "copied 0 of {} file(s); clipboard unchanged. {} path(s) not found: {}.              The {} resolved path(s) were not copied either — fix or drop the missing              path(s) and retry the whole set.",
            paths.len(),
            missing.len(),
            missing.join(", "),
            resolved.len()
        ));
    }
    Ok(resolved)
}

/// Strip the Windows `\\?\` extended-length prefix canonicalize
/// returns, so Explorer/Chromium CF_HDROP consumers accept the
/// path. UNC paths canonicalize to `\\?\UNC\server\share\...`:
/// stripping only `\\?\` left `UNC\server\...`, a relative path
/// that pastes nothing (or the wrong file) — they must become
/// `\\server\share\...`.
fn strip_extended_length_prefix(abs: &Path) -> PathBuf {
    let s = abs.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    match s.strip_prefix(r"\\?\") {
        Some(rest) => PathBuf::from(rest),
        None => abs.to_path_buf(),
    }
}

fn image_dimensions_within_cap(width: u32, height: u32) -> bool {
    width > 0
        && height > 0
        && width <= 32_768
        && height <= 32_768
        && width as u64 * height as u64 <= 64_000_000
}

fn resolve_user_file_path(raw: &str) -> PathBuf {
    let t = raw.trim().trim_matches('"');
    let p = Path::new(t);
    if p.is_absolute() {
        return p.to_path_buf();
    }
    let profile = crate::apps::home();
    let low = t.to_ascii_lowercase();
    for (prefix, folder) in [
        ("downloads\\", "Downloads"),
        ("downloads/", "Downloads"),
        ("desktop\\", "Desktop"),
        ("desktop/", "Desktop"),
        ("documents\\", "Documents"),
        ("documents/", "Documents"),
    ] {
        if low.starts_with(prefix) {
            return profile
                .join(folder)
                .join(&t[prefix.len()..]);
        }
    }
    PathBuf::from(t)
}

#[cfg(not(target_os = "linux"))]
fn clipboard() -> Result<Clipboard> {
    Clipboard::new().context("failed to open the clipboard")
}

// X11 selections disappear when their last owner drops.
#[cfg(target_os = "linux")]
fn clipboard() -> Result<Clipboard> {
    static OWNER: std::sync::OnceLock<Clipboard> = std::sync::OnceLock::new();
    if OWNER.get().is_none() {
        let _ = OWNER.set(Clipboard::new()?);
    }
    Clipboard::new().context("failed to open the clipboard")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_resolution_copies_nothing_and_names_every_missing_path() {
        let dir = std::env::temp_dir().join(format!("buadive-clip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.txt");
        std::fs::write(&real, b"x").unwrap();
        let paths = vec![
            real.to_string_lossy().into_owned(),
            dir.join("gone-a.txt").to_string_lossy().into_owned(),
            dir.join("gone-b.txt").to_string_lossy().into_owned(),
        ];
        let err = resolve_clipboard_files(&paths).unwrap_err().to_string();
        assert!(err.contains("copied 0 of 3"), "{err}");
        assert!(err.contains("clipboard unchanged"), "{err}");
        assert!(err.contains("gone-a.txt") && err.contains("gone-b.txt"), "{err}");
        assert!(err.contains("1 resolved path(s) were not copied"), "{err}");
        // Duplicates collapse: the count returned is distinct files.
        let dup = vec![paths[0].clone(), paths[0].clone()];
        assert_eq!(resolve_clipboard_files(&dup).unwrap().len(), 1);
        assert!(resolve_clipboard_files(&[]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_text_truncation_is_announced_not_silent() {
        assert_eq!(truncate_clipboard_text("short", 64), "short");
        let long = "x".repeat(5000);
        let out = truncate_clipboard_text(&long, 64);
        assert!(out.starts_with(&"x".repeat(64)), "{out}");
        assert!(out.contains("[truncated"), "{out}");
        // Exactly at the cap is not truncation.
        assert_eq!(truncate_clipboard_text(&"y".repeat(64), 64), "y".repeat(64));
        // An unbounded file list must fail before per-path FS work.
        let many: Vec<String> = (0..513).map(|i| format!("f{i}.txt")).collect();
        let err = resolve_clipboard_files(&many).unwrap_err().to_string();
        assert!(err.contains("too many"), "{err}");
        assert!(err.contains("copied 0"), "{err}");
    }

    #[test]
    fn extended_length_prefix_strips_to_a_pasteable_path() {
        assert_eq!(
            strip_extended_length_prefix(Path::new(r"\\?\C:\Temp\a.txt")),
            PathBuf::from(r"C:\Temp\a.txt")
        );
        // UNC: must regain the leading `\\`, not become `UNC\...`.
        assert_eq!(
            strip_extended_length_prefix(Path::new(r"\\?\UNC\server\share\a.txt")),
            PathBuf::from(r"\\server\share\a.txt")
        );
        assert_eq!(
            strip_extended_length_prefix(Path::new("/home/user/a.txt")),
            PathBuf::from("/home/user/a.txt")
        );
        // The direct RGBA path enforces the same cap as the file
        // path, before opening the clipboard.
        let err = clipboard_write_image_rgba(40_000, 1, vec![0u8; 160_000])
            .unwrap_err()
            .to_string();
        assert!(err.contains("size cap"), "{err}");
        assert!(clipboard_write_text(&"x".repeat(16 * 1024 * 1024 + 1)).is_err());
        assert!(image_dimensions_within_cap(1920, 1080));
        assert!(!image_dimensions_within_cap(100_000, 100_000));
        assert!(!image_dimensions_within_cap(0, 1080));
        assert!(clipboard_write_image_rgba(0, 10, Vec::new()).is_err());
    }
}
