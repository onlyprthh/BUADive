//! A locked file next to the settings marks the running copy. Finder and the Dock already reopen a
//! running app, so this covers a second copy of the app and launches from Terminal.
use parking_lot::Mutex;
use std::{
    fs::{File, OpenOptions, TryLockError},
    io::{Read, Write},
    path::{Path, PathBuf},
};

/// Held by the running copy. The system drops the lock with the process, so a crash never blocks
/// the next launch.
pub struct Instance {
    lock: Mutex<Option<File>>,
    request: PathBuf,
    /// Content of the open-request file as seen before this copy
    /// took the lock. A later launch writes a fresh nonce, so
    /// anything different from this is a request aimed at this
    /// copy; identical content is a leftover from a previous
    /// session. (File mtimes cannot fence this: coarse kernel
    /// timestamps can predate the claim that preceded the create.)
    stale_request: Mutex<Option<String>>,
}

fn beside(config: &Path, suffix: &str) -> PathBuf {
    let mut path = config.as_os_str().to_owned();
    path.push(suffix);
    path.into()
}

/// Bounded read: the request file is ours, but a corrupted or
/// planted huge file must not be slurped whole on every poll.
fn read_request(request: &Path) -> Option<String> {
    let mut buf = Vec::new();
    File::open(request)
        .ok()?
        .take(256)
        .read_to_end(&mut buf)
        .ok()?;
    Some(String::from_utf8_lossy(&buf).trim().to_string())
}

/// Opens the lock file without truncating it: `File::create`
/// follows a planted symlink and erases its target on every
/// launch. The lock is the OS lock on the open file, so the
/// contents never mattered.
fn open_lock(config: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .create(true)
        .write(true)
        .open(beside(config, ".lock"))
}

/// Writes the open-request nonce without following a planted
/// symlink at `.open` (a plain write overwrote its target with
/// the nonce): stage a unique sibling and rename over the link
/// itself, atomically, so the holder only ever reads a whole
/// nonce.
fn write_request(config: &Path, nonce: &str) -> std::io::Result<()> {
    let request = beside(config, ".open");
    let parent = request.parent().unwrap_or(Path::new("."));
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let stage = parent.join(format!(".buadive-open.{}-{nanos}-{seq}.tmp", std::process::id()));
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&stage) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let written = file.write_all(nonce.as_bytes()).and_then(|_| file.sync_data());
        drop(file);
        let replaced = written.and_then(|_| std::fs::rename(&stage, &request));
        if let Err(err) = replaced {
            let _ = std::fs::remove_file(&stage);
            return Err(err);
        }
        return Ok(());
    }
    Err(std::io::Error::other("could not create a unique open-request staging file"))
}

fn request_is_fresh(content: Option<&str>, stale: Option<&str>) -> bool {
    // Empty means a writer is mid-create (truncate, then nonce):
    // not fresh yet; the next poll sees the nonce.
    content.is_some_and(|c| !c.is_empty() && Some(c) != stale)
}

/// Silent claim attempt: `None` only when another copy holds the
/// lock. Never writes an open-request — an update successor
/// retries this while the old copy exits, and a request aimed at
/// a quitting copy would be lost. A failure to even check
/// degrades to a held-but-empty instance (starting twice is
/// better than not starting), which also stops the successor
/// retrying a broken check until its deadline.
pub fn try_claim(config: &Path) -> Option<Instance> {
    let request = beside(config, ".open");
    // Read the leftover BEFORE the lock attempt, and never delete
    // it after: the old delete-after-lock lost a real request when
    // a second launch failed the lock and created the file between
    // this copy's lock and its delete. A launch can only write a
    // request after losing the lock to this copy (or to a previous
    // holder, whose request this read correctly treats as stale),
    // so a nonce differing from this snapshot is aimed here.
    let stale_request = read_request(&request);
    let file = config
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| open_lock(config));
    let lock = match file.map(|file| (file.try_lock(), file)) {
        Ok((Ok(()), file)) => Some(file),
        Ok((Err(TryLockError::WouldBlock), _)) => return None,
        // Starting twice is better than not starting.
        Ok((Err(TryLockError::Error(e)), _)) | Err(e) => {
            tracing::warn!("Could not check for a running copy: {e}");
            None
        }
    };
    Some(Instance {
        lock: Mutex::new(lock),
        request,
        stale_request: Mutex::new(stale_request),
    })
}

