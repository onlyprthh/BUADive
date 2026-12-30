//! One running app per profile. Launching it again shows the copy that is already running.
#[cfg(windows)]
#[path = "instance/windows.rs"]
mod platform;
#[cfg(unix)]
#[path = "instance/macos.rs"]
mod platform;

pub use platform::{claim, Instance};

/// How long a successor waits for the old copy to release the slot.
/// Shutdown before the update launch already happened in the old
/// copy; after launching the successor it only has to exit, so
/// this bound is generous. On expiry the successor falls back to
/// the ordinary claim (signal the holder and exit), so a hung old
/// copy can never cause two running copies.
const SUCCESSOR_WAIT: Duration = Duration::from_secs(15);
const SUCCESSOR_POLL: Duration = Duration::from_millis(50);

/// How long a launch waits out a holder that is already
/// quitting. Shutdown releases the slot right after the
/// companion exits, so this is generous; on expiry the launch
/// exits as before rather than starting a second copy beside a
/// hung holder.
const QUIT_WAIT: Duration = Duration::from_secs(5);

/// Claim for a GUI launch: the copy an update restart launches
/// (`gui --update-successor`, set only by `package::launch*`
/// successor launches) waits out the old copy; ordinary launches
/// signal the running copy and exit. A CLI flag, not an
/// environment variable, so children of the successor cannot
/// inherit successor behaviour.
pub fn claim_for_launch(
    config: &Path,
    update_successor: bool,
    background: bool,
) -> Option<Instance> {
    if update_successor {
        claim_successor(config)
    } else if background {
        // A login/background launch must never pop the companion
        // window of a copy that is already running: the ordinary
        // claim signals "open", which is exactly what --background
        // promises not to do. Claim silently or exit silently.
        // The one exception is a holder already mid-quit: exiting
        // then left no copy running at all, so wait out an
        // ordinary quit and claim the freed slot silently. An
        // update quit already has a successor coming — never
        // race it for the slot.
        match platform::try_claim(config) {
            Some(instance) => Some(instance),
            None if quitting_kind(config) == Some(QuitKind::Ordinary) => {
                successor_claim(
                    QUIT_WAIT,
                    SUCCESSOR_POLL,
                    || platform::try_claim(config),
                    || platform::try_claim(config),
                )
            }
            None => None,
        }
    } else {
        // Signal the running copy to open. If it was already
        // quitting, that signal lands on a dying copy and
        // exiting here left no copy running despite the user
        // launching the app — wait out the quit and claim.
        // A quit decided only after this launch is not marked
        // yet at the check, so this never resurrects an app the
        // user quit after seeing its window open.
        match claim(config) {
            Some(instance) => Some(instance),
            None if quitting_kind(config).is_some() => successor_claim(
                QUIT_WAIT,
                SUCCESSOR_POLL,
                || platform::try_claim(config),
                || platform::try_claim(config),
            ),
            None => None,
        }
    }
}

/// Why the running copy is quitting, marked at the quit signal
/// site so a launch racing shutdown can tell "already quitting
/// when I arrived" from "running normally".
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QuitKind {
    Ordinary,
    Update,
}

fn quitting_marker_path(config: &Path, kind: QuitKind) -> PathBuf {
    let mut path = config.as_os_str().to_owned();
    path.push(match kind {
        QuitKind::Ordinary => ".quitting",
        QuitKind::Update => ".updating",
    });
    path.into()
}

/// The held marker file. An OS lock on it is the marker: the
/// kernel drops it when this process exits or crashes, so a
/// stale marker file can never make later launches wait on a
/// dead holder — the same mechanism as the consent slot.
static QUITTING_MARKER: parking_lot::Mutex<Option<File>> = parking_lot::Mutex::new(None);

