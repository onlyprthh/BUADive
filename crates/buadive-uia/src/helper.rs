//! Dive 3 Phase 1 out-of-process Windows UIA helper supervised by a Win32 Job Object
//! (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) with a strict 1.5s timeout (inspired by DeskDive).
//!
//! A hung third-party COM/UIA provider can never freeze the Dynamic Notch, global hotkeys,
//! or `Esc` emergency stop — and closing BUA Dive guarantees zero orphaned helper processes.

use crate::engine::UiaEngine;
use crate::types::UiSnapshot;
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader, Read, Write};
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;
#[cfg(windows)]
use windows::Win32::Foundation::{CloseHandle, HANDLE};

pub const UIA_HELPER_TIMEOUT: Duration = Duration::from_millis(1500);
/// One protocol line, bounded both directions: an unbounded
/// `read_line` let a wedged/compromised peer grow memory without
/// limit before the timeout ever fired. A capped snapshot
/// (<=512 nodes, capped fields) serialises far below this.
const MAX_HELPER_LINE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_HELPER_REQUEST_BYTES: u64 = 64 * 1024;

/// Read one newline-terminated line with a hard byte bound.
/// `Err` on an over-long line: the stream is desynchronised and
/// the caller must kill the peer, never parse a truncated prefix.
fn read_bounded_line(reader: &mut impl BufRead, max_bytes: u64) -> std::io::Result<Option<String>> {
    let mut line = String::new();
    let read = reader.by_ref().take(max_bytes + 1).read_line(&mut line)?;
    if read == 0 {
        return Ok(None);
    }
    if line.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("helper protocol line exceeds {max_bytes} bytes"),
        ));
    }
    Ok(Some(line))
}
#[cfg(windows)]
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
#[cfg(windows)]
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct IoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: IoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateJobObjectW(lp_job_attributes: *const core::ffi::c_void, lp_name: *const u16)
        -> HANDLE;
    fn SetInformationJobObject(
        h_job: HANDLE,
        job_object_information_class: u32,
        lp_job_object_information: *const core::ffi::c_void,
        cb_job_object_information_length: u32,
    ) -> i32;
    fn AssignProcessToJobObject(h_job: HANDLE, h_process: HANDLE) -> i32;
}

/// RAII process supervisor (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` on Windows; Drop kills child on macOS).
#[cfg(windows)]
pub struct KillOnCloseJob {
    handle: HANDLE,
}

#[cfg(not(windows))]
pub struct KillOnCloseJob;

#[cfg(windows)]
unsafe impl Send for KillOnCloseJob {}
#[cfg(windows)]
unsafe impl Sync for KillOnCloseJob {}

#[cfg(not(windows))]
impl KillOnCloseJob {
    pub fn new() -> Result<Self> {
        Ok(Self)
    }
    pub fn assign_child(&self, _child: &Child) -> Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
impl KillOnCloseJob {
    pub fn new() -> Result<Self> {
        let handle = unsafe { CreateJobObjectW(core::ptr::null(), core::ptr::null()) };
        if handle.is_invalid() || handle.0.is_null() {
            return Err(anyhow!("CreateJobObjectW failed"));
        }
        let mut info = JobObjectExtendedLimitInformation::default();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &info as *const _ as *const core::ffi::c_void,
                core::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Err(anyhow!("SetInformationJobObject(KILL_ON_JOB_CLOSE) failed"));
        }
        Ok(Self { handle })
    }

