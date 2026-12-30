use crate::discovery::{account_env, command_for_provider, resolve_executable, spawn_cli_command};
use crate::types::{TurnDelta, TurnRequest, TurnResponse};
use anyhow::{anyhow, Context, Result};
use buadive_core::{ProviderKind, ReasoningEffort};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::{mpsc, oneshot, Mutex, Notify};

#[derive(Debug, Clone)]
struct StandbySession {
    system_prompt: String,
    session_id: String,
    model: String,
    effort: ReasoningEffort,
}

/// Dedicated stdin writer task. Every JSON-RPC line is enqueued
/// whole and written to completion by this one task, so dropping a
/// request future (deadline, compaction yield, caller cancel) can
/// never cancel a `write_all` mid-line and corrupt the stream with
/// a partial JSON object the next message gets appended to. It also
/// removes the stdin lock from the turn path entirely.
#[derive(Clone)]
struct LineWriter {
    tx: mpsc::UnboundedSender<String>,
}

impl LineWriter {
    fn spawn(mut write: impl AsyncWrite + Unpin + Send + 'static) -> Self {
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if write.write_all(line.as_bytes()).await.is_err()
                    || write.flush().await.is_err()
                {
                    break;
                }
            }
        });
        Self { tx }
    }

    fn send_line(&self, line: String) -> Result<()> {
        self.tx
            .send(line)
            .map_err(|_| anyhow!("ACP process stdin is closed"))
    }
}

/// One ACP stdout line cap: session/update chunks and session/new
/// replies are far below this; beyond it the line is discarded
/// (its request times out) instead of buffering without bound.
const MAX_ACP_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Removes a session's stream entry on drop: a turn/sidecar future
/// dropped by its caller (deadline, yield, cancel) must not leak
/// the entry or keep its collector task forwarding deltas for a
/// turn nobody is waiting on. Explicit removal before awaiting the
/// collector makes the guard's drop a no-op on the normal path.
struct StreamGuard {
    streams: Arc<std::sync::Mutex<HashMap<String, mpsc::UnboundedSender<TurnDelta>>>>,
    session_id: String,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.streams.lock().unwrap().remove(&self.session_id);
    }
}

/// Persistent warm JSON-RPC 2.0 ACP client (e.g. `agy acp`, `opencode acp`, `cursor-agent acp`).
/// Keeps the child process, auth, AND a pre-configured standby session warm for 0ms first-turn setup!
pub struct WarmAcpClient {
    kind: ProviderKind,
    cwd: PathBuf,
    stdin: LineWriter,
    // std mutexes, never held across an await: cleanup on future drop
    // (compaction yield, caller cancel) must be synchronous or the
    // pending/stream entries leak until the server happens to reply.
    pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    session_streams:
        Arc<std::sync::Mutex<HashMap<String, mpsc::UnboundedSender<TurnDelta>>>>,
    next_id: AtomicU64,
    /// Tracks the JSON-RPC request ID of an in-flight `session/prompt` (0 = none).
    /// Cleared by the stdout reader thread when its response arrives — even if the caller dropped
    /// the turn future on user cancel/steer — so the next prompt never collides with a cancelling turn.
    inflight_prompt_id: Arc<AtomicU64>,
    prompt_done_notify: Arc<Notify>,
    /// Woken when a live prompt starts, a newer compaction supersedes
    /// an older one, or compaction is cancelled — everything a running
    /// compaction sidecar must yield/abort for, immediately.
    sidecar_wake: Arc<Notify>,
    /// Single-flight claim for compaction on this client (one client
    /// per account+kind, so this is the scope lock).
    compaction_lock: Mutex<()>,
    /// Latest-wins compaction generation (see BYOK scope state).
    compaction_generation: AtomicU64,
    /// Bumped by `cancel_active_turn`/`shutdown`: a user cancel/steer
    /// or disconnect kills deferred/running compaction too, instead
    /// of it starting the moment the cancelled turn clears.
    compaction_cancel_generation: AtomicU64,
    child: Arc<Mutex<Option<Child>>>,
    active_session_id: Arc<Mutex<Option<String>>>,
    standby_session: Arc<Mutex<Option<StandbySession>>>,
    current_model: Arc<Mutex<String>>,
    current_effort: Arc<Mutex<ReasoningEffort>>,
    supports_sys_prompt_append: bool,
}

