//! Dive 3 built-in MCP server (`buadive mcp` stdio AND `buadive mcp --http 127.0.0.1:8787`
//! Streamable HTTP transport — implements GitHub Issue #5!).
//!
//! Exposes BUA Dive's pure-Rust Windows UIA observation, execution, Dive Lens, status,
//! and emergency-stop controls to Claude Code, Codex, Antigravity, Cursor, OpenCode,
//! and T3 Code over standard JSON-RPC 2.0 `stdio` or localhost Streamable HTTP —
//! enforcing `excluded_apps`, `stale_target` re-verification, `confirm_dialog_enabled`,
//! and emergency cancellation on every call!

use anyhow::{Context, Result};
use buadive_agent::ToolExecutor;
use buadive_core::{AppConfig, SteeringHub};
use buadive_cursor::{emergency_release_all_inputs, AppCatalog, DiveLensStore};
use buadive_uia::UiaEngine;
use serde_json::{json, Value};
use std::io::{BufRead, Read};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

pub fn mcp_tool_catalog() -> Value {
    json!([
        {
            "name": "desktop_observe",
            "description": "Observe the active Windows foreground window via UI Automation (UIA) DOM (respects excluded_apps and redacts password fields).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "max_nodes": { "type": "integer", "default": 90, "minimum": 10, "maximum": 200 }
                }
            }
        },
        {
            "name": "desktop_act",
            "description": "Execute a single BUA Dive desktop tool (click, type_text, open_url, open_app, switch_tab, hotkey, scroll, screenshot, show_numbers, click_number, etc.) with live UIA stale_target and privacy guards.",
            "inputSchema": {
                "type": "object",
                "required": ["tool"],
                "properties": {
                    "tool": { "type": "string" },
                    "args": { "type": "object", "default": {} }
                }
            }
        },
        {
            "name": "desktop_lens",
            "description": "Inspect the current Dive Lens visual region selection if active.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_status",
            "description": "Return BUA Dive version, foreground window metadata, and active privacy/safety settings.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "desktop_stop",
            "description": "Release held synthetic mouse/keyboard inputs and cancel MCP-local automation. This server is a separate process: it cannot cancel a run in the GUI app (use the notch Stop or Esc there).",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn jsonrpc_err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

fn tool_text_result(text: impl Into<String>, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text.into() }],
        "isError": is_error
    })
}

/// Handles protocol-level JSON-RPC messages (`initialize`, `ping`, `tools/list`, notifications)
/// purely deterministically without touching the OS desktop. Returns `None` for notifications
/// or `Some(Err(tool_call))` when the request requires live `tools/call` dispatch.
pub fn handle_protocol_message(msg: &Value) -> Result<Option<Value>, (Value, String, Value)> {
    let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let id = msg.get("id").cloned();

    // Notifications (no `id`) never get a response per JSON-RPC 2.0
    if id.is_none() || method.starts_with("notifications/") {
        return Ok(None);
    }
    let id = id.unwrap();

    match method {
        "initialize" => Ok(Some(jsonrpc_ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": {
                    "name": "buadive",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        ))),
        "ping" => Ok(Some(jsonrpc_ok(id, json!({})))),
        "tools/list" => Ok(Some(jsonrpc_ok(id, json!({ "tools": mcp_tool_catalog() })))),
        "tools/call" => {
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Err((id, name, args))
        }
        other => Ok(Some(jsonrpc_err(
            id,
            -32601,
            format!("Method not found: {other}"),
        ))),
    }
}

/// Bypass-all from an MCP consent card, persisted onto a fresh load
/// so it never clobbers settings the GUI changed since this server
/// started (same rule as the detached CLI handler in main).
fn persist_bypass_at(config_path: &std::path::Path) -> Result<()> {
    // Load-modify-save under the cross-process save lock, or a
    // GUI commit landing between load and save is reverted
    // wholesale by this stale copy.
    crate::instance::with_config_save_lock(
        config_path,
        std::time::Duration::from_secs(5),
        || {
            let mut fresh = AppConfig::load_from(config_path);
            fresh.confirm_dialog_enabled = false;
            fresh.save_to(config_path)
        },
    )
    .ok_or_else(|| anyhow::anyhow!("config save lock contended"))?
}

/// Consent-card detail for an MCP action. Raw tool arguments must
/// never reach the card: `type_text` into a protected field asks
/// with a generic label precisely so the secret stays hidden, yet
/// the old detail embedded the full args JSON — the password in
/// clear on the macOS/Linux dialog (and in any capture of it).
/// Field names and value shapes are enough to judge the action
/// alongside the approval label; values stay hidden.
fn redacted_args_detail(tool: &str, args: &Value) -> String {
    let Some(obj) = args.as_object() else {
        return format!("{tool} arguments (values hidden)");
    };
    if obj.is_empty() {
        return format!("{tool} with no arguments");
    }
    let mut parts: Vec<String> = obj
        .iter()
        .take(12)
        .map(|(key, value)| {
            let key: String = key.chars().take(40).collect();
            let shape = match value {
                Value::String(text) => format!("text, {} chars", text.chars().count()),
                Value::Number(_) => "number".to_string(),
                Value::Bool(_) => "boolean".to_string(),
                Value::Array(items) => format!("list of {}", items.len()),
                Value::Object(fields) => format!("object, {} fields", fields.len()),
                Value::Null => "null".to_string(),
            };
            format!("{key} ({shape})")
        })
        .collect();
    if obj.len() > parts.len() {
        parts.push(format!("… {} more fields", obj.len() - parts.len()));
    }
    parts.sort();
    format!("{tool} arguments: {} (values hidden)", parts.join(", "))
}

