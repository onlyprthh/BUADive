use crate::types::{TurnDelta, TurnRequest, TurnResponse};
use anyhow::{anyhow, Result};
use buadive_core::{ByokConfig, ProviderKind, ReasoningEffort};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex, Notify};

const MAX_BYOK_HISTORY_TURNS: usize = 10;
/// Each stored history entry (user or assistant) is capped to this many chars.
const MAX_BYOK_HISTORY_ENTRY_CHARS: usize = 1200;
/// Whole stored history budget; oldest turns drain first past this.
const MAX_BYOK_HISTORY_BYTES: usize = 12 * 1024;
/// Everything from this marker onward is the live screen snapshot: stale the
/// moment the next turn starts, and by far the largest part of a prompt, so
/// it never enters history.
const SCREEN_DOM_MARKER: &str = "CURRENT SCREEN UIA DOM";

fn cap_history_entry(text: &str) -> String {
    // Keep head (goal) + tail (last result / recovery notes), drop middle boilerplate.
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= MAX_BYOK_HISTORY_ENTRY_CHARS {
        return text.to_string();
    }
    let head: String = chars[..400].iter().collect();
    let tail: String = chars[chars.len() - 783..].iter().collect();
    format!("{head}\n...[trimmed]...\n{tail}")
}

/// The user side of a history turn: prompt up to the screen snapshot, capped.
fn compact_history_user(prompt: &str, image_count: usize) -> String {
    let kept = match prompt.find(SCREEN_DOM_MARKER) {
        Some(idx) => prompt[..idx].trim_end(),
        None => prompt.trim_end(),
    };
    let kept = if kept.is_empty() { "[current screen omitted from history]" } else { kept };
    if image_count == 0 {
        cap_history_entry(kept)
    } else {
        cap_history_entry(&format!("[{image_count} screenshot(s) attached]\n{kept}"))
    }
}

/// Append one turn, then drain oldest turns until the turn-count and total
/// byte budgets both hold.
fn push_history_turn(turns: &mut Vec<(String, String)>, user: String, assistant: &str) {
    turns.push((cap_history_entry(&user), cap_history_entry(assistant)));
    while turns.len() > MAX_BYOK_HISTORY_TURNS {
        turns.drain(0..1);
    }
    while turns.len() > 1
        && turns.iter().map(|(u, a)| u.len() + a.len()).sum::<usize>() > MAX_BYOK_HISTORY_BYTES
    {
        turns.drain(0..1);
    }
}

#[derive(Debug, Clone, Default)]
struct ByokSession {
    model: String,
    system_prompt: String,
    /// Stable conversation id for gateways that route by session (OpenCode Go's
    /// `x-opencode-session` header), regenerated whenever the session resets.
    session_id: String,
    /// Multi-turn `(user_text, assistant_text)` history (prior images omitted to keep payloads fast
    /// while preserving full step memory and prompt prefix KV-cache!).
    turns: Vec<(String, String)>,
}

/// OpenCode's gateway (zen/go) routes by a stable per-conversation session header.
pub(crate) fn is_opencode_gateway(base: &str) -> bool {
    reqwest::Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "opencode.ai" || h.ends_with(".opencode.ai"))
}

/// Identifies BUA Dive to gateways that ask clients to send their own user agent.
pub(crate) fn buadive_user_agent() -> String {
    format!("buadive/{}", env!("CARGO_PKG_VERSION"))
}

/// Persistent HTTP/2 keep-alive BYOK client with multi-turn session history, Anthropic prompt
/// caching, live SSE streaming, effort forwarding, and instant cancellation across OpenAI,
/// Anthropic, and Gemini REST APIs.
pub struct WarmByokClient {
    http: reqwest::Client,
    sessions: Arc<Mutex<HashMap<ProviderKind, ByokSession>>>,
    cancel_notify: Arc<Notify>,
    /// Gemini models that refused a request, and when to ask them again.
    resting: std::sync::Mutex<HashMap<String, Instant>>,
    /// Why another Gemini model took the last turn.
    handover: std::sync::Mutex<Option<String>>,
    gemini_patience: Duration,
}

impl Default for WarmByokClient {
    fn default() -> Self {
        Self::new()
    }
}

/// How long a provider may go without sending a byte before the request fails.
/// An idle limit, not a total one, so a long reply that keeps streaming is never cut off.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a Gemini model may stay silent before another one takes the turn.
const GEMINI_PATIENCE: Duration = Duration::from_secs(25);

/// Google limits each model separately and free keys reach those limits quickly, so other models
/// that free keys can use take the turn when the chosen one is at its limit, busy or silent.
fn gemini_stand_ins(model: &str) -> &'static [&'static str] {
    match model {
        "gemini-3.5-flash-lite" => &["gemini-3.1-flash-lite", "gemini-3.6-flash", "gemini-3.8-flash"],
        "gemini-helium" => &["gemini-3.8-flash", "gemini-3.6-flash", "gemini-3.5-flash-lite"],
        "gemini-3.8-flash" => &["gemini-3.6-flash", "gemini-3.5-flash-lite"],
        _ => &[],
    }
}

/// How long to leave a Gemini model alone after this error. None when another model would not help.
fn gemini_rest(error: &str) -> Option<Duration> {
    const HOUR: u64 = 3600;
    let secs = if error.contains("HTTP 429") {
        if error.contains(DAILY_LIMIT) {
            HOUR
        } else {
            let wait = error.split_once("Resets in ").and_then(|(_, s)| s.split_once('s')?.0.parse().ok());
            wait.unwrap_or(60).min(HOUR)
        }
    } else if error.contains("HTTP 404") {
        HOUR
    } else if error.contains("HTTP 5") || error.contains(SILENT) {
        60
    } else {
        return None;
    };
    Some(Duration::from_secs(secs))
}

const DAILY_LIMIT: &str = "Daily limit.";
const SILENT: &str = "did not answer in time";

impl WarmByokClient {
    pub fn new() -> Self {
        Self::with_idle_timeout(STREAM_IDLE_TIMEOUT)
    }

    fn with_idle_timeout(idle: Duration) -> Self {
        let http = reqwest::Client::builder()
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(4)
            .tcp_keepalive(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(idle)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            http,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            cancel_notify: Arc::new(Notify::new()),
            resting: Default::default(),
            handover: Default::default(),
            gemini_patience: GEMINI_PATIENCE,
        }
    }

    pub fn take_handover(&self) -> Option<String> {
        self.handover.lock().unwrap().take()
    }

    /// The chosen model and its stand-ins, without those that are resting.
    fn gemini_models(&self, chosen: &str, free_key: bool) -> Vec<String> {
        let stand_ins = if free_key { gemini_stand_ins(chosen) } else { &[] };
        let resting = self.resting.lock().unwrap();
        let ready: Vec<String> = std::iter::once(&chosen)
            .chain(stand_ins)
            .filter(|m| resting.get(**m).is_none_or(|until| *until <= Instant::now()))
            .map(|m| m.to_string())
            .collect();
        if ready.is_empty() { vec![chosen.to_string()] } else { ready }
    }

    pub fn cancel_inflight(&self) {
        self.cancel_notify.notify_waiters();
    }

    pub async fn reset_session(&self, kind: &ProviderKind) {
        self.sessions.lock().await.remove(kind);
    }

    /// Runs a stateless, lock-free sidecar prompt over the existing HTTP/2 pool (used for
    /// background pre-compaction without touching the active session's history or cancel signal).
    pub async fn run_sidecar_prompt(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        _effort: ReasoningEffort,
        system_prompt: &str,
        prompt: &str,
    ) -> Result<String> {
        // Sidecar compaction never thinks: it is background bookkeeping, and
        // a thinking budget here only delays it or returns empty content.
        let req = TurnRequest {
            system_prompt: system_prompt.to_string(),
            prompt: prompt.to_string(),
            images: Vec::new(),
            model: model.to_string(),
            effort: ReasoningEffort::None,
            codex_fast: false,
            new_session: true,
        };
        let empty: Vec<(String, String)> = Vec::new();
        let (raw_text, _) = match kind {
            ProviderKind::OpenAiByok | ProviderKind::NvidiaByok => {
                let session = format!("ses_{}", uuid::Uuid::new_v4().simple());
                self.send_openai(kind, byok, &req, &empty, &session, None).await?
            }
            ProviderKind::AnthropicByok => self.send_anthropic(byok, &req, &empty, None).await?,
            ProviderKind::FreebuffByok => crate::freebuff::send(byok, &req, &empty).await?,
            ProviderKind::GeminiByok => self.send_gemini(byok, &req, &empty, None).await?,
            _ => return Err(anyhow!("not a BYOK provider")),
        };
        Ok(raw_text.trim().to_string())
    }