impl WarmAcpClient {
    pub async fn connect(kind: ProviderKind, account: Option<uuid::Uuid>) -> Result<Self> {
        let cmd_name = command_for_provider(&kind);
        let exe = resolve_executable(cmd_name)
            .ok_or_else(|| anyhow!("CLI '{}' not found in PATH", cmd_name))?;
        let cwd = std::env::temp_dir().join("buadive-acp-cwd");
        let _ = std::fs::create_dir_all(&cwd);

        let mut cmd = spawn_cli_command(&exe, &["acp"]);
        cmd.current_dir(&cwd)
            .env_clear()
            .envs(account_env(&kind, account)?)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn {} acp", exe.display()))?;
        let stdin = LineWriter::spawn(child.stdin.take().unwrap());
        let stdout = child.stdout.take().unwrap();

        let pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(std::sync::Mutex::new(HashMap::new()));
        let session_streams: Arc<
            std::sync::Mutex<HashMap<String, mpsc::UnboundedSender<TurnDelta>>>,
        > = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let inflight_prompt_id = Arc::new(AtomicU64::new(0));
        let prompt_done_notify = Arc::new(Notify::new());
        let active_session_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        Self::spawn_reader(
            stdout,
            Arc::clone(&pending),
            Arc::clone(&session_streams),
            Arc::clone(&active_session_id),
            stdin.clone(),
            Arc::clone(&inflight_prompt_id),
            Arc::clone(&prompt_done_notify),
        );

        let mut client = Self {
            kind: kind.clone(),
            cwd,
            stdin,
            pending,
            session_streams,
            next_id: AtomicU64::new(1),
            inflight_prompt_id,
            prompt_done_notify,
            sidecar_wake: Arc::new(Notify::new()),
            compaction_lock: Mutex::new(()),
            compaction_generation: AtomicU64::new(0),
            compaction_cancel_generation: AtomicU64::new(0),
            child: Arc::new(Mutex::new(Some(child))),
            active_session_id,
            standby_session: Arc::new(Mutex::new(None)),
            current_model: Arc::new(Mutex::new(String::new())),
            current_effort: Arc::new(Mutex::new(ReasoningEffort::Low)),
            supports_sys_prompt_append: false,
        };

        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false } },
                    "clientInfo": { "name": "BUADive-Computer", "title": "BUADive-Computer", "version": "0.1.0" }
                }),
                Duration::from_secs(15),
            )
            .await?;

        client.supports_sys_prompt_append = init
            .pointer("/agentCapabilities/_meta/antigravity/systemPrompt/append")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if matches!(kind, ProviderKind::Antigravity) {
            client
                .request(
                    "authenticate",
                    json!({ "methodId": "oauth-personal" }),
                    Duration::from_secs(15),
                )
                .await
                .context("Antigravity ACP authenticate failed — run `agy login`")?;
        }

        Ok(client)
    }

    /// Background stdout reader dispatching JSON-RPC responses,
    /// per-session streaming `session/update` notifications, and
    /// rejecting unsolicited native tool permissions.
    fn spawn_reader(
        stdout: impl tokio::io::AsyncRead + Unpin + Send + 'static,
        pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
        session_streams: Arc<
            std::sync::Mutex<HashMap<String, mpsc::UnboundedSender<TurnDelta>>>,
        >,
        active_session_id: Arc<Mutex<Option<String>>>,
        stdin: LineWriter,
        inflight_prompt_id: Arc<AtomicU64>,
        prompt_done_notify: Arc<Notify>,
    ) {
        // Background stdout reader dispatching JSON-RPC responses, per-session streaming
        // `session/update` notifications, and rejecting unsolicited native tool permissions.
        tokio::spawn(async move {
            // Bounded line assembly: `Lines` buffers a line without
            // limit and errors the whole reader on invalid UTF-8,
            // failing every waiter. Here an oversized line is
            // discarded up to its newline and malformed bytes are
            // lossy-decoded, so one bad line cannot kill the client.
            let mut reader = BufReader::new(stdout);
            let mut partial: Vec<u8> = Vec::new();
            let mut discarding = false;
            'read: loop {
                let mut lines: Vec<String> = Vec::new();
                let mut eof = false;
                match reader.fill_buf().await {
                    Ok(buf) if !buf.is_empty() => {
                        let segment = buf.to_vec();
                        reader.consume(segment.len());
                        let mut start = 0;
                        while let Some(pos) =
                            segment[start..].iter().position(|&b| b == b'\n')
                        {
                            let end = start + pos;
                            if discarding {
                                discarding = false;
                            } else if partial.len() + (end - start) > MAX_ACP_LINE_BYTES {
                                partial.clear();
                            } else {
                                partial.extend_from_slice(&segment[start..end]);
                                lines.push(
                                    String::from_utf8_lossy(&partial).into_owned(),
                                );
                                partial.clear();
                            }
                            start = end + 1;
                        }
                        if start < segment.len() && !discarding {
                            if partial.len() + (segment.len() - start)
                                > MAX_ACP_LINE_BYTES
                            {
                                partial.clear();
                                discarding = true;
                            } else {
                                partial.extend_from_slice(&segment[start..]);
                            }
                        }
                    }
                    _ => {
                        eof = true;
                        if !partial.is_empty() && !discarding {
                            lines.push(
                                String::from_utf8_lossy(&partial).into_owned(),
                            );
                            partial.clear();
                        }
                    }
                }
                for line in lines {
                let trimmed = line.trim();
                if !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                // Server -> client RPC request (e.g. session/request_permission): deny cleanly so agy never runs shell/file tools itself!
                if let (Some(req_id), Some(method)) = (msg.get("id"), msg.get("method").and_then(|m| m.as_str())) {
                    if method == "session/request_permission" {
                        let reject_option = msg
                            .pointer("/params/options")
                            .and_then(|o| o.as_array())
                            .and_then(|arr| {
                                arr.iter()
                                    .find(|opt| {
                                        opt.get("kind").and_then(|k| k.as_str()) == Some("reject_once")
                                    })
                                    .and_then(|opt| opt.get("optionId").and_then(|v| v.as_str()))
                            });
                        let result = if let Some(opt_id) = reject_option {
                            json!({ "outcome": { "outcome": "selected", "optionId": opt_id } })
                        } else {
                            json!({ "outcome": { "outcome": "cancelled" } })
                        };
                        let resp = json!({ "jsonrpc": "2.0", "id": req_id, "result": result });
                        let _ = stdin.send_line(format!("{resp}\n"));
                    }
                    continue;
                }

                // Response to our request
                if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
                    if inflight_prompt_id
                        .compare_exchange(id, 0, Ordering::SeqCst, Ordering::SeqCst)
                        .is_ok()
                    {
                        prompt_done_notify.notify_waiters();
                    }
                    if let Some(tx) = pending.lock().unwrap().remove(&id) {
                        if let Some(err) = msg.get("error") {
                            let emsg = err
                                .get("message")
                                .and_then(|m| m.as_str())
                                .unwrap_or("ACP error");
                            let err_name = err
                                .pointer("/data/errorName")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            let full = if err_name.is_empty() {
                                emsg.to_string()
                            } else {
                                format!("{emsg} [{err_name}]")
                            };
                            let _ = tx.send(Err(anyhow!("{}", full)));
                        } else {
                            let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                    continue;
                }

                // Notification: session/update (routed strictly by `params.sessionId` so a concurrent
                // background pre-compaction sidecar session NEVER mixes chunks into the main session!)
                if msg.get("method").and_then(|m| m.as_str()) == Some("session/update") {
                    let update = msg
                        .pointer("/params/update")
                        .or_else(|| msg.get("params"));
                    let msg_sid = msg
                        .pointer("/params/sessionId")
                        .or_else(|| msg.pointer("/params/update/sessionId"))
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    if let Some(upd) = update {
                        let kind = upd
                            .get("sessionUpdate")
                            .or_else(|| upd.get("type"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let text = upd
                            .pointer("/content/text")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if !text.is_empty() {
                            let target_sid = match msg_sid {
                                Some(s) => Some(s),
                                None => active_session_id.lock().await.clone(),
                            };
                            if let Some(sid) = target_sid {
                                let tx = session_streams.lock().unwrap().get(&sid).cloned();
                                if let Some(tx) = tx {
                                    if kind == "agent_thought_chunk" {
                                        let _ = tx.send(TurnDelta::Thought(text.to_string()));
                                    } else if kind == "agent_message_chunk" {
                                        let _ = tx.send(TurnDelta::Text(text.to_string()));
                                    }
                                }
                            }
                        }
                    }
                }
                }
                if eof {
                    break 'read;
                }
            }

            // Fail any remaining waiters if child exited
            inflight_prompt_id.store(0, Ordering::SeqCst);
            prompt_done_notify.notify_waiters();
            let mut guard = pending.lock().unwrap();
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(anyhow!("ACP process exited")));
            }
        });

    }

    pub async fn is_alive(&self) -> bool {
        let mut guard = self.child.lock().await;
        if let Some(child) = guard.as_mut() {
            matches!(child.try_wait(), Ok(None))
        } else {
            false
        }
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        self.request_inner(method, params, timeout, method == "session/prompt")
            .await
    }

    async fn request_inner(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        track_as_active_prompt: bool,
    ) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let is_prompt = track_as_active_prompt;
        if is_prompt {
            self.inflight_prompt_id.store(id, Ordering::SeqCst);
        }
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        // Dropping this future (compaction yield, caller cancel) must
        // not leak the pending entry until the server replies.
        struct PendingGuard {
            pending: Arc<std::sync::Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
            id: u64,
        }
        impl Drop for PendingGuard {
            fn drop(&mut self) {
                self.pending.lock().unwrap().remove(&self.id);
            }
        }
        let _pending_guard = PendingGuard { pending: Arc::clone(&self.pending), id };
        if is_prompt {
            // A live turn just claimed this account+kind's quota pool:
            // wake any running compaction sidecar so it yields now,
            // not at its next poll. The live turn itself never waits.
            self.sidecar_wake.notify_waiters();
        }

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        if let Err(e) = self.stdin.send_line(format!("{payload}\n")) {
            if is_prompt {
                let _ = self.inflight_prompt_id.compare_exchange(id, 0, Ordering::SeqCst, Ordering::SeqCst);
                self.prompt_done_notify.notify_waiters();
            }
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(anyhow!("ACP waiter dropped for {}", method)),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                if method == "session/prompt" && !is_prompt {
                    // Sidecar prompt timed out: cancel it server-side
                    // or it keeps spending the quota pool unseen.
                    if let Some(sid) = params.get("sessionId").and_then(|v| v.as_str()) {
                        let _ = self.notify("session/cancel", json!({ "sessionId": sid }));
                    }
                }
                if is_prompt {
                    // Inform the server to cancel the timed-out prompt, and if it hung, tear down
                    // the wedged child process so ProviderEngine auto-reconnects cleanly on retry.
                    if let Some(sid) = self.active_session_id.lock().await.clone() {
                        let _ = self.notify("session/cancel", json!({ "sessionId": sid }));
                    }
                    self.inflight_prompt_id.store(0, Ordering::SeqCst);
                    self.prompt_done_notify.notify_waiters();
                    self.shutdown().await;
                }
                Err(anyhow!("ACP request '{}' timed out after {:?}", method, timeout))
            }
        }
    }

    pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        self.stdin.send_line(format!("{payload}\n"))
    }

    pub async fn cancel_active_turn(&self) {
        // User cancel/steer also kills deferred/running compaction:
        // its summary is intent-stale and it must not start the
        // moment the cancelled turn clears, competing with the
        // redirected turn.
        self.compaction_cancel_generation
            .fetch_add(1, Ordering::SeqCst);
        self.sidecar_wake.notify_waiters();
        // Detach active session immediately (<1ms) and fire `session/cancel` asynchronously so
        // mid-way Stop or voice redirect never stalls 800-1300ms waiting on the cancelled turn.
        // Trailing chunks for the detached sessionId are dropped by `session_streams`, and the
        // next turn seamlessly pops the pre-warmed `standby_session` in 0ms!
        let prev_sid = self.active_session_id.lock().await.take();
        self.inflight_prompt_id.store(0, Ordering::SeqCst);
        self.prompt_done_notify.notify_waiters();
        if let Some(session_id) = prev_sid {
            self.session_streams.lock().unwrap().remove(&session_id);
            let payload = json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": { "sessionId": session_id }
            });
            let _ = self.stdin.send_line(format!("{payload}\n"));
        }
    }

    async fn wait_for_inflight_drain(&self, max_wait: Duration) -> bool {
        let deadline = Instant::now() + max_wait;
        while self.inflight_prompt_id.load(Ordering::SeqCst) != 0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let notified = self.prompt_done_notify.notified();
            tokio::pin!(notified);
            // Register BEFORE re-checking: an unregistered `notified()`
            // misses a notify landing before its first poll, and the
            // drain then sleeps the whole `max_wait` for nothing.
            let _ = notified.as_mut().enable();
            if self.inflight_prompt_id.load(Ordering::SeqCst) == 0 {
                return true;
            }
            if tokio::time::timeout(rem, &mut notified).await.is_err() {
                return self.inflight_prompt_id.load(Ordering::SeqCst) == 0;
            }
        }
        true
    }

    /// Pre-creates and configures a fresh ACP session while idle so the next voice/text command
    /// skips `session/new` + `session/set_model` + `set_config_option` (~1.2s saved per task!).
    pub async fn prewarm_session(
        &self,
        model: &str,
        effort: ReasoningEffort,
        system_prompt: &str,
    ) -> Result<()> {
        let inferred = infer_effort_from_model(model).unwrap_or(effort);
        if let Some(ref existing) = *self.standby_session.lock().await {
            if existing.model == model && existing.effort == inferred && existing.system_prompt == system_prompt {
                return Ok(());
            }
        }
        let (sid, _) = self
            .create_configured_session(model, effort, system_prompt, false)
            .await?;
        *self.standby_session.lock().await = Some(StandbySession {
            system_prompt: system_prompt.to_owned(),
            session_id: sid,
            model: model.to_string(),
            effort: inferred,
        });
        Ok(())
    }

    async fn create_configured_session(
        &self,
        model: &str,
        effort: ReasoningEffort,
        system_prompt: &str,
        update_active_state: bool,
    ) -> Result<(String, Value)> {
        let mut params = json!({
            "cwd": self.cwd.to_string_lossy(),
            "mcpServers": []
        });
        if matches!(self.kind, ProviderKind::Antigravity)
            && self.supports_sys_prompt_append
            && !system_prompt.is_empty()
        {
            params["_meta"] = json!({
                "antigravity": {
                    "systemPrompt": {
                        "append": system_prompt
                    }
                }
            });
        }

        let sess = self
            .request("session/new", params, Duration::from_secs(20))
            .await?;
        let sid = sess
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("ACP session/new returned no sessionId"))?
            .to_string();

        self.apply_model_and_effort(&sid, model, effort, &sess, update_active_state)
            .await?;
        Ok((sid, sess))
    }

    /// Compaction sidecar, lowest priority on this client (one client
    /// per account+kind = one quota pool): it defers its start while
    /// a live prompt is in flight, YIELDS mid-run the moment a live
    /// prompt starts (aborting its own session server-side via
    /// `session/cancel`, cleaning its stream/pending entries, and
    /// retrying in the next idle gap), is single-flight with
    /// latest-wins supersede (a fresher rollover snapshot drops a
    /// stale compaction instead of queueing behind it), and dies on
    /// user cancel/disconnect. The live turn never waits on it: it
    /// only bumps an atomic and notifies. `Ok(None)` on deadline
    /// expiry or supersede — compaction dropped rather than run stale.
    pub async fn run_sidecar_prompt_deferred(
        &self,
        model: &str,
        effort: ReasoningEffort,
        system_prompt: &str,
        prompt: &str,
    ) -> Result<Option<String>> {
        self.run_sidecar_prompt_deferred_within(
            model, effort, system_prompt, prompt, Duration::from_secs(180),
        )
        .await
    }

    async fn run_sidecar_prompt_deferred_within(
        &self,
        model: &str,
        effort: ReasoningEffort,
        system_prompt: &str,
        prompt: &str,
        total_deadline: Duration,
    ) -> Result<Option<String>> {
        let cancel_baseline = self.compaction_cancel_generation.load(Ordering::SeqCst);
        let my_generation = self.compaction_generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.sidecar_wake.notify_waiters();
        let cancelled = || {
            self.compaction_cancel_generation.load(Ordering::SeqCst) != cancel_baseline
        };
        let superseded = || self.compaction_generation.load(Ordering::SeqCst) != my_generation;
        let deadline = Instant::now() + total_deadline;

        // Single-flight claim, bounded by deadline/cancel/supersede.
        let _claim = loop {
            if cancelled() {
                return Err(anyhow!("compaction cancelled"));
            }
            if superseded() {
                return Ok(None);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let wake = self.sidecar_wake.notified();
            tokio::pin!(wake);
            let _ = wake.as_mut().enable();
            tokio::select! {
                biased;
                guard = self.compaction_lock.lock() => break guard,
                _ = &mut wake => continue,
                _ = tokio::time::sleep(remaining) => return Ok(None),
            }
        };

        loop {
            // Wait for an idle gap.
            while self.inflight_prompt_id.load(Ordering::SeqCst) != 0 {
                if cancelled() {
                    return Err(anyhow!("compaction cancelled"));
                }
                if superseded() {
                    return Ok(None);
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Ok(None);
                };
                let wake = self.sidecar_wake.notified();
                tokio::pin!(wake);
                let _ = wake.as_mut().enable();
                tokio::select! {
                    biased;
                    _ = &mut wake => {}
                    _ = self.wait_for_inflight_drain(remaining.min(Duration::from_secs(5))) => {}
                    _ = tokio::time::sleep(remaining) => return Ok(None),
                }
            }
            if cancelled() {
                return Err(anyhow!("compaction cancelled"));
            }
            if superseded() {
                return Ok(None);
            }
            if deadline.checked_duration_since(Instant::now()).is_none() {
                return Ok(None);
            }

            // One attempt, racing live-prompt start / cancel /
            // supersede. Setup (session/new + model) is inside the
            // race too: a live turn starting then still wins.
            let sid_slot: Arc<std::sync::Mutex<Option<String>>> =
                Arc::new(std::sync::Mutex::new(None));
            let work = self.run_sidecar_prompt(model, effort, system_prompt, prompt, &sid_slot);
            tokio::pin!(work);
            // The total deadline bounds the attempt too, not just
            // the waits around it: an attempt starting near the
            // deadline must not run its full request timeout past it.
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or(Duration::ZERO);
            let deadline_sleep = tokio::time::sleep(remaining);
            tokio::pin!(deadline_sleep);
            enum Attempt {
                Yielded,
                Deadline,
                Done(Result<String>),
            }
            let attempt = loop {
                let wake = self.sidecar_wake.notified();
                tokio::pin!(wake);
                let _ = wake.as_mut().enable();
                if cancelled() || superseded()
                    || self.inflight_prompt_id.load(Ordering::SeqCst) != 0
                {
                    break Attempt::Yielded;
                }
                tokio::select! {
                    biased;
                    _ = &mut wake => continue,
                    _ = &mut deadline_sleep => break Attempt::Deadline,
                    res = &mut work => break Attempt::Done(res),
                }
            };
            match attempt {
                Attempt::Done(res) => return res.map(Some),
                attempt @ (Attempt::Yielded | Attempt::Deadline) => {
                    let deadline_hit = matches!(attempt, Attempt::Deadline);
                    // Abort server-side so the yielded prompt stops
                    // spending the quota pool the live turn needs;
                    // dropping `work` already cleaned pending, and
                    // the stream entry goes here. The cancel is a
                    // queued line, so it never delays the live turn
                    // or the superseding compaction.
                    drop(work);
                    if let Some(sid) = sid_slot.lock().unwrap().take() {
                        self.session_streams.lock().unwrap().remove(&sid);
                        let payload = json!({
                            "jsonrpc": "2.0",
                            "method": "session/cancel",
                            "params": { "sessionId": sid }
                        });
                        let _ = self.stdin.send_line(format!("{payload}\n"));
                    }
                    if cancelled() {
                        return Err(anyhow!("compaction cancelled"));
                    }
                    if superseded() || deadline_hit {
                        return Ok(None);
                    }
                    // Yielded to a live turn: loop waits for the next
                    // idle gap and retries, until the total deadline.
                }
            }
        }
    }

    /// Runs an isolated sidecar prompt on a separate ACP `sessionId`
    /// over the same already-authenticated ACP process. Never touches
    /// `active_session_id`, `standby_session`, or `inflight_prompt_id`.
    /// `sid_slot` publishes the session id as soon as it exists so a
    /// yielding caller can cancel it server-side.
    pub async fn run_sidecar_prompt(
        &self,
        model: &str,
        effort: ReasoningEffort,
        system_prompt: &str,
        prompt: &str,
        sid_slot: &Arc<std::sync::Mutex<Option<String>>>,
    ) -> Result<String> {
        let (sid, _) = self
            .create_configured_session(model, effort, system_prompt, false)
            .await?;
        *sid_slot.lock().unwrap() = Some(sid.clone());
        let prompt_text = if !self.supports_sys_prompt_append && !system_prompt.is_empty() {
            format!("{}\n\n{}", system_prompt, prompt)
        } else {
            prompt.to_string()
        };

        let (local_tx, mut local_rx) = mpsc::unbounded_channel::<TurnDelta>();
        self.session_streams
            .lock()
            .unwrap()
            .insert(sid.clone(), local_tx);
        let _stream_guard = StreamGuard {
            streams: Arc::clone(&self.session_streams),
            session_id: sid.clone(),
        };

        let collector = tokio::spawn(async move {
            let mut text = String::new();
            while let Some(d) = local_rx.recv().await {
                if let TurnDelta::Text(t) = d {
                    text.push_str(&t);
                }
            }
            text
        });

        let turn_res = self
            .request_inner(
                "session/prompt",
                json!({
                    "sessionId": sid,
                    "prompt": [{ "type": "text", "text": prompt_text }]
                }),
                Duration::from_secs(20),
                false,
            )
            .await;

        self.session_streams.lock().unwrap().remove(&sid);
        let mut text = collector.await.unwrap_or_default();

        match turn_res {
            Ok(res_val) => {
                if let Some(err) = acp_stop_error(&res_val) {
                    return Err(err);
                }
                if text.trim().is_empty() {
                    if let Some(fallback) = res_val.get("text").and_then(|v| v.as_str()) {
                        text = fallback.to_string();
                    }
                }
                Ok(text.trim().to_string())
            }
            Err(e) => Err(e),
        }
    }

    pub async fn send_turn(
        &self,
        req: &TurnRequest,
        delta_tx: Option<mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<TurnResponse> {
        let started = Instant::now();
        // User cancel/shutdown bump this generation. The busy/
        // cancelling recovery below is for a PREVIOUS prompt's
        // cancellation blocking a new turn — without the latch it
        // also resurrected the very turn the user just cancelled
        // when the server answered its prompt with that error.
        let cancel_baseline = self.compaction_cancel_generation.load(Ordering::SeqCst);
        let cancelled = |client: &Self| {
            client.compaction_cancel_generation.load(Ordering::SeqCst) != cancel_baseline
        };

        // If a previous prompt is still cancelling on the active session, wait briefly for it to
        // drain. If it still hasn't settled, seamlessly rotate to a fresh/standby session instead
        // of hitting "the running prompt is being cancelled; wait for it to finish".
        let mut force_new_session = req.new_session;
        if !force_new_session && self.inflight_prompt_id.load(Ordering::SeqCst) != 0 {
            let drained = self.wait_for_inflight_drain(Duration::from_millis(850)).await;
            if !drained {
                tracing::info!("Previous ACP prompt still cancelling after 850ms; rotating to fresh session cleanly");
                force_new_session = true;
            }
        }

        let mut attempts = 0usize;
        loop {
            attempts += 1;
            let need_new = force_new_session || self.active_session_id.lock().await.is_none();
            let session_id = if need_new {
                let inferred = infer_effort_from_model(&req.model).unwrap_or(req.effort);
                let popped = {
                    let mut guard = self.standby_session.lock().await;
                    if guard
                        .as_ref()
                        .is_some_and(|st| st.model == req.model && st.effort == inferred && st.system_prompt == req.system_prompt)
                    {
                        guard.take().map(|st| st.session_id)
                    } else {
                        None
                    }
                };

                let sid = if let Some(ready_sid) = popped {
                    tracing::debug!("Using pre-warmed standby ACP session {} (0ms setup!)", ready_sid);
                    *self.current_model.lock().await =
                        canonical_model_state(&self.kind, &req.model);
                    *self.current_effort.lock().await = inferred;
                    ready_sid
                } else {
                    let (sid, _) = self
                        .create_configured_session(&req.model, req.effort, &req.system_prompt, true)
                        .await?;
                    sid
                };
                *self.active_session_id.lock().await = Some(sid.clone());
                sid
            } else {
                let sid = self.active_session_id.lock().await.clone().unwrap();
                // Compare in the same canonical form apply stores:
                // comparing the stored base family against the full
                // combined id (or inferred effort against the raw
                // request effort) re-applied model+effort every turn.
                let state_matches = session_state_matches(
                    &self.kind,
                    &self.current_model.lock().await,
                    *self.current_effort.lock().await,
                    &req.model,
                    req.effort,
                );
                if !state_matches {
                    self.apply_model_and_effort(&sid, &req.model, req.effort, &Value::Null, true)
                        .await?;
                }
                sid
            };

            let mut content_blocks = Vec::new();
            let prompt_text = if need_new && !self.supports_sys_prompt_append && !req.system_prompt.is_empty() {
                format!("{}\n\n{}", req.system_prompt, req.prompt)
            } else {
                req.prompt.clone()
            };
            content_blocks.push(json!({ "type": "text", "text": prompt_text }));

            for img in &req.images {
                content_blocks.push(json!({
                    "type": "image",
                    "mimeType": img.mime_type,
                    "data": img.base64_data
                }));
            }

            let (local_tx, mut local_rx) = mpsc::unbounded_channel::<TurnDelta>();
            self.session_streams
                .lock()
                .unwrap()
                .insert(session_id.clone(), local_tx);
            let _stream_guard = StreamGuard {
                streams: Arc::clone(&self.session_streams),
                session_id: session_id.clone(),
            };
            let delta_fwd = delta_tx.clone();

            let collector = tokio::spawn(async move {
                let mut text = String::new();
                let mut thoughts = String::new();
                while let Some(d) = local_rx.recv().await {
                    match &d {
                        TurnDelta::Thought(t) => thoughts.push_str(t),
                        TurnDelta::Text(t) => text.push_str(t),
                    }
                    if let Some(ref ext) = delta_fwd {
                        let _ = ext.send(d);
                    }
                }
                (text, thoughts)
            });

            let turn_res = self
                .request(
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": content_blocks
                    }),
                    if matches!(req.effort, ReasoningEffort::None | ReasoningEffort::Low)
                        && req.images.is_empty()
                    {
                        Duration::from_secs(22)
                    } else {
                        Duration::from_secs(45)
                    },
                )
                .await;

            // Close local stream for this session so collector finishes cleanly
            self.session_streams.lock().unwrap().remove(&session_id);
            let (mut text, thoughts) = collector.await.unwrap_or_default();

            match turn_res {
                Ok(res_val) => {
                    if cancelled(self) {
                        return Err(anyhow!("ACP turn cancelled"));
                    }
                    if let Some(err) = acp_stop_error(&res_val) {
                        return Err(err);
                    }
                    if text.trim().is_empty() {
                        if let Some(fallback) = res_val.get("text").and_then(|v| v.as_str()) {
                            text = fallback.to_string();
                        }
                    }
                    return Ok(TurnResponse {
                        raw_text: text,
                        thoughts,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    });
                }
                Err(_err) if cancelled(self) => {
                    return Err(anyhow!("ACP turn cancelled"));
                }
                Err(err) if attempts < 3 && is_session_busy_or_cancelling(&err) => {
                    tracing::warn!(
                        "ACP session busy/cancelling on attempt {} ({}); recovering cleanly",
                        attempts,
                        err
                    );
                    if attempts == 1 {
                        // First retry: briefly wait for cancellation to settle on same session
                        let drained = self.wait_for_inflight_drain(Duration::from_millis(350)).await;
                        if !drained {
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                    } else {
                        // Second retry: switch seamlessly to a fresh/standby ACP session
                        force_new_session = true;
                        self.inflight_prompt_id.store(0, Ordering::SeqCst);
                    }
                    continue;
                }
                Err(err) => {
                    if matches!(self.kind, ProviderKind::OpenCode) {
                        let low = format!("{err:#}").to_ascii_lowercase();
                        if low.contains("provider.free-limit") || low.contains("free usage limit") {
                            let chosen = if req.model.trim().is_empty() {
                                "opencode/big-pickle"
                            } else {
                                req.model.trim()
                            };
                            return Err(anyhow!(
                                "OpenCode free-tier model '{chosen}' hit its temporary free limit. Select one of your connected OpenCode models (e.g. opencode-go/* or your configured provider) in Settings → Model."
                            ));
                        }
                    }
                    return Err(err);
                }
            }
        }
    }

    async fn apply_model_and_effort(
        &self,
        session_id: &str,
        model: &str,
        effort: ReasoningEffort,
        sess_info: &Value,
        update_active_state: bool,
    ) -> Result<()> {
        let base_family = strip_effort_suffix(model);
        let inferred_effort = infer_effort_from_model(model).unwrap_or(effort);

        // Build candidate combined modelId when the caller passed a clean base model like "gemini-helium".
        // Antigravity variants only exist for low/medium/high/xhigh, so None maps to -low for the model ID.
        let has_explicit_suffix = infer_effort_from_model(model).is_some();
        let model_effort_str = if inferred_effort == ReasoningEffort::None {
            "low"
        } else {
            inferred_effort.as_str()
        };
        let combined_id = if !has_explicit_suffix
            && matches!(self.kind, ProviderKind::Antigravity)
            && !base_family.contains("orchestrator")
        {
            format!("{}-{}", base_family, model_effort_str)
        } else {
            model.to_string()
        };

        let current_model_in_sess = sess_info
            .pointer("/models/currentModelId")
            .and_then(|v| v.as_str())
            .or_else(|| {
                sess_info
                    .get("configOptions")
                    .and_then(|v| v.as_array())
                    .and_then(|arr| {
                        arr.iter().find_map(|opt| {
                            let cat = opt.get("category").and_then(|c| c.as_str()).unwrap_or("");
                            let id = opt.get("id").and_then(|c| c.as_str()).unwrap_or("");
                            if cat == "model" || id == "model" {
                                opt.get("currentValue").and_then(|c| c.as_str())
                            } else {
                                None
                            }
                        })
                    })
            })
            .unwrap_or("");

        if !model.is_empty() && model != "default" && current_model_in_sess != combined_id {
            if matches!(self.kind, ProviderKind::OpenCode) {
                // OpenCode ACP selects models strictly via `session/set_config_option("model", ...)`
                // (never `session/set_model`). Preserve exact model IDs (e.g. `opencode-go/gpt-6-luna`).
                let exact = self
                    .request(
                        "session/set_config_option",
                        json!({ "sessionId": session_id, "configId": "model", "value": model }),
                        Duration::from_secs(6),
                    )
                    .await;
                if exact.is_err() && base_family != model {
                    self.request(
                        "session/set_config_option",
                        json!({ "sessionId": session_id, "configId": "model", "value": base_family }),
                        Duration::from_secs(6),
                    )
                    .await
                    .map_err(|e| anyhow!("Model {model} unavailable in OpenCode. Choose a working model in Settings. {e}"))?;
                } else {
                    exact.map_err(|e| anyhow!("Model {model} unavailable in OpenCode. Choose a working model in Settings. {e}"))?;
                }
            } else {
                // Try combined variant modelId first (e.g. "gemini-helium-low" / "gemini-4-neon-medium")
                let direct = self
                    .request(
                        "session/set_model",
                        json!({ "sessionId": session_id, "modelId": combined_id }),
                        Duration::from_secs(8),
                    )
                    .await;

                // Fall back to base modelId or config option `model` (e.g. Orchestrator or newer ACP schemas)
                if direct.is_err() {
                    let base_direct = if combined_id != base_family {
                        self.request(
                            "session/set_model",
                            json!({ "sessionId": session_id, "modelId": base_family }),
                            Duration::from_secs(6),
                        )
                        .await
                    } else {
                        Err(anyhow!("skip"))
                    };
                    if base_direct.is_err() {
                        self.request(
                            "session/set_config_option",
                            json!({ "sessionId": session_id, "configId": "model", "value": base_family }),
                            Duration::from_secs(6),
                        )
                        .await
                        .map_err(|e| anyhow!("Model {model} unavailable. Choose a working model in Settings. {e}"))?;
                    }
                }
            }
        }

        // Apply thought_level / reasoning effort ONLY if the server advertises it (OpenCode v2.6 does not)
        let effort_opt = sess_info
            .get("configOptions")
            .and_then(|v| v.as_array())
            .and_then(|arr| {
                arr.iter().find_map(|opt| {
                    let cat = opt.get("category").and_then(|c| c.as_str()).unwrap_or("");
                    let id = opt.get("id").and_then(|c| c.as_str()).unwrap_or("");
                    if cat == "thought_level" || id.contains("thought") || id.contains("effort") {
                        let cur = opt
                            .get("currentValue")
                            .and_then(|c| c.as_str())
                            .unwrap_or("")
                            .to_string();
                        let values: Vec<String> = opt
                            .get("options")
                            .and_then(|v| v.as_array())
                            .map(|opts| {
                                opts.iter()
                                    .filter_map(|o| o.get("value").and_then(|v| v.as_str()))
                                    .map(|s| s.to_string())
                                    .collect()
                            })
                            .unwrap_or_default();
                        Some((id.to_string(), cur, values))
                    } else {
                        None
                    }
                })
            });
        // Cursor/Kiro show no effort control: a stored Low+ effort
        // from another provider must not be sent to them. The one
        // exception is None (ultra-fast / deadline shed): sending
        // the off/floor level is the shown mode's whole point.
        let effort_shown = !matches!(self.kind, ProviderKind::Cursor | ProviderKind::Kiro)
            || inferred_effort == ReasoningEffort::None;
        let (effort_id, current_effort_val, effort_values, should_set_effort) = match effort_opt {
            Some((id, cur, vals)) => (id, cur, vals, effort_shown),
            None => (
                "thought_level".to_string(),
                String::new(),
                Vec::new(),
                effort_shown && !matches!(self.kind, ProviderKind::OpenCode),
            ),
        };
        // Known floor, not a fake off: when the server advertises no
        // none/off thought_level (and Antigravity has no -none model
        // variant), None runs at Low. Servers that do offer off get
        // it exactly. Discovery/UI do not claim "none" for ACP
        // providers (core supported_efforts floors at Low); a stored
        // or deadline-shed None still lands here and floors honestly.
        let target_effort_val = if inferred_effort == ReasoningEffort::None {
            effort_values
                .iter()
                .find(|v| matches!(v.to_ascii_lowercase().as_str(), "none" | "off"))
                .map(|s| s.as_str())
                .unwrap_or("low")
        } else {
            inferred_effort.as_str()
        };

        if should_set_effort
            && !base_family.contains("orchestrator")
            && !current_effort_val.eq_ignore_ascii_case(target_effort_val)
        {
            let _ = self
                .request(
                    "session/set_config_option",
                    json!({
                        "sessionId": session_id,
                        "configId": effort_id,
                        "value": target_effort_val
                    }),
                    Duration::from_secs(5),
                )
                .await;
        }

        if update_active_state {
            *self.current_model.lock().await = canonical_model_state(&self.kind, model);
            *self.current_effort.lock().await = inferred_effort;
        }
        Ok(())
    }

    pub async fn shutdown(&self) {
        self.compaction_cancel_generation
            .fetch_add(1, Ordering::SeqCst);
        self.sidecar_wake.notify_waiters();
        if let Some(mut child) = self.child.lock().await.take() {
            let _ = child.kill().await;
        }
    }
}