/// Tools whose safety is judged from their arguments alone and
/// which do not act on the current foreground window. Every other
/// `desktop_act` tool needs a foreground snapshot: without one the
/// excluded-apps check and the consent label both silently
/// degrade (a coordinate click judged `None` = no consent), so an
/// observation failure must refuse the action, not downgrade it.
/// Unknown tools fail closed here too.
fn act_needs_foreground(tool: &str) -> bool {
    !matches!(
        tool,
        "wait"
            | "list_windows"
            | "list_apps"
            | "list_files"
            | "memory_search"
            | "memory_read"
            | "memory_save"
            | "app_control"
            | "done"
            | "open_url"
            | "open_app"
            | "open_path"
    )
}

/// After a consent wait (queue + card can take minutes) the
/// approved window may no longer be foreground, or the new
/// foreground may be an excluded app. The approval was for the
/// window the card named, so anything else refuses and the caller
/// retries against the current screen. A zero hwnd (unix snapshot
/// without one) cannot be fenced by identity; exclusion still is.
fn foreground_still_approved(
    approved_hwnd: Option<isize>,
    now: Option<(isize, bool)>,
) -> bool {
    match (approved_hwnd, now) {
        // No foreground target was approved (e.g. open_url): the
        // argument-judged approval stands on its own.
        (None, _) => true,
        // Approved a specific window but cannot confirm what is
        // foreground now: fail closed.
        (Some(_), None) => false,
        (Some(_), Some((_, true))) => false,
        (Some(approved), Some((current, false))) => {
            approved == 0 || current == 0 || approved == current
        }
    }
}

/// Stop generation shared by both transports. `desktop_stop`
/// bumps it; a `desktop_act` captures it before queueing on the
/// act lock and refuses to execute if it moved — Stop used to
/// release inputs while acts queued behind the lock (or waiting
/// on consent) still ran afterwards, so the kill switch did not
/// kill the queue. Acts arriving after the Stop capture the new
/// generation and run normally. An act already inside execute()
/// cannot be cancelled from here (the executor takes no token);
/// that residual is stated in the stop result.
type StopEpoch = std::sync::atomic::AtomicU64;

fn act_cancelled_by_stop(captured: u64, current: u64) -> bool {
    captured != current
}

