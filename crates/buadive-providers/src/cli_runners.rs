use crate::discovery::{account_env, command_for_provider, resolve_executable, spawn_cli_command};
use crate::types::{TurnDelta, TurnRequest, TurnResponse};
use anyhow::{anyhow, Context, Result};
use buadive_core::{ByokConfig, ProviderKind, ReasoningEffort};
use base64::Engine;
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};

#[derive(Debug, Clone, Default)]
pub struct CliTurnOptions {
    pub isolated: bool,
    /// For session-capable CLIs like Grok (`--session-id` / `--resume`) and OpenCode (`--session`):
    /// `(session_id, is_resume)`.
    pub resume_session: Option<(String, bool)>,
    /// Populated when a CLI emits its server-assigned session ID (e.g. OpenCode JSON `sessionID`).
    pub captured_session_id: Option<Arc<parking_lot::Mutex<Option<String>>>>,
    /// Optional cancel notifier that immediately aborts the child process on Stop/steer.
    pub cancel_notify: Option<Arc<Notify>>,
}

/// The error message of a Claude stream-json `result` event, if
/// it is an error result. Shared shape with the warm path's
/// is_error check: an error result is never reply text.
fn claude_result_error(evt: &Value) -> Option<String> {
    if evt.get("type").and_then(|v| v.as_str()) != Some("result") {
        return None;
    }
    let is_error = evt.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false)
        || evt.get("subtype").and_then(|v| v.as_str()) == Some("error_during_execution");
    if !is_error {
        return None;
    }
    let msg = evt.get("result").and_then(|v| v.as_str()).unwrap_or("").trim();
    Some(if msg.is_empty() {
        "Claude returned an error result".to_string()
    } else {
        msg.to_string()
    })
}

/// One CLI stdout line cap, matching the 1 MiB reply bound below:
/// the bound was checked only after `lines().next_line()` returned
/// a whole line, so one newline-free runaway line grew memory
/// without limit for the full 45 s deadline. Reading chunk-wise
/// and refusing past the cap kills that growth at the source.
const MAX_CLI_LINE_BYTES: usize = 1024 * 1024;

async fn read_cli_line<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(pos) => {
                if buf.len() + pos > MAX_CLI_LINE_BYTES {
                    return Err(anyhow!(
                        "provider reply line exceeded {MAX_CLI_LINE_BYTES} bytes; cancelling"
                    ));
                }
                buf.extend_from_slice(&chunk[..pos]);
                reader.consume(pos + 1);
                break;
            }
            None => {
                if buf.len() + chunk.len() > MAX_CLI_LINE_BYTES {
                    return Err(anyhow!(
                        "provider reply line exceeded {MAX_CLI_LINE_BYTES} bytes; cancelling"
                    ));
                }
                buf.extend_from_slice(chunk);
                let n = chunk.len();
                reader.consume(n);
            }
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(Some(
        String::from_utf8(buf).context("provider reply was not valid UTF-8")?,
    ))
}

/// Executes a turn via non-ACP subscription CLI (`codex exec`, `claude -p --output-format stream-json`,
/// `opencode run`, `cursor-agent -p`, `grok`, `pi`).
pub async fn run_cli_turn(
    kind: &ProviderKind,
    account: Option<uuid::Uuid>,
    req: &TurnRequest,
    delta_tx: Option<mpsc::UnboundedSender<TurnDelta>>,
) -> Result<TurnResponse> {
    run_cli_turn_with_opts(kind, account, req, delta_tx, CliTurnOptions::default()).await
}