    pub async fn send_turn(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        req: &TurnRequest,
        delta_tx: Option<mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<TurnResponse> {
        let started = Instant::now();
        let (history, session_id) = {
            let mut guard = self.sessions.lock().await;
            let entry = guard.entry(kind.clone()).or_default();
            if req.new_session
                || entry.model != req.model
                || entry.system_prompt != req.system_prompt
            {
                entry.model = req.model.clone();
                entry.system_prompt = req.system_prompt.clone();
                entry.turns.clear();
                entry.session_id.clear();
            }
            if entry.session_id.is_empty() {
                entry.session_id = format!("ses_{}", uuid::Uuid::new_v4().simple());
            }
            (entry.turns.clone(), entry.session_id.clone())
        };

        let fut = async {
            match kind {
                ProviderKind::OpenAiByok | ProviderKind::NvidiaByok => {
                    self.send_openai(kind, byok, req, &history, &session_id, delta_tx.as_ref()).await
                }
                ProviderKind::AnthropicByok => {
                    self.send_anthropic(byok, req, &history, delta_tx.as_ref()).await
                }
                ProviderKind::FreebuffByok => crate::freebuff::send(byok, req, &history).await,
                ProviderKind::GeminiByok => {
                    self.send_gemini(byok, req, &history, delta_tx.as_ref()).await
                }
                _ => Err(anyhow!("not a BYOK provider")),
            }
        };

        let cancel = self.cancel_notify.notified();
        let (raw_text, thoughts) = tokio::select! {
            biased;
            _ = cancel => return Err(anyhow!("BYOK request cancelled")),
            res = fut => res?,
        };

        // Persist compact multi-turn record for KV-cache & action memory on subsequent steps
        if !raw_text.trim().is_empty() {
            let mut guard = self.sessions.lock().await;
            let entry = guard.entry(kind.clone()).or_default();
            let compact_user = compact_history_user(&req.prompt, req.images.len());
            push_history_turn(&mut entry.turns, compact_user, &raw_text);
        }

        Ok(TurnResponse {
            raw_text,
            thoughts,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// OpenAI chat-completions transport, shared by OpenAI and NVIDIA NIM.
    async fn send_openai(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        req: &TurnRequest,
        history: &[(String, String)],
        session_id: &str,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<(String, String)> {
        let (key, base, label) = byok
            .openai_compatible(kind)
            .ok_or_else(|| anyhow!("not an OpenAI-compatible provider"))?;
        if key.is_empty() {
            return Err(anyhow!("{label} API key is empty — set it in Settings"));
        }

        let mut messages: Vec<Value> = Vec::with_capacity(history.len() * 2 + 2);
        if !req.system_prompt.is_empty() {
            messages.push(json!({ "role": "system", "content": req.system_prompt }));
        }
        for (u, a) in history {
            messages.push(json!({ "role": "user", "content": u }));
            messages.push(json!({ "role": "assistant", "content": a }));
        }
        if req.images.is_empty() || !model_accepts_images(&req.model) {
            // Text-only models (e.g. Nemotron Lightning) reject the whole turn
            // when a screenshot part is attached; the UIA text still grounds it.
            messages.push(json!({ "role": "user", "content": req.prompt }));
        } else {
            let mut user_parts = vec![json!({ "type": "text", "text": req.prompt })];
            for img in &req.images {
                let detail = if img.base64_data.len() <= 24_000 { "low" } else { "auto" };
                user_parts.push(json!({
                    "type": "image_url",
                    "image_url": {
                        "url": format!("data:{};base64,{}", img.mime_type, img.base64_data),
                        "detail": detail
                    }
                }));
            }
            messages.push(json!({ "role": "user", "content": user_parts }));
        }

        let body = openai_chat_body(kind, &req.model, req.effort, &req.prompt, messages, true);

        // Overload retry: 5xx (and 429 carrying Retry-After) plus transport
        // failures before any delta, jittered 400ms then 900ms, honoring
        // Retry-After when the provider sends one. Terminal errors and
        // failures after a delta surface immediately — a retry there could
        // repeat actions the partial reply already triggered.
        let mut attempt = 0u32;
        loop {
            attempt += 1;
            let mut request = self
                .http
                .post(format!("{}/chat/completions", base))
                .bearer_auth(key)
                .header("User-Agent", buadive_user_agent())
                .json(&body);
            if is_opencode_gateway(base) {
                request = request.header("x-opencode-session", session_id);
            }
            match request.send().await {
                Ok(resp) if resp.status().is_success() => {
                    let mut emitted = false;
                    match read_sse_or_json(resp, SseVendor::OpenAi, delta_tx, &mut emitted).await {
                        Ok(reply) => return Ok(reply),
                        Err(e) => {
                            let transport = e
                                .downcast_ref::<reqwest::Error>()
                                .is_some_and(|re| !re.is_timeout());
                            if attempt < 3 && !emitted && transport {
                                tokio::time::sleep(overload_retry_delay(attempt, None, jitter_ms()))
                                    .await;
                                continue;
                            }
                            return Err(e);
                        }
                    }
                }
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_retry_after);
                    if attempt < 3 && retryable_overload_status(status, retry_after) {
                        tokio::time::sleep(overload_retry_delay(attempt, retry_after, jitter_ms()))
                            .await;
                        continue;
                    }
                    return match ensure_success(resp, key).await {
                        Ok(_) => unreachable!("non-success status checked above"),
                        Err(e) => Err(e),
                    };
                }
                Err(e) => {
                    if attempt < 3 && !e.is_timeout() {
                        tokio::time::sleep(overload_retry_delay(attempt, None, jitter_ms())).await;
                        continue;
                    }
                    return Err(e.into());
                }
            }
        }
    }

    async fn send_anthropic(
        &self,
        byok: &ByokConfig,
        req: &TurnRequest,
        history: &[(String, String)],
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<(String, String)> {
        let key = byok.anthropic_api_key.trim();
        if key.is_empty() {
            return Err(anyhow!("Anthropic API key is empty — set it in Settings"));
        }
        let base = if byok.anthropic_base_url.trim().is_empty() {
            "https://api.anthropic.com"
        } else {
            byok.anthropic_base_url.trim_end_matches('/')
        };
        let endpoint = if base.ends_with("/v1") {
            format!("{}/messages", base)
        } else {
            format!("{}/v1/messages", base)
        };

        let mut messages: Vec<Value> = Vec::with_capacity(history.len() * 2 + 1);
        for (u, a) in history {
            messages.push(json!({ "role": "user", "content": u }));
            messages.push(json!({ "role": "assistant", "content": a }));
        }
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
        messages.push(json!({ "role": "user", "content": content }));

        // Mark system prompt with Anthropic ephemeral prompt caching for ~90% TTFT/token savings!
        let max_tok = if req.effort == ReasoningEffort::None {
            byok_max_output_tokens(&req.prompt)
        } else {
            4096
        };
        let mut body = json!({
            "model": req.model,
            "max_tokens": max_tok,
            "stream": true,
            "messages": messages
        });
        if req.effort == ReasoningEffort::None {
            body["thinking"] = json!({ "type": "disabled" });
        }
        if !req.system_prompt.is_empty() {
            body["system"] = json!([{
                "type": "text",
                "text": req.system_prompt,
                "cache_control": { "type": "ephemeral" }
            }]);
        }

        let resp = self
            .http
            .post(endpoint)
            .header("x-api-key", key)
            .header("anthropic-version", "2023-06-01")
            .json(&body)
            .send()
            .await?;
        let resp = ensure_success(resp, key).await?;

        read_sse_or_json(resp, SseVendor::Anthropic, delta_tx, &mut false).await
    }

    async fn send_gemini(
        &self,
        byok: &ByokConfig,
        req: &TurnRequest,
        history: &[(String, String)],
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<(String, String)> {
        let key = byok.gemini_api_key.trim();
        if key.is_empty() {
            return Err(anyhow!("Gemini API key is empty — set it in Settings"));
        }
        let base = if byok.gemini_base_url.trim().is_empty() {
            "https://generativelanguage.googleapis.com"
        } else {
            byok.gemini_base_url.trim_end_matches('/')
        };

        let mut contents: Vec<Value> = Vec::with_capacity(history.len() * 2 + 1);
        for (u, a) in history {
            contents.push(json!({ "role": "user", "parts": [{ "text": u }] }));
            contents.push(json!({ "role": "model", "parts": [{ "text": a }] }));
        }
        let mut parts = Vec::with_capacity(req.images.len() + 1);
        for img in &req.images {
            parts.push(json!({
                "inline_data": {
                    "mime_type": img.mime_type,
                    "data": img.base64_data
                }
            }));
        }
        parts.push(json!({ "text": req.prompt }));
        contents.push(json!({ "role": "user", "parts": parts }));

        let mut body = json!({ "contents": contents });
        if !req.system_prompt.is_empty() {
            body["system_instruction"] = json!({ "parts": [{ "text": req.system_prompt }] });
        }

        let mut models = self.gemini_models(&req.model, byok.gemini_free_key).into_iter().peekable();
        let mut refusals: Vec<String> = Vec::new();
        *self.handover.lock().unwrap() = None;
        loop {
            let model = models.next().unwrap_or_else(|| req.model.clone());
            let last = models.peek().is_none();
            body["generationConfig"] = gemini_generation_config(&model, req.effort);
            if req.effort == ReasoningEffort::None {
                body["generationConfig"]["responseMimeType"] = json!("application/json");
                // Newer models may still think a little, which counts as output.
                if !takes_thinking_level(&model) {
                    body["generationConfig"]["maxOutputTokens"] = json!(byok_max_output_tokens(&req.prompt));
                }
            }
            let url = format!("{base}/v1beta/models/{model}:streamGenerateContent?alt=sse");
            let patience = (!last).then_some(self.gemini_patience);
            let (answer, started) = self.ask_gemini(&url, key, &body, delta_tx, patience).await;
            let refusal = match &answer {
                Ok((text, _)) if text.trim().is_empty() => Some("empty answer".to_string()),
                // After the first word its actions may already run, so an error stands.
                Err(e) if !started => {
                    let e = format!("{e:#}");
                    gemini_rest(&e).map(|rest| {
                        self.resting.lock().unwrap().insert(model.clone(), Instant::now() + rest);
                        e
                    })
                }
                _ => None,
            };
            if let Some(refusal) = refusal.filter(|_| !last) {
                refusals.push(format!("{model}: {refusal}"));
                continue;
            }
            if model != req.model {
                refusals.push(format!("{model} took the turn."));
                let note = refusals.join("\n");
                tracing::info!("{note}");
                *self.handover.lock().unwrap() = Some(note);
            }
            return answer;
        }
    }

    /// Asks one model. Also tells whether it had started to answer.
    async fn ask_gemini(
        &self,
        url: &str,
        key: &str,
        body: &Value,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
        patience: Option<Duration>,
    ) -> (Result<(String, String)>, bool) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let answer = async {
            // reqwest errors include the URL, so the key must not be part of it.
            let resp = self.http.post(url).header("x-goog-api-key", key).json(body).send().await?;
            read_sse_or_json(ensure_success(resp, key).await?, SseVendor::Gemini, Some(&tx), &mut false).await
        };
        let silence = tokio::time::sleep(patience.unwrap_or_default());
        tokio::pin!(answer, silence);
        let mut started = false;
        let mut forward = |delta| {
            started = true;
            if let Some(tx) = delta_tx {
                let _ = tx.send(delta);
            }
            true
        };
        let mut waiting = patience.is_some();
        loop {
            tokio::select! {
                biased;
                Some(delta) = rx.recv() => waiting &= !forward(delta),
                res = &mut answer => {
                    while let Ok(delta) = rx.try_recv() {
                        forward(delta);
                    }
                    return (res, started);
                }
                _ = &mut silence, if waiting => return (Err(anyhow!("The model {SILENT}")), false),
            }
        }
    }
}

const MAX_ERROR_BODY_BYTES: usize = 8192;
const MAX_ERROR_SNIPPET_CHARS: usize = 320;

/// Checks an HTTP response status without discarding the provider's error body,
/// and redacts the request secret if a gateway ever echoes it back.
pub(crate) async fn ensure_success(
    mut resp: reqwest::Response,
    secret: &str,
) -> Result<reqwest::Response> {
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let mut raw = Vec::new();
    while raw.len() < MAX_ERROR_BODY_BYTES {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                let take = (MAX_ERROR_BODY_BYTES - raw.len()).min(chunk.len());
                raw.extend_from_slice(&chunk[..take]);
                if take < chunk.len() {
                    break;
                }
            }
            Ok(None) | Err(_) => break,
        }
    }
    let body = String::from_utf8_lossy(&raw);
    let mut detail = extract_error_detail(&body);
    if !secret.is_empty() && detail.contains(secret) {
        detail = detail.replace(secret, "[REDACTED]");
    }
    let reason = status.canonical_reason().unwrap_or("Error");
    if detail.is_empty() {
        Err(anyhow!("HTTP {} {}", status.as_u16(), reason))
    } else {
        Err(anyhow!("HTTP {} {}: {}", status.as_u16(), reason, detail))
    }
}

fn extract_error_detail(body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
        // Gemini streaming endpoints may wrap errors in a 1-element JSON array: `[{"error": {...}}]`.
        let root = val
            .as_array()
            .and_then(|arr| arr.first())
            .unwrap_or(&val);
        if let Some(err_obj) = root.get("error").and_then(|v| v.as_object()) {
            let mut parts: Vec<String> = Vec::new();
            for field in ["code", "type", "status", "message"] {
                if let Some(s) = err_obj.get(field).and_then(|v| v.as_str()) {
                    let s = s.trim();
                    if !s.is_empty() && !parts.iter().any(|p| p.eq_ignore_ascii_case(s)) {
                        parts.push(s.to_string());
                    }
                }
            }
            if !parts.is_empty() {
                return truncate_snippet(&parts.join(": ")) + &gemini_limit(err_obj);
            }
        }
        for key in ["error", "message", "detail"] {
            if let Some(s) = root.get(key).and_then(|v| v.as_str()) {
                let s = s.trim();
                if !s.is_empty() {
                    return truncate_snippet(s);
                }
            }
        }
    }
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_snippet(&collapsed)
}

/// Which limit was reached and when it ends, from the details of a Google error.
fn gemini_limit(error: &serde_json::Map<String, Value>) -> String {
    let Some(details) = error.get("details") else { return String::new() };
    if details.to_string().contains("PerDay") {
        return format!(" {DAILY_LIMIT}");
    }
    let delay = details.as_array().into_iter().flatten().find_map(|d| d.get("retryDelay")?.as_str());
    match delay.and_then(|d| d.trim_end_matches('s').parse::<f64>().ok()) {
        Some(secs) => format!(" Resets in {}s.", secs.ceil().max(1.0)),
        None => String::new(),
    }
}

fn truncate_snippet(s: &str) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= MAX_ERROR_SNIPPET_CHARS {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[derive(Clone, Copy)]
enum SseVendor {
    OpenAi,
    Anthropic,
    Gemini,
}

/// Reads a streamed or plain reply. `emitted` flips true on the first
/// content/thought delta, so callers can tell a pre-delta transport failure
/// (safe to retry) from a mid-reply one (not). A reply that ends on the
/// output-token limit with no content is a distinct error, never an
/// indistinguishable empty answer.
async fn read_sse_or_json(
    mut resp: reqwest::Response,
    vendor: SseVendor,
    delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    emitted: &mut bool,
) -> Result<(String, String)> {
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    if !is_sse {
        let body: Value = resp.json().await?;
        let text = extract_non_stream_text(&body, vendor);
        *emitted = !text.is_empty();
        ensure_not_length_truncated(extract_finish_reason(&body, vendor).as_deref(), &text)?;
        return Ok((text, String::new()));
    }

    let mut text = String::new();
    let mut thoughts = String::new();
    let mut finish_reason: Option<String> = None;
    // Keep raw bytes until a line is complete: a chunk can end inside a multi-byte character.
    let mut buf: Vec<u8> = Vec::new();

    while let Some(chunk) = resp.chunk().await? {
        buf.extend_from_slice(&chunk);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(&buf[..nl]).trim().to_string();
            buf.drain(..=nl);
            let Some(data) = line.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let Ok(evt) = serde_json::from_str::<Value>(data) else {
                continue;
            };
            consume_sse_event(&evt, vendor, &mut text, &mut thoughts, &mut finish_reason, emitted, delta_tx);
        }
    }

    // Drain any final line without trailing newline
    let tail = String::from_utf8_lossy(&buf);
    if let Some(data) = tail.trim().strip_prefix("data:").map(str::trim) {
        if !data.is_empty() && data != "[DONE]" {
            if let Ok(evt) = serde_json::from_str::<Value>(data) {
                consume_sse_event(&evt, vendor, &mut text, &mut thoughts, &mut finish_reason, emitted, delta_tx);
            }
        }
    }

    ensure_not_length_truncated(finish_reason.as_deref(), &text)?;
    Ok((text, thoughts))
}

fn consume_sse_event(
    evt: &Value,
    vendor: SseVendor,
    text: &mut String,
    thoughts: &mut String,
    finish_reason: &mut Option<String>,
    emitted: &mut bool,
    delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
) {
    if let Some(reason) = extract_finish_reason(evt, vendor) {
        *finish_reason = Some(reason);
    }
    match vendor {
        SseVendor::OpenAi => {
            if let Some(delta) = evt.pointer("/choices/0/delta") {
                if let Some(th) = delta
                    .get("reasoning_content")
                    .or_else(|| delta.get("reasoning"))
                    .and_then(|v| v.as_str())
                {
                    if !th.is_empty() {
                        *emitted = true;
                        thoughts.push_str(th);
                        if let Some(tx) = delta_tx {
                            let _ = tx.send(TurnDelta::Thought(th.to_string()));
                        }
                    }
                }
                if let Some(c) = delta.get("content").and_then(|v| v.as_str()) {
                    if !c.is_empty() {
                        *emitted = true;
                        text.push_str(c);
                        if let Some(tx) = delta_tx {
                            let _ = tx.send(TurnDelta::Text(c.to_string()));
                        }
                    }
                }
            }
        }
        SseVendor::Anthropic => {
            if evt.get("type").and_then(|v| v.as_str()) == Some("content_block_delta") {
                if let Some(delta) = evt.get("delta") {
                    let dtype = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if dtype == "thinking_delta" {
                        if let Some(th) = delta.get("thinking").and_then(|v| v.as_str()) {
                            if !th.is_empty() {
                                *emitted = true;
                        thoughts.push_str(th);
                                if let Some(tx) = delta_tx {
                                    let _ = tx.send(TurnDelta::Thought(th.to_string()));
                                }
                            }
                        }
                    } else if dtype == "text_delta" {
                        if let Some(c) = delta.get("text").and_then(|v| v.as_str()) {
                            if !c.is_empty() {
                                *emitted = true;
                        text.push_str(c);
                                if let Some(tx) = delta_tx {
                                    let _ = tx.send(TurnDelta::Text(c.to_string()));
                                }
                            }
                        }
                    }
                }
            }
        }
        SseVendor::Gemini => {
            if let Some(parts) = evt
                .pointer("/candidates/0/content/parts")
                .and_then(|v| v.as_array())
            {
                for part in parts {
                    let Some(txt) = part.get("text").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    if txt.is_empty() {
                        continue;
                    }
                    if part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                        *emitted = true;
                        thoughts.push_str(txt);
                        if let Some(tx) = delta_tx {
                            let _ = tx.send(TurnDelta::Thought(txt.to_string()));
                        }
                    } else {
                        *emitted = true;
                        text.push_str(txt);
                        if let Some(tx) = delta_tx {
                            let _ = tx.send(TurnDelta::Text(txt.to_string()));
                        }
                    }
                }
            }
        }
    }
}