async fn dispatch_tool_call(
    executor: &ToolExecutor,
    hub: &SteeringHub,
    lens: &DiveLensStore,
    act_lock: &tokio::sync::Mutex<()>,
    stop_epoch: &StopEpoch,
    name: &str,
    args: &Value,
) -> Value {
    // Captured at dispatch entry, before any queueing: a Stop
    // landing after this call arrived cancels it.
    let stop_at_arrival = stop_epoch.load(std::sync::atomic::Ordering::SeqCst);
    // Fresh config per call, never a startup snapshot: this server
    // outlives GUI setting changes, and a stale snapshot both
    // re-asked after Bypass-all and — worse — kept acting without
    // consent (or observing an app) after the user re-enabled
    // confirmation (or excluded the app) in the GUI. MCP calls are
    // seconds-scale UIA operations; a config parse is not the cost.
    let cfg = AppConfig::load();
    match name {
        "desktop_stop" => {
            stop_epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            hub.request_cancel();
            let (keys, buttons) = emergency_release_all_inputs();
            // Honest scope: this hub is MCP-local and execute()
            // never received it, so claiming "stopped active
            // automation" promised a GUI cancellation this process
            // cannot perform. Releasing held inputs is real and
            // cross-process (key/button-up events); a GUI run is
            // stopped from the notch/Esc, not from here.
            tool_text_result(
                format!(
                    "Released {keys} held key(s) and {buttons} mouse button(s), cancelled queued MCP actions, and cancelled MCP-local automation. An action already executing may finish its current step. A run in the GUI app is not cancelled by this server; stop it from the notch or with Esc."
                ),
                false,
            )
        }
        "desktop_status" => {
            let fg = executor.uia.foreground_window_info().await.ok();
            let payload = json!({
                "version": env!("CARGO_PKG_VERSION"),
                "set_of_mark_enabled": cfg.set_of_mark_enabled,
                "confirm_dialog_enabled": cfg.confirm_dialog_enabled,
                "excluded_apps_count": cfg.excluded_apps.len(),
                "foreground": fg.map(|w| json!({
                    "title": w.title,
                    "process_name": w.process_name,
                    "hwnd": w.hwnd,
                    "excluded": cfg.is_app_excluded(&w.process_name, &w.title)
                }))
            });
            tool_text_result(serde_json::to_string_pretty(&payload).unwrap_or_default(), false)
        }
        "desktop_lens" => match lens.current() {
            Some(sel) => tool_text_result(
                format!(
                    "Active Dive Lens selection: mode={:?}, bounds={:?}",
                    sel.mode,
                    sel.gesture.physical_bounds()
                ),
                false,
            ),
            None => tool_text_result("No active Dive Lens selection.", false),
        },
        "desktop_observe" => {
            let max_nodes = args
                .get("max_nodes")
                .and_then(|v| v.as_u64())
                .unwrap_or(90)
                .clamp(10, 200) as usize;
            match executor.uia.snapshot_foreground(max_nodes).await {
                Ok(snap) => {
                    if cfg.is_app_excluded(&snap.window.process_name, &snap.window.title) {
                        tool_text_result(
                            format!(
                                "Blocked: '{}' is in privacy excluded_apps.",
                                snap.window.process_name
                            ),
                            true,
                        )
                    } else {
                        tool_text_result(snap.to_compact_prompt(max_nodes), false)
                    }
                }
                Err(e) => tool_text_result(format!("Observation failed: {e:#}"), true),
            }
        }
        "desktop_act" => {
            let Some(tool) = args.get("tool").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                return tool_text_result("Missing required string field 'tool'.", true);
            };
            // One desktop, one actor: HTTP calls arrive concurrently
            // (admission allows 32), and two unserialized acts
            // interleave synthetic clicks/typing into each other's
            // targets. Consent cards were serialized; execution was
            // not. desktop_stop deliberately bypasses this lock so
            // it can release inputs while an act waits on consent.
            let _act_guard = act_lock.lock().await;
            if act_cancelled_by_stop(
                stop_at_arrival,
                stop_epoch.load(std::sync::atomic::Ordering::SeqCst),
            ) {
                return tool_text_result(
                    format!("Blocked: '{tool}' was cancelled by desktop_stop while queued."),
                    true,
                );
            }
            // Fresh config after the queue wait, not the dispatch-
            // start copy: queueing behind other acts can take
            // minutes, and judging consent/exclusion from the old
            // copy ran acts the user had since fenced off.
            let cfg = AppConfig::load();
            let tool_args = args.get("args").cloned().unwrap_or_else(|| json!({}));
            let snap = match executor.uia.snapshot_foreground(90).await {
                Ok(snap) => Some(snap),
                Err(e) if act_needs_foreground(tool) => {
                    return tool_text_result(
                        format!(
                            "Blocked: could not observe the foreground window ({e:#}); refusing to run '{tool}' blind, without the excluded-apps and consent checks."
                        ),
                        true,
                    );
                }
                Err(_) => None,
            };
            if let Some(ref s) = snap {
                if cfg.is_app_excluded(&s.window.process_name, &s.window.title) {
                    return tool_text_result(
                        format!(
                            "Blocked: '{}' is in privacy excluded_apps.",
                            s.window.process_name
                        ),
                        true,
                    );
                }
            }
            let mut bypass_note = String::new();
            let approval = if cfg.confirm_dialog_enabled {
                executor.approval_label(tool, &tool_args, snap.as_ref())
            } else {
                None
            };
            let approval_required = approval.is_some();
            if let Some(label) = approval {
                let req = crate::confirm::ConfirmRequest {
                    action: format!("MCP · {tool} \"{label}\""),
                    target: snap
                        .as_ref()
                        .map(|s| s.window.title.clone())
                        .unwrap_or_else(|| "Active window".into()),
                    detail: redacted_args_detail(tool, &tool_args),
                };
                let outcome = tokio::task::spawn_blocking(move || {
                    crate::confirm::request_human_confirmation(&req)
                })
                .await
                .unwrap_or(crate::confirm::ConfirmOutcome::Denied);
                match outcome {
                    crate::confirm::ConfirmOutcome::Denied => {
                        return tool_text_result(
                            format!(
                                "Blocked: consequential MCP action '{tool}' denied by user."
                            ),
                            true,
                        );
                    }
                    // The card promised "Bypass all" disables future
                    // popups; MCP used to approve once and silently
                    // ask again next call. Persist it — and say so
                    // in the result if the save failed.
                    crate::confirm::ConfirmOutcome::BypassAll => {
                        if let Err(e) = persist_bypass_at(&AppConfig::config_path()) {
                            tracing::warn!("MCP Bypass-all could not be saved: {e:#}");
                            bypass_note = format!(
                                "\nNote: Bypass all could not be saved ({e:#}); confirmation will be asked again."
                            );
                        }
                    }
                    crate::confirm::ConfirmOutcome::Approved => {}
                }
            }
            // Consent may have waited minutes: settings (excluded
            // apps) and the foreground itself can have changed
            // since the snapshot the card named. Re-read both and
            // refuse rather than act on a stale approval; execute
            // with the fresh config, never the pre-consent one.
            let cfg = AppConfig::load();
            if let Some(ref s) = snap {
                if cfg.is_app_excluded(&s.window.process_name, &s.window.title) {
                    return tool_text_result(
                        format!(
                            "Blocked: '{}' is in privacy excluded_apps.",
                            s.window.process_name
                        ),
                        true,
                    );
                }
            }
            if approval_required {
                let now = executor
                    .uia
                    .foreground_window_info()
                    .await
                    .ok()
                    .map(|w| {
                        let excluded = !w.process_name.is_empty()
                            && cfg.is_app_excluded(&w.process_name, &w.title);
                        (w.hwnd, excluded)
                    });
                if !foreground_still_approved(snap.as_ref().map(|s| s.window.hwnd), now) {
                    return tool_text_result(
                        format!(
                            "Blocked: the foreground window changed (or became excluded) while approval for '{tool}' was pending; retry against the current screen."
                        ),
                        true,
                    );
                }
            }
            if act_cancelled_by_stop(
                stop_at_arrival,
                stop_epoch.load(std::sync::atomic::Ordering::SeqCst),
            ) {
                return tool_text_result(
                    format!("Blocked: '{tool}' was cancelled by desktop_stop before it ran."),
                    true,
                );
            }
            // Confirmation re-enabled while this act waited on
            // consent (or ran a no-card path): the approval
            // decision predates it, so an act that now needs consent
            // but never got it must not run on the stale "no card
            // needed". Fail closed; the caller retries and gets
            // the card.
            if !approval_required
                && cfg.confirm_dialog_enabled
                && executor.approval_label(tool, &tool_args, snap.as_ref()).is_some()
            {
                return tool_text_result(
                    format!(
                        "Blocked: confirmation was re-enabled while '{tool}' was pending; retry to get the approval card."
                    ),
                    true,
                );
            }
            match executor
                .execute(tool, &tool_args, snap.as_ref(), &cfg)
                .await
            {
                Ok(exec) => tool_text_result(
                    format!(
                        "{} ({}ms)\n{}{}",
                        exec.summary, exec.duration_ms, exec.output, bypass_note
                    ),
                    false,
                ),
                Err(e) => tool_text_result(format!("Action failed: {e:#}{bypass_note}"), true),
            }
        }
        other => tool_text_result(format!("Unknown MCP tool '{other}'"), true),
    }
}

/// One stdio request line, bounded like the HTTP body. The old
/// `BufRead::lines` buffered a line of any size, so a client (or a
/// pasted blob) could grow this process without limit; it also
/// killed the server on the first invalid-UTF8 line.
const MAX_STDIO_LINE: usize = 2 * 1024 * 1024;

enum CappedLine {
    Line(String),
    TooLong,
}