/// A prompt that ended cancelled / truncated is not a completed
/// reply, however much partial text streamed first: returning Ok
/// let the harness treat a partial plan (or a partial compaction
/// summary) as complete. `end_turn`, `refusal` (the refusal text
/// is the reply) and a missing stopReason (older servers) pass.
fn acp_stop_error(res: &Value) -> Option<anyhow::Error> {
    match res.get("stopReason").and_then(|v| v.as_str()) {
        Some("cancelled") => Some(anyhow!("ACP turn cancelled")),
        Some(reason @ ("max_tokens" | "max_turn_requests")) => {
            Some(anyhow!("ACP turn stopped incomplete ({reason})"))
        }
        _ => None,
    }
}

fn is_session_busy_or_cancelling(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("being cancelled")
        || msg.contains("being canceled")
        || msg.contains("wait for it to finish")
        || msg.contains("already running")
        || msg.contains("prompt in progress")
        || msg.contains("can't add this prompt")
}

/// The form `current_model` is stored in: OpenCode keeps exact ids,
/// other ACP providers store the base family (effort lives in the
/// combined variant id / thought_level, tracked separately).
fn canonical_model_state(kind: &ProviderKind, model: &str) -> String {
    if matches!(kind, ProviderKind::OpenCode) {
        model.to_string()
    } else {
        strip_effort_suffix(model).to_string()
    }
}

