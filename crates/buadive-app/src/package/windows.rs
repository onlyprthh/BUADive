//! Per-user Windows setup. The release asset is the application itself.
use anyhow::{Context, Result};
use std::{
    fs,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use windows::{
    Win32::{
        System::Com::*,
        UI::Shell::{IShellLinkW, ShellLink},
    },
    core::{HSTRING, Interface},
};
pub const ASSET: &str = "BUA-Dive-Setup.exe";

pub fn installed_path() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Missing LocalAppData")?)
            .join("Programs")
            .join("BUA Dive")
            .join("buadive.exe"),
    )
}

pub fn updates_dir() -> Result<PathBuf> {
    Ok(installed_path()?.parent().context("Missing installation folder")?.join("Updates"))
}

/// Retries brief Windows Defender / sharing locks when moving freshly written executables.
pub fn rename_with_retry(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..15 {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(err) => {
                let retryable = err.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(err.raw_os_error(), Some(5 | 32));
                if !retryable || attempt == 14 {
                    return Err(err);
                }
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("rename failed")))
}

fn create_stage(target: &Path) -> Result<(PathBuf, fs::File)> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stage = target.with_extension(format!("{}-{nanos}-{seq}.tmp", std::process::id()));
        match fs::OpenOptions::new().write(true).create_new(true).open(&stage) {
            Ok(file) => return Ok((stage, file)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    anyhow::bail!("Could not create a unique installation staging file")
}

fn copy_app(source: &Path, target: &Path, shortcut: &Path) -> Result<()> {
    let folder = target.parent().context("Missing installation folder")?;
    fs::create_dir_all(folder).context("Could not create the installation directory")?;
    fs::create_dir_all(shortcut.parent().context("Missing Start menu")?).context("Could not create the Start menu directory")?;
    // Unique create_new stage, never the predictable
    // `buadive.{pid}.tmp`: fs::copy truncates through a symlink
    // planted there (overwriting its target with the exe) and
    // the rename then installed the link itself. Same root fix
    // as the update/model staging files.
    let (temp, mut stage) = create_stage(target)?;
    let copied = std::fs::File::open(source)
        .and_then(|mut src| std::io::copy(&mut src, &mut stage))
        .and_then(|_| stage.sync_data());
    drop(stage);
    if let Err(err) = copied {
        let _ = fs::remove_file(&temp);
        return Err(err).context("Could not copy the application into the installation directory");
    }
    if let Err(err) = rename_with_retry(&temp, target) {
        let _ = fs::remove_file(&temp);
        return Err(err).context("Close BUA Dive and try setup again");
    }
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().context("Could not initialize Windows shortcuts")?;
        let result = (|| -> Result<()> {
            let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            link.SetPath(&HSTRING::from(target))?;
            link.SetWorkingDirectory(&HSTRING::from(folder))?;
            link.cast::<IPersistFile>()?
                .Save(&HSTRING::from(shortcut), true)?;
            Ok(())
        })();
        CoUninitialize();
        result.context("Could not save the Start menu shortcut")
    }
}

/// Explorer may give setup a private console that has already been detached.
/// Do not duplicate invalid console handles into the installed GUI process.
/// `successor` marks the copy an update restart launches: it
/// waits for this process to release the instance slot instead
/// of signalling it and exiting (`gui --update-successor`).
pub fn launch_app(target: &Path, successor: bool) -> Result<()> {
    let mut command = Command::new(target);
    if successor {
        command.args(["gui", "--update-successor"]);
    }
    command
        .current_dir(target.parent().context("Missing application directory")?)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .spawn()
        .with_context(|| format!("Could not launch {}", target.display()))?;
    Ok(())
}

pub fn setup(source: &Path, launch: bool, successor: bool) -> Result<()> {
    let target = installed_path()?;
    let shortcut = PathBuf::from(std::env::var_os("APPDATA").context("Missing AppData")?)
        .join(r"Microsoft\Windows\Start Menu\Programs\BUA Dive.lnk");
    copy_app(source, &target, &shortcut)?;
    if launch {
        launch_app(&target, successor)?;
    }
    Ok(())
}

pub fn is_setup(path: &Path) -> bool {
    path.file_name().and_then(|f| f.to_str()).is_some_and(|s| {
        s.eq_ignore_ascii_case(ASSET) || s.to_ascii_lowercase().starts_with("bua-dive-setup (")
    })
}

pub fn report_error(error: &anyhow::Error) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
    unsafe {
        MessageBoxW(
            None,
            &HSTRING::from(format!("{error:#}")),
            windows::core::w!("BUA Dive setup"),
            MB_ICONERROR,
        );
    }
}

#[test]
fn install_and_replace_in_isolated_profile() -> Result<()> {
    let folder = std::env::temp_dir().join(format!("bua-package-{}", std::process::id()));
    fs::create_dir(&folder)?;
    let source = folder.join(ASSET);
    let target = folder.join("app").join("buadive.exe");
    let link = folder.join("Start Menu").join("BUA Dive.lnk");
    for data in [b"old", b"new"] {
        fs::write(&source, data)?;
        copy_app(&source, &target, &link)?;
        assert_eq!(fs::read(&target)?, data);
        assert!(link.metadata()?.len() > 0);
    }
    fs::remove_dir_all(folder)?;
    Ok(())
}

#[test]
fn install_never_writes_through_a_planted_stage_symlink() -> Result<()> {
    let folder = std::env::temp_dir().join(format!("bua-package-link-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(folder.join("app"))?;
    let source = folder.join(ASSET);
    fs::write(&source, b"new")?;
    let target = folder.join("app").join("buadive.exe");
    let victim = folder.join("victim.txt");
    fs::write(&victim, b"keep me")?;
    // The old predictable stage name, planted as a link.
    let planted = target.with_extension(format!("{}.tmp", std::process::id()));
    std::os::windows::fs::symlink_file(&victim, &planted)?;
    let link = folder.join("Start Menu").join("BUA Dive.lnk");
    copy_app(&source, &target, &link)?;
    assert_eq!(fs::read(&victim)?, b"keep me");
    assert_eq!(fs::read(&target)?, b"new");
    assert!(!target.symlink_metadata()?.file_type().is_symlink());
    fs::remove_dir_all(folder)?;
    Ok(())
}