    pub fn assign_child(&self, child: &Child) -> Result<()> {
        let raw = HANDLE(child.as_raw_handle());
        let ok = unsafe { AssignProcessToJobObject(self.handle, raw) };
        if ok == 0 {
            return Err(anyhow!("AssignProcessToJobObject failed"));
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for KillOnCloseJob {
    fn drop(&mut self) {
        if !self.handle.is_invalid() && !self.handle.0.is_null() {
            unsafe {
                let _ = CloseHandle(self.handle);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum HelperRequest {
    Ping,
    SnapshotForeground { max_nodes: usize },
    SnapshotWindow { hwnd: isize, max_nodes: usize },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum HelperResponse {
    Pong,
    Snapshot { snapshot: UiSnapshot },
    Error { message: String },
}

/// Entrypoint executed inside `buadive uia-helper`: reads newline-delimited `HelperRequest`
/// JSON from stdin, performs isolated UIA snapshot, and writes `HelperResponse` JSON to stdout.
pub async fn run_uia_helper_stdio() -> Result<()> {
    let engine = UiaEngine::start()?;
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    let mut stdin = stdin.lock();
    loop {
        let Some(line) = read_bounded_line(&mut stdin, MAX_HELPER_REQUEST_BYTES)? else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<HelperRequest>(trimmed) {
            Ok(HelperRequest::Ping) => HelperResponse::Pong,
            Ok(HelperRequest::SnapshotForeground { max_nodes }) => {
                match engine.snapshot_foreground(max_nodes).await {
                    Ok(snapshot) => HelperResponse::Snapshot { snapshot },
                    Err(e) => HelperResponse::Error {
                        message: format!("{e:#}"),
                    },
                }
            }
            Ok(HelperRequest::SnapshotWindow { hwnd, max_nodes }) => {
                match engine.snapshot_window(hwnd, max_nodes).await {
                    Ok(snapshot) => HelperResponse::Snapshot { snapshot },
                    Err(e) => HelperResponse::Error {
                        message: format!("{e:#}"),
                    },
                }
            }
            Err(e) => HelperResponse::Error {
                message: format!("invalid helper request: {e}"),
            },
        };
        writeln!(stdout, "{}", serde_json::to_string(&resp)?)?;
        stdout.flush()?;
    }
    Ok(())
}

/// Parent-side supervisor managing a single Job-Object-bound `buadive uia-helper` child.
///
/// The request deadline is real, not decorative: a hung helper (the
/// exact failure this process boundary exists for) used to block
/// `read_line` forever, freezing the caller the timeout was meant to
/// protect. Replies are read on a side thread; on timeout the child
/// is killed and the helper is dead — a late reply can never be
/// mistaken for the next request's answer.
pub struct SupervisedUiaHelper {
    job: KillOnCloseJob,
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<std::io::Result<String>>,
    dead: bool,
}

impl SupervisedUiaHelper {
    pub fn spawn(exe: &std::path::Path) -> Result<Self> {
        let job = KillOnCloseJob::new()?;
        let mut cmd = Command::new(exe);
        cmd.arg("uia-helper")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to spawn UIA helper {}", exe.display()))?;
        // No silent orphan guarantee: if the job cannot own the child,
        // kill it rather than claim kill-on-close protection we lack.
        if let Err(e) = job.assign_child(&child) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(e.context("UIA helper could not be bound to its kill-on-close job"));
        }
        let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => (stdin, stdout),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(anyhow!("Missing helper stdio pipes"));
            }
        };
        // Bounded: a spewing helper must not grow an unbounded
        // queue of up-to-8MiB lines in the reader thread while the
        // caller is between requests. Capacity 1 + the line the
        // reader is holding bounds it; the reader blocks on send
        // until the next request reads or the helper is dropped.
        let (tx, replies) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("buadive-uia-helper-reader".into())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_bounded_line(&mut reader, MAX_HELPER_LINE_BYTES) {
                        Ok(None) => break,
                        Ok(Some(line)) => {
                            if tx.send(Ok(line)).is_err() {
                                break;
                            }
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                            break;
                        }
                    }
                }
            })
            .context("Failed to spawn UIA helper reader thread")?;
        Ok(Self { job, child, stdin, replies, dead: false })
    }

    pub fn request(&mut self, req: &HelperRequest) -> Result<HelperResponse> {
        self.request_within(req, UIA_HELPER_TIMEOUT)
    }

    fn request_within(&mut self, req: &HelperRequest, limit: Duration) -> Result<HelperResponse> {
        let _ = &self.job;
        if self.dead {
            return Err(anyhow!("UIA helper is dead (killed after a timeout); respawn it"));
        }
        // A failed write/flush leaves the request half-delivered:
        // the helper may still answer it, and that late reply
        // would be served as the next request's answer. Kill.
        if let Err(e) = writeln!(self.stdin, "{}", serde_json::to_string(req)?)
            .and_then(|()| self.stdin.flush())
        {
            self.kill();
            return Err(e).context("UIA helper stdin failed; helper killed");
        }
        match self.replies.recv_timeout(limit) {
            Ok(Ok(line)) => match serde_json::from_str(line.trim()) {
                Ok(resp) if response_matches(req, &resp) => Ok(resp),
                Ok(_) => {
                    // A Pong answering a snapshot request (or vice
                    // versa) means the stream is desynchronised:
                    // this reply belongs to another request, and
                    // the real one is still queued behind it.
                    self.kill();
                    Err(anyhow!(
                        "UIA helper reply does not match the request; helper killed"
                    ))
                }
                Err(e) => {
                    // One stray log line desynchronises the whole
                    // stream: the real reply is still queued and
                    // must never answer the next request.
                    self.kill();
                    Err(e).context("Malformed UIA helper JSON response; helper killed")
                }
            },
            Ok(Err(e)) => {
                self.kill();
                Err(e).context("UIA helper stdout failed")
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.kill();
                Err(anyhow!(
                    "UIA helper timed out after {}ms and was killed",
                    limit.as_millis()
                ))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.kill();
                Err(anyhow!("UIA helper closed stdout unexpectedly"))
            }
        }
    }

    fn kill(&mut self) {
        self.dead = true;
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn response_matches(req: &HelperRequest, resp: &HelperResponse) -> bool {
    match (req, resp) {
        (HelperRequest::Ping, HelperResponse::Pong) => true,
        (HelperRequest::SnapshotForeground { .. }, HelperResponse::Snapshot { .. }) => true,
        (HelperRequest::SnapshotWindow { .. }, HelperResponse::Snapshot { .. }) => true,
        // An error reply is valid for any request.
        (_, HelperResponse::Error { .. }) => true,
        _ => false,
    }
}

impl Drop for SupervisedUiaHelper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_kill_on_close_job_object_and_roundtrips_helper_protocol() {
        let job = KillOnCloseJob::new().expect("Win32 KillOnCloseJob should initialize");
        drop(job);

        let req = HelperRequest::SnapshotForeground { max_nodes: 90 };
        let raw = serde_json::to_string(&req).unwrap();
        let parsed: HelperRequest = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, req);

        let resp = HelperResponse::Pong;
        let raw_r = serde_json::to_string(&resp).unwrap();
        assert!(raw_r.contains("\"pong\""));
    }

    #[test]
    fn helper_protocol_lines_are_bounded() {
        let mut ok = std::io::Cursor::new(b"{\"op\":\"ping\"}\n".to_vec());
        assert_eq!(
            read_bounded_line(&mut ok, MAX_HELPER_REQUEST_BYTES).unwrap().unwrap().trim(),
            "{\"op\":\"ping\"}"
        );
        let mut huge = std::io::Cursor::new(vec![b'x'; (MAX_HELPER_REQUEST_BYTES + 10) as usize]);
        assert!(read_bounded_line(&mut huge, MAX_HELPER_REQUEST_BYTES).is_err());
        let mut empty = std::io::Cursor::new(Vec::new());
        assert!(read_bounded_line(&mut empty, 16).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn hung_helper_times_out_is_killed_and_stays_dead() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("buadive-helper-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("hung-helper.sh");
        std::fs::write(&script, "#!/bin/sh\n# never replies\nsleep 30\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut helper = SupervisedUiaHelper::spawn(&script).unwrap();
        let err = helper
            .request_within(&HelperRequest::Ping, Duration::from_millis(120))
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        // A late reply must never answer the next request: it stays dead.
        let err = helper
            .request_within(&HelperRequest::Ping, Duration::from_millis(120))
            .unwrap_err();
        assert!(err.to_string().contains("dead"), "{err}");
        drop(helper);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn helper_reply_must_match_the_request_kind() {
        assert!(response_matches(&HelperRequest::Ping, &HelperResponse::Pong));
        assert!(!response_matches(
            &HelperRequest::SnapshotForeground { max_nodes: 10 },
            &HelperResponse::Pong
        ));
        assert!(response_matches(
            &HelperRequest::Ping,
            &HelperResponse::Error { message: "x".into() }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn malformed_helper_reply_desyncs_and_stays_dead() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("buadive-helper-garbage-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("garbage-helper.sh");
        // A stray log line before the real reply: the stream is
        // desynchronised, so the queued Pong must never be served
        // as the *next* request's answer.
        std::fs::write(
            &script,
            "#!/bin/sh\nread line\necho 'startup log, not protocol'\necho '{\"status\":\"pong\"}'\nread line\necho '{\"status\":\"pong\"}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut helper = SupervisedUiaHelper::spawn(&script).unwrap();
        assert!(helper.request_within(&HelperRequest::Ping, Duration::from_secs(2)).is_err());
        let err = helper
            .request_within(&HelperRequest::Ping, Duration::from_secs(2))
            .unwrap_err();
        assert!(err.to_string().contains("dead"), "{err}");
        drop(helper);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