fn read_capped_line<R: BufRead>(
    reader: &mut R,
    cap: usize,
) -> std::io::Result<Option<CappedLine>> {
    let mut buf = Vec::new();
    let read = reader
        .by_ref()
        .take(cap as u64 + 1)
        .read_until(b'\n', &mut buf)?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > cap && !buf.ends_with(b"\n") {
        return Ok(Some(CappedLine::TooLong));
    }
    // Lossy: a non-UTF8 line becomes a JSON parse error reply,
    // not a dead server.
    Ok(Some(CappedLine::Line(
        String::from_utf8_lossy(&buf).into_owned(),
    )))
}

/// Runs the newline-delimited JSON-RPC 2.0 MCP server on stdin/stdout until EOF.
///
/// Tool calls dispatch concurrently (bounded by the same
/// admission cap as HTTP): the old sequential loop read the next
/// line only after the previous call finished, so a
/// `desktop_stop` sent while an act waited on consent (up to
/// 120 s) sat unread in the pipe — Stop was exactly the call
/// that could not arrive. Acts still serialize on `act_lock`,
/// Stop bypasses both the lock and admission, and responses
/// correlate by JSON-RPC id. EOF waits for in-flight calls so a
/// client that half-closes after sending still gets its reply.
pub async fn run_stdio_server() -> Result<()> {
    let hub = Arc::new(SteeringHub::new());
    let lens = Arc::new(DiveLensStore::new());
    let uia = UiaEngine::start()?;
    let apps = AppCatalog::new_indexed();
    let executor = Arc::new(ToolExecutor::new(uia, None, apps));
    let act_lock = Arc::new(tokio::sync::Mutex::new(()));
    let stop_epoch = Arc::new(StopEpoch::new(0));
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_MCP_DISPATCH));
    let stdout = Arc::new(tokio::sync::Mutex::new(tokio::io::stdout()));
    let mut tasks = tokio::task::JoinSet::new();

    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    loop {
        let line = match read_capped_line(&mut reader, MAX_STDIO_LINE)? {
            None => break,
            Some(CappedLine::Line(line)) => line,
            Some(CappedLine::TooLong) => {
                // No reliable resync inside an over-cap line
                // without draining it unbounded: say so and close.
                let err = jsonrpc_err(
                    Value::Null,
                    -32700,
                    "Request line exceeds size limit; closing",
                );
                write_stdio_line(&stdout, &err).await;
                break;
            }
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = jsonrpc_err(Value::Null, -32700, format!("Parse error: {e}"));
                write_stdio_line(&stdout, &err).await;
                continue;
            }
        };
        match handle_protocol_message(&msg) {
            Ok(Some(resp)) => write_stdio_line(&stdout, &resp).await,
            Ok(None) => {}
            Err((id, name, args)) => {
                let permit = match admit_dispatch(&slots, &name) {
                    DispatchAdmission::Permit(permit) => Some(permit),
                    DispatchAdmission::StopBypass => None,
                    DispatchAdmission::Refused => {
                        let resp = jsonrpc_ok(
                            id,
                            tool_text_result(
                                "Too many concurrent MCP calls; retry shortly.",
                                true,
                            ),
                        );
                        write_stdio_line(&stdout, &resp).await;
                        continue;
                    }
                };
                if name == "desktop_stop" {
                    // Inline, never spawned: Stop bypasses admission,
                    // so spawning made its task count unbounded under
                    // a stop flood (each blocked on the stdout mutex
                    // behind a client that stopped reading). Inline
                    // also orders Stop against the lines after it.
                    let result = dispatch_tool_call(
                        &executor, &hub, &lens, &act_lock, &stop_epoch, &name, &args,
                    )
                    .await;
                    write_stdio_line(&stdout, &jsonrpc_ok(id, result)).await;
                    continue;
                }
                let (executor, hub, lens, act_lock, stop_epoch, stdout) = (
                    Arc::clone(&executor),
                    Arc::clone(&hub),
                    Arc::clone(&lens),
                    Arc::clone(&act_lock),
                    Arc::clone(&stop_epoch),
                    Arc::clone(&stdout),
                );
                tasks.spawn(async move {
                    let _permit = permit;
                    let result = dispatch_tool_call(
                        &executor, &hub, &lens, &act_lock, &stop_epoch, &name, &args,
                    )
                    .await;
                    write_stdio_line(&stdout, &jsonrpc_ok(id, result)).await;
                });
            }
        }
    }
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn write_stdio_line(stdout: &tokio::sync::Mutex<tokio::io::Stdout>, value: &Value) {
    let Ok(line) = serde_json::to_string(value) else {
        return;
    };
    let mut out = stdout.lock().await;
    let _ = out.write_all(line.as_bytes()).await;
    let _ = out.write_all(b"\n").await;
    let _ = out.flush().await;
}

/// Parsed HTTP/1.1 request including security-relevant headers (`Host`, `Origin`, `Authorization`).
#[derive(Debug, Clone)]
pub struct ParsedHttpRequest {
    pub method: String,
    pub path: String,
    pub host: Option<String>,
    pub origin: Option<String>,
    pub authorization: Option<String>,
    pub body: Vec<u8>,
}

/// Parses a single HTTP/1.1 request buffer into `(method, path, body_bytes)`.
#[allow(dead_code)]
pub fn parse_http_request(raw: &[u8]) -> Option<(String, String, Vec<u8>)> {
    let req = parse_http_request_full(raw)?;
    Some((req.method, req.path, req.body))
}