/// Asks the copy holding the lock to show its window. Returns
/// whether a holder was actually signalled: `false` means the
/// lock was free (the holder exited first), so the caller must
/// retry the claim instead of exiting with no copy running.
pub fn signal_existing(config: &Path) -> bool {
    let Ok(file) = open_lock(config) else {
        return false;
    };
    match file.try_lock() {
        Err(TryLockError::WouldBlock) => {
            let nonce = buadive_core::Uuid::new_v4().to_string();
            if let Err(e) = write_request(config, &nonce) {
                tracing::warn!("Could not reach the running copy: {e}");
                return false;
            }
            // The holder can exit between the lock check and the
            // write: the nonce then sits in a file the next claim
            // snapshots as stale, and this launch exiting would
            // leave no copy. Re-check: if the lock is free now,
            // nobody was signalled and the caller must claim.
            // (Taking it here is fine — dropping `file` on return
            // releases it for the caller's claim attempt.)
            matches!(file.try_lock(), Err(TryLockError::WouldBlock))
        }
        // Lock free or uncheckable: no holder was signalled.
        _ => false,
    }
}

/// Returns `None` after asking the copy that already runs to show its window.
pub fn claim(config: &Path) -> Option<Instance> {
    // The holder can exit between the failed claim and the
    // signal; exiting then would leave no copy. Retry the claim
    // instead (bounded: each cycle needs a holder to exit).
    for _ in 0..8 {
        if let Some(instance) = try_claim(config) {
            return Some(instance);
        }
        if signal_existing(config) {
            return None;
        }
    }
    // Eight holders each exited mid-signal: the ninth holder (if
    // any) must still be signalled, or this launch vanishes
    // without showing the running copy.
    if signal_existing(config) {
        return None;
    }
    try_claim(config)
}

impl Instance {
    /// Whether another launch asked for the window since the last call.
    pub fn open_requested(&self) -> bool {
        if self.lock.lock().is_none() {
            return false;
        }
        let content = read_request(&self.request);
        let mut stale = self.stale_request.lock();
        if !request_is_fresh(content.as_deref(), stale.as_deref()) {
            return false;
        }
        // Consume by remembering the nonce, never by deleting:
        // a second launch can rewrite the file between our read
        // and a delete, and deleting then destroys its request
        // unread. The leftover nonce is harmless — the next
        // claim snapshots it as stale before taking the lock.
        *stale = content;
        true
    }

    /// Lets the next launch start normally. Call before restarting for an update.
    pub fn release(&self) {
        self.lock.lock().take();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_new_nonce_counts_as_an_open_request() {
        assert!(!request_is_fresh(None, None), "no file");
        assert!(!request_is_fresh(Some(""), None), "writer mid-create");
        assert!(!request_is_fresh(Some("old"), Some("old")), "previous session leftover");
        assert!(request_is_fresh(Some("new"), Some("old")));
        assert!(request_is_fresh(Some("new"), None));
    }

    #[test]
    fn leftover_request_does_not_open_and_relaunch_opens_once() {
        let dir = std::env::temp_dir().join(format!("bua-instance-nonce-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.json");
        // Leftover from a previous session that never got consumed.
        std::fs::write(beside(&config, ".open"), "stale-nonce").unwrap();
        let running = claim(&config).expect("first launch runs");
        assert!(!running.open_requested(), "leftover never opens the window");

        assert!(claim(&config).is_none(), "second launch asks the running copy");
        assert!(running.open_requested(), "fresh nonce opens");
        assert!(!running.open_requested(), "exactly once");
        // Consuming must not delete the request file: a launch
        // that rewrote it between read and delete would lose its
        // request. The nonce stays as the next claim's stale
        // snapshot, and a newer nonce still opens again.
        assert!(beside(&config, ".open").exists(), "consumed request is not deleted");
        assert!(claim(&config).is_none());
        assert!(running.open_requested(), "newer nonce opens again");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn planted_symlinks_at_lock_and_open_paths_are_never_written_through() {
        // File::create truncates through a symlink: a link planted
        // at config.json.lock made every launch erase its target,
        // and the open-request nonce write did the same at .open.
        let dir = std::env::temp_dir().join(format!("bua-instance-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("config.json");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, "keep me").unwrap();
        std::os::unix::fs::symlink(&victim, beside(&config, ".lock")).unwrap();
        let running = claim(&config).expect("first launch runs");
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep me",
            "claiming must not truncate the lock link target");
        let victim2 = dir.join("victim2.txt");
        std::fs::write(&victim2, "keep me too").unwrap();
        std::os::unix::fs::symlink(&victim2, beside(&config, ".open")).unwrap();
        assert!(claim(&config).is_none(), "second launch asks the running copy");
        assert_eq!(std::fs::read_to_string(&victim2).unwrap(), "keep me too",
            "signalling must not write the nonce through the link");
        assert!(running.open_requested(), "the request still lands");
        assert!(!beside(&config, ".open").symlink_metadata().unwrap().file_type().is_symlink(),
            "the link itself is replaced by the request file");
        let _ = std::fs::remove_dir_all(&dir);
    }

}