fn extract_non_stream_text(resp: &Value, vendor: SseVendor) -> String {
    match vendor {
        SseVendor::OpenAi => resp
            .pointer("/choices/0/message/content")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        SseVendor::Anthropic => resp
            .pointer("/content/0/text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        SseVendor::Gemini => resp
            .pointer("/candidates/0/content/parts/0/text")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    }
}


/// Why a reply stopped, per vendor spelling (`finish_reason` / `stop_reason`
/// / `finishReason`), from a streamed event or a whole non-streamed body.
fn extract_finish_reason(resp: &Value, vendor: SseVendor) -> Option<String> {
    let value = match vendor {
        SseVendor::OpenAi => resp.pointer("/choices/0/finish_reason"),
        SseVendor::Anthropic => resp
            .pointer("/delta/stop_reason")
            .filter(|v| v.is_string())
            .or_else(|| resp.get("stop_reason")),
        SseVendor::Gemini => resp.pointer("/candidates/0/finishReason"),
    };
    value.and_then(|v| v.as_str()).map(str::to_string)
}

pub(crate) fn openai_finish_reason(resp: &Value) -> Option<String> {
    extract_finish_reason(resp, SseVendor::OpenAi)
}

pub(crate) fn anthropic_finish_reason(resp: &Value) -> Option<String> {
    extract_finish_reason(resp, SseVendor::Anthropic)
}

pub(crate) fn gemini_finish_reason(resp: &Value) -> Option<String> {
    extract_finish_reason(resp, SseVendor::Gemini)
}

/// Hitting the output-token limit with no content at all (thinking ate the
/// whole budget) must surface as itself, not as a generic empty answer.
pub(crate) fn ensure_not_length_truncated(finish_reason: Option<&str>, text: &str) -> Result<()> {
    let Some(reason) = finish_reason else { return Ok(()) };
    let hit_limit = matches!(
        reason.to_ascii_lowercase().as_str(),
        "length" | "max_tokens" | "max_output_tokens"
    );
    if hit_limit && text.trim().is_empty() {
        return Err(anyhow!(
            "Model hit the output token limit (finish_reason={reason}) before producing any \
             content — thinking likely consumed the whole budget. Lower the reasoning effort \
             or raise the output cap."
        ));
    }
    Ok(())
}

/// A connection-test ping only proves the model works if it actually said
/// something; an empty 200 (e.g. thinking ate a tiny cap) is a failure.
pub(crate) fn ensure_ping_content(
    finish_reason: Option<&str>,
    text: &str,
    model: &str,
) -> Result<()> {
    ensure_not_length_truncated(finish_reason, text)?;
    if text.trim().is_empty() {
        return Err(anyhow!(
            "The key works, but {model} returned an empty reply to the connection test."
        ));
    }
    Ok(())
}

/// NVIDIA routing gate: the NVIDIA provider kind, or an `nvidia/…` model id
/// reached through another OpenAI-compatible gateway.
pub(crate) fn is_nvidia_model(kind: &ProviderKind, model: &str) -> bool {
    *kind == ProviderKind::NvidiaByok
        || model.trim().to_ascii_lowercase().starts_with("nvidia/")
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NvidiaControls {
    /// Nemotron Super VL: documented control is `reasoning_effort` only.
    SuperVl,
    /// Nemotron Lightning: documented controls are `enable_thinking` +
    /// `reasoning_budget` only.
    Lightning,
}

fn nvidia_controls(kind: &ProviderKind, model: &str) -> Option<NvidiaControls> {
    if !is_nvidia_model(kind, model) {
        return None;
    }
    let m = model.trim().to_ascii_lowercase();
    if m.contains("lightning") {
        Some(NvidiaControls::Lightning)
    } else if m.contains("-vl") || m.contains("vision") || m.contains("super") {
        Some(NvidiaControls::SuperVl)
    } else if m.starts_with("nvidia/") {
        // Other nvidia/… Nemotron ids take the Lightning-style controls.
        Some(NvidiaControls::Lightning)
    } else {
        // NVIDIA kind with a foreign model id: no documented thinking
        // controls to send, so send none rather than guessing.
        None
    }
}

/// Chat-completions body with each model's documented thinking controls only.
/// Super VL gets `reasoning_effort` (none/low/high) and never
/// `chat_template_kwargs`/`reasoning_budget`; Lightning gets
/// `enable_thinking` + `reasoning_budget` (None 0, Low 256, Medium 1024,
/// High 2048) with `max_tokens = budget + 1536`, and never
/// `reasoning_effort`.
pub(crate) fn openai_chat_body(
    kind: &ProviderKind,
    model: &str,
    effort: ReasoningEffort,
    prompt: &str,
    messages: Vec<Value>,
    stream: bool,
) -> Value {
    let mut body = json!({ "model": model, "messages": messages, "stream": stream });
    match nvidia_controls(kind, model) {
        Some(NvidiaControls::SuperVl) => {
            body["temperature"] = json!(0.3);
            body["max_tokens"] = json!(match effort {
                ReasoningEffort::High | ReasoningEffort::XHigh => 4096,
                // No-think turns get the tight dynamic cap: a 2048 ceiling let
                // the model narrate/think in content for ~20s on trivial asks.
                ReasoningEffort::None => byok_max_output_tokens(prompt),
                _ => 2048,
            });
            body["reasoning_effort"] = json!(match effort {
                ReasoningEffort::None => "none",
                ReasoningEffort::High | ReasoningEffort::XHigh => "high",
                _ => "low",
            });
        }
        Some(NvidiaControls::Lightning) => {
            let budget: u32 = match effort {
                ReasoningEffort::None => 0,
                ReasoningEffort::Low => 256,
                ReasoningEffort::Medium => 1024,
                ReasoningEffort::High | ReasoningEffort::XHigh => 2048,
            };
            body["temperature"] = json!(0.3);
            body["chat_template_kwargs"] = json!({ "enable_thinking": budget > 0 });
            body["reasoning_budget"] = json!(budget);
            body["max_tokens"] = json!(if budget == 0 {
                byok_max_output_tokens(prompt)
            } else {
                budget + 1536
            });
        }
        None if is_nvidia_model(kind, model) => {
            // Unknown/foreign id under NVIDIA: never send zero controls —
            // unbounded server-default thinking was the largest latency hole.
            body["temperature"] = json!(0.3);
            body["reasoning_effort"] = json!("none");
            body["chat_template_kwargs"] = json!({ "enable_thinking": false });
            body["max_tokens"] = json!(byok_max_output_tokens(prompt));
        }
        None if is_openai_reasoning_model(model) => {
            body["reasoning_effort"] = json!(openai_reasoning_effort(model, effort));
            if effort == ReasoningEffort::None {
                body["max_completion_tokens"] = json!(byok_max_output_tokens(prompt));
            }
        }
        None => {
            body["temperature"] = json!(0.1);
            if effort == ReasoningEffort::None {
                body["max_tokens"] = json!(byok_max_output_tokens(prompt));
            }
        }
    }
    body
}

/// Connection-test ping body: always no-think, with a small output cap so a
/// thinking model cannot burn the whole budget before saying OK.
pub(crate) fn openai_ping_body(kind: &ProviderKind, model: &str) -> Value {
    let messages = vec![json!({ "role": "user", "content": "Reply with OK." })];
    let mut body = openai_chat_body(kind, model, ReasoningEffort::None, "Reply with OK.", messages, false);
    if is_openai_reasoning_model(model) && !is_nvidia_model(kind, model) {
        body.as_object_mut().unwrap().remove("max_tokens");
        body["max_completion_tokens"] = json!(64);
    } else {
        body.as_object_mut().unwrap().remove("max_completion_tokens");
        body["max_tokens"] = json!(64);
    }
    body
}

/// 5xx is overload and always retryable; 429 only when the provider says
/// when to come back (a bare 429 is usually quota, where retrying is futile).
fn retryable_overload_status(status: u16, _retry_after: Option<Duration>) -> bool {
    // NIM overload arrives as bare 429 too; bounded attempts cap quota waste.
    (500..=599).contains(&status) || status == 429
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    let secs: f64 = value.trim().parse().ok()?;
    if secs.is_finite() && secs >= 0.0 {
        Some(Duration::from_secs_f64(secs.min(30.0)))
    } else {
        None
    }
}

/// Jittered overload backoff: 400ms before the first retry, 900ms before
/// the second, plus up to +25% jitter. A provider `Retry-After` is a floor.
fn overload_retry_delay(retry_index: u32, retry_after: Option<Duration>, jitter_ms: u64) -> Duration {
    let base_ms: u64 = if retry_index <= 1 { 400 } else { 900 };
    let jittered = Duration::from_millis(base_ms + jitter_ms % (base_ms / 4 + 1));
    match retry_after {
        Some(after) => jittered.max(after.min(Duration::from_secs(30))),
        None => jittered,
    }
}

fn jitter_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| (d.subsec_nanos() % 251) as u64)
        .unwrap_or(0)
}