pub fn parse_http_request_full(raw: &[u8]) -> Option<ParsedHttpRequest> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let mut lines = head.lines();
    let req_line = lines.next()?;
    let mut parts = req_line.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let content_len = content_length_of(head).unwrap_or(0);
    let mut host = None;
    let mut origin = None;
    let mut authorization = None;
    // A duplicated security header is malformed, never
    // last-one-wins: which Host/Origin/token a checker saw must
    // not depend on header order. Content-Length duplicates are
    // rejected here too (the read loop bounds itself by the first
    // one, then this parser refuses the request).
    let mut seen_content_length = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim();
            let slot = if key.eq_ignore_ascii_case("host") {
                &mut host
            } else if key.eq_ignore_ascii_case("origin") {
                &mut origin
            } else if key.eq_ignore_ascii_case("authorization") {
                &mut authorization
            } else if key.eq_ignore_ascii_case("content-length") {
                if seen_content_length {
                    return None;
                }
                seen_content_length = true;
                continue;
            } else {
                continue;
            };
            if slot.is_some() {
                return None;
            }
            *slot = Some(val.to_string());
        }
    }
    let body_start = split + 4;
    let body = if content_len > 0 && raw.len() >= body_start {
        raw[body_start..raw.len().min(body_start + content_len)].to_vec()
    } else if raw.len() > body_start {
        raw[body_start..].to_vec()
    } else {
        Vec::new()
    };
    Some(ParsedHttpRequest {
        method,
        path,
        host,
        origin,
        authorization,
        body,
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if let Some(bracketed) = h.strip_prefix('[') {
        let ip = bracketed.split(']').next().unwrap_or("");
        return ip.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback());
    }
    let without_port = h.split(':').next().unwrap_or("");
    // Parse, never prefix-match: "127.evil.com" starts with "127."
    // but is a public DNS name — exactly the rebinding Host this
    // check exists to reject.
    without_port == "localhost"
        || without_port
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// First `Content-Length` header, for the read loop's byte bound
/// only. The parser rejects a duplicated header outright, so the
/// bound never decides what the body is.
fn content_length_of(head: &str) -> Option<usize> {
    head.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())
            .flatten()
    })
}

fn is_loopback_origin(origin: &str) -> bool {
    let trimmed = origin.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or("");
    let host_port = rest.split('/').next().unwrap_or("");
    !host_port.is_empty() && is_loopback_host(host_port)
}

/// Rejects non-loopback bind addresses unless `allow_non_loopback` is explicitly set AND a
/// caller-provided `BUADIVE_MCP_TOKEN` is configured (#61).
pub fn validate_http_bind_addr(
    bind_addr: &str,
    allow_non_loopback: bool,
    has_explicit_token: bool,
) -> Result<()> {
    let addr: std::net::SocketAddr = bind_addr
        .parse()
        .or_else(|_| {
            // Allow "localhost:PORT" shorthand
            if let Some(port) = bind_addr.strip_prefix("localhost:") {
                format!("127.0.0.1:{port}").parse()
            } else {
                Err(bind_addr.parse::<std::net::SocketAddr>().unwrap_err())
            }
        })
        .with_context(|| format!("Invalid MCP HTTP bind address '{bind_addr}'"))?;
    if !addr.ip().is_loopback() {
        anyhow::ensure!(
            allow_non_loopback && has_explicit_token,
            "Refusing to bind MCP HTTP server on non-loopback address '{bind_addr}'. Set BUADIVE_MCP_ALLOW_NON_LOOPBACK=1 and BUADIVE_MCP_TOKEN to explicitly expose it."
        );
    }
    Ok(())
}

/// Validates Host (DNS-rebinding defense), Origin (browser CSRF defense), and Bearer token
/// authentication for an incoming MCP HTTP request (#61).
pub fn authorize_http_request(
    req: &ParsedHttpRequest,
    expected_token: &str,
    allow_non_loopback_host: bool,
) -> Result<(), (&'static str, String)> {
    if !allow_non_loopback_host {
        let host_ok = req.host.as_deref().is_some_and(is_loopback_host);
        if !host_ok {
            return Err((
                "403 Forbidden",
                r#"{"error":"Forbidden Host header (loopback required)"}"#.into(),
            ));
        }
    }
    if let Some(ref origin) = req.origin {
        if !is_loopback_origin(origin) {
            return Err((
                "403 Forbidden",
                r#"{"error":"Forbidden cross-origin request"}"#.into(),
            ));
        }
    }
    // `/health` stays readable locally without leaking sensitive data; `/mcp` ALWAYS requires Bearer token!
    if req.method == "GET" && req.path == "/health" {
        return Ok(());
    }
    let provided = req
        .authorization
        .as_deref()
        .and_then(|h| h.strip_prefix("Bearer ").or_else(|| h.strip_prefix("bearer ")))
        .map(str::trim)
        .unwrap_or("");
    if expected_token.is_empty() || !constant_time_eq(provided.as_bytes(), expected_token.as_bytes()) {
        return Err((
            "401 Unauthorized",
            r#"{"error":"Missing or invalid Authorization: Bearer token"}"#.into(),
        ));
    }
    Ok(())
}

/// Hard bounds for the HTTP transport. Connections were spawned
/// unbounded (each buffering up to the request cap), and the read
/// timeout reset per chunk, so a trickling client held its task
/// forever. Admission is capped, the whole request read has one
/// deadline, and an over-cap `Content-Length` is refused up front
/// instead of being read toward.
const MAX_HTTP_CONNECTIONS: usize = 32;
/// Concurrent tool dispatches per transport. HTTP holds this
/// separately from the connection/read cap so long acts waiting
/// on consent cannot starve a later `desktop_stop` connection.
const MAX_MCP_DISPATCH: usize = 32;
const MAX_HTTP_REQUEST: usize = 2 * 1024 * 1024;
const HTTP_READ_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

fn normalize_bind_addr(bind_addr: &str) -> String {
    match bind_addr.strip_prefix("localhost:") {
        Some(port) => format!("127.0.0.1:{port}"),
        None => bind_addr.to_string(),
    }
}

fn try_admit(
    slots: &Arc<tokio::sync::Semaphore>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    Arc::clone(slots).try_acquire_owned().ok()
}

enum DispatchAdmission {
    Permit(tokio::sync::OwnedSemaphorePermit),
    /// `desktop_stop` is never refused by admission: a flood of
    /// long acts must not be able to block the kill switch.
    StopBypass,
    Refused,
}