fn session_state_matches(
    kind: &ProviderKind,
    current_model: &str,
    current_effort: ReasoningEffort,
    model: &str,
    effort: ReasoningEffort,
) -> bool {
    current_model == canonical_model_state(kind, model)
        && current_effort == infer_effort_from_model(model).unwrap_or(effort)
}

fn strip_effort_suffix(model: &str) -> &str {
    for suf in ["-low", "-medium", "-high", "-xhigh"] {
        if let Some(base) = model.strip_suffix(suf) {
            return base;
        }
    }
    model
}

fn infer_effort_from_model(model: &str) -> Option<ReasoningEffort> {
    let l = model.to_ascii_lowercase();
    if l.ends_with("-xhigh") || l.contains("(xhigh)") {
        Some(ReasoningEffort::XHigh)
    } else if l.ends_with("-high") || l.contains("(high)") {
        Some(ReasoningEffort::High)
    } else if l.ends_with("-medium") || l.contains("(medium)") {
        Some(ReasoningEffort::Medium)
    } else if l.ends_with("-low") || l.contains("(low)") {
        Some(ReasoningEffort::Low)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::AsyncReadExt as _;

    /// In-memory ACP peer. Sessions are `s1`, `s2`, … in creation
    /// order. A `session/prompt` whose text contains "compact" hangs
    /// (until cancelled) the first time per prompt text, then answers
    /// "summary" on retry; other prompts answer "live-ok" after
    /// 300ms. Records every method + cancelled session id.
    struct FakeAcp {
        client: Arc<WarmAcpClient>,
        methods: Arc<std::sync::Mutex<Vec<String>>>,
        cancels: Arc<std::sync::Mutex<Vec<String>>>,
        prompts: Arc<AtomicUsize>,
    }

    fn fake_acp() -> FakeAcp {
        let (client_write, mut server_read) = tokio::io::duplex(64 * 1024);
        let (server_write, client_read) = tokio::io::duplex(64 * 1024);
        let stdin = LineWriter::spawn(client_write);
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let session_streams = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let inflight_prompt_id = Arc::new(AtomicU64::new(0));
        let prompt_done_notify = Arc::new(Notify::new());
        let active_session_id = Arc::new(Mutex::new(None));
        WarmAcpClient::spawn_reader(
            client_read,
            Arc::clone(&pending),
            Arc::clone(&session_streams),
            Arc::clone(&active_session_id),
            stdin.clone(),
            Arc::clone(&inflight_prompt_id),
            Arc::clone(&prompt_done_notify),
        );
        let client = Arc::new(WarmAcpClient {
            kind: ProviderKind::Antigravity,
            cwd: std::env::temp_dir(),
            stdin,
            pending,
            session_streams,
            next_id: AtomicU64::new(1),
            inflight_prompt_id,
            prompt_done_notify,
            sidecar_wake: Arc::new(Notify::new()),
            compaction_lock: Mutex::new(()),
            compaction_generation: AtomicU64::new(0),
            compaction_cancel_generation: AtomicU64::new(0),
            child: Arc::new(Mutex::new(None)),
            active_session_id,
            standby_session: Arc::new(Mutex::new(None)),
            current_model: Arc::new(Mutex::new(String::new())),
            current_effort: Arc::new(Mutex::new(ReasoningEffort::Low)),
            supports_sys_prompt_append: false,
        });

        let methods = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cancels = Arc::new(std::sync::Mutex::new(Vec::new()));
        let prompts = Arc::new(AtomicUsize::new(0));
        let (m2, c2, p2) = (Arc::clone(&methods), Arc::clone(&cancels), Arc::clone(&prompts));
        tokio::spawn(async move {
            let mut server_write = server_write;
            let mut sessions = 0usize;
            let mut compact_seen: Vec<String> = Vec::new();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Delayed prompt replies are queued here and flushed by
            // the read loop's timeout tick.
            let mut delayed: Vec<(Instant, String)> = Vec::new();
            loop {
                let read = tokio::time::timeout(
                    Duration::from_millis(20),
                    server_read.read(&mut chunk),
                )
                .await;
                match read {
                    Ok(Ok(0)) | Ok(Err(_)) => break,
                    Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => {}
                }
                while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                    let line: Vec<u8> = buf.drain(..=pos).collect();
                    let Ok(msg) = serde_json::from_slice::<Value>(&line) else { continue };
                    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
                    m2.lock().unwrap().push(method.to_string());
                    let id = msg.get("id").cloned();
                    let sid = msg
                        .pointer("/params/sessionId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let reply = |result: Value| {
                        format!(
                            "{}\n",
                            json!({ "jsonrpc": "2.0", "id": id, "result": result })
                        )
                    };
                    match method {
                        "session/new" => {
                            sessions += 1;
                            let out = reply(json!({
                                "sessionId": format!("s{sessions}"),
                                "models": { "currentModelId": "m-low" },
                                "configOptions": []
                            }));
                            let _ = server_write.write_all(out.as_bytes()).await;
                        }
                        "session/prompt" => {
                            p2.fetch_add(1, Ordering::SeqCst);
                            let text = msg
                                .pointer("/params/prompt/0/text")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            if text.contains("compact") && !compact_seen.contains(&text) {
                                // First attempt hangs: only a
                                // session/cancel (yield) frees it,
                                // and no reply ever comes for it.
                                compact_seen.push(text);
                                continue;
                            }
                            let answer = if text.contains("compact") {
                                "summary"
                            } else {
                                "live-ok"
                            };
                            let update = format!(
                                "{}\n",
                                json!({
                                    "jsonrpc": "2.0",
                                    "method": "session/update",
                                    "params": {
                                        "sessionId": sid,
                                        "update": {
                                            "sessionUpdate": "agent_message_chunk",
                                            "content": { "type": "text", "text": answer }
                                        }
                                    }
                                })
                            );
                            delayed.push((Instant::now() + Duration::from_millis(250), update));
                            let stop = if text.contains("cancelled-stop") {
                                "cancelled"
                            } else {
                                "end_turn"
                            };
                            delayed.push((
                                Instant::now() + Duration::from_millis(300),
                                reply(json!({ "stopReason": stop })),
                            ));
                        }
                        "session/cancel" => {
                            c2.lock().unwrap().push(sid);
                        }
                        _ => {
                            if id.is_some() {
                                let out = reply(json!({}));
                                let _ = server_write.write_all(out.as_bytes()).await;
                            }
                        }
                    }
                }
                let now = Instant::now();
                let mut i = 0;
                while i < delayed.len() {
                    if delayed[i].0 <= now {
                        let (_, out) = delayed.remove(i);
                        let _ = server_write.write_all(out.as_bytes()).await;
                        let _ = server_write.flush().await;
                    } else {
                        i += 1;
                    }
                }
            }
        });
        FakeAcp { client, methods, cancels, prompts }
    }

    #[test]
    fn session_state_compares_in_canonical_form() {
        // Stored base family + inferred effort must match the full
        // combined id request, or every turn re-applies model/effort.
        assert!(session_state_matches(
            &ProviderKind::Antigravity, "gemini-helium", ReasoningEffort::Low,
            "gemini-helium-low", ReasoningEffort::None,
        ));
        assert!(!session_state_matches(
            &ProviderKind::Antigravity, "gemini-helium", ReasoningEffort::Low,
            "gemini-helium-high", ReasoningEffort::None,
        ));
        assert!(session_state_matches(
            &ProviderKind::OpenCode, "opencode-go/gpt-6-luna", ReasoningEffort::None,
            "opencode-go/gpt-6-luna", ReasoningEffort::None,
        ));
    }

    #[tokio::test]
    async fn reader_survives_garbage_and_eof_tail() {
        // Invalid UTF-8 and non-JSON lines must not kill the reader
        // (failing every waiter), and a final line without a
        // trailing newline still dispatches at EOF.
        let (mut server_write, client_read) = tokio::io::duplex(64 * 1024);
        let (client_write, _server_read) = tokio::io::duplex(64 * 1024);
        let pending = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let (tx, rx) = oneshot::channel();
        pending.lock().unwrap().insert(7, tx);
        WarmAcpClient::spawn_reader(
            client_read,
            Arc::clone(&pending),
            Arc::new(std::sync::Mutex::new(HashMap::new())),
            Arc::new(Mutex::new(None)),
            LineWriter::spawn(client_write),
            Arc::new(AtomicU64::new(0)),
            Arc::new(Notify::new()),
        );
        server_write.write_all(b"\xff\xfe not json\n").await.unwrap();
        server_write
            .write_all(br#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#)
            .await
            .unwrap();
        drop(server_write);
        let res = tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .expect("reader must dispatch the EOF tail")
            .unwrap()
            .unwrap();
        assert_eq!(res["ok"], true);
    }

    #[tokio::test]
    async fn acp_compaction_deadline_bounds_the_attempt() {
        let fake = fake_acp();
        let started = Instant::now();
        let out = fake
            .client
            .run_sidecar_prompt_deferred_within(
                "m", ReasoningEffort::None, "SYS", "compact this",
                Duration::from_millis(300),
            )
            .await
            .unwrap();
        assert!(out.is_none(), "deadline expiry drops compaction: {out:?}");
        assert!(started.elapsed() < Duration::from_secs(2),
            "attempt must not run past the total deadline: {:?}", started.elapsed());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fake.cancels.lock().unwrap().clone(), ["s1"],
            "deadline-aborted sidecar is cancelled server-side");
    }

    #[tokio::test]
    async fn acp_compaction_yields_mid_run_to_live_turn_and_retries() {
        let fake = fake_acp();
        let compact_client = Arc::clone(&fake.client);
        let compaction = tokio::spawn(async move {
            compact_client
                .run_sidecar_prompt_deferred("m", ReasoningEffort::None, "SYS", "compact this")
                .await
        });
        // Compaction attempt in flight (hanging server-side).
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(fake.prompts.load(Ordering::SeqCst), 1);

        let started = Instant::now();
        let req = TurnRequest {
            system_prompt: "SYS".into(),
            prompt: "live goal".into(),
            images: vec![],
            model: "m".into(),
            effort: ReasoningEffort::None,
            codex_fast: false,
            new_session: true,
        };
        let resp = fake.client.send_turn(&req, None).await.unwrap();
        assert_eq!(resp.raw_text, "live-ok");
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "live turn must not wait on compaction: {:?}",
            started.elapsed()
        );
        // Yielded compaction cancelled its sidecar session server-side
        // (s1), retried in the idle gap, and completed.
        let summary = compaction.await.unwrap().unwrap();
        assert_eq!(summary.as_deref(), Some("summary"));
        assert_eq!(fake.cancels.lock().unwrap().clone(), ["s1"]);
        // No leaked stream/pending entries after yield + retry.
        assert!(fake.client.session_streams.lock().unwrap().is_empty());
        assert!(fake.client.pending.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn acp_newer_compaction_supersedes_and_cancel_kills_compaction() {
        let fake = fake_acp();
        let spawn_compact = |prompt: &'static str| {
            let c = Arc::clone(&fake.client);
            tokio::spawn(async move {
                c.run_sidecar_prompt_deferred("m", ReasoningEffort::None, "SYS", prompt)
                    .await
            })
        };
        let stale = spawn_compact("compact stale");
        tokio::time::sleep(Duration::from_millis(200)).await;
        let fresh = spawn_compact("compact fresh");
        // Stale drops promptly (superseded), fresh runs and completes
        // on its retry after... its first attempt hangs by design, so
        // cancel it: user cancel must kill running compaction too.
        assert!(stale.await.unwrap().unwrap().is_none(), "stale compaction superseded");
        tokio::time::sleep(Duration::from_millis(200)).await;
        fake.client.cancel_active_turn().await;
        let err = fresh.await.unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert!(
            !fake.cancels.lock().unwrap().is_empty(),
            "yielded/cancelled sidecars are cancelled server-side: {:?}",
            fake.methods.lock().unwrap()
        );
        assert!(fake.client.session_streams.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancelled_stop_reason_is_not_a_completed_reply() {
        // ACP's terminal stopReason was ignored: a cancelled (or
        // max_tokens) prompt with partial streamed text returned
        // Ok, so the harness treated a partial plan as complete.
        let fake = fake_acp();
        let req = TurnRequest {
            system_prompt: "SYS".into(),
            prompt: "cancelled-stop goal".into(),
            images: vec![],
            model: "m".into(),
            effort: ReasoningEffort::None,
            codex_fast: false,
            new_session: true,
        };
        let err = fake.client.send_turn(&req, None).await.unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
    }
}