/// NVIDIA NIM hosts text-only and vision models behind one endpoint; only the
/// VL/vision ids accept `image_url` parts. Other gateways keep their images.
pub(crate) fn model_accepts_images(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    !m.starts_with("nvidia/") || m.contains("-vl") || m.contains("vision")
}

fn is_openai_reasoning_model(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("gpt-5")
        || m.starts_with("gpt-6")
}

fn byok_max_output_tokens(prompt: &str) -> u32 {
    let low = prompt.to_ascii_lowercase();
    if low.contains("draw_strokes")
        || low.contains("mspaint")
        || low.contains("blender")
        || low.contains("excalidraw")
        || low.contains("essay")
        || low.contains("story")
    {
        2048
    } else {
        512
    }
}

fn openai_reasoning_effort(model: &str, effort: ReasoningEffort) -> &'static str {
    if effort == ReasoningEffort::None {
        let m = model.trim().to_ascii_lowercase();
        if m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") {
            return "low";
        }
    }
    effort.as_str()
}

fn takes_thinking_level(model: &str) -> bool {
    ["gemini-3", "gemini-4", "helium"].iter().any(|family| model.contains(family))
}

/// Gemini 3 and newer take a thinking level instead of a token budget, and no temperature.
pub(crate) fn gemini_generation_config(model: &str, effort: ReasoningEffort) -> Value {
    let m = model.trim().to_ascii_lowercase();
    if takes_thinking_level(&m) {
        let level = match effort {
            // The lowest level there is. Neon and Carbon start at "low".
            ReasoningEffort::None if m.contains("flash") || m.contains("helium") => "minimal",
            ReasoningEffort::None => "low",
            ReasoningEffort::XHigh if m.contains("gemini-3") || m.contains("carbon") => "high",
            effort => effort.as_str(),
        };
        return json!({ "thinkingConfig": { "thinkingLevel": level } });
    }
    let mut config = json!({ "temperature": 0.1 });
    if let Some(budget) = gemini_thinking_budget(&m, effort) {
        config["thinkingConfig"] = json!({ "thinkingBudget": budget });
    }
    config
}