fn admit_dispatch(slots: &Arc<tokio::sync::Semaphore>, tool: &str) -> DispatchAdmission {
    if tool == "desktop_stop" {
        return DispatchAdmission::StopBypass;
    }
    match try_admit(slots) {
        Some(permit) => DispatchAdmission::Permit(permit),
        None => DispatchAdmission::Refused,
    }
}

async fn finish_http(mut stream: tokio::net::TcpStream, status: &str, body: &str) {
    let resp = http_response(status, body);
    // Bounded write: a client that stops reading held its
    // connection task (and, on the protocol path, a read-admission
    // slot) forever; 32 such clients refused every later
    // connection, including desktop_stop.
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        stream.write_all(resp.as_bytes()),
    )
    .await;
    let _ = stream.shutdown().await;
}

fn http_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

/// Runs the Streamable HTTP MCP transport (`POST /mcp`, `GET /health`) bound to `bind_addr`
/// (defaults to loopback `127.0.0.1:8787` for local safety, with mandatory Bearer token, Host,
/// and Origin verification per #61).
pub async fn run_http_server(bind_addr: &str) -> Result<()> {
    let allow_non_loopback = std::env::var("BUADIVE_MCP_ALLOW_NON_LOOPBACK")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let env_token = std::env::var("BUADIVE_MCP_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    validate_http_bind_addr(bind_addr, allow_non_loopback, env_token.is_some())?;
    let generated = env_token.is_none();
    let token = Arc::new(env_token.unwrap_or_else(|| {
        format!(
            "{}{}",
            buadive_core::Uuid::new_v4().simple(),
            buadive_core::Uuid::new_v4().simple()
        )
    }));

    let hub = Arc::new(SteeringHub::new());
    let lens = Arc::new(DiveLensStore::new());
    let uia = UiaEngine::start()?;
    let apps = AppCatalog::new_indexed();
    let executor = Arc::new(ToolExecutor::new(uia, None, apps));

    // "localhost" can resolve to ::1 only, while clients dial
    // 127.0.0.1 (and the Host check accepts both): bind the
    // address validation actually approved.
    let bind_addr = normalize_bind_addr(bind_addr);
    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind MCP Streamable HTTP server on {bind_addr}"))?;
    tracing::info!("BUA Dive MCP Streamable HTTP listening on http://{bind_addr}/mcp (Bearer auth enabled)");
    eprintln!("BUA Dive MCP Streamable HTTP listening on http://{bind_addr}/mcp");
    if generated {
        eprintln!("BUA Dive MCP Bearer Token (pass as Authorization: Bearer <token>): {token}");
    }

    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_HTTP_CONNECTIONS));
    let dispatch_slots = Arc::new(tokio::sync::Semaphore::new(MAX_MCP_DISPATCH));
    let act_lock = Arc::new(tokio::sync::Mutex::new(()));
    let stop_epoch = Arc::new(StopEpoch::new(0));
    loop {
        // One transient accept failure (fd exhaustion under a
        // connection flood) must not kill the server for the
        // rest of the session; back off briefly and keep serving.
        let (mut stream, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(e) => {
                tracing::warn!("MCP HTTP accept failed, continuing: {e}");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                continue;
            }
        };
        let Some(_permit) = try_admit(&slots) else {
            let resp = http_response(
                "503 Service Unavailable",
                r#"{"error":"Too many concurrent MCP connections"}"#,
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
            continue;
        };
        let executor = Arc::clone(&executor);
        let hub = Arc::clone(&hub);
        let lens = Arc::clone(&lens);
        let token = Arc::clone(&token);
        let act_lock = Arc::clone(&act_lock);
        let stop_epoch = Arc::clone(&stop_epoch);
        let dispatch_slots = Arc::clone(&dispatch_slots);
        tokio::spawn(async move {
            // Read admission: held only while reading/parsing the
            // request (bounded by the read deadline), then dropped
            // before dispatch so long acts cannot starve later
            // connections — above all a `desktop_stop`.
            let read_permit = _permit;
            let mut buf = Vec::with_capacity(4096);
            let mut tmp = [0u8; 4096];
            let mut expected_total: Option<usize> = None;
            let mut oversized = false;
            let read_deadline = tokio::time::Instant::now() + HTTP_READ_DEADLINE;
            loop {
                let remaining = read_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let n = match tokio::time::timeout(remaining, stream.read(&mut tmp)).await {
                    Ok(Ok(0)) | Err(_) | Ok(Err(_)) => break,
                    Ok(Ok(n)) => n,
                };
                buf.extend_from_slice(&tmp[..n]);
                if expected_total.is_none() {
                    if let Some(split) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..split]);
                        let cl = content_length_of(&head).unwrap_or(0);
                        if cl > MAX_HTTP_REQUEST {
                            oversized = true;
                            break;
                        }
                        expected_total = Some(split + 4 + cl);
                    }
                }
                if let Some(tot) = expected_total {
                    if buf.len() >= tot {
                        break;
                    }
                }
                if buf.len() > MAX_HTTP_REQUEST {
                    oversized = true;
                    break;
                }
            }

            let (status, body) = if oversized {
                (
                    "413 Payload Too Large",
                    r#"{"error":"MCP request exceeds size limit"}"#.to_string(),
                )
            } else {
                match parse_http_request_full(&buf) {
                    Some(req) => match authorize_http_request(&req, &token, allow_non_loopback) {
                        Err((code, err_body)) => (code, err_body),
                        Ok(()) if req.method == "GET" && (req.path == "/health" || req.path == "/") => (
                            "200 OK",
                            json!({"ok": true, "server": "buadive", "version": env!("CARGO_PKG_VERSION"), "endpoint": "/mcp"}).to_string(),
                        ),
                        Ok(()) if req.method == "POST" && (req.path == "/mcp" || req.path == "/") => {
                            match serde_json::from_slice::<Value>(&req.body) {
                                Ok(msg) => {
                                    let reply = match handle_protocol_message(&msg) {
                                        Ok(Some(v)) => Some(v),
                                        Ok(None) => None,
                                        Err((id, name, args)) => {
                                            // Dispatch admission is
                                            // separate from read
                                            // admission, and Stop
                                            // bypasses it entirely.
                                            drop(read_permit);
                                            match admit_dispatch(&dispatch_slots, &name) {
                                                DispatchAdmission::Refused => {
                                                    return finish_http(
                                                        stream,
                                                        "503 Service Unavailable",
                                                        r#"{"error":"Too many concurrent MCP calls"}"#,
                                                    )
                                                    .await;
                                                }
                                                admission => {
                                                    let _dispatch_permit = match admission {
                                                        DispatchAdmission::Permit(p) => Some(p),
                                                        _ => None,
                                                    };
                                                    let res = dispatch_tool_call(&executor, &hub, &lens, &act_lock, &stop_epoch, &name, &args).await;
                                                    Some(jsonrpc_ok(id, res))
                                                }
                                            }
                                        }
                                    };
                                    match reply {
                                        Some(v) => ("200 OK", serde_json::to_string(&v).unwrap_or_default()),
                                        None => ("202 Accepted", String::new()),
                                    }
                                }
                                Err(e) => (
                                    "400 Bad Request",
                                    serde_json::to_string(&jsonrpc_err(Value::Null, -32700, format!("Parse error: {e}")))
                                        .unwrap_or_default(),
                                ),
                            }
                        }
                        Ok(()) => ("404 Not Found", r#"{"error":"Use POST /mcp or GET /health"}"#.into()),
                    },
                    None => ("400 Bad Request", r#"{"error":"Malformed HTTP request"}"#.into()),
                }
            };

            finish_http(stream, status, &body).await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_protocol_handles_initialize_tools_list_notifications_and_tool_call() {
        let init = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}});
        let resp = handle_protocol_message(&init).unwrap().unwrap();
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["serverInfo"]["name"], "buadive");
        assert_eq!(resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);

        let notif = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        assert!(handle_protocol_message(&notif).unwrap().is_none());

        let list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
        let list_resp = handle_protocol_message(&list).unwrap().unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().filter_map(|t| t["name"].as_str()).collect();
        assert_eq!(
            names,
            vec![
                "desktop_observe",
                "desktop_act",
                "desktop_lens",
                "desktop_status",
                "desktop_stop"
            ]
        );

        let call = json!({
            "jsonrpc":"2.0",
            "id":3,
            "method":"tools/call",
            "params":{"name":"desktop_stop","arguments":{}}
        });
        let (id, name, _args) = handle_protocol_message(&call).unwrap_err();
        assert_eq!(id, 3);
        assert_eq!(name, "desktop_stop");

        let raw_http = b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8787\r\nContent-Length: 42\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}  ";
        let (method, path, body) = parse_http_request(raw_http).unwrap();
        assert_eq!(method, "POST");
        assert_eq!(path, "/mcp");
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(parsed["method"], "ping");
    }

    #[test]
    fn mcp_http_hardening_rejects_non_loopback_missing_token_rebinding_host_and_foreign_origin() {
        // 1. Bind validation
        assert!(validate_http_bind_addr("127.0.0.1:8787", false, false).is_ok());
        assert!(validate_http_bind_addr("[::1]:8787", false, false).is_ok());
        assert!(validate_http_bind_addr("0.0.0.0:8787", false, false).is_err());
        assert!(validate_http_bind_addr("0.0.0.0:8787", true, false).is_err());
        assert!(validate_http_bind_addr("0.0.0.0:8787", true, true).is_ok());

        // 2. Missing token -> 401
        let no_tok = parse_http_request_full(
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8787\r\nContent-Length: 2\r\n\r\n{}",
        )
        .unwrap();
        assert_eq!(authorize_http_request(&no_tok, "secret123", false).unwrap_err().0, "401 Unauthorized");

        // 3. DNS-rebinding Host -> 403
        let rebind = parse_http_request_full(
            b"POST /mcp HTTP/1.1\r\nHost: evil.example:8787\r\nAuthorization: Bearer secret123\r\nContent-Length: 2\r\n\r\n{}",
        )
        .unwrap();
        assert_eq!(authorize_http_request(&rebind, "secret123", false).unwrap_err().0, "403 Forbidden");

        // 4. Foreign Origin -> 403
        let foreign_origin = parse_http_request_full(
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:8787\r\nOrigin: https://attacker.site\r\nAuthorization: Bearer secret123\r\nContent-Length: 2\r\n\r\n{}",
        )
        .unwrap();
        assert_eq!(authorize_http_request(&foreign_origin, "secret123", false).unwrap_err().0, "403 Forbidden");

        // 5. Valid loopback Host + Bearer token (+ optional loopback Origin) -> Ok
        let good = parse_http_request_full(
            b"POST /mcp HTTP/1.1\r\nHost: localhost:8787\r\nOrigin: http://127.0.0.1:3000\r\nAuthorization: Bearer secret123\r\nContent-Length: 2\r\n\r\n{}",
        )
        .unwrap();
        assert!(authorize_http_request(&good, "secret123", false).is_ok());
    }

    #[test]
    fn loopback_host_is_parsed_not_prefix_matched() {
        for host in ["127.0.0.1:8787", "127.0.0.2", "localhost:8787", "[::1]:8787"] {
            assert!(is_loopback_host(host), "{host}");
        }
        // Public DNS names that merely start like loopback: the
        // rebinding Hosts this check exists to reject.
        for host in [
            "127.evil.com:8787",
            "127.0.0.1.evil.com",
            "localhost.evil.com",
            "128.0.0.1",
            "[::2]:8787",
        ] {
            assert!(!is_loopback_host(host), "{host}");
        }
        assert!(!is_loopback_origin("http://127.evil.com:3000"));
        assert!(is_loopback_origin("http://127.0.0.1:3000"));
    }

    #[test]
    fn duplicate_security_headers_are_malformed_not_last_one_wins() {
        // The read loop still bounds itself by the first length…
        let head = "POST /mcp HTTP/1.1\r\nContent-Length: 2\r\nContent-Length: 999";
        assert_eq!(content_length_of(head), Some(2));
        // …but the parser refuses every duplicated security header,
        // so no checker can be shown a different Host/Origin/token
        // than the one that was authorized.
        for raw in [
            &b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nContent-Length: 999\r\n\r\n{}"[..],
            b"POST /mcp HTTP/1.1\r\nHost: evil.example\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer wrong\r\nAuthorization: Bearer secret123\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://attacker.site\r\nOrigin: http://127.0.0.1\r\nContent-Length: 2\r\n\r\n{}",
        ] {
            assert!(parse_http_request_full(raw).is_none(), "{raw:?}");
        }
    }

    #[test]
    fn consent_detail_never_carries_argument_values() {
        // Typing into a protected field asks with a generic label;
        // the detail must not undo that by embedding the secret.
        let detail = redacted_args_detail(
            "type_text",
            &json!({"id": "e7", "text": "do-not-show-this", "press_enter": true}),
        );
        assert!(!detail.contains("do-not-show"), "{detail}");
        assert!(detail.contains("text (text, 16 chars)"), "{detail}");
        assert!(detail.contains("values hidden"), "{detail}");
        assert_eq!(
            redacted_args_detail("click", &json!({})),
            "click with no arguments"
        );
    }

    #[test]
    fn blind_act_fails_closed_except_argument_judged_tools() {
        for tool in ["click", "type_text", "hotkey", "screenshot", "clipboard_write", "switch_tab", "made_up_tool"] {
            assert!(act_needs_foreground(tool), "{tool} must not run blind");
        }
        for tool in ["open_url", "open_app", "wait", "list_windows", "memory_read"] {
            assert!(!act_needs_foreground(tool), "{tool} is judged from its arguments");
        }
    }

    #[test]
    fn approval_does_not_survive_a_foreground_change() {
        assert!(foreground_still_approved(Some(42), Some((42, false))));
        assert!(!foreground_still_approved(Some(42), Some((43, false))), "different window");
        assert!(!foreground_still_approved(Some(42), Some((42, true))), "now excluded");
        assert!(!foreground_still_approved(Some(42), None), "unconfirmable");
        assert!(foreground_still_approved(None, Some((43, true))), "no foreground target approved");
        assert!(foreground_still_approved(Some(0), Some((43, false))), "unix zero hwnd cannot fence identity");
    }

    #[test]
    fn stdio_lines_are_capped_and_bad_utf8_does_not_kill_the_server() {
        let mut input = std::io::Cursor::new(b"{}\n".to_vec());
        assert!(matches!(
            read_capped_line(&mut input, 8).unwrap(),
            Some(CappedLine::Line(ref line)) if line == "{}\n"
        ));
        let mut input = std::io::Cursor::new(vec![b'x'; 64]);
        assert!(matches!(
            read_capped_line(&mut input, 8).unwrap(),
            Some(CappedLine::TooLong)
        ));
        let mut input = std::io::Cursor::new(vec![0xFF, b'\n']);
        assert!(matches!(
            read_capped_line(&mut input, 8).unwrap(),
            Some(CappedLine::Line(_))
        ));
        let mut input = std::io::Cursor::new(Vec::new());
        assert!(read_capped_line(&mut input, 8).unwrap().is_none());
    }

    #[test]
    fn stop_bypasses_dispatch_admission_when_full() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let _held = try_admit(&slots).expect("first dispatch admitted");
        assert!(matches!(
            admit_dispatch(&slots, "desktop_act"),
            DispatchAdmission::Refused
        ));
        // The kill switch is never refused by a flood of acts.
        assert!(matches!(
            admit_dispatch(&slots, "desktop_stop"),
            DispatchAdmission::StopBypass
        ));
    }

    #[test]
    fn stop_cancels_acts_queued_before_it_not_after() {
        let epoch = StopEpoch::new(0);
        let queued_before = epoch.load(std::sync::atomic::Ordering::SeqCst);
        epoch.fetch_add(1, std::sync::atomic::Ordering::SeqCst); // desktop_stop
        assert!(act_cancelled_by_stop(
            queued_before,
            epoch.load(std::sync::atomic::Ordering::SeqCst)
        ));
        let arrived_after = epoch.load(std::sync::atomic::Ordering::SeqCst);
        assert!(!act_cancelled_by_stop(
            arrived_after,
            epoch.load(std::sync::atomic::Ordering::SeqCst)
        ));
        assert_eq!(normalize_bind_addr("localhost:8787"), "127.0.0.1:8787");
        assert_eq!(normalize_bind_addr("127.0.0.1:8787"), "127.0.0.1:8787");
        assert_eq!(normalize_bind_addr("[::1]:8787"), "[::1]:8787");
    }

    #[test]
    fn http_admission_is_capped() {
        let slots = Arc::new(tokio::sync::Semaphore::new(1));
        let held = try_admit(&slots).expect("first connection admitted");
        assert!(try_admit(&slots).is_none(), "over-cap connection refused, not spawned");
        drop(held);
        assert!(try_admit(&slots).is_some());
    }

    #[test]
    fn mcp_bypass_all_persists_without_clobbering_other_settings() {
        let dir = std::env::temp_dir().join(format!("bua-mcp-bypass-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.json");
        let mut cfg = AppConfig::load_from(&path);
        cfg.confirm_dialog_enabled = true;
        cfg.excluded_apps = vec!["bank.exe".into()];
        cfg.save_to(&path).unwrap();

        persist_bypass_at(&path).unwrap();
        let saved = AppConfig::load_from(&path);
        assert!(!saved.confirm_dialog_enabled, "bypass persisted");
        assert_eq!(saved.excluded_apps, vec!["bank.exe".to_string()], "other settings kept");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
