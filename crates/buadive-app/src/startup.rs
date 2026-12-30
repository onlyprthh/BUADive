//! Per-user login startup registration (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` on Windows).
//! Launches BUA Dive silently into the tray with the Dynamic Notch active (`buadive gui --background`).

use anyhow::Result;
#[cfg(windows)]
use anyhow::Context;
use std::path::Path;
#[cfg(windows)]
use windows::core::PCWSTR;
#[cfg(windows)]
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};

#[cfg(windows)]
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const VALUE_NAME: &str = "BUA Dive";

#[cfg(windows)]
fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Formats the quoted Registry command line launching BUA Dive in background tray + notch mode.
#[allow(dead_code)]
pub fn startup_command(exe: &Path) -> String {
    format!("\"{}\" gui --background", exe.display())
}

/// Whether a registered startup command actually launches this
/// executable quietly. Presence alone lied: an entry left by an
/// old install (moved/deleted exe, or a foreground launch) showed
/// "Start with Windows" on while sign-in launched nothing — or
/// the wrong copy. Windows spellings compare through the same
/// normalization as the instance key.
pub(crate) fn startup_command_points_at(command: &str, exe: &Path) -> bool {
    let command = command.trim();
    let (target, args) = if let Some(rest) = command.strip_prefix('"') {
        match rest.split_once('"') {
            Some((target, args)) => (target, args.trim()),
            None => return false,
        }
    } else {
        match command.split_once(char::is_whitespace) {
            Some((target, args)) => (target, args.trim()),
            None => (command, ""),
        }
    };
    // Whitespace runs are the same command to the shell/registry
    // launcher; exact-string matching read a working entry with
    // doubled spaces as "off".
    if args.split_whitespace().collect::<Vec<_>>() != ["gui", "--background"] {
        return false;
    }
    let exe = exe.to_string_lossy();
    if target.contains('\\') || exe.contains('\\') {
        crate::instance::normalize_windows_path_spelling(target)
            == crate::instance::normalize_windows_path_spelling(&exe)
    } else {
        target == exe.as_ref()
    }
}

/// The exe a startup entry should point at: the installed copy
/// when present, else the running one (same choice registration
/// makes, so the toggle compares against what enabling writes).
#[cfg(windows)]
fn expected_startup_exe() -> Option<std::path::PathBuf> {
    crate::package::installed_path()
        .ok()
        .filter(|p| p.is_file())
        .or_else(|| std::env::current_exe().ok())
}

/// Enables or disables starting BUA Dive automatically when the current user signs in.
#[cfg(target_os = "macos")]
pub fn set_launch_at_startup(_enabled: bool) -> Result<()> {
    // Not implemented on macOS (the toggle is hidden there).
    // Returning Ok claimed a registration that never happened.
    anyhow::bail!("Launch at startup is not supported on macOS yet")
}

#[cfg(target_os = "macos")]
pub fn is_launch_at_startup_enabled() -> bool {
    false
}

/// Enables or disables starting BUA Dive automatically when the current Windows user signs in.
#[cfg(windows)]
pub fn set_launch_at_startup(enabled: bool) -> Result<()> {
    let subkey = wide_null(RUN_SUBKEY);
    let name = wide_null(VALUE_NAME);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_SET_VALUE,
            &mut hkey,
        )
    };
    if status.is_err() {
        anyhow::bail!("Could not open Windows startup registry key ({status:?})");
    }

    let result = if enabled {
        let exe = expected_startup_exe()
            .context("Could not determine buadive.exe path for startup entry")?;
        let cmd = wide_null(&startup_command(&exe));
        let bytes = unsafe {
            std::slice::from_raw_parts(cmd.as_ptr() as *const u8, cmd.len() * 2)
        };
        let st = unsafe { RegSetValueExW(hkey, PCWSTR(name.as_ptr()), 0, REG_SZ, Some(bytes)) };
        if st.is_err() {
            Err(anyhow::anyhow!("Failed to register startup entry ({st:?})"))
        } else {
            Ok(())
        }
    } else {
        // Already-absent is success; any other failure (access
        // denied, policy) must surface, or the toggle claims the
        // entry was removed while Windows still launches it.
        let st = unsafe { RegDeleteValueW(hkey, PCWSTR(name.as_ptr())) };
        if st.is_ok() || st == windows::Win32::Foundation::ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(anyhow::anyhow!("Failed to remove startup entry ({st:?})"))
        }
    };

    unsafe {
        let _ = RegCloseKey(hkey);
    }
    result
}