fn gemini_thinking_budget(model: &str, effort: ReasoningEffort) -> Option<u32> {
    let m = model.trim().to_ascii_lowercase();
    if !m.contains("2.5") {
        return None;
    }
    let is_flash = m.contains("flash") || m.contains("lite");
    Some(match effort {
        ReasoningEffort::None => if is_flash { 0 } else { 128 },
        ReasoningEffort::Low => if is_flash { 0 } else { 256 },
        ReasoningEffort::Medium => 1024,
        ReasoningEffort::High => 4096,
        ReasoningEffort::XHigh => 8192,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ChatImage;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn only_vision_nvidia_models_get_screenshots() {
        assert!(!model_accepts_images("nvidia/nemotron-3.5-lightning-30b-a3b"));
        assert!(model_accepts_images("nvidia/nemotron-3.5-super-vl-120b-a12b"));
        assert!(model_accepts_images("gpt-5.4-mini"));
    }

    #[test]
    fn opencode_gateway_uses_its_session_header() {
        assert!(is_opencode_gateway("https://opencode.ai/inference/go/openai/v1"));
        assert!(is_opencode_gateway("https://opencode.ai/zen/v1"));
        assert!(!is_opencode_gateway("https://api.openai.com/v1"));
        assert!(!is_opencode_gateway("https://notopencode.ai.example/v1"));
        assert!(buadive_user_agent().starts_with("buadive/"));
    }

    #[test]
    fn no_think_mode_maps_cleanly_for_openai_and_gemini() {
        assert_eq!(openai_reasoning_effort("gpt-5.4-mini", ReasoningEffort::None), "none");
        assert_eq!(openai_reasoning_effort("gpt-6-luna", ReasoningEffort::None), "none");
        assert_eq!(openai_reasoning_effort("o3-mini", ReasoningEffort::None), "low");
        assert_eq!(gemini_thinking_budget("gemini-2.5-flash", ReasoningEffort::None), Some(0));
        assert_eq!(gemini_thinking_budget("gemini-2.5-pro", ReasoningEffort::None), Some(128));
    }

    async fn spawn_mock_http(
        responses: Vec<(&'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            for (content_type, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_bytes = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len = 0usize;
                let mut header_end = None;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    req_bytes.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&req_bytes[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if req_bytes.len() >= he + content_len {
                            break;
                        }
                    }
                }
                captured.push(String::from_utf8_lossy(&req_bytes).to_string());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
            captured
        });
        (format!("http://{}", addr), handle)
    }

    /// Serves one SSE response whose events arrive `gap` apart, as a slow model streams.
    async fn spawn_drip_sse(events: Vec<String>, gap: Duration) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut tmp = [0u8; 8192];
            let _ = sock.read(&mut tmp).await;
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            for evt in events {
                tokio::time::sleep(gap).await;
                if sock.write_all(evt.as_bytes()).await.is_err() {
                    return;
                }
            }
            let _ = sock.shutdown().await;
        });
        base
    }

    fn openai_turn(base: String) -> (ByokConfig, TurnRequest) {
        (
            ByokConfig {
                openai_api_key: "sk-test".into(),
                openai_base_url: base,
                ..Default::default()
            },
            TurnRequest {
                system_prompt: "SYS".into(),
                prompt: "Go".into(),
                images: vec![],
                model: "gpt-5.4-mini".into(),
                effort: ReasoningEffort::High,
                codex_fast: false,
                new_session: true,
            },
        )
    }

    #[tokio::test]
    async fn a_stream_longer_than_the_idle_timeout_still_completes() {
        // Six events 200 ms apart take about 1.2 s, longer than the 500 ms limit, but the
        // connection is never idle for 500 ms, so the reply must arrive whole.
        let mut events: Vec<String> = ["{", "\\\"done\\\":", "\\\"a", "b", "c\\\"", "}"]
            .iter()
            .map(|t| format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"{t}\"}}}}]}}\n\n"))
            .collect();
        events.push("data: [DONE]\n\n".into());
        let base = spawn_drip_sse(events, Duration::from_millis(200)).await;
        let (cfg, req) = openai_turn(base);
        let r = WarmByokClient::with_idle_timeout(Duration::from_millis(500))
            .send_turn(&ProviderKind::OpenAiByok, &cfg, &req, None)
            .await
            .unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"abc\"}");
    }

    #[tokio::test]
    async fn a_stalled_stream_still_times_out() {
        let first = "data: {\"choices\":[{\"delta\":{\"content\":\"{\"}}]}\n\n".to_string();
        let base = spawn_drip_sse(
            vec![first, "data: [DONE]\n\n".into()],
            Duration::from_secs(3),
        )
        .await;
        let (cfg, req) = openai_turn(base);
        let started = std::time::Instant::now();
        let err = WarmByokClient::with_idle_timeout(Duration::from_millis(300))
            .send_turn(&ProviderKind::OpenAiByok, &cfg, &req, None)
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2), "{err:#}");
    }

    #[tokio::test]
    async fn openai_byok_key_is_not_forwarded_on_a_cross_host_redirect() {
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\\\"ok\\\"}\"}}]}\n\ndata: [DONE]\n\n".to_string();
        let (other, other_srv) = spawn_mock_http(vec![("text/event-stream", sse)]).await;
        let other_port = other.rsplit(':').next().unwrap().to_string();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let first = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let resp = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://localhost:{other_port}/chat/completions\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
            req
        });

        let cfg = ByokConfig {
            openai_api_key: "sk-test".into(),
            openai_base_url: base,
            ..Default::default()
        };
        let r = WarmByokClient::new()
            .send_turn(
                &ProviderKind::OpenAiByok,
                &cfg,
                &TurnRequest {
                    system_prompt: String::new(),
                    prompt: "hi".into(),
                    images: vec![],
                    model: "openai/gpt-4.1-mini".into(),
                    effort: ReasoningEffort::Low,
                    codex_fast: false,
                    new_session: true,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");

        let first_req = first.await.unwrap().to_ascii_lowercase();
        assert!(first_req.contains("authorization: bearer sk-test"));
        let redirected = other_srv.await.unwrap().remove(0).to_ascii_lowercase();
        assert!(redirected.starts_with("post /chat/completions"));
        assert!(!redirected.contains("authorization"));
        assert!(!redirected.contains("sk-test"));
    }

    #[tokio::test]
    async fn openai_byok_streams_sse_and_preserves_multiturn_history() {
        let sse1 = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"\\\"step1\\\"}\"}}]}\n\ndata: [DONE]\n\n".to_string();
        let sse2 = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\\\"step2\\\"}\"}}]}\n\ndata: [DONE]\n\n".to_string();
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", sse1),
            ("text/event-stream", sse2),
        ])
        .await;

        let client = WarmByokClient::new();
        let cfg = ByokConfig {
            openai_api_key: "sk-test".into(),
            openai_base_url: base,
            ..Default::default()
        };
        let r1 = client
            .send_turn(
                &ProviderKind::OpenAiByok,
                &cfg,
                &TurnRequest {
                    system_prompt: "SYS".into(),
                    prompt: "First turn".into(),
                    images: vec![],
                    model: "gpt-5.4-mini".into(),
                    effort: ReasoningEffort::Low,
                    codex_fast: false,
                    new_session: true,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(r1.raw_text, "{\"done\":\"step1\"}");

        let r2 = client
            .send_turn(
                &ProviderKind::OpenAiByok,
                &cfg,
                &TurnRequest {
                    system_prompt: "SYS".into(),
                    prompt: "Second turn".into(),
                    images: vec![],
                    model: "gpt-5.4-mini".into(),
                    effort: ReasoningEffort::Low,
                    codex_fast: false,
                    new_session: false,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(r2.raw_text, "{\"done\":\"step2\"}");

        let reqs = srv.await.unwrap();
        assert!(reqs[0].contains("\"reasoning_effort\":\"low\""));
        assert!(!reqs[0].contains("\"temperature\""));
        // Second turn MUST include Turn 1's user + assistant messages in history!
        assert!(reqs[1].contains("First turn"));
        assert!(reqs[1].contains("step1"));
        assert!(reqs[1].contains("Second turn"));
    }

    #[tokio::test]
    async fn anthropic_byok_enables_ephemeral_prompt_caching_and_streams_thinking() {
        let sse = concat!(
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"{\\\"done\\\":\\\"ok\\\"}\"}}\n\n"
        )
        .to_string();
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", sse)]).await;

        let client = WarmByokClient::new();
        let cfg = ByokConfig {
            anthropic_api_key: "sk-ant-test".into(),
            anthropic_base_url: base,
            ..Default::default()
        };
        let r = client
            .send_turn(
                &ProviderKind::AnthropicByok,
                &cfg,
                &TurnRequest {
                    system_prompt: "SYS_CACHED".into(),
                    prompt: "Check canvas".into(),
                    images: vec![ChatImage {
                        mime_type: "image/jpeg".into(),
                        base64_data: "XYZ".into(),
                    }],
                    model: "claude-sonnet-5-6".into(),
                    effort: ReasoningEffort::Low,
                    codex_fast: false,
                    new_session: true,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(r.thoughts, "plan");
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");

        let reqs = srv.await.unwrap();
        assert!(reqs[0].contains("\"cache_control\":{\"type\":\"ephemeral\"}"));
        assert!(reqs[0].contains("\"max_tokens\":4096"));
        assert!(reqs[0].contains("\"data\":\"XYZ\""));
    }

    #[tokio::test]
    async fn gemini_byok_streams_sse_thoughts_and_sets_low_thinking_budget() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"fast\",\"thought\":true}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"{\\\"done\\\":\\\"gem\\\"}\"}]}}]}\n\n"
        )
        .to_string();
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", sse)]).await;

        let client = WarmByokClient::new();
        let cfg = ByokConfig {
            gemini_api_key: "AIza-test".into(),
            gemini_base_url: base,
            ..Default::default()
        };
        let r = client
            .send_turn(
                &ProviderKind::GeminiByok,
                &cfg,
                &TurnRequest {
                    system_prompt: "SYS_GEM".into(),
                    prompt: "Go".into(),
                    images: vec![],
                    model: "gemini-2.5-flash".into(),
                    effort: ReasoningEffort::Low,
                    codex_fast: false,
                    new_session: true,
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(r.thoughts, "fast");
        assert_eq!(r.raw_text, "{\"done\":\"gem\"}");

        let reqs = srv.await.unwrap();
        assert!(reqs[0].contains("streamGenerateContent?alt=sse"));
        assert!(reqs[0].contains("\"thinkingBudget\":0"));
    }

    #[test]
    fn newer_gemini_models_take_a_thinking_level() {
        for (model, effort, level) in [
            ("gemini-helium", ReasoningEffort::Low, "low"),
            ("gemini-helium", ReasoningEffort::None, "minimal"),
            ("gemini-4-carbon", ReasoningEffort::None, "low"),
            ("gemini-helium", ReasoningEffort::XHigh, "xhigh"),
            ("gemini-4-neon", ReasoningEffort::XHigh, "xhigh"),
            ("gemini-4-carbon", ReasoningEffort::XHigh, "high"),
            ("gemini-3.5-flash-lite", ReasoningEffort::XHigh, "high"),
        ] {
            assert_eq!(
                gemini_generation_config(model, effort),
                json!({ "thinkingConfig": { "thinkingLevel": level } }),
                "{model}"
            );
        }
        assert_eq!(
            gemini_generation_config("gemini-2.5-pro", ReasoningEffort::Low),
            json!({ "temperature": 0.1, "thinkingConfig": { "thinkingBudget": 256 } })
        );
    }

    /// "Test API" in Settings shows errors as they are, so they must never contain the key.
    #[tokio::test]
    async fn gemini_errors_do_not_contain_the_api_key() {
        const KEY: &str = "AIza-secret-key";
        let request = TurnRequest {
            system_prompt: String::new(),
            prompt: "Go".into(),
            images: vec![],
            model: "gemini-2.5-flash".into(),
            effort: ReasoningEffort::Low,
            codex_fast: false,
            new_session: true,
        };
        let config = |base: String| ByokConfig {
            gemini_api_key: KEY.into(),
            gemini_base_url: base,
            ..Default::default()
        };

        // The provider rejects the request.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut bytes = vec![0u8; 4096];
            let n = sock.read(&mut bytes).await.unwrap();
            sock.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let _ = sock.shutdown().await;
            // Closing with unread request bytes could reset the connection.
            let _ = sock.read_to_end(&mut Vec::new()).await;
            String::from_utf8_lossy(&bytes[..n]).to_string()
        });
        let err = WarmByokClient::new()
            .send_turn(&ProviderKind::GeminiByok, &config(base.clone()), &request, None)
            .await
            .unwrap_err();
        let sent = server.await.unwrap();
        let shown = format!("{err:#}");
        assert!(shown.contains("429"), "{shown}");
        assert!(!shown.contains(KEY), "{shown}");
        assert!(sent.contains(&format!("x-goog-api-key: {KEY}")), "{sent}");
        assert!(!sent.lines().next().unwrap().contains(KEY), "{sent}");

        // The server is gone, so the connection itself fails.
        let err = WarmByokClient::new()
            .send_turn(&ProviderKind::GeminiByok, &config(base.clone()), &request, None)
            .await
            .unwrap_err();
        assert!(!format!("{err:#} {err:?}").contains(KEY), "{err:#}");
        let err = crate::test_byok_connection(&ProviderKind::GeminiByok, &config(base), "")
            .await
            .unwrap_err();
        assert!(!format!("{err:#} {err:?}").contains(KEY), "{err:#}");
    }

    #[tokio::test]
    async fn gemini_connection_test_sends_the_key_as_a_header() {
        let body = r#"{"models":[{"name":"models/gemini-2.5-flash"}]}"#.to_string();
        let (base, srv) = spawn_mock_http(vec![("application/json", body)]).await;
        let cfg = ByokConfig {
            gemini_api_key: "AIza-test".into(),
            gemini_base_url: base,
            ..Default::default()
        };
        let status = crate::test_byok_connection(&ProviderKind::GeminiByok, &cfg, "").await.unwrap();
        assert!(status.contains("1 models visible"), "{status}");
        let reqs = srv.await.unwrap();
        assert!(reqs[0].starts_with("GET /v1beta/models HTTP/1.1"), "{}", reqs[0]);
        assert!(reqs[0].contains("x-goog-api-key: AIza-test"), "{}", reqs[0]);
    }

    /// Answers each request through `reply`, which gets the model name. None keeps the request open.
    async fn gemini_server(
        reply: fn(&str) -> Option<(&'static str, &'static str)>,
    ) -> (ByokConfig, Arc<Mutex<Vec<(String, String)>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = ByokConfig {
            gemini_api_key: "AIza-test".into(),
            gemini_base_url: format!("http://{}", listener.local_addr().unwrap()),
            gemini_free_key: true,
            ..Default::default()
        };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            let mut silent = Vec::new();
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut request = String::new();
                // The body ends with the closing brace of the JSON object.
                while !request.contains("\r\n\r\n{") || !request.ends_with("}}}") {
                    let mut buf = [0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap();
                    assert!(n > 0, "{request}");
                    request.push_str(&String::from_utf8_lossy(&buf[..n]));
                }
                let model = request.split("/models/").nth(1).unwrap().split(':').next().unwrap().to_string();
                let answer = reply(&model);
                log.lock().await.push((model, request));
                let Some((status, body)) = answer else {
                    silent.push(sock);
                    continue;
                };
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                sock.write_all((head + body).as_bytes()).await.unwrap();
            }
        });
        (cfg, seen)
    }

    const DONE: &str = r#"{"candidates":[{"content":{"parts":[{"text":"done"}]}}]}"#;

    fn gemini_turn(model: &str, new_session: bool) -> TurnRequest {
        TurnRequest {
            system_prompt: String::new(),
            prompt: "Go".into(),
            images: vec![],
            model: model.into(),
            effort: ReasoningEffort::Low,
            codex_fast: false,
            new_session,
        }
    }

    #[tokio::test]
    async fn a_gemini_model_at_its_limit_hands_over_and_rests() {
        let (cfg, seen) = gemini_server(|model| {
            Some(match model {
                "gemini-3.5-flash-lite" => ("429 Too Many Requests", r#"{"error":{"message":"You exceeded your current quota","details":[{"retryDelay":"23.4s"}]}}"#),
                "gemini-3.1-flash-lite" => ("503 Service Unavailable", "{}"),
                _ => ("200 OK", DONE),
            })
        })
        .await;
        let client = WarmByokClient::new();
        for new_session in [true, false] {
            let turn = gemini_turn("gemini-3.5-flash-lite", new_session);
            let reply = client.send_turn(&ProviderKind::GeminiByok, &cfg, &turn, None).await.unwrap();
            assert_eq!(reply.raw_text, "done");
        }
        let note = client.take_handover().unwrap();
        assert!(note.ends_with("gemini-3.6-flash took the turn."), "{note}");
        let seen = seen.lock().await;
        let models: Vec<&str> = seen.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(models, ["gemini-3.5-flash-lite", "gemini-3.1-flash-lite", "gemini-3.6-flash", "gemini-3.6-flash"]);
        assert!(seen[3].1.contains(r#""text":"done""#), "the stand-in must know the earlier steps");
    }

    #[tokio::test]
    async fn only_free_gemini_keys_use_other_models() {
        let (mut cfg, seen) = gemini_server(|_| Some(("429 Too Many Requests", "{}"))).await;
        cfg.gemini_free_key = false;
        let turn = gemini_turn("gemini-helium", true);
        assert!(WarmByokClient::new().send_turn(&ProviderKind::GeminiByok, &cfg, &turn, None).await.is_err());
        assert_eq!(seen.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn a_silent_or_empty_gemini_model_hands_over() {
        let (cfg, seen) = gemini_server(|model| match model {
            "gemini-helium" => None,
            "gemini-3.8-flash" => Some(("200 OK", r#"{"candidates":[{"finishReason":"STOP"}]}"#)),
            _ => Some(("200 OK", DONE)),
        })
        .await;
        let mut client = WarmByokClient::new();
        client.gemini_patience = Duration::from_millis(300);
        let turn = gemini_turn("gemini-helium", true);
        let reply = client.send_turn(&ProviderKind::GeminiByok, &cfg, &turn, None).await.unwrap();
        assert_eq!(reply.raw_text, "done");
        let seen = seen.lock().await;
        let models: Vec<&str> = seen.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(models, ["gemini-helium", "gemini-3.8-flash", "gemini-3.6-flash"]);
    }

    #[tokio::test]
    async fn a_refused_gemini_key_is_not_tried_on_other_models() {
        let (cfg, seen) = gemini_server(|_| Some(("403 Forbidden", "{}"))).await;
        let turn = gemini_turn("gemini-helium", true);
        assert!(WarmByokClient::new().send_turn(&ProviderKind::GeminiByok, &cfg, &turn, None).await.is_err());
        assert_eq!(seen.lock().await.len(), 1);
    }

    #[test]
    fn google_errors_say_which_limit_was_reached() {
        let detail = |details: &str| {
            extract_error_detail(&format!(r#"[{{"error":{{"code":429,"message":"Quota exceeded","details":[{details}]}}}}]"#))
        };
        let minute = detail(r#"{"quotaId":"GenerateRequestsPerMinutePerProjectPerModel-FreeTier"},{"retryDelay":"23.4s"}"#);
        assert!(minute.ends_with("Quota exceeded Resets in 24s."), "{minute}");
        assert_eq!(gemini_rest(&format!("HTTP 429 Too Many Requests: {minute}")), Some(Duration::from_secs(24)));
        let day = detail(r#"{"violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]},{"retryDelay":"9s"}"#);
        assert_eq!(gemini_rest(&format!("HTTP 429 Too Many Requests: {day}")), Some(Duration::from_secs(3600)));
        assert_eq!(gemini_rest("HTTP 403 Forbidden"), None);
    }

    /// Google can list a model that this key can't use, so the test must ask the selected one.
    #[tokio::test]
    async fn gemini_connection_test_asks_the_selected_model() {
        let list = r#"{"models":[{"name":"models/gemini-2.5-flash"}]}"#.to_string();
        let config = |base: String| ByokConfig {
            gemini_api_key: "AIza-test".into(),
            gemini_base_url: base,
            ..Default::default()
        };

        let answer = r#"{"candidates":[{"content":{"parts":[{"text":"OK"}]}}]}"#.to_string();
        let (base, srv) =
            spawn_mock_http(vec![("application/json", list.clone()), ("application/json", answer)]).await;
        let status =
            crate::test_byok_connection(&ProviderKind::GeminiByok, &config(base), "gemini-helium").await.unwrap();
        assert!(status.contains("gemini-helium answered"), "{status}");
        let reqs = srv.await.unwrap();
        assert!(reqs[1].starts_with("POST /v1beta/models/gemini-helium:generateContent "), "{}", reqs[1]);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let gone = r#"{"error":{"code":404,"message":"This model models/gemini-2.5-flash is no longer available.","status":"NOT_FOUND"}}"#;
            for (status, body) in [("200 OK", list.as_str()), ("404 Not Found", gone)] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let _ = sock.read(&mut [0u8; 4096]).await.unwrap();
                let head = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                sock.write_all((head + body).as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
                // Closing with unread request bytes could reset the connection.
                let _ = sock.read_to_end(&mut Vec::new()).await;
            }
        });
        let err = crate::test_byok_connection(&ProviderKind::GeminiByok, &config(base), "gemini-2.5-flash")
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(format!("{err:#}").contains("no longer available"), "{err:#}");
    }

    /// Network chunks can end anywhere, including inside a multi-byte UTF-8 character.
    #[tokio::test]
    async fn sse_keeps_characters_split_across_network_chunks() {
        let expected = "café 日本語 🚀";
        let events = [
            (ProviderKind::OpenAiByok, json!({"choices": [{"delta": {"content": expected}}]})),
            (ProviderKind::AnthropicByok, json!({
                "type": "content_block_delta",
                "delta": {"type": "text_delta", "text": expected}
            })),
            (ProviderKind::GeminiByok, json!({
                "candidates": [{"content": {"parts": [{"text": expected}]}}]
            })),
        ];
        for (kind, event) in events {
            // The second form has no trailing newline, so it covers the end-of-stream path.
            for sse in [format!("data: {event}\n\n"), format!("data: {event}")] {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let (mut sock, _) = listener.accept().await.unwrap();
                    let mut request = [0u8; 4096];
                    let _ = sock.read(&mut request).await.unwrap();
                    let mut resp = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
                    // One HTTP chunk per byte splits every multi-byte character.
                    for byte in sse.bytes() {
                        resp.extend_from_slice(b"1\r\n");
                        resp.push(byte);
                        resp.extend_from_slice(b"\r\n");
                    }
                    resp.extend_from_slice(b"0\r\n\r\n");
                    sock.write_all(&resp).await.unwrap();
                    let _ = sock.shutdown().await;
                    // Closing with unread request bytes could reset the connection.
                    let _ = sock.read_to_end(&mut Vec::new()).await;
                });
                let cfg = ByokConfig {
                    openai_api_key: "test".into(),
                    openai_base_url: base.clone(),
                    anthropic_api_key: "test".into(),
                    anthropic_base_url: base.clone(),
                    gemini_api_key: "test".into(),
                    freebuff_api_key: String::new(),
                    gemini_base_url: base,
                    gemini_free_key: false,
                    ..Default::default()
                };
                let request = TurnRequest {
                    system_prompt: String::new(),
                    prompt: "Go".into(),
                    images: vec![],
                    model: "test-model".into(),
                    effort: ReasoningEffort::Low,
                    codex_fast: false,
                    new_session: true,
                };
                let (delta_tx, mut delta_rx) = mpsc::unbounded_channel();
                let reply = WarmByokClient::new()
                    .send_turn(&kind, &cfg, &request, Some(delta_tx))
                    .await
                    .unwrap();
                server.await.unwrap();
                assert_eq!(reply.raw_text, expected, "{kind:?}");
                assert!(matches!(delta_rx.try_recv(), Ok(TurnDelta::Text(t)) if t == expected));
            }
        }
    }

    #[tokio::test]
    async fn byok_errors_preserve_provider_reason_for_diagnosis_and_redact_keys() {
        use buadive_core::{diagnose_provider_error, FailureDiagnosis, NetworkSnapshot, NetworkStatus};

        let healthy = NetworkSnapshot {
            status: NetworkStatus::Healthy { rtt_ms: 25 },
            ..Default::default()
        };

        let cases = [
            (
                ProviderKind::OpenAiByok,
                "OpenAI",
                "429 Too Many Requests",
                r#"{"error":{"message":"You exceeded your current quota, please check your plan.","type":"insufficient_quota","code":"insufficient_quota"}}"#,
                "sk-secret-openai",
                FailureDiagnosis::QuotaExceeded,
                "quota reached",
            ),
            (
                ProviderKind::AnthropicByok,
                "Anthropic",
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"Your credit balance is too low to access the Anthropic API."}}"#,
                "sk-ant-secret",
                FailureDiagnosis::QuotaExceeded,
                "quota reached",
            ),
            (
                ProviderKind::GeminiByok,
                "Gemini",
                "400 Bad Request",
                r#"[{"error":{"code":400,"message":"API key not valid. Please pass a valid API key. (AIza-secret-echo)","status":"INVALID_ARGUMENT"}}]"#,
                "AIza-secret-echo",
                FailureDiagnosis::AuthRequired,
                "Settings",
            ),
        ];

        for (kind, provider_name, status_line, body, secret, expected_diag, expected_hint) in cases {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let status_owned = status_line.to_string();
            let body_owned = body.to_string();
            let server = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_buf = vec![0u8; 4096];
                let _ = sock.read(&mut req_buf).await.unwrap();
                let resp = format!(
                    "HTTP/1.1 {status_owned}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_owned}",
                    body_owned.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
                let _ = sock.read_to_end(&mut Vec::new()).await;
            });

            let cfg = ByokConfig {
                openai_api_key: secret.into(),
                openai_base_url: base.clone(),
                anthropic_api_key: secret.into(),
                anthropic_base_url: base.clone(),
                gemini_api_key: secret.into(),
                freebuff_api_key: String::new(),
                gemini_base_url: base,
                gemini_free_key: false,
                ..Default::default()
            };
            let request = TurnRequest {
                system_prompt: String::new(),
                prompt: "Go".into(),
                images: vec![],
                model: "test-model".into(),
                effort: ReasoningEffort::Low,
                codex_fast: false,
                new_session: true,
            };

            let err = WarmByokClient::new()
                .send_turn(&kind, &cfg, &request, None)
                .await
                .unwrap_err();
            server.await.unwrap();

            let shown = format!("{err:#}");
            assert!(!shown.contains(secret), "secret leaked for {provider_name}: {shown}");
            let (diag, msg) = diagnose_provider_error(&shown, "test-model", provider_name, &healthy);
            assert_eq!(diag, expected_diag, "wrong diagnosis for {provider_name} raw={shown} msg={msg}");
            assert!(msg.contains(expected_hint), "unexpected msg for {provider_name}: {msg} (raw={shown})");
        }
    }

    fn body_of(captured: &str) -> Value {
        serde_json::from_str(captured.split("\r\n\r\n").nth(1).unwrap()).unwrap()
    }

    #[test]
    fn nvidia_bodies_carry_only_documented_per_model_controls() {
        let msgs = || vec![json!({ "role": "user", "content": "Go" })];
        // Super VL: reasoning_effort only, for every stored effort.
        for (effort, want) in [
            (ReasoningEffort::None, "none"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "low"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::XHigh, "high"),
        ] {
            let body = openai_chat_body(
                &ProviderKind::NvidiaByok,
                "nvidia/nemotron-3.5-super-vl-120b-a12b",
                effort, "Go", msgs(), true,
            );
            assert_eq!(body["reasoning_effort"], want, "{effort:?}");
            assert!(body.get("chat_template_kwargs").is_none(), "{body}");
            assert!(body.get("reasoning_budget").is_none(), "{body}");
        }
        // Lightning: enable_thinking + reasoning_budget only, capped output.
        for (effort, budget) in [
            (ReasoningEffort::None, 0),
            (ReasoningEffort::Low, 256),
            (ReasoningEffort::Medium, 1024),
            (ReasoningEffort::High, 2048),
            (ReasoningEffort::XHigh, 2048),
        ] {
            let body = openai_chat_body(
                &ProviderKind::NvidiaByok,
                "nvidia/nemotron-3.5-lightning-30b-a3b",
                effort, "Go", msgs(), true,
            );
            assert_eq!(body["reasoning_budget"], budget, "{effort:?}");
            assert_eq!(body["chat_template_kwargs"]["enable_thinking"], budget > 0);
            assert_eq!(body["max_tokens"], if budget==0 {512} else {budget+1536}, "{effort:?}");
            assert!(body.get("reasoning_effort").is_none(), "{body}");
        }
        // Gate: nvidia/ prefix through another gateway, and bare ids under
        // the NVIDIA kind, both get their model's controls.
        let via_gateway = openai_chat_body(
            &ProviderKind::OpenAiByok, "nvidia/nemotron-3.5-lightning-30b-a3b",
            ReasoningEffort::None, "Go", msgs(), true,
        );
        assert_eq!(via_gateway["reasoning_budget"], 0);
        let bare = openai_chat_body(
            &ProviderKind::NvidiaByok, "nemotron-3.5-super-vl-120b-a12b",
            ReasoningEffort::None, "Go", msgs(), true,
        );
        assert_eq!(bare["reasoning_effort"], "none");
        // Ping bodies are no-think with a small cap for both models.
        let ping = openai_ping_body(&ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-super-vl-120b-a12b");
        assert_eq!(ping["reasoning_effort"], "none");
        assert_eq!(ping["max_tokens"], 64);
        let ping = openai_ping_body(&ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-lightning-30b-a3b");
        assert_eq!(ping["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(ping["reasoning_budget"], 0);
        assert_eq!(ping["max_tokens"], 64);
        assert!(ping.get("reasoning_effort").is_none());
    }

    #[test]
    fn byok_history_strips_screen_dom_caps_entries_and_drains_oldest() {
        let prompt = format!("Open WhatsApp\n\nCURRENT SCREEN UIA DOM:\n{}", "x".repeat(5000));
        let user = compact_history_user(&prompt, 1);
        assert_eq!(user, "[1 screenshot(s) attached]\nOpen WhatsApp");
        assert!(!user.contains("CURRENT SCREEN"));
        // Entry cap is in chars, not bytes.
        assert_eq!(cap_history_entry(&"é".repeat(2000)).chars().count(), 1200);

        let mut turns: Vec<(String, String)> = Vec::new();
        for i in 0..10 {
            push_history_turn(&mut turns, format!("turn{i} {}", "u".repeat(1190)), &"a".repeat(1190));
        }
        let total: usize = turns.iter().map(|(u, a)| u.len() + a.len()).sum();
        assert!(total <= MAX_BYOK_HISTORY_BYTES, "total {total}");
        assert!(turns.len() < 10, "oldest drained to fit the byte budget");
        assert!(turns.last().unwrap().0.starts_with("turn9"), "newest kept");
        assert!(!turns.first().unwrap().0.starts_with("turn0"), "oldest drained first");
        for (u, a) in &turns {
            assert!(u.chars().count() <= 1200 && a.chars().count() <= 1200);
        }
    }

    #[test]
    fn overload_retry_delay_is_jittered_and_honors_retry_after() {
        assert!(retryable_overload_status(503, None));
        assert!(retryable_overload_status(500, None));
        assert!(retryable_overload_status(429, None), "NIM bare 429 is overload");
        assert!(retryable_overload_status(429, Some(Duration::from_secs(2))));
        assert!(!retryable_overload_status(400, Some(Duration::from_secs(2))));
        let first = overload_retry_delay(1, None, 0);
        assert_eq!(first, Duration::from_millis(400));
        let jittered = overload_retry_delay(1, None, 10_000);
        assert!(jittered > first && jittered <= Duration::from_millis(500), "{jittered:?}");
        assert_eq!(overload_retry_delay(2, None, 0), Duration::from_millis(900));
        assert_eq!(
            overload_retry_delay(1, Some(Duration::from_secs(3)), 0),
            Duration::from_secs(3),
            "Retry-After is a floor"
        );
        assert_eq!(parse_retry_after("2"), Some(Duration::from_secs(2)));
        assert_eq!(parse_retry_after("1.5"), Some(Duration::from_millis(1500)));
        assert_eq!(parse_retry_after("soon"), None);
    }

    #[test]
    fn length_finish_with_empty_content_is_distinct() {
        for reason in ["length", "max_tokens", "MAX_TOKENS"] {
            let err = ensure_not_length_truncated(Some(reason), "  ").unwrap_err();
            assert!(format!("{err:#}").contains(&format!("finish_reason={reason}")), "{err:#}");
        }
        assert!(ensure_not_length_truncated(Some("length"), "{\"done\":\"ok\"}").is_ok());
        assert!(ensure_not_length_truncated(Some("stop"), "").is_ok());
        assert!(ensure_ping_content(Some("stop"), "", "m").is_err());
        assert!(ensure_ping_content(Some("stop"), "OK", "m").is_ok());
    }

    /// Like `spawn_mock_http`, but each reply carries its own status line and
    /// extra headers (for overload / Retry-After sequences).
    async fn spawn_status_mock_http(
        responses: Vec<(&'static str, &'static str, String)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            for (status, extra, body) in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut req_bytes = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len = 0usize;
                let mut header_end = None;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    if n == 0 { break; }
                    req_bytes.extend_from_slice(&tmp[..n]);
                    if header_end.is_none() {
                        if let Some(pos) = req_bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            header_end = Some(pos + 4);
                            let hdr = String::from_utf8_lossy(&req_bytes[..pos]);
                            for line in hdr.lines() {
                                if let Some((k, v)) = line.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        content_len = v.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(he) = header_end {
                        if req_bytes.len() >= he + content_len { break; }
                    }
                }
                captured.push(String::from_utf8_lossy(&req_bytes).to_string());
                let ctype = if body.starts_with("data:") { "text/event-stream" } else { "application/json" };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
                    body.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
            captured
        });
        (format!("http://{}", addr), handle)
    }

    fn nvidia_cfg(base: String) -> ByokConfig {
        ByokConfig { nvidia_api_key: "nvapi-test".into(), nvidia_base_url: base, ..Default::default() }
    }

    fn nvidia_turn(model: &str, effort: ReasoningEffort) -> TurnRequest {
        TurnRequest {
            system_prompt: "SYS".into(),
            prompt: "Go\n\nCURRENT SCREEN UIA DOM:\n[item] Chat".into(),
            images: vec![],
            model: model.into(),
            effort,
            codex_fast: false,
            new_session: true,
        }
    }

    const OK_SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\\\"ok\\\"}\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";

    #[tokio::test]
    async fn nvidia_turn_bodies_are_captured_per_model() {
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", OK_SSE.to_string()),
            ("text/event-stream", OK_SSE.to_string()),
        ]).await;
        let cfg = nvidia_cfg(base);
        let client = WarmByokClient::new();
        client.send_turn(&ProviderKind::NvidiaByok, &cfg,
            &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        client.send_turn(&ProviderKind::NvidiaByok, &cfg,
            &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::Low), None)
            .await.unwrap();
        let reqs = srv.await.unwrap();
        let super_body = body_of(&reqs[0]);
        assert_eq!(super_body["reasoning_effort"], "none");
        assert!(super_body.get("chat_template_kwargs").is_none());
        assert!(super_body.get("reasoning_budget").is_none());
        let lightning_body = body_of(&reqs[1]);
        assert_eq!(lightning_body["chat_template_kwargs"]["enable_thinking"], true);
        assert_eq!(lightning_body["reasoning_budget"], 256);
        assert_eq!(lightning_body["max_tokens"], 256 + 1536);
        assert!(lightning_body.get("reasoning_effort").is_none());
    }

    #[tokio::test]
    async fn overload_5xx_and_retry_after_429_retry_the_same_body() {
        let (base, srv) = spawn_status_mock_http(vec![
            ("503 Service Unavailable", "", "{}".to_string()),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let started = Instant::now();
        let r = WarmByokClient::new()
            .send_turn(&ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        assert!(started.elapsed() >= Duration::from_millis(400), "{:?}", started.elapsed());
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(body_of(&reqs[0]), body_of(&reqs[1]), "retry resends the same body");

        let (base, srv) = spawn_status_mock_http(vec![
            ("429 Too Many Requests", "Retry-After: 1\r\n", "{}".to_string()),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let started = Instant::now();
        WarmByokClient::new()
            .send_turn(&ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        assert!(started.elapsed() >= Duration::from_secs(1), "Retry-After honored: {:?}", started.elapsed());
        assert_eq!(srv.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn transport_failure_before_any_delta_retries() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            // First connection dies without a response byte.
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            drop(sock);
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                OK_SSE.len(), OK_SSE
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
        });
        let r = WarmByokClient::new()
            .send_turn(&ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        server.await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
    }

    #[tokio::test]
    async fn length_finish_with_only_thinking_surfaces_distinctly() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"planning…\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n"
        ).to_string();
        let (base, _srv) = spawn_mock_http(vec![("text/event-stream", sse)]).await;
        let err = WarmByokClient::new()
            .send_turn(&ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::High), None)
            .await.unwrap_err();
        assert!(format!("{err:#}").contains("finish_reason=length"), "{err:#}");
    }

    #[tokio::test]
    async fn sidecar_and_readiness_are_no_think() {
        // Sidecar: caller asks High, wire must still be no-think.
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", OK_SSE.to_string())]).await;
        WarmByokClient::new()
            .run_sidecar_prompt(&ProviderKind::NvidiaByok, &nvidia_cfg(base),
                "nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::High, "SYS", "compact")
            .await.unwrap();
        let body = body_of(&srv.await.unwrap()[0]);
        assert_eq!(body["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(body["reasoning_budget"], 0);

        // Readiness probe: configured effort High, probe body no-think.
        let ready_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\\\"READY\\\"}\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string();
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", ready_sse)]).await;
        let engine = crate::ProviderEngine::new();
        engine.ensure_ready(
            &ProviderKind::NvidiaByok, &nvidia_cfg(base),
            "nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::High, false,
            Duration::from_secs(60), |t| t.contains("READY"),
        ).await.unwrap();
        let body = body_of(&srv.await.unwrap()[0]);
        assert_eq!(body["reasoning_effort"], "none");
        assert!(body.get("reasoning_budget").is_none());
    }

    #[tokio::test]
    async fn nvidia_test_ping_is_no_think_and_requires_content() {
        let models = r#"{"data":[{"id":"nvidia/nemotron-3.5-lightning-30b-a3b"}]}"#.to_string();
        // Empty length-truncated ping must fail, distinctly.
        let empty = r#"{"choices":[{"message":{"content":""},"finish_reason":"length"}]}"#.to_string();
        let (base, srv) = spawn_mock_http(vec![
            ("application/json", models.clone()),
            ("application/json", empty),
        ]).await;
        let err = crate::test_byok_connection(
            &ProviderKind::NvidiaByok, &nvidia_cfg(base),
            "nvidia/nemotron-3.5-lightning-30b-a3b",
        ).await.unwrap_err();
        assert!(format!("{err:#}").contains("finish_reason=length"), "{err:#}");
        let reqs = srv.await.unwrap();
        let ping = body_of(&reqs[1]);
        assert_eq!(ping["chat_template_kwargs"]["enable_thinking"], false);
        assert_eq!(ping["reasoning_budget"], 0);
        assert_eq!(ping["max_tokens"], 64);
        assert!(ping.get("reasoning_effort").is_none());

        // Empty stop ping fails too; a real OK passes.
        let empty_stop = r#"{"choices":[{"message":{"content":"  "},"finish_reason":"stop"}]}"#.to_string();
        let (base, _srv) = spawn_mock_http(vec![
            ("application/json", models.clone()),
            ("application/json", empty_stop),
        ]).await;
        let err = crate::test_byok_connection(
            &ProviderKind::NvidiaByok, &nvidia_cfg(base),
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
        ).await.unwrap_err();
        assert!(format!("{err:#}").contains("empty reply"), "{err:#}");

        let ok = r#"{"choices":[{"message":{"content":"OK"},"finish_reason":"stop"}]}"#.to_string();
        let (base, srv) = spawn_mock_http(vec![
            ("application/json", models),
            ("application/json", ok),
        ]).await;
        let status = crate::test_byok_connection(
            &ProviderKind::NvidiaByok, &nvidia_cfg(base),
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
        ).await.unwrap();
        assert!(status.contains("answered"), "{status}");
        let ping = body_of(&srv.await.unwrap()[1]);
        assert_eq!(ping["reasoning_effort"], "none");
        assert!(ping.get("chat_template_kwargs").is_none());
        assert!(ping.get("reasoning_budget").is_none());
    }
}