/// Marks this copy as quitting. First mark wins: an update
/// restart followed by a tray quit is still an update quit
/// with a successor coming.
pub fn mark_quitting(config: &Path, kind: QuitKind) {
    let mut held = QUITTING_MARKER.lock();
    if held.is_some() {
        return;
    }
    let path = quitting_marker_path(config, kind);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(parent);
        }
    }
    match OpenOptions::new().create(true).write(true).open(&path) {
        Ok(file) => match file.try_lock() {
            Ok(()) => *held = Some(file),
            Err(e) => tracing::warn!("Could not mark quitting state: {e:?}"),
        },
        Err(e) => tracing::warn!("Could not mark quitting state: {e}"),
    }
}

/// The quit kind a live holder has marked, if any. Probing
/// takes and immediately drops the lock when it is free, so a
/// leftover marker file reads as absent.
pub fn quitting_kind(config: &Path) -> Option<QuitKind> {
    for kind in [QuitKind::Update, QuitKind::Ordinary] {
        let path = quitting_marker_path(config, kind);
        let Ok(file) = OpenOptions::new().create(true).write(true).open(&path) else {
            continue;
        };
        if matches!(file.try_lock(), Err(TryLockError::WouldBlock)) {
            return Some(kind);
        }
    }
    None
}

pub fn claim_successor(config: &Path) -> Option<Instance> {
    successor_claim(
        SUCCESSOR_WAIT,
        SUCCESSOR_POLL,
        || platform::try_claim(config),
        || claim(config),
    )
}

/// Successor handover core, extracted so the race is unit-testable
/// without two processes: retry the silent claim while the old
/// copy holds the slot (never signalling it — it is quitting, and
/// an open-request aimed at it would be lost), and only at the
/// deadline fall back to the ordinary claim-or-signal, whose
/// result stands either way (the holder may have exited in the
/// final instant, in which case the fallback claims normally).
fn successor_claim<T>(
    wait: Duration,
    poll: Duration,
    mut try_claim: impl FnMut() -> Option<T>,
    mut final_claim: impl FnMut() -> Option<T>,
) -> Option<T> {
    let deadline = Instant::now() + wait;
    loop {
        if let Some(claimed) = try_claim() {
            return Some(claimed);
        }
        let now = Instant::now();
        if now >= deadline {
            return final_claim();
        }
        std::thread::sleep(poll.min(deadline - now));
    }
}

/// Lexical Windows path-spelling normalization for hashing: the
/// same profile reached as `C:\Users\…\config.json`,
/// `\\?\c:/users/…/config.json`, `C:\Users\…\.\config.json.` or
/// with doubled separators must hash identically, or each spelling
/// claims a different named event and two copies run at once.
/// Pure and platform-independent so it is tested on every OS; the
/// filesystem half (8.3 short names, junctions, relative paths)
/// is resolved by canonicalizing the existing ancestor in
/// `windows_config_key` before this runs. Drive-relative
/// (`C:config.json`) stays distinct from drive-absolute: lexically
/// they can name different files, and only canonicalization of an
/// existing ancestor may merge them.
pub(crate) fn normalize_windows_path_spelling(raw: &str) -> String {
    let mut s = raw.replace('/', "\\");
    // Verbatim / device prefixes name the same file as the plain
    // spelling; `\\?\UNC\server\share` is `\\server\share`.
    if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
        s = format!(r"\\{rest}");
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        s = rest.to_string();
    } else if let Some(rest) = s.strip_prefix(r"\\.\") {
        s = rest.to_string();
    }
    let bytes = s.as_bytes();
    let (prefix, rest, absolute) = if s.starts_with(r"\\") {
        // UNC: keep `\\server\share` as the root `..` cannot escape.
        let mut parts = s[2..].splitn(3, '\\');
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        let rest = parts.next().unwrap_or_default();
        (
            format!(r"\\{}\{}", server.to_lowercase(), share.to_lowercase()),
            rest.to_string(),
            true,
        )
    } else if bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic() {
        let drive = (bytes[0] as char).to_ascii_lowercase();
        if bytes.get(2) == Some(&b'\\') {
            (format!(r"{drive}:\"), s[3..].to_string(), true)
        } else {
            (format!("{drive}:"), s[2..].to_string(), false)
        }
    } else if s.starts_with('\\') {
        ("\\".to_string(), s[1..].to_string(), true)
    } else {
        (String::new(), s.clone(), false)
    };
    let mut components: Vec<String> = Vec::new();
    for part in rest.split('\\') {
        // Win32 strips trailing spaces, then `.`/`..` act, and
        // trailing dots/spaces on a name are ignored
        // (`config.json.` is `config.json`).
        let part = part.trim_end_matches(' ');
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            match components.last() {
                Some(last) if last != ".." => {
                    components.pop();
                }
                _ if !absolute => components.push("..".to_string()),
                _ => {}
            }
            continue;
        }
        let name = part.trim_end_matches(['.', ' ']).to_lowercase();
        if !name.is_empty() {
            components.push(name);
        }
    }
    let joined = components.join("\\");
    if joined.is_empty() {
        prefix
    } else if prefix.is_empty() || prefix.ends_with(':') || prefix.ends_with('\\') {
        format!("{prefix}{joined}")
    } else {
        format!("{prefix}\\{joined}")
    }
}