/// Returns `true` only when the Run entry launches this exe
/// quietly (see `startup_command_points_at`).
#[cfg(windows)]
pub fn is_launch_at_startup_enabled() -> bool {
    let Some(exe) = expected_startup_exe() else {
        return false;
    };
    let subkey = wide_null(RUN_SUBKEY);
    let name = wide_null(VALUE_NAME);
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        )
    };
    if status.is_err() {
        return false;
    }
    let mut value_type = windows::Win32::System::Registry::REG_VALUE_TYPE::default();
    let mut len = 0u32;
    let sized = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            Some(&mut value_type),
            None,
            Some(&mut len),
        )
        .is_ok()
    };
    // Only a plain string entry can be the one registration
    // writes; an expand-string entry shows as off and toggling
    // on rewrites it in the plain form.
    let mut command = String::new();
    if sized && value_type == REG_SZ && len >= 2 && len <= 64 * 1024 {
        let mut buf = vec![0u16; (len as usize) / 2 + 1];
        let mut bytes = (buf.len() * 2) as u32;
        let read = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(name.as_ptr()),
                None,
                None,
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut bytes),
            )
            .is_ok()
        };
        if read {
            let units = &buf[..(bytes as usize) / 2];
            let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
            command = String::from_utf16_lossy(&units[..end]);
        }
    }
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    startup_command_points_at(&command, &exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_truth_requires_this_exe_launched_quietly() {
        let exe = Path::new(r"C:\Users\Ali\AppData\Local\Programs\BUA Dive\buadive.exe");
        assert!(startup_command_points_at(&startup_command(exe), exe));
        // Same exe, other spelling: still this install.
        assert!(startup_command_points_at(
            r#""\\?\c:/users/ali/appdata/local/programs/bua dive/BUADIVE.EXE" gui --background"#,
            exe
        ));
        // Stale entry from an old install, a foreground launch,
        // and garbage all read as off, not as enabled.
        assert!(!startup_command_points_at(
            r#""C:\Old\buadive.exe" gui --background"#,
            exe
        ));
        assert!(!startup_command_points_at(
            r#""C:\Users\Ali\AppData\Local\Programs\BUA Dive\buadive.exe" gui"#,
            exe
        ));
        assert!(!startup_command_points_at("", exe));
        assert!(!startup_command_points_at("notepad.exe gui --background", exe));
        // Unix spelling compares exactly.
        let unix = Path::new("/home/ali/.local/bin/buadive");
        assert!(startup_command_points_at(
            "\"/home/ali/.local/bin/buadive\" gui --background",
            unix
        ));
        assert!(!startup_command_points_at(
            "\"/usr/bin/buadive\" gui --background",
            unix
        ));
        // Doubled whitespace is still the same launch command.
        assert!(startup_command_points_at(
            "\"/home/ali/.local/bin/buadive\"  gui   --background",
            unix
        ));
        assert!(!startup_command_points_at(
            "\"/home/ali/.local/bin/buadive\" gui --background --extra",
            unix
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_autostart_never_writes_through_a_symlink() {
        let dir = std::env::temp_dir().join(format!("bua-autostart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("important.txt");
        std::fs::write(&target, "keep me").unwrap();
        let entry = dir.join("buadive.desktop");
        std::os::unix::fs::symlink(&target, &entry).unwrap();
        write_autostart_at(&entry, "/home/ali/.local/bin/buadive").unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
        assert!(!entry.symlink_metadata().unwrap().file_type().is_symlink());
        assert!(std::fs::read_to_string(&entry)
            .unwrap()
            .contains("gui --background"));
        remove_autostart_at(&entry).unwrap();
        assert!(!entry.exists());
        remove_autostart_at(&entry).unwrap(); // absent is success
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn formats_quoted_background_startup_command() {
        let cmd = startup_command(Path::new(r"C:\Users\Ali\AppData\Local\Programs\BUA Dive\buadive.exe"));
        assert_eq!(
            cmd,
            r#""C:\Users\Ali\AppData\Local\Programs\BUA Dive\buadive.exe" gui --background"#
        );
    }
}

#[cfg(target_os = "linux")]
fn autostart() -> std::path::PathBuf {
    buadive_core::paths::config_root().join("autostart/buadive.desktop")
}

#[cfg(target_os = "linux")]
pub fn set_launch_at_startup(enabled: bool) -> Result<()> {
    let path = autostart();
    if enabled {
        let exe = std::env::current_exe()?;
        write_autostart_at(&path, &exe.to_string_lossy())
    } else {
        remove_autostart_at(&path)
    }
}

/// Writes the autostart entry without following a symlink at
/// `path`: `fs::write` through a planted link would overwrite
/// its target with desktop-entry text. The link itself is
/// replaced, never its target.
#[cfg(target_os = "linux")]
fn write_autostart_at(path: &Path, exe: &str) -> Result<()> {
    anyhow::ensure!(
        !exe.contains(['\n', '\r', '"', '`', '$', '\\']),
        "Unsupported executable path"
    );
    std::fs::create_dir_all(path.parent().unwrap())?;
    if path
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        std::fs::remove_file(path)?;
    }
    std::fs::write(
        path,
        format!(
            "[Desktop Entry]\nType=Application\nName=BUA Dive\nExec=\"{}\" gui --background\n",
            exe.replace('%', "%%")
        ),
    )?;
    Ok(())
}

/// Removes the autostart entry itself (a symlink is unlinked,
/// its target untouched); absent is success, other failures
/// surface so the toggle cannot claim removal that did not stick.
#[cfg(target_os = "linux")]
fn remove_autostart_at(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}
#[cfg(target_os = "linux")]
pub fn is_launch_at_startup_enabled() -> bool {
    // Presence alone lied: a desktop file left by an old install
    // (moved/deleted exe) showed "Start at login" on while login
    // launched nothing. The Exec line must launch this exe.
    let Ok(content) = std::fs::read_to_string(autostart()) else {
        return false;
    };
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    content
        .lines()
        .find_map(|line| line.strip_prefix("Exec="))
        .is_some_and(|exec| {
            startup_command_points_at(&exec.trim().replace("%%", "%"), &exe)
        })
}