pub async fn run_cli_turn_with_opts(
    kind: &ProviderKind,
    account: Option<uuid::Uuid>,
    req: &TurnRequest,
    delta_tx: Option<mpsc::UnboundedSender<TurnDelta>>,
    opts: CliTurnOptions,
) -> Result<TurnResponse> {
    let started = Instant::now();
    let cmd_name = command_for_provider(kind);
    let exe = resolve_executable(cmd_name)
        .ok_or_else(|| anyhow!("CLI '{}' not found in PATH", cmd_name))?;

    let workdir = std::env::temp_dir().join(format!("buadive-cli-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&workdir)?;
    // Also dispose of temporary screen captures when a steer drops this future.
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    let _cleanup = Scratch(workdir.clone());

    let combined_prompt = if req.system_prompt.is_empty() {
        req.prompt.clone()
    } else {
        format!("{}\n\n{}", req.system_prompt, req.prompt)
    };

    let combined_prompt = if matches!(kind, ProviderKind::Codex) {
        format!("Produce the JSON input for a separate {} program. Its actions are implemented by BUA Dive after you respond. Do not call CLI tools.\n{combined_prompt}", buadive_core::paths::OS)
    } else {
        combined_prompt
    };

    // Materialize images to temp files for Codex `--image`
    let mut image_paths = Vec::new();
    for (i, img) in req.images.iter().enumerate() {
        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&img.base64_data) {
            let ext = if img.mime_type.contains("png") { "png" } else { "jpg" };
            let p = workdir.join(format!("screen-{}.{}", i + 1, ext));
            if std::fs::write(&p, bytes).is_ok() {
                image_paths.push(p);
            }
        }
    }

    let mut args: Vec<String> = Vec::new();
    match kind {
        ProviderKind::Codex => {
            anyhow::ensure!(!opts.isolated, "CLI isolation requires Codex app-server");
            args.extend([
                "exec".into(),
                "--skip-git-repo-check".into(),
                "--sandbox".into(),
                "read-only".into(),
                "--ephemeral".into(),
                "-c".into(),
                format!("model_reasoning_effort=\"{}\"", req.effort.as_str()),
            ]);
            append_codex_fast_args(&mut args, req.codex_fast);
            for p in &image_paths {
                args.push("--image".into());
                args.push(p.to_string_lossy().to_string());
            }
            if !req.model.is_empty() && req.model != "default" {
                args.push("--model".into());
                args.push(req.model.clone());
            }
            args.push("-".into());
        }
        ProviderKind::Claude => {
            if opts.isolated {
                args.push("--safe-mode".into());
            }
            args.extend([
                "-p".into(),
                "--tools".into(),
                "".into(),
                "--strict-mcp-config".into(),
                "--disable-slash-commands".into(),
                "--no-session-persistence".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--verbose".into(),
                "--include-partial-messages".into(),
                "--effort".into(),
                crate::claude_stream::claude_effort_arg(req.effort).into(),
            ]);
            if !req.model.is_empty() && req.model != "default" {
                args.push("--model".into());
                args.push(req.model.clone());
            }
        }
        ProviderKind::OpenCode => {
            args.extend(build_opencode_run_args(
                &req.model,
                opts.resume_session
                    .as_ref()
                    .and_then(|(sid, resuming)| resuming.then_some(sid.as_str())),
            ));
        }
        ProviderKind::Cursor => {
            args.extend(["-p".into(), "--output-format".into(), "text".into()]);
            if !req.model.is_empty() && req.model != "default" {
                args.push("--model".into());
                args.push(req.model.clone());
            }
        }
        ProviderKind::Grok => {
            let is_resume = opts
                .resume_session
                .as_ref()
                .is_some_and(|(_, resuming)| *resuming);
            let prompt_body = if is_resume {
                &req.prompt
            } else {
                &combined_prompt
            };
            let prompt_file = workdir.join("task.txt");
            std::fs::write(&prompt_file, prompt_body)?;
            args.extend([
                "--tools".into(),
                "".into(),
                "--disable-web-search".into(),
                "--no-memory".into(),
                "--no-plan".into(),
                "--no-subagents".into(),
                "--prompt-file".into(),
                prompt_file.to_string_lossy().to_string(),
            ]);
            // Always send it: omitting the flag leaves Grok's default
            // thinking on, so a stored None (ultra-fast preset, another
            // provider's value) silently ran at default effort. Grok
            // has no off switch; Low is the floor and is what the UI
            // offers (ProviderKind::supported_efforts).
            args.push("--reasoning-effort".into());
            args.push(
                if req.effort == ReasoningEffort::None {
                    "low"
                } else {
                    req.effort.as_str()
                }
                .into(),
            );
            if let Some((ref sid, resuming)) = opts.resume_session {
                if resuming {
                    args.push("--resume".into());
                    args.push(sid.clone());
                } else {
                    args.push("--session-id".into());
                    args.push(sid.clone());
                    args.push("--system-prompt-override".into());
                    args.push(crate::claude_stream::compact_base_prompt());
                }
            }
            if !req.model.is_empty() && req.model != "default" {
                args.push("--model".into());
                args.push(req.model.clone());
            }
        }
        ProviderKind::Pi => {
            let thinking = if req.effort == ReasoningEffort::None {
                "off"
            } else {
                req.effort.as_str()
            };
            args.extend([
                "--print".into(),
                "--no-tools".into(),
                "--thinking".into(),
                thinking.into(),
            ]);
            if !req.model.is_empty() && req.model != "default" {
                args.push("--model".into());
                args.push(req.model.clone());
            }
        }
        _ => return Err(anyhow!("unsupported CLI provider {:?}", kind)),
    }

    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let mut cmd = spawn_cli_command(&exe, &arg_refs);
    cmd.current_dir(&workdir)
        .env_clear()
        .envs(account_env(kind, account)?);
    if matches!(kind, ProviderKind::Claude) && req.effort == ReasoningEffort::None {
        cmd.env("MAX_THINKING_TOKENS", "0");
    }
    cmd
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    // Register the cancel waiter BEFORE spawn: notify_waiters has no
    // latch, so a Stop landing during spawn or the stdin write (up
    // to 10s) was lost when the waiter was only created for the
    // read phase.
    let cancel_arc = opts.cancel_notify.clone();
    let mut cancel_wait = cancel_arc.as_ref().map(|c| Box::pin(c.notified()));
    if let Some(wait) = cancel_wait.as_mut() {
        let _ = wait.as_mut().enable();
    }

    let mut child = cmd.spawn().with_context(|| format!("spawn {} failed", exe.display()))?;
    if let Some(mut stdin) = child.stdin.take() {
        if !matches!(kind, ProviderKind::Grok) {
            let resuming_opencode = matches!(kind, ProviderKind::OpenCode)
                && opts
                    .resume_session
                    .as_ref()
                    .is_some_and(|(_, resuming)| *resuming);
            let stdin_prompt = if resuming_opencode {
                req.prompt.as_str()
            } else {
                combined_prompt.as_str()
            };
            let write = tokio::time::timeout(
                Duration::from_secs(10),
                stdin.write_all(stdin_prompt.as_bytes()),
            );
            let written = if let Some(wait) = cancel_wait.as_mut() {
                tokio::select! {
                    biased;
                    _ = wait.as_mut() => {
                        let _ = child.kill().await;
                        return Err(anyhow!("{} turn cancelled", kind.short_name()));
                    }
                    r = write => r,
                }
            } else {
                write.await
            };
            written.context("Provider did not accept its prompt in time")??;
        }
        let _ = stdin.shutdown().await;
    }

    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout);
    let mut raw_text = String::new();
    let mut thoughts = String::new();

    let read_future = async {
        while let Some(line) = read_cli_line(&mut lines).await? {
            if matches!(kind, ProviderKind::Claude) {
                let t = line.trim();
                if t.starts_with('{') {
                    if let Ok(evt) = serde_json::from_str::<Value>(t) {
                        if evt.get("type").and_then(|v| v.as_str()) == Some("stream_event") {
                            if let Some(delta) = evt.pointer("/event/delta") {
                                let dtype = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                                if dtype == "thinking_delta" {
                                    if let Some(th) = delta.get("thinking").and_then(|v| v.as_str()) {
                                        thoughts.push_str(th);
                                        if let Some(ref tx) = delta_tx {
                                            let _ = tx.send(TurnDelta::Thought(th.to_string()));
                                        }
                                    }
                                } else if dtype == "text_delta" {
                                    if let Some(tx_s) = delta.get("text").and_then(|v| v.as_str()) {
                                        raw_text.push_str(tx_s);
                                        if let Some(ref tx) = delta_tx {
                                            let _ = tx.send(TurnDelta::Text(tx_s.to_string()));
                                        }
                                    }
                                }
                            }
                        } else if let Some(emsg) = claude_result_error(&evt) {
                            return Err(anyhow!("Claude error: {emsg}"));
                        } else if evt.get("type").and_then(|v| v.as_str()) == Some("result")
                            && raw_text.is_empty()
                        {
                            if let Some(r) = evt.get("result").and_then(|v| v.as_str()) {
                                raw_text.push_str(r);
                                if let Some(ref tx) = delta_tx {
                                    let _ = tx.send(TurnDelta::Text(r.to_string()));
                                }
                            }
                        }
                    }
                }
            } else if matches!(kind, ProviderKind::OpenCode) {
                if let Ok(evt) = serde_json::from_str::<Value>(line.trim()) {
                    if let Some(ref slot) = opts.captured_session_id {
                        if let Some(sid) = extract_opencode_session_id(&evt) {
                            *slot.lock() = Some(sid.to_string());
                        }
                    }
                    let etype = evt.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if etype == "text" {
                        if let Some(txt) = evt.pointer("/part/text").and_then(|v| v.as_str()) {
                            raw_text.push_str(txt);
                            if let Some(ref tx) = delta_tx {
                                let _ = tx.send(TurnDelta::Text(txt.to_string()));
                            }
                        }
                    } else if etype == "error" {
                        let emsg = evt
                            .pointer("/error/data/message")
                            .or_else(|| evt.pointer("/error/message"))
                            .or_else(|| evt.get("message"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("OpenCode CLI error");
                        return Err(anyhow!("{emsg}"));
                    }
                }
            } else {
                raw_text.push_str(&line);
                raw_text.push('\n');
            }
            // Same reply bound as the BYOK transports: a runaway CLI
            // must not grow memory without limit for 45 seconds.
            if raw_text.len() + thoughts.len() > 1024 * 1024 {
                return Err(anyhow!("provider reply exceeded 1048576 bytes; cancelling"));
            }
        }
        Ok::<_, anyhow::Error>(())
    };

    let read_res = if let Some(wait) = cancel_wait.as_mut() {
        tokio::select! {
            biased;
            _ = wait.as_mut() => {
                let _ = child.kill().await;
                return Err(anyhow!("{} turn cancelled", kind.short_name()));
            }
            r = tokio::time::timeout(Duration::from_secs(45), read_future) => r,
        }
    } else {
        tokio::time::timeout(Duration::from_secs(45), read_future).await
    };

    // Propagate the timeout before waiting. A stalled CLI used to keep the
    // notch running indefinitely even after the response deadline expired.
    read_res.context("Provider took more than 45 seconds to respond")??;
    let wait_res = if let Some(wait) = cancel_wait.as_mut() {
        tokio::select! {
            biased;
            _ = wait.as_mut() => {
                // kill_on_drop reaps the child as this returns.
                return Err(anyhow!("{} turn cancelled", kind.short_name()));
            }
            r = tokio::time::timeout(Duration::from_secs(3), child.wait()) => r,
        }
    } else {
        tokio::time::timeout(Duration::from_secs(3), child.wait()).await
    };
    let status = wait_res.context("Provider did not close after returning its response")??;
    anyhow::ensure!(status.success() || !raw_text.trim().is_empty(),
        "{} exited with {status}. Check sign-in under Settings → Providers.", kind.short_name());
    Ok(TurnResponse {
        raw_text,
        thoughts,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

/// Direct BYOK HTTP client (OpenAI, Anthropic, Gemini REST APIs).
pub async fn run_byok_turn(
    kind: &ProviderKind,
    byok: &ByokConfig,
    req: &TurnRequest,
) -> Result<TurnResponse> {
    let started = Instant::now();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .redirect(crate::byok::credential_redirect_policy())
        .build()?;

    let (raw_text, thoughts) = match kind {
        ProviderKind::FreebuffByok => crate::freebuff::send(byok, req, &[]).await?,
        ProviderKind::OpenAiByok | ProviderKind::NvidiaByok => {
            let (key, base, label) = byok
                .openai_compatible(kind)
                .ok_or_else(|| anyhow!("not an OpenAI-compatible provider"))?;
            if key.is_empty() {
                return Err(anyhow!("{label} API key is empty — set it in Settings"));
            }
            // Text-only NVIDIA models reject turns carrying screenshot
            // parts; capture notes claiming a frame is attached go too, and
            // a text-only turn is a plain string, not a parts array some
            // gateways reject on text-only models.
            let accepts = crate::byok::model_accepts_images(kind, &req.model);
            let user_content = if req.images.is_empty() || !accepts {
                let prompt = if accepts {
                    req.prompt.clone()
                } else {
                    crate::byok::strip_capture_notes(&req.prompt)
                };
                json!(prompt)
            } else {
                let mut user_parts = vec![json!({ "type": "text", "text": req.prompt })];
                for img in &req.images {
                    // Same truthful shaping as the warm client: NIM
                    // parts carry no undocumented detail field.
                    user_parts.push(crate::byok::image_url_part(kind, &req.model, img));
                }
                json!(user_parts)
            };
            let mut messages = Vec::with_capacity(2);
            if !req.system_prompt.is_empty() {
                messages.push(json!({ "role": "system", "content": req.system_prompt }));
            }
            messages.push(json!({ "role": "user", "content": user_content }));
            let body = crate::byok::openai_chat_body(
                kind,
                &req.model,
                req.effort,
                &req.prompt,
                messages,
                false,
            );
            let mut request = http
                .post(crate::byok::endpoint_url(base, "/chat/completions"))
                .bearer_auth(key)
                .header("User-Agent", crate::byok::buadive_user_agent())
                .json(&body);
            if crate::byok::is_opencode_gateway(base) {
                request = request.header("x-opencode-session", format!("ses_{}", uuid::Uuid::new_v4().simple()));
            }
            let resp = request.send().await.map_err(crate::byok::transport_error)?;
            let resp: Value = crate::byok::read_json_bounded(
                crate::byok::ensure_success(resp, key).await?,
            )
            .await?;
            crate::byok::non_stream_reply(&resp, crate::byok::SseVendor::OpenAi, key)?
        }
        ProviderKind::AnthropicByok => {
            if byok.anthropic_api_key.trim().is_empty() {
                return Err(anyhow!("Anthropic API key is empty — set it in Settings"));
            }
            let base = if byok.anthropic_base_url.trim().is_empty() {
                "https://api.anthropic.com"
            } else {
                byok.anthropic_base_url.trim_end_matches('/')
            };
            let endpoint = crate::byok::versioned_endpoint_url(base, "/messages");
            let mut content = Vec::with_capacity(req.images.len() + 1);
            for img in &req.images {
                content.push(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": img.mime_type,
                        "data": img.base64_data
                    }
                }));
            }
            content.push(json!({ "type": "text", "text": req.prompt }));
            let mut body = json!({
                "model": req.model,
                "max_tokens": if req.effort == ReasoningEffort::None {
                    crate::byok::byok_max_output_tokens(&req.prompt)
                } else {
                    4096
                },
                "messages": [{ "role": "user", "content": content }]
            });
            if !req.system_prompt.is_empty() {
                body["system"] = json!(req.system_prompt);
            }
            if req.effort == ReasoningEffort::None {
                body["thinking"] = json!({ "type": "disabled" });
            }
            let key = byok.anthropic_api_key.trim();
            let resp = http
                .post(endpoint)
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
                .json(&body)
                .send()
                .await
                .map_err(crate::byok::transport_error)?;
            let resp: Value = crate::byok::read_json_bounded(
                crate::byok::ensure_success(resp, key).await?,
            )
            .await?;
            crate::byok::non_stream_reply(&resp, crate::byok::SseVendor::Anthropic, key)?
        }
        ProviderKind::GeminiByok => {
            if byok.gemini_api_key.trim().is_empty() {
                return Err(anyhow!("Gemini API key is empty — set it in Settings"));
            }
            let base = if byok.gemini_base_url.trim().is_empty() {
                "https://generativelanguage.googleapis.com"
            } else {
                byok.gemini_base_url.trim_end_matches('/')
            };
            let mut parts = vec![json!({ "text": req.prompt })];
            for img in &req.images {
                parts.push(json!({
                    "inline_data": {
                        "mime_type": img.mime_type,
                        "data": img.base64_data
                    }
                }));
            }
            let mut body = json!({
                "contents": [{ "role": "user", "parts": parts }],
                "generationConfig": crate::byok::gemini_generation_config(&req.model, req.effort)
            });
            if !req.system_prompt.is_empty() {
                body["system_instruction"] = json!({ "parts": [{ "text": req.system_prompt }] });
            }
            if req.effort == ReasoningEffort::None {
                body["generationConfig"]["responseMimeType"] = json!("application/json");
                body["generationConfig"]["maxOutputTokens"] =
                    json!(crate::byok::byok_max_output_tokens(&req.prompt));
            }
            // One encoded path segment, like the warm client: a raw
            // model string here could traverse to another endpoint
            // or inject query parameters into the keyed request.
            let url = crate::byok::gemini_model_url(base, &req.model, "generateContent", None);
            let key = byok.gemini_api_key.trim();
            let resp = http
                .post(url)
                // reqwest errors include the URL, so the key must not be part of it.
                .header("x-goog-api-key", key)
                .json(&body)
                .send()
                .await
                .map_err(crate::byok::transport_error)?;
            let resp: Value = crate::byok::read_json_bounded(
                crate::byok::ensure_success(resp, key).await?,
            )
            .await?;
            crate::byok::non_stream_reply(&resp, crate::byok::SseVendor::Gemini, key)?
        }
        _ => return Err(anyhow!("not a BYOK provider")),
    };

    Ok(TurnResponse {
        raw_text,
        thoughts,
        elapsed_ms: started.elapsed().as_millis() as u64,
    })
}

fn redact_secret(text: &str, secret: &str) -> String {
    crate::byok::redact_secret(text, secret)
}

/// Bounded error-body snippet for connection-test failures: reading
/// the whole body to keep 120 chars lets a hostile gateway buffer
/// unbounded memory into a settings screen.
async fn error_snippet(resp: reqwest::Response, key: &str) -> String {
    let bytes = crate::byok::read_body_bounded(resp).await.unwrap_or_default();
    redact_secret(&String::from_utf8_lossy(&bytes), key)
        .chars()
        .take(120)
        .collect()
}

/// A ping reply must carry non-empty content: an empty 200 (thinking ate a
/// tiny cap, finish_reason=length) does not prove the model can answer.
async fn check_ping_reply(resp: reqwest::Response, key: &str, model: &str) -> Result<()> {
    let resp = crate::byok::ensure_success(resp, key)
        .await
        .with_context(|| format!("The key works, but {model} did not answer"))?;
    let body: Value = crate::byok::read_json_bounded(resp).await.unwrap_or(Value::Null);
    // Same extraction as a real turn, per vendor shape: thinking blocks,
    // thought parts and content-parts arrays must not read as empty.
    let text = [
        crate::byok::SseVendor::OpenAi,
        crate::byok::SseVendor::Anthropic,
        crate::byok::SseVendor::Gemini,
    ]
    .iter()
    .map(|vendor| crate::byok::extract_non_stream(&body, *vendor).0)
    .find(|t| !t.trim().is_empty())
    .unwrap_or_default();
    let finish = crate::byok::openai_finish_reason(&body)
        .or_else(|| crate::byok::anthropic_finish_reason(&body))
        .or_else(|| crate::byok::gemini_finish_reason(&body));
    crate::byok::ensure_ping_content(finish.as_deref(), &text, model)
}

/// Validates a BYOK API key & optional custom Base URL live, returning latency and model info.
pub async fn test_byok_connection(
    kind: &ProviderKind,
    byok: &ByokConfig,
    model: &str,
) -> Result<String> {
    let started = Instant::now();
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .redirect(crate::byok::credential_redirect_policy())
        .build()?;

    match kind {
        ProviderKind::OpenAiByok | ProviderKind::NvidiaByok => {
            let (key, base, label) = byok
                .openai_compatible(kind)
                .ok_or_else(|| anyhow!("not an OpenAI-compatible provider"))?;
            if key.is_empty() {
                return Err(anyhow!("Enter an {label} API key first"));
            }
            let resp = http
                .get(crate::byok::endpoint_url(base, "/models"))
                .bearer_auth(key)
                .header("User-Agent", crate::byok::buadive_user_agent())
                .send()
                .await
                .map_err(crate::byok::transport_error)
                .with_context(|| format!("Failed to reach {}", crate::byok::display_endpoint(base, "/models")))?;
            let status = resp.status();
            if status.is_success() {
                let json: Value = crate::byok::read_json_bounded(resp).await.unwrap_or(Value::Null);
                let count = json.get("data").and_then(|d| d.as_array()).map_or(0, |a| a.len());
                // Listing models does not prove this key can run the selected
                // one (NVIDIA NIM lists far more than a key may use), so ask it.
                let model = model.trim();
                if !model.is_empty() {
                    let asked = Instant::now();
                    let ping = http
                        .post(crate::byok::endpoint_url(base, "/chat/completions"))
                        .bearer_auth(key)
                        .header("User-Agent", crate::byok::buadive_user_agent())
                        // Hosted models can cold-start for most of a minute.
                        .timeout(Duration::from_secs(45))
                        // No-think ping: a thinking model under a tiny cap
                        // returns empty content and proves nothing.
                        .json(&crate::byok::openai_ping_body(kind, model))
                        .send()
                        .await
                        .map_err(|e| {
                            if e.is_timeout() {
                                anyhow!("The key works, but {model} gave no answer in 45 seconds. Try again or pick another model.")
                            } else {
                                anyhow!("The key works, but {model} did not answer: {:#}", crate::byok::transport_error(e))
                            }
                        })?;
                    check_ping_reply(ping, key, model).await?;
                    return Ok(format!(
                        "Connected · {model} answered in {}ms ({} models visible)",
                        asked.elapsed().as_millis(),
                        count
                    ));
                }
                return Ok(format!(
                    "Connected · {}ms ({} models visible)",
                    started.elapsed().as_millis(),
                    count
                ));
            }
            // Some OpenAI-compatible gateways disable GET /models; fallback to a no-think ping
            if status.as_u16() == 404 || status.as_u16() == 405 {
                let ping_model = if model.trim().is_empty() { "gpt-4.1-mini" } else { model.trim() };
                let mut ping = http
                    .post(crate::byok::endpoint_url(base, "/chat/completions"))
                    .bearer_auth(key)
                    .header("User-Agent", crate::byok::buadive_user_agent())
                    .json(&crate::byok::openai_ping_body(kind, ping_model));
                if crate::byok::is_opencode_gateway(base) {
                    ping = ping.header("x-opencode-session", format!("ses_{}", uuid::Uuid::new_v4().simple()));
                }
                let r2 = ping.send().await.map_err(crate::byok::transport_error)?;
                if r2.status().is_success() {
                    check_ping_reply(r2, key, ping_model).await?;
                    return Ok(format!("Connected · {}ms ({})", started.elapsed().as_millis(), ping_model));
                }
                let st2 = r2.status();
                let txt2 = error_snippet(r2, key).await;
                return Err(anyhow!("HTTP {} · {}", st2.as_u16(), txt2));
            }
            let body = error_snippet(resp, key).await;
            Err(anyhow!("HTTP {} · {}", status.as_u16(), body))
        }
        ProviderKind::AnthropicByok => {
            let key = byok.anthropic_api_key.trim();
            if key.is_empty() {
                return Err(anyhow!("Enter an Anthropic API key first"));
            }
            let base = if byok.anthropic_base_url.trim().is_empty() {
                "https://api.anthropic.com"
            } else {
                byok.anthropic_base_url.trim_end_matches('/')
            };
            let url = crate::byok::versioned_endpoint_url(base, "/models");
            let resp = http
                .get(&url)
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
                .send()
                .await
                .map_err(crate::byok::transport_error)
                .with_context(|| format!("Failed to reach {}", crate::byok::display_endpoint(&url, "")))?;
            let status = resp.status();
            if status.is_success() {
                let json: Value = crate::byok::read_json_bounded(resp).await.unwrap_or(Value::Null);
                let count = json.get("data").and_then(|d| d.as_array()).map_or(0, |a| a.len());
                // Listing models does not prove this key can run the selected
                // one (NVIDIA NIM lists far more than a key may use), so ask it.
                let model = model.trim();
                if !model.is_empty() {
                    let asked = Instant::now();
                    // Anthropic speaks /v1/messages with x-api-key, not
                    // OpenAI chat/completions with a bearer token: the
                    // copy-pasted OpenAI ping could never succeed here
                    // and sent the Anthropic key in the wrong header.
                    let messages_url = crate::byok::versioned_endpoint_url(base, "/messages");
                    let ping = http
                        .post(messages_url)
                        .header("x-api-key", key)
                        .header("anthropic-version", "2023-06-01")
                        .timeout(Duration::from_secs(45))
                        // No-think ping under a tiny cap, like a real
                        // effort-None turn.
                        .json(&json!({
                            "model": model,
                            "max_tokens": 64,
                            "thinking": { "type": "disabled" },
                            "messages": [{ "role": "user", "content": "Reply with OK." }]
                        }))
                        .send()
                        .await
                        .map_err(|e| {
                            if e.is_timeout() {
                                anyhow!("The key works, but {model} gave no answer in 45 seconds. Try again or pick another model.")
                            } else {
                                anyhow!("The key works, but {model} did not answer: {:#}", crate::byok::transport_error(e))
                            }
                        })?;
                    check_ping_reply(ping, key, model).await?;
                    return Ok(format!(
                        "Connected · {model} answered in {}ms ({} models visible)",
                        asked.elapsed().as_millis(),
                        count
                    ));
                }
                return Ok(format!(
                    "Connected · {}ms ({} models visible)",
                    started.elapsed().as_millis(),
                    count
                ));
            }
            let body = error_snippet(resp, key).await;
            Err(anyhow!("HTTP {} · {}", status.as_u16(), body))
        }
        ProviderKind::FreebuffByok => {
            crate::freebuff::probe(byok, model).await?;
            Ok(format!("Connected · {}ms", started.elapsed().as_millis()))
        }
        ProviderKind::GeminiByok => {
            let key = byok.gemini_api_key.trim();
            if key.is_empty() {
                return Err(anyhow!("Enter a Gemini API key first"));
            }
            let base = if byok.gemini_base_url.trim().is_empty() {
                "https://generativelanguage.googleapis.com"
            } else {
                byok.gemini_base_url.trim_end_matches('/')
            };
            let url = crate::byok::endpoint_url(base, "/v1beta/models");
            let resp = http
                .get(&url)
                // reqwest errors include the URL, so the key must not be part of it.
                .header("x-goog-api-key", key)
                .send()
                .await
                .map_err(crate::byok::transport_error)
                .with_context(|| format!("Failed to reach {}", crate::byok::display_endpoint(base, "/v1beta/models")))?;
            let status = resp.status();
            if status.is_success() {
                let json: Value = crate::byok::read_json_bounded(resp).await.unwrap_or(Value::Null);
                let count = json.get("models").and_then(|d| d.as_array()).map_or(0, |a| a.len());
                // The list can include models that this key can't use, so ask the selected one.
                let model = model.trim();
                if !model.is_empty() {
                    let asked = Instant::now();
                    let resp = http
                        .post(crate::byok::gemini_model_url(base, model, "generateContent", None))
                        // Busy models can take most of a minute.
                        .timeout(Duration::from_secs(60))
                        .header("x-goog-api-key", key)
                        .json(&json!({
                            "contents": [{ "role": "user", "parts": [{ "text": "Reply with OK." }] }],
                            "generationConfig": crate::byok::gemini_generation_config(model, ReasoningEffort::None)
                        }))
                        .send()
                        .await
                        .map_err(|e| {
                            if e.is_timeout() {
                                anyhow!("The key works, but {model} gave no answer in 60 seconds. Try again later or pick another model.")
                            } else {
                                anyhow!("The key works, but {model} did not answer: {:#}", crate::byok::transport_error(e))
                            }
                        })?;
                    check_ping_reply(resp, key, model).await?;
                    return Ok(format!("Connected · {model} answered in {}ms", asked.elapsed().as_millis()));
                }
                return Ok(format!(
                    "Connected · {}ms ({} models visible)",
                    started.elapsed().as_millis(),
                    count
                ));
            }
            let body = error_snippet(resp, key).await;
            Err(anyhow!("HTTP {} · {}", status.as_u16(), body))
        }
        _ => Err(anyhow!("API test is only for BYOK providers")),
    }
}

fn append_codex_fast_args(args: &mut Vec<String>, fast: bool) {
    if fast {
        args.extend(["-c".into(), r#"service_tier="priority""#.into()]);
    }
}

/// OpenCode CLI fallback: `opencode run` exposes no effort flag we
/// can send, so the shown effort applies only on the ACP path (when
/// the server advertises thought_level). This path runs the model's
/// default thinking — a fallback, never the primary transport.
fn build_opencode_run_args(model: &str, resume_session_id: Option<&str>) -> Vec<String> {
    let mut args = vec!["run".into(), "--format".into(), "json".into()];
    if let Some(sid) = resume_session_id.filter(|s| !s.trim().is_empty()) {
        args.push("--session".into());
        args.push(sid.to_string());
    }
    if !model.is_empty() && model != "default" {
        args.push("--model".into());
        args.push(model.to_string());
    }
    args
}

fn extract_opencode_session_id(evt: &Value) -> Option<&str> {
    evt.get("sessionID")
        .or_else(|| evt.get("sessionId"))
        .or_else(|| evt.pointer("/part/sessionID"))
        .or_else(|| evt.pointer("/part/sessionId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_error_result_is_an_error_not_reply_text() {
        // The one-shot fallback ignored is_error: an error result
        // was returned as the planner reply (and a non-zero exit
        // was excused because raw_text was non-empty), unlike the
        // warm stream-json path which checks it.
        let err = json!({"type":"result","subtype":"error_during_execution","is_error":true,"result":"boom"});
        assert_eq!(claude_result_error(&err).as_deref(), Some("boom"));
        let err2 = json!({"type":"result","is_error":true,"result":""});
        assert!(claude_result_error(&err2).is_some());
        let ok = json!({"type":"result","subtype":"success","is_error":false,"result":"{\"done\":\"ok\"}"});
        assert_eq!(claude_result_error(&ok), None);
    }

    #[tokio::test]
    async fn cli_line_reader_caps_a_single_runaway_line() {
        // The 1 MiB reply bound was checked only after a whole
        // line landed: one newline-free runaway line grew memory
        // without limit for the full 45 s deadline.
        let data = vec![b'x'; MAX_CLI_LINE_BYTES + 4096];
        let mut reader = BufReader::new(&data[..]);
        let err = read_cli_line(&mut reader).await.unwrap_err();
        assert!(format!("{err:#}").contains("exceeded"), "{err:#}");
        let mut reader = BufReader::new(&b"hello\r\nworld"[..]);
        assert_eq!(read_cli_line(&mut reader).await.unwrap().as_deref(), Some("hello"));
        assert_eq!(read_cli_line(&mut reader).await.unwrap().as_deref(), Some("world"));
        assert_eq!(read_cli_line(&mut reader).await.unwrap(), None);
    }

    #[test]
    fn codex_fallback_only_sets_priority_when_requested() {
        let mut args = vec!["exec".into()];
        append_codex_fast_args(&mut args, false);
        assert_eq!(args, ["exec"]);
        append_codex_fast_args(&mut args, true);
        assert_eq!(args, ["exec", "-c", r#"service_tier="priority""#]);
    }

    #[test]
    fn opencode_run_reuses_session_flag_and_extracts_session_id() {
        assert_eq!(
            build_opencode_run_args("opencode-go/gpt-6-luna", None),
            vec!["run", "--format", "json", "--model", "opencode-go/gpt-6-luna"]
        );
        assert_eq!(
            build_opencode_run_args("opencode-go/gpt-6-luna", Some("ses_abc123")),
            vec![
                "run",
                "--format",
                "json",
                "--session",
                "ses_abc123",
                "--model",
                "opencode-go/gpt-6-luna"
            ]
        );
        let top = json!({"type": "text", "sessionID": "ses_1", "part": {"text": "ok"}});
        assert_eq!(extract_opencode_session_id(&top), Some("ses_1"));
        let nested = json!({"type": "text", "part": {"sessionID": "ses_2", "text": "ok"}});
        assert_eq!(extract_opencode_session_id(&nested), Some("ses_2"));
    }

    #[tokio::test]
    async fn byok_turn_extracts_answer_past_thinking_blocks() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        async fn serve_once(body: &'static str) -> (String, tokio::task::JoinHandle<String>) {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let handle = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let n = sock.read(&mut buf).await.unwrap();
                let request = String::from_utf8_lossy(&buf[..n]).to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                request
            });
            (base, handle)
        }
        let req = TurnRequest {
            system_prompt: "SYS".into(),
            prompt: "USER GOAL: WhatsApp par sandesh bhejo\nनमस्ते".into(),
            images: vec![],
            model: "m".into(),
            effort: ReasoningEffort::None,
            codex_fast: false,
            new_session: true,
        };

        // Gemini: thought part first must not become the answer.
        let (base, srv) = serve_once(
            r#"{"candidates":[{"content":{"parts":[{"text":"planning","thought":true},{"text":"{\"done\":\"ok\"}"}]},"finishReason":"STOP"}]}"#,
        )
        .await;
        let cfg = ByokConfig {
            gemini_api_key: "test-key".into(),
            gemini_base_url: base,
            ..Default::default()
        };
        let r = run_byok_turn(&ProviderKind::GeminiByok, &cfg, &req).await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        assert_eq!(r.thoughts, "planning");
        let request = srv.await.unwrap();
        assert!(request.contains("\"maxOutputTokens\":2048"), "{request}");

        // Anthropic: thinking block first must not read as empty.
        let (base, srv) = serve_once(
            r#"{"content":[{"type":"thinking","thinking":"planning"},{"type":"text","text":"{\"done\":\"ok\"}"}],"stop_reason":"end_turn"}"#,
        )
        .await;
        let cfg = ByokConfig {
            anthropic_api_key: "test-key".into(),
            anthropic_base_url: base,
            ..Default::default()
        };
        let r = run_byok_turn(&ProviderKind::AnthropicByok, &cfg, &req).await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        assert_eq!(r.thoughts, "planning");
        let request = srv.await.unwrap();
        assert!(request.contains("\"max_tokens\":2048"), "{request}");

        // OpenAI-compatible: content as parts array.
        let (base, _srv) = serve_once(
            r#"{"choices":[{"message":{"content":[{"type":"text","text":"{\"done\":"},{"type":"text","text":"\"ok\"}"}]},"finish_reason":"stop"}]}"#,
        )
        .await;
        let cfg = ByokConfig {
            openai_api_key: "test-key".into(),
            openai_base_url: base,
            ..Default::default()
        };
        let r = run_byok_turn(&ProviderKind::OpenAiByok, &cfg, &req).await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
    }

    #[tokio::test]
    async fn anthropic_connection_test_pings_messages_not_chat_completions() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let mut requests = Vec::new();
            for body in [
                r#"{"data":[{"id":"claude-test"}]}"#,
                r#"{"content":[{"type":"text","text":"OK"}],"stop_reason":"end_turn"}"#,
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                // Read headers, then exactly Content-Length body bytes.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap();
                    if n == 0 { break; }
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_string();
                    if let Some(split) = text.find("\r\n\r\n") {
                        let want = text[..split]
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse::<usize>().ok()))
                            .unwrap_or(0);
                        if text.len() - (split + 4) >= want { break; }
                    }
                }
                requests.push(String::from_utf8_lossy(&buf).to_string());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            }
            requests
        });
        let cfg = ByokConfig {
            anthropic_api_key: "sk-ant-test".into(),
            anthropic_base_url: base,
            ..Default::default()
        };
        let out = test_byok_connection(&ProviderKind::AnthropicByok, &cfg, "claude-test")
            .await
            .unwrap();
        assert!(out.contains("claude-test answered"), "{out}");
        let requests = srv.await.unwrap();
        assert!(requests[0].starts_with("GET /v1/models"), "{}", requests[0]);
        assert!(requests[1].starts_with("POST /v1/messages"), "{}", requests[1]);
        assert!(!requests[1].contains("chat/completions"), "{}", requests[1]);
        let lower = requests[1].to_ascii_lowercase();
        assert!(lower.contains("x-api-key: sk-ant-test"), "{}", requests[1]);
        assert!(!lower.contains("authorization:"), "key must not ride as bearer: {}", requests[1]);
        assert!(requests[1].contains("\"thinking\":{\"type\":\"disabled\"}")
            || requests[1].contains("\"thinking\": {\"type\": \"disabled\"}")
            || requests[1].contains("disabled"), "{}", requests[1]);
    }

    #[test]
    fn redacts_api_keys_from_error_bodies() {
        let key = "AIzaSy-secret-key-1234";
        let leaked = format!("Upstream rejected key {key} in request");
        let clean = redact_secret(&leaked, key);
        assert!(!clean.contains(key));
        assert!(clean.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn gemini_turn_model_is_one_encoded_path_segment() {
        // run_byok_turn built the Gemini URL by string formatting:
        // a model id with '/'/'?' traversed to another endpoint with
        // the key header attached, bypassing gemini_model_url.
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let n = sock.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(), body
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            request
        });
        let cfg = ByokConfig {
            gemini_api_key: "test-key".into(),
            gemini_base_url: base,
            ..Default::default()
        };
        let req = TurnRequest {
            system_prompt: String::new(), prompt: "hi".into(), images: vec![],
            model: "../../files?key=evil".into(), effort: ReasoningEffort::None,
            codex_fast: false, new_session: true,
        };
        let r = run_byok_turn(&ProviderKind::GeminiByok, &cfg, &req).await.unwrap();
        assert_eq!(r.raw_text, "ok");
        let request = srv.await.unwrap();
        let line = request.lines().next().unwrap();
        assert_eq!(
            line,
            "POST /v1beta/models/..%2F..%2Ffiles%3Fkey%3Devil:generateContent HTTP/1.1",
            "{line}"
        );
    }
}
