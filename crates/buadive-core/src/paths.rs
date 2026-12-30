//! Per-user folders. Windows uses its environment variables, macOS uses `~/Library`.
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

/// Named in the instructions sent to models.
pub const OS: &str = if cfg!(windows) {
    "Windows"
} else if cfg!(target_os = "linux") {
    "Linux"
} else {
    "macOS"
};
pub const TRANSCRIBE_LIB: &str = if cfg!(windows) {
    "transcribe.dll"
} else if cfg!(target_os = "linux") {
    "libtranscribe.so"
} else {
    "libtranscribe.dylib"
};
pub const ONNX_LIB: &str = if cfg!(windows) {
    "onnxruntime.dll"
} else if cfg!(target_os = "linux") {
    "libonnxruntime.so"
} else {
    "libonnxruntime.dylib"
};

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

#[cfg(target_os = "macos")]
fn app_support() -> Option<PathBuf> {
    home_dir().map(|h| h.join("Library").join("Application Support"))
}

#[cfg(target_os = "linux")]
fn xdg(var: &str, fallback: &str) -> Option<PathBuf> {
    std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home_dir().map(|p| p.join(fallback)))
}

/// Parent of the settings folder. Settings can hold API keys, so temp is only a last resort.
pub fn config_root() -> PathBuf {
    #[cfg(windows)]
    let root = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let root = app_support();
    #[cfg(target_os = "linux")]
    let root = xdg("XDG_CONFIG_HOME", ".config");
    root.unwrap_or_else(std::env::temp_dir)
}

/// Parent of large local files such as speech models.
pub fn local_data_root() -> Option<PathBuf> {
    #[cfg(windows)]
    return std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    return app_support();
    #[cfg(target_os = "linux")]
    return xdg("XDG_DATA_HOME", ".local/share");
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn settings_live_in_application_support_not_temp() {
    let home = home_dir().expect("HOME");
    let path = crate::AppConfig::config_path();
    assert!(path.starts_with(home.join("Library/Application Support/BUADive-Computer")));
    assert!(!path.starts_with(std::env::temp_dir()));
    assert_eq!(
        local_data_root(),
        Some(home.join("Library/Application Support"))
    );
}

/// Write via a same-directory temp file + rename, so readers and crashes
/// only ever see the old or the new contents. Callers hold API keys or private memory,
/// so the temp file is owner-only on Unix from creation (no window where
/// a renamed file is world-readable).
pub(crate) fn write_atomic(path: &Path, body: &[u8]) -> Result<()> {
    use std::io::Write;
    // A symlinked config (dotfiles-style) must be written through, not
    // replaced: rename-over would silently detach the link and leave
    // the real file stale. A broken link is refused, never replaced.
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        let target = std::fs::canonicalize(path).with_context(|| {
            format!("{} is a broken symlink; refusing to replace it", path.display())
        })?;
        return write_atomic(&target, body);
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let dir = parent.map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    let name = path.file_name().map_or_else(
        || "file".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let mut last_err = None;
    for _ in 0..16 {
        let tmp = dir.join(format!(
            ".{name}.tmp-{}-{}",
            std::process::id(),
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = match options.open(&tmp) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        };
        let written = file
            .write_all(body)
            .and_then(|()| file.sync_all())
            .map_err(anyhow::Error::from);
        drop(file);
        if let Err(e) = written {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        match std::fs::rename(&tmp, path) {
            Ok(()) => {
                #[cfg(unix)]
                if let Ok(dir_file) = std::fs::File::open(&dir) {
                    let _ = dir_file.sync_all();
                }
                return Ok(());
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                last_err = Some(e);
                break;
            }
        }
    }
    Err(last_err
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow::anyhow!("could not create a temp file in {}", dir.display())))
}