/// The identity a Windows instance event is hashed from: the
/// config path with every existing ancestor canonicalized (which
/// resolves 8.3 short names like `PRTHA~1`, junctions/symlinks and
/// relative spellings through the filesystem — the only place
/// those equivalences exist), the not-yet-existing tail appended
/// back, then spelling-normalized. Canonicalizing only the file
/// itself would fail on first launch, before the config exists,
/// and hash the raw spelling while the second launch hashes the
/// canonical one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn windows_config_key(config: &Path) -> String {
    let mut ancestor = config;
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let resolved = loop {
        if let Ok(canonical) = std::fs::canonicalize(ancestor) {
            let mut path = canonical;
            for part in tail.iter().rev() {
                path.push(part);
            }
            break path;
        }
        match (ancestor.parent(), ancestor.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_os_string());
                ancestor = parent;
            }
            _ => break config.to_path_buf(),
        }
    };
    normalize_windows_path_spelling(&resolved.to_string_lossy())
}

use std::{
    fs::{File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Cross-process consent arbiter. The GUI claims the single-instance
/// slot above, but MCP servers (stdio/HTTP) deliberately coexist with
/// the GUI and with each other, so the in-process consent mutex alone
/// let two processes stack confirmation cards at once — an answer
/// could land on the wrong action, and Bypass-all persistence raced.
/// One OS file lock beside the config serializes the card across
/// every process sharing that profile.
///
/// The lock is the OS lock on the open file (`flock` / `LockFileEx`
/// via `File::try_lock`), never a PID/mtime file: the kernel drops
/// it when the holder exits or crashes, so a dead holder can never
/// deadlock consent and no stale-lock heuristics are needed. The
/// lock file itself is never deleted — unlinking it while another
/// process holds it open would let a third process lock a fresh
/// inode and break exclusion.
pub struct ConsentGuard {
    _file: File,
}

/// Lock file for a profile's consent card, beside its config.
pub fn consent_lock_path(config: &Path) -> PathBuf {
    let mut path = config.as_os_str().to_owned();
    path.push(".consent.lock");
    path.into()
}

/// Lock file serializing whole-config saves across processes
/// sharing a profile, beside its config. Every save writes the
/// whole config, so an MCP/CLI Bypass-all load-modify-save racing
/// a GUI settings commit was last-writer-wins: one side's change
/// (confirmations, excluded apps, notch state) silently reverted
/// on disk. Same OS-file-lock mechanism as the consent slot.
pub fn config_lock_path(config: &Path) -> PathBuf {
    let mut path = config.as_os_str().to_owned();
    path.push(".config.lock");
    path.into()
}

/// Runs `f` under the cross-process config-save lock for
/// `config`, waiting up to `wait`. `None` means the lock could
/// not be taken: the caller must not save unserialized (report
/// the failure instead of clobbering another process's save).
/// Lock ordering: callers may already hold the in-process config
/// lock; nobody takes the file lock first and then waits on a
/// config lock, so the order cannot cycle.
pub fn with_config_save_lock<T>(
    config: &Path,
    wait: Duration,
    f: impl FnOnce() -> T,
) -> Option<T> {
    let _guard = acquire_consent_lock_at(&config_lock_path(config), wait, &mut || false)?;
    Some(f())
}

const CONSENT_POLL: Duration = Duration::from_millis(25);

/// Waits up to `wait` for the cross-process consent slot, polling so
/// a queued request can abandon the wait the moment `stale` reports
/// its run died (Stop pressed, consent future dropped) instead of
/// surfacing a card for a dead action once the holder finishes.
///
/// Returns `None` — the caller must deny without showing a card,
/// never approve — when the wait expires, the request goes stale,
/// or the lock cannot be opened/taken for a reason other than
/// contention. Fail-closed is deliberate here, unlike `claim`:
/// starting twice is harmless, but two stacked consent cards are
/// not, and a consent that cannot be arbitrated must not run.
pub fn acquire_consent_lock_at(
    lock_path: &Path,
    wait: Duration,
    stale: &mut dyn FnMut() -> bool,
) -> Option<ConsentGuard> {
    if let Some(parent) = lock_path.parent() {
        if !parent.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!("Consent lock directory unavailable, denying: {e}");
                return None;
            }
        }
    }
    let file = match OpenOptions::new().create(true).write(true).open(lock_path) {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!("Consent lock unavailable, denying: {e}");
            return None;
        }
    };
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Some(ConsentGuard { _file: file }),
            Err(TryLockError::WouldBlock) => {
                if stale() {
                    return None;
                }
                let now = Instant::now();
                if now >= deadline {
                    tracing::warn!(
                        "Consent card still held by another process after {wait:?}, denying queued request"
                    );
                    return None;
                }
                std::thread::sleep(CONSENT_POLL.min(deadline - now));
            }
            Err(TryLockError::Error(e)) => {
                tracing::warn!("Consent lock failed, denying: {e}");
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relaunch_asks_the_running_copy_to_open_exactly_once() {
        let config = std::env::temp_dir().join(format!("bua-instance-{}", std::process::id()));
        let running = claim(&config).expect("the first launch runs");
        assert!(!running.open_requested());

        assert!(claim(&config).is_none());
        assert!(running.open_requested());
        assert!(!running.open_requested(), "one launch opens the window once");

        // Windows paths ignore case, so this is still the same profile.
        #[cfg(windows)]
        {
            let upper = config.to_string_lossy().to_uppercase();
            assert!(claim(std::path::Path::new(&upper)).is_none());
            assert!(running.open_requested());
            // Verbatim-prefix and forward-slash spellings of the
            // same profile must not claim a second instance.
            let verbatim = format!(r"\\?\{}", config.display()).replace('\\', "/");
            assert!(claim(std::path::Path::new(&verbatim)).is_none());
            assert!(running.open_requested());
        }
    }

    #[test]
    fn windows_spelling_variants_of_one_profile_hash_identically() {
        let key = normalize_windows_path_spelling(
            r"C:\Users\Prtha\AppData\Roaming\BUADive-Computer\config.json",
        );
        for variant in [
            r"\\?\c:\users\prtha\appdata\roaming\buadive-computer\config.json",
            "C:/Users/Prtha/AppData/Roaming/BUADive-Computer/config.json",
            r"C:\Users\Prtha\AppData\Roaming\BUADive-Computer\.\config.json",
            r"C:\Users\Prtha\AppData\Roaming\Other\..\BUADive-Computer\config.json",
            r"C:\\Users\\Prtha\\AppData\\Roaming\\BUADive-Computer\\config.json.",
            r"C:\Users\Prtha\AppData\Roaming\BUADive-Computer \config.json ",
            r"\\.\C:\Users\Prtha\AppData\Roaming\BUADive-Computer\config.json",
        ] {
            assert_eq!(normalize_windows_path_spelling(variant), key, "{variant}");
        }
        // UNC verbatim and plain spellings agree; `..` cannot
        // escape the share root.
        assert_eq!(
            normalize_windows_path_spelling(r"\\?\UNC\Server\Share\..\config.json"),
            normalize_windows_path_spelling(r"\\server\share\config.json")
        );
        // Different profiles stay different, and drive-relative is
        // not lexically the drive-absolute path.
        assert_ne!(
            normalize_windows_path_spelling(r"D:\Users\Prtha\config.json"),
            key
        );
        assert_ne!(
            normalize_windows_path_spelling(r"C:config.json"),
            normalize_windows_path_spelling(r"C:\config.json")
        );
        assert_eq!(
            normalize_windows_path_spelling(r"..\config.json"),
            r"..\config.json"
        );
    }

    #[test]
    fn config_key_canonicalizes_the_existing_ancestor() {
        // The config file itself need not exist (first launch):
        // spellings through `.`/`..` of an existing directory must
        // still key identically, or first and second launches
        // claim different events.
        let dir = std::env::temp_dir().join(format!("bua-key-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("profile")).unwrap();
        let direct = dir.join("profile").join("config.json");
        let via_dotdot = dir.join("profile").join("..").join("profile").join("config.json");
        assert_eq!(windows_config_key(&direct), windows_config_key(&via_dotdot));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn successor_waits_out_the_old_copy_without_signalling_it() {
        // Old copy holds the slot for the first attempts, then
        // exits: the successor claims silently, never signalling
        // the quitting copy (that signal would be lost and no
        // copy would remain).
        let mut attempts = 0;
        let mut final_calls = 0;
        let claimed = successor_claim(
            Duration::from_secs(5),
            Duration::from_millis(1),
            || {
                attempts += 1;
                (attempts >= 4).then_some("instance")
            },
            || {
                final_calls += 1;
                None
            },
        );
        assert_eq!(claimed, Some("instance"));
        assert_eq!(final_calls, 0);
    }

    #[test]
    fn successor_falls_back_to_claim_or_signal_at_the_deadline() {
        // Holder never exits: exactly one ordinary claim-or-signal
        // at the deadline, so there is never a second copy.
        let mut final_calls = 0;
        let claimed: Option<&str> = successor_claim(
            Duration::from_millis(20),
            Duration::from_millis(5),
            || None,
            || {
                final_calls += 1;
                None
            },
        );
        assert_eq!(claimed, None);
        assert_eq!(final_calls, 1);
        // Holder exits in the final instant: the fallback claim
        // itself succeeds and the successor runs.
        let claimed = successor_claim(
            Duration::from_millis(1),
            Duration::from_millis(1),
            || None,
            || Some("instance"),
        );
        assert_eq!(claimed, Some("instance"));
    }

    #[test]
    fn other_profiles_and_update_restarts_are_not_blocked() {
        let config = std::env::temp_dir().join(format!("bua-restart-{}", std::process::id()));
        let running = claim(&config).unwrap();
        let other = claim(&config.with_extension("other")).expect("separate profiles are independent");
        assert!(!running.open_requested());
        drop(other);

        // An update starts the new copy while the old process is still exiting.
        running.release();
        assert!(!running.open_requested());
        assert!(claim(&config).is_some());
    }

    #[test]
    fn background_launch_never_signals_the_running_copy_to_open() {
        let config = std::env::temp_dir().join(format!("bua-bg-{}", std::process::id()));
        let running = claim_for_launch(&config, false, true).expect("first background launch runs");
        // Login autostart firing while a copy already runs: exit
        // silently, never pop its window.
        assert!(claim_for_launch(&config, false, true).is_none());
        assert!(!running.open_requested(), "background launch sent no open request");
        // A foreground launch still asks for the window.
        assert!(claim_for_launch(&config, false, false).is_none());
        assert!(running.open_requested());
    }

    #[test]
    fn launch_during_an_ordinary_quit_claims_the_freed_slot() {
        // The holder marked itself quitting before this launch
        // arrived: a background launch must wait out the quit
        // and claim silently instead of exiting with no copy
        // running, and must never signal the dying holder.
        let config = std::env::temp_dir().join(format!("bua-quitting-{}", std::process::id()));
        assert_eq!(quitting_kind(&config), None, "no marker, no quit in progress");
        let running = claim_for_launch(&config, false, true).expect("first launch runs");
        mark_quitting(&config, QuitKind::Ordinary);
        assert_eq!(quitting_kind(&config), Some(QuitKind::Ordinary));
        // First mark wins even if a later quit path disagrees.
        mark_quitting(&config, QuitKind::Update);
        assert_eq!(quitting_kind(&config), Some(QuitKind::Ordinary));
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            running.release();
        });
        let claimed = claim_for_launch(&config, false, true)
            .expect("background launch claims once the quitting holder releases");
        assert!(!claimed.open_requested(), "waiting never signalled the holder");
        claimed.release();
    }

    #[test]
    fn config_save_lock_is_exclusive_and_fail_closed() {
        let lock = consent_lock_in("cfgsave");
        let config = lock.parent().unwrap().join("config.json");
        let held = acquire_consent_lock_at(
            &config_lock_path(&config),
            Duration::from_secs(1),
            &mut || false,
        )
        .expect("first saver takes the slot");
        assert!(
            with_config_save_lock(&config, Duration::from_millis(50), || 1).is_none(),
            "contended save lock refuses instead of clobbering"
        );
        drop(held);
        assert_eq!(
            with_config_save_lock(&config, Duration::from_secs(1), || 7),
            Some(7)
        );
        let _ = std::fs::remove_dir_all(lock.parent().unwrap());
    }

    fn consent_lock_in(tag: &str) -> PathBuf {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "bua-consent-{tag}-{}-{seq}",
            std::process::id()
        ));
        consent_lock_path(&dir.join("config.json"))
    }

    #[test]
    fn consent_slot_is_exclusive_until_holder_releases() {
        let lock = consent_lock_in("exclusive");
        let held = acquire_consent_lock_at(&lock, Duration::from_secs(1), &mut || false)
            .expect("first holder takes the slot");
        // A second process (separate open file description) must not
        // stack a second card: it queues, then denies on expiry —
        // never approves, never shows.
        let started = Instant::now();
        assert!(
            acquire_consent_lock_at(&lock, Duration::from_millis(150), &mut || false).is_none(),
            "contended slot denies after the wait bound"
        );
        assert!(started.elapsed() >= Duration::from_millis(150));
        drop(held);
        assert!(
            acquire_consent_lock_at(&lock, Duration::from_secs(1), &mut || false).is_some(),
            "released slot is takeable again"
        );
        let _ = std::fs::remove_dir_all(lock.parent().unwrap());
    }

    #[test]
    fn queued_consent_abandons_wait_when_its_run_dies() {
        let lock = consent_lock_in("stale");
        let _held = acquire_consent_lock_at(&lock, Duration::from_secs(1), &mut || false).unwrap();
        let started = Instant::now();
        assert!(
            acquire_consent_lock_at(&lock, Duration::from_secs(30), &mut || true).is_none(),
            "stale queued request denies instead of waiting out the holder"
        );
        assert!(started.elapsed() < Duration::from_secs(5), "stale check is prompt");
        let _ = std::fs::remove_dir_all(lock.parent().unwrap());
    }

    #[test]
    fn consent_lock_fails_closed_when_it_cannot_be_opened() {
        // A directory where the lock file should be: opening fails.
        // The answer must be deny (None), never an unarbitrated card.
        let lock = consent_lock_in("unopenable");
        std::fs::create_dir_all(&lock).unwrap();
        assert!(acquire_consent_lock_at(&lock, Duration::from_secs(1), &mut || false).is_none());
        let _ = std::fs::remove_dir_all(lock.parent().unwrap());
    }

    #[test]
    fn consent_lock_path_sits_beside_the_config() {
        assert_eq!(
            consent_lock_path(Path::new("/tmp/profile/config.json")),
            PathBuf::from("/tmp/profile/config.json.consent.lock")
        );
    }
}
