use crate::types::{ChatImage, TurnDelta, TurnRequest, TurnResponse};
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
    // Keep head (goal) + tail (last result / recovery notes), drop middle
    // boilerplate. Char-indexed without collecting the whole entry: history
    // capping runs on every turn, including large assistant replies.
    let mut indices = text.char_indices();
    let Some((head_end, _)) = indices.nth(400) else {
        return text.to_string();
    };
    // Total char count is only needed once the entry is known oversized.
    let total = 401 + indices.count();
    if total <= MAX_BYOK_HISTORY_ENTRY_CHARS {
        return text.to_string();
    }
    let tail_start = text
        .char_indices()
        .nth(total - 783)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    format!("{}\n...[trimmed]...\n{}", &text[..head_end], &text[tail_start..])
}

/// The user side of a history turn: goal + last result only. Recovery
/// notes, session memory, capture notes and the screen snapshot are stale
/// next turn and were the bulk of history payload; the assistant side
/// already records what was planned/done.
fn compact_history_user(prompt: &str, _image_count: usize) -> String {
    let goal = extract_goal(prompt);
    let result = extract_last_result(prompt);
    let mut out = format!("GOAL: {}", cap_chars(goal.trim(), 400));
    if let Some(result) = result.filter(|r| !r.trim().is_empty()) {
        out.push_str(&format!("\nLAST RESULT: {}", cap_chars(result.trim(), 700)));
    }
    cap_history_entry(&out)
}

fn cap_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        text.chars().take(max.saturating_sub(1)).collect::<String>() + "…"
    }
}

/// Goal from a planner prompt (`USER GOAL:` / `GOAL:` / `Goal:`), including
/// continuation lines of a multi-line goal (a dictated message to send is
/// rarely one line) up to the next planner block, else the first non-empty
/// line before the screen snapshot.
fn extract_goal(prompt: &str) -> &str {
    let mut offset = 0usize;
    for raw_line in prompt.split_inclusive('\n') {
        let line = raw_line.trim_end_matches(['\n', '\r']);
        for prefix in ["USER GOAL:", "GOAL:", "Goal:"] {
            if let Some(rest) = line.trim_start().strip_prefix(prefix) {
                if !rest.trim().is_empty() {
                    // Byte offset of the goal text itself, so the returned
                    // slice can span the continuation lines below.
                    let start = offset + (line.len() - rest.len());
                    let mut end = offset + line.len();
                    for next in prompt[end..].lines().skip(1) {
                        let t = next.trim_start();
                        if t.starts_with('[')
                            || t.starts_with("LAST RESULT:")
                            || t.starts_with("Reply with ONE JSON")
                            || t.contains(SCREEN_DOM_MARKER)
                        {
                            break;
                        }
                        end += 1 + next.len();
                    }
                    return prompt[start..end].trim();
                }
            }
        }
        if line.contains(SCREEN_DOM_MARKER) {
            break;
        }
        offset += raw_line.len();
    }
    prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.contains(SCREEN_DOM_MARKER))
        .unwrap_or("[current screen omitted from history]")
}

/// `LAST RESULT:` block, stopping at the next bracketed context block,
/// the screen snapshot, or the reply instruction.
fn extract_last_result(prompt: &str) -> Option<String> {
    // Only the planner preamble counts: a "LAST RESULT:" quoted inside the
    // screen snapshot is screen content, and pulling it into history would
    // resurrect stale DOM (the bulk this compaction exists to drop).
    let preamble = match prompt.find(SCREEN_DOM_MARKER) {
        Some(dom) => &prompt[..dom],
        None => prompt,
    };
    let start = preamble.find("LAST RESULT:")? + "LAST RESULT:".len();
    let prompt = preamble;
    let rest = &prompt[start..];
    let mut kept: Vec<&str> = Vec::new();
    for line in rest.lines() {
        let t = line.trim_start();
        if t.contains(SCREEN_DOM_MARKER)
            || t.starts_with("Reply with ONE JSON")
            || (t.starts_with('[') && kept.iter().any(|l| !l.trim().is_empty()))
        {
            break;
        }
        kept.push(line);
    }
    Some(kept.join("\n"))
}

/// Append one turn, then drain oldest turns until the turn-count and total
/// byte budgets both hold.
fn push_history_turn(turns: &mut Vec<(String, String)>, user: String, assistant: &str) {
    turns.push((cap_history_entry(&user), cap_history_entry(assistant)));
    let excess = turns.len().saturating_sub(MAX_BYOK_HISTORY_TURNS);
    if excess > 0 {
        turns.drain(..excess);
    }
    let mut total: usize = turns.iter().map(|(u, a)| u.len() + a.len()).sum();
    let mut drop = 0;
    while turns.len() - drop > 1 && total > MAX_BYOK_HISTORY_BYTES {
        total -= turns[drop].0.len() + turns[drop].1.len();
        drop += 1;
    }
    if drop > 0 {
        turns.drain(..drop);
    }
}

#[derive(Debug, Clone, Default)]
struct ByokSession {
    model: String,
    system_prompt: String,
    /// Fingerprint of the effective endpoint+credential this history
    /// was spoken to (never the raw key/base). A change means a new
    /// gateway or credential: replaying the stored conversation to
    /// it would leak prior goals/results across that boundary.
    endpoint_fingerprint: Option<u64>,
    /// Stable conversation id for gateways that route by session (OpenCode Go's
    /// `x-opencode-session` header), regenerated whenever the session resets.
    session_id: String,
    /// Multi-turn `(user_text, assistant_text)` history (prior images omitted to keep payloads fast
    /// while preserving full step memory and prompt prefix KV-cache!).
    turns: Vec<(String, String)>,
    /// Previous reply was length-truncated after streaming partial text:
    /// the recovery turn runs with a doubled output cap.
    double_cap_next: bool,
}

/// OpenCode's gateway (zen/go) routes by a stable per-conversation session header.
pub(crate) fn is_opencode_gateway(base: &str) -> bool {
    reqwest::Url::parse(base)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
        .is_some_and(|h| h == "opencode.ai" || h.ends_with(".opencode.ai"))
}

/// Identifies BUA Dive to gateways that ask clients to send their own user agent.
pub(crate) fn buadive_user_agent() -> &'static str {
    concat!("buadive/", env!("CARGO_PKG_VERSION"))
}

/// Pre-serialize a request body once. Retries clone the `Bytes`
/// (a refcount bump) instead of re-running serde over the whole
/// body — screenshot base64 included — on every overload resend.
/// Re-serialize only where a capability strip mutates the body.
fn json_body_bytes(body: &Value) -> Result<bytes::Bytes> {
    // Never an empty body on serialize failure: that sent a
    // content-type: application/json request with no JSON, and the
    // provider's 400 blamed the request shape instead of us.
    Ok(bytes::Bytes::from(
        serde_json::to_vec(body)
            .map_err(|e| anyhow!("serialize provider request body: {e}"))?,
    ))
}

/// Append `suffix` (starting with '/') to a configured base URL as a
/// path, never as raw string concatenation: a base carrying a query
/// (Azure's `?api-version=…`) keeps it after the full path instead of
/// swallowing the suffix into the query value, and a fragment is
/// dropped rather than sent. Unparseable bases fall back to the old
/// concatenation so reqwest surfaces its own error for them.
pub(crate) fn endpoint_url(base: &str, suffix: &str) -> String {
    let base = base.trim().trim_end_matches('/');
    match reqwest::Url::parse(base) {
        Ok(mut url) => {
            url.set_fragment(None);
            let path = format!("{}{}", url.path().trim_end_matches('/'), suffix);
            url.set_path(&path);
            url.to_string()
        }
        Err(_) => format!("{base}{suffix}"),
    }
}

/// Anthropic-style versioned endpoint: `…/v1` + `/messages`, or a bare
/// host gets `/v1/messages`. The `/v1` test reads the parsed path, so
/// a query on the base cannot hide it.
pub(crate) fn versioned_endpoint_url(base: &str, leaf: &str) -> String {
    let path_ends_v1 = reqwest::Url::parse(base.trim())
        .map(|u| u.path().trim_end_matches('/').ends_with("/v1"))
        .unwrap_or_else(|_| base.trim().trim_end_matches('/').ends_with("/v1"));
    if path_ends_v1 {
        endpoint_url(base, leaf)
    } else {
        endpoint_url(base, &format!("/v1{leaf}"))
    }
}

/// One Gemini model action URL. The model id is exactly one path
/// segment: a pasted `models/…` prefix (the list API's spelling) is
/// stripped and every non-unreserved byte is percent-encoded, so a
/// model string containing '/', '?' or '#' cannot traverse to a
/// different endpoint or inject query parameters into the keyed
/// request. `extra_query` (e.g. `alt=sse`) merges with any query the
/// base already carries.
pub(crate) fn gemini_model_url(base: &str, model: &str, action: &str, extra_query: Option<&str>) -> String {
    let model = model.trim().trim_start_matches('/');
    let model = model.strip_prefix("models/").unwrap_or(model);
    let mut segment = String::with_capacity(model.len());
    for b in model.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                segment.push(b as char)
            }
            _ => segment.push_str(&format!("%{b:02X}")),
        }
    }
    let url = endpoint_url(base, &format!("/v1beta/models/{segment}:{action}"));
    match extra_query {
        Some(q) if url.contains('?') => format!("{url}&{q}"),
        Some(q) => format!("{url}?{q}"),
        None => url,
    }
}

/// Whether a credential-carrying request may follow `prev` -> `next`.
/// Same origin only, plus an http->https upgrade on the same host to
/// the standard https port: an upgrade to any other port is a
/// different service on that host (another tenant/process), and
/// following it would hand the credential headers to it.
fn credential_redirect_allowed(prev: &reqwest::Url, next: &reqwest::Url) -> bool {
    let same_host = prev.host_str().is_some_and(|h| {
        next.host_str().is_some_and(|n| h.eq_ignore_ascii_case(n))
    });
    if !same_host {
        return false;
    }
    let same_origin = prev.scheme() == next.scheme()
        && prev.port_or_known_default() == next.port_or_known_default();
    let https_upgrade = prev.scheme() == "http"
        && next.scheme() == "https"
        && next.port_or_known_default() == Some(443);
    same_origin || https_upgrade
}

/// Redirect policy for every client that sends a credential header.
/// reqwest strips `Authorization` on a cross-host redirect but not
/// `x-api-key` / `x-goog-api-key` / session headers, so following one
/// handed the key to whatever host the first endpoint named. Only
/// same-origin redirects (and an http→https upgrade on the same host
/// to the standard port) are followed; anything else stops and
/// surfaces as its 3xx status.
pub(crate) fn credential_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > 10 {
            return attempt.error("too many redirects");
        }
        let Some(prev) = attempt.previous().last() else {
            return attempt.follow();
        };
        if credential_redirect_allowed(prev, attempt.url()) {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

/// A reqwest error with its URL removed: base URLs may carry userinfo
/// or an api-key query, and reqwest embeds the full URL in its error
/// display, so a verbatim transport error leaks those credentials
/// into logs and the notch. Kind/timeout classification is preserved.
pub(crate) fn transport_error(e: reqwest::Error) -> anyhow::Error {
    e.without_url().into()
}

/// Endpoint for display in errors: scheme, host, port and path only —
/// never userinfo, query or fragment, which may carry credentials.
pub(crate) fn display_endpoint(base: &str, suffix: &str) -> String {
    let url = endpoint_url(base, suffix);
    match reqwest::Url::parse(&url) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => suffix.to_string(),
    }
}

/// Persistent HTTP/2 keep-alive BYOK client with multi-turn session history, Anthropic prompt
/// caching, live SSE streaming, effort forwarding, and instant cancellation across OpenAI,
/// Anthropic, and Gemini REST APIs.
/// One BYOK conversation scope: the account that owns the credentials and
/// history, plus the provider kind. The client itself is shared by every
/// `ProviderEngine::for_account` clone (one HTTP pool), so EVERY piece of
/// per-conversation state below is keyed by this scope — keying by kind
/// alone let concurrent accounts share/reset each other's history, and a
/// global cancel killed other accounts'/kinds' turns.
pub(crate) type ByokScope = (Option<uuid::Uuid>, ProviderKind);

/// Per-scope live state: cancel signal + in-flight turn count.
#[derive(Default)]
struct ScopeState {
    /// Cancel generation: each cancel bumps it, each turn/probe captures
    /// the value at its start. A boolean latch reset by `send_turn` let a
    /// concurrent turn erase a cancel aimed at the turn before it (and a
    /// cancel landing between deadline retries was lost the same way).
    cancel_generation: std::sync::atomic::AtomicU64,
    /// Woken only on cancel; live turns wait on this.
    cancel_notify: Notify,
    /// Woken on cancel, on a live turn/probe starting, and on a live
    /// turn/probe ending, so lower-priority work can yield the moment
    /// higher-priority work appears and retry the moment it drains
    /// (see `run_readiness_probe` / `run_compaction_prompt`).
    activity: Notify,
    /// Live turns in flight for this scope. A readiness probe and a
    /// compaction sidecar must never compete with one for the same
    /// quota pool (NIM 429s the live turn).
    inflight_turns: std::sync::atomic::AtomicUsize,
    /// Readiness probes in flight. A probe outranks compaction (a user
    /// is waiting on it; compaction is bookkeeping), so compaction
    /// yields to a probe exactly as it yields to a live turn.
    inflight_probes: std::sync::atomic::AtomicUsize,
    /// Single-flight claim for compaction: a second compaction for the
    /// same scope (e.g. the next rollover cycle launching while the
    /// previous one is still deferred) queues behind the first instead
    /// of spending the same quota pool concurrently.
    compaction_lock: Mutex<()>,
    /// Latest-wins compaction generation: each new compaction bumps
    /// it, superseding any older one still deferred/running for this
    /// scope. A stale summary (previous rollover cycle) must never
    /// hog the single-flight lock while the fresh one expires unsent
    /// behind it — the fresh snapshot is strictly more useful.
    compaction_generation: std::sync::atomic::AtomicU64,
}

impl ScopeState {
    /// True while higher-priority work (live turn or readiness probe)
    /// owns this scope's quota pool; compaction must wait/yield.
    fn busy_for_compaction(&self) -> bool {
        use std::sync::atomic::Ordering;
        self.inflight_turns.load(Ordering::SeqCst) > 0
            || self.inflight_probes.load(Ordering::SeqCst) > 0
    }
}

/// RAII in-flight marker: dropping it (finish, error, cancel, deadline)
/// always releases the scope and wakes deferred work, so a probe or
/// compaction can never defer forever.
struct InflightTurn(Arc<ScopeState>);
impl Drop for InflightTurn {
    fn drop(&mut self) {
        self.0.inflight_turns.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.0.activity.notify_waiters();
    }
}

/// RAII readiness-probe marker; same release-and-wake contract as
/// `InflightTurn`, for the compaction waiting behind the probe.
struct InflightProbe(Arc<ScopeState>);
impl Drop for InflightProbe {
    fn drop(&mut self) {
        self.0.inflight_probes.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        self.0.activity.notify_waiters();
    }
}

/// Cache identity for a named capability strip. Effort is part of
/// the key: the controls a body carries (and their values) differ
/// by effort, so a rejection at None says nothing about Low. The
/// gateway base is too — the same model id behind another gateway
/// is another capability surface — as are account and kind, whose
/// credentials/entitlements differ.
pub(crate) type CapabilityStripKey =
    (Option<uuid::Uuid>, ProviderKind, u64, String, ReasoningEffort);

pub(crate) fn capability_strip_key(
    account: Option<uuid::Uuid>,
    kind: &ProviderKind,
    base: &str,
    model: &str,
    effort: ReasoningEffort,
    key: &str,
) -> CapabilityStripKey {
    // Fingerprint, never the raw base/key: a base may carry
    // userinfo or an api-key query, and storing it in the cache
    // key retained that credential for the process lifetime.
    // The key itself is part of the identity — entitlement is per
    // key, so a strip learned under one key must not pre-strip
    // the guard after rotation. The base is canonicalised
    // (scheme/host case, default port, trailing slash, fragment)
    // so spelling variants of one gateway share the entry, while
    // path/query/userinfo still distinguish capability surfaces.
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let base = base.trim();
    match reqwest::Url::parse(base) {
        Ok(url) => {
            url.scheme().hash(&mut h);
            url.host_str().unwrap_or_default().to_ascii_lowercase().hash(&mut h);
            url.port_or_known_default().hash(&mut h);
            url.path().trim_end_matches('/').hash(&mut h);
            url.query().hash(&mut h);
            url.username().hash(&mut h);
            url.password().hash(&mut h);
        }
        Err(_) => base.trim_end_matches('/').hash(&mut h),
    }
    key.trim().hash(&mut h);
    (
        account,
        kind.clone(),
        h.finish(),
        model.trim().to_string(),
        effort,
    )
}

/// How long a named strip is trusted before re-probing: long
/// enough to cover a working session's turns, short enough that a
/// gateway which gains the control (or a model variant swap behind
/// the same id) is not stripped forever.
const CAPABILITY_STRIP_TTL: Duration = Duration::from_secs(15 * 60);
/// Bound on cached strip identities; model/base strings are
/// user-configured, so the map must not grow without limit.
const MAX_CAPABILITY_STRIPS: usize = 128;

pub struct WarmByokClient {
    http: reqwest::Client,
    sessions: Arc<Mutex<HashMap<ByokScope, ByokSession>>>,
    scopes: std::sync::Mutex<HashMap<ByokScope, Arc<ScopeState>>>,
    /// Gemini models that refused a request, per account (quota is per
    /// key: one account's refusal must not rest the model for another),
    /// and when to ask them again.
    resting: std::sync::Mutex<HashMap<(Option<uuid::Uuid>, String), Instant>>,
    /// Why another Gemini model took each account's last turn.
    /// Keyed by full scope (account + kind): concurrent turns of two
    /// kinds on one account must not clobber or clear each other's note.
    handover: std::sync::Mutex<HashMap<ByokScope, String>>,
    /// Thinking controls a provider NAMED as rejected, per
    /// account+kind+gateway+model+effort, with expiry. Only named
    /// rejections land here (see `record_capability_strip`): an
    /// unnamed generic rejection cannot be attributed to a control,
    /// and caching it would strip every guard on later turns.
    capability_strips: std::sync::Mutex<HashMap<CapabilityStripKey, (Vec<&'static str>, Instant)>>,
    gemini_patience: Duration,
    /// Test override for (first-content, wall-clock) turn deadlines.
    deadline_override: Option<(Duration, Duration)>,
}

impl Default for WarmByokClient {
    fn default() -> Self {
        Self::new()
    }
}

/// How long a provider may go without sending a byte before the request fails.
/// An idle limit, not a total one, so a long reply that keeps streaming is never cut off.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Total budget for a deferred compaction, waiting + yielded retries
/// included. Generous because gaps between turns can be short and the
/// summary stays useful past the rollover it was launched for (the
/// harness watermarks it); bounded so a scope that never goes idle
/// does not pin a background task (and its prompt) forever.
const COMPACTION_TOTAL_DEADLINE: Duration = Duration::from_secs(180);

/// How long a Gemini model may stay silent before another one takes the turn.
const GEMINI_PATIENCE: Duration = Duration::from_secs(12);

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

/// How long to leave a Gemini model alone after this error. None
/// when another model would not help. Reads the TYPED status and
/// retry delay off the error (a daily limit is already folded into
/// `retry_after` as an hour by `ensure_success`), never the message
/// string: a details-only 429 whose message carries no "Resets in"
/// text rests exactly as long as one that does.
fn gemini_rest(error: &anyhow::Error) -> Option<Duration> {
    const HOUR: u64 = 3600;
    let secs = match http_status_of(error) {
        Some(429) => retry_after_of(error)
            .map(|wait| wait.as_secs_f64().ceil() as u64)
            .unwrap_or(60)
            .clamp(1, HOUR),
        Some(404) => HOUR,
        Some(500..=599) => 60,
        Some(_) => return None,
        // An in-stream error that named its wait without a numeric
        // status still rests the model for that wait.
        None if retry_after_of(error).is_some() => retry_after_of(error)
            .map(|wait| wait.as_secs_f64().ceil() as u64)
            .unwrap_or(60)
            .clamp(1, HOUR),
        None if format!("{error:#}").contains(SILENT) => 60,
        None => return None,
    };
    Some(Duration::from_secs(secs))
}

const DAILY_LIMIT: &str = "Daily limit.";
const SILENT: &str = "did not answer in time";

/// Per-turn (first-content, wall-clock) deadlines by effort. A turn that
/// produces no text by the first deadline, or does not finish by the
/// second, is cancelled and retried once at effort None (see send_turn).
/// First-content is text, not thought: endless thinking is the stall this
/// bounds. Gemini stand-in patience (12s) sits inside the Low first-content
/// deadline so a silent model can still hand over before cancellation.
fn turn_deadlines(effort: ReasoningEffort) -> (Duration, Duration) {
    match effort {
        ReasoningEffort::None => (Duration::from_secs(15), Duration::from_secs(35)),
        ReasoningEffort::Low => (Duration::from_secs(25), Duration::from_secs(50)),
        ReasoningEffort::Medium => (Duration::from_secs(30), Duration::from_secs(65)),
        ReasoningEffort::High | ReasoningEffort::XHigh => {
            (Duration::from_secs(40), Duration::from_secs(95))
        }
    }
}

const DEADLINE_MARKER: &str = "turn deadline exceeded";

fn is_length_truncation_error(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains("hit the output token limit")
}

/// The prompt (history + current screen) exceeded the model's
/// context window, in each vendor's wording. Distinct from output
/// truncation: resending the identical body cannot clear it, but
/// dropping stored history can — and without that, the same history
/// poisons every later turn identically.
fn is_context_length_error(error: &anyhow::Error) -> bool {
    let d = format!("{error:#}").to_ascii_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "context window",
        "context length",
        "context capacity",
        "exceeds the context",
        "prompt is too long",
        "input is too long",
        "too many tokens",
        "input token count",
        "exceeds the maximum number of tokens",
    ]
    .iter()
    .any(|phrase| d.contains(phrase))
}

fn is_length_finish(finish_reason: Option<&str>) -> bool {
    finish_reason.is_some_and(|r| {
        matches!(r.to_ascii_lowercase().as_str(), "length" | "max_tokens" | "max_output_tokens")
    })
}

/// Partial JSON cut off mid-object/array/string (unbalanced), as opposed to
/// a complete reply that merely ended on the token limit.
fn looks_truncated(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() {
        return true;
    }
    let Some(start) = text.find(['{', '[']) else { return false };
    let (mut depth, mut in_string, mut escaped) = (0i32, false, false);
    for ch in text[start..].chars() {
        if in_string {
            if escaped { escaped = false; }
            else if ch == '\\' { escaped = true; }
            else if ch == '"' { in_string = false; }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => depth += 1,
            '}' | ']' => depth -= 1,
            _ => {}
        }
    }
    in_string || depth > 0
}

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
            .redirect(credential_redirect_policy())
            .build()
            // Never fall back to a default client: its redirect policy
            // follows cross-host hops with x-api-key attached, which
            // is exactly the leak the policy above exists to stop. A
            // bare client with the same policy (or no redirects at
            // all) keeps the credential boundary on every path.
            .or_else(|_| {
                reqwest::Client::builder()
                    .redirect(credential_redirect_policy())
                    .build()
            })
            .unwrap_or_else(|_| {
                reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .expect("bare reqwest client with no redirects must build")
            });
        Self {
            http,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            scopes: Default::default(),
            resting: Default::default(),
            handover: Default::default(),
            capability_strips: Default::default(),
            gemini_patience: GEMINI_PATIENCE,
            deadline_override: None,
        }
    }

    /// All pending notes for the account, every kind, joined. The
    /// harness API carries no kind, so taking must not drop another
    /// kind's note; `take_handover_for` is the precise form.
    pub fn take_handover(&self, account: Option<uuid::Uuid>) -> Option<String> {
        let mut guard = self.handover.lock().unwrap();
        let mut notes: Vec<(String, String)> = guard
            .extract_if(|(acct, _), _| *acct == account)
            .map(|((_, kind), note)| (kind.id().to_string(), note))
            .collect();
        if notes.is_empty() {
            return None;
        }
        notes.sort();
        Some(notes.into_iter().map(|(_, n)| n).collect::<Vec<_>>().join("\n"))
    }

    pub fn take_handover_for(
        &self,
        account: Option<uuid::Uuid>,
        kind: &ProviderKind,
    ) -> Option<String> {
        self.handover.lock().unwrap().remove(&(account, kind.clone()))
    }

    /// Record a fallback the user/harness must not be misled about
    /// (screenshot dropped, thinking controls stripped, effort shed
    /// on a deadline retry): the harness surfaces it via
    /// `take_handover` after the turn, like a Gemini model handover.
    fn record_handover(&self, account: Option<uuid::Uuid>, kind: &ProviderKind, note: &str) {
        let mut guard = self.handover.lock().unwrap();
        match guard.get_mut(&(account, kind.clone())) {
            Some(existing) => {
                existing.push('\n');
                existing.push_str(note);
            }
            None => {
                guard.insert((account, kind.clone()), note.to_string());
            }
        }
    }

    fn scope_state(&self, account: Option<uuid::Uuid>, kind: &ProviderKind) -> Arc<ScopeState> {
        self.scopes
            .lock()
            .unwrap()
            .entry((account, kind.clone()))
            .or_default()
            .clone()
    }

    /// Controls to pre-strip for this identity, or empty when
    /// nothing named was rejected (or the entry expired, which also
    /// prunes it so the next turn re-probes).
    fn cached_capability_strip(
        &self,
        key: &CapabilityStripKey,
        now: Instant,
    ) -> Vec<&'static str> {
        let mut guard = self.capability_strips.lock().unwrap();
        match guard.get(key) {
            Some((controls, expiry)) if *expiry > now => controls.clone(),
            Some(_) => {
                guard.remove(key);
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    /// Remember a strip ONLY when the provider named the control.
    /// The `named` gate lives here, at the cache boundary, so no
    /// caller path can cache an unnamed generic strip by accident.
    /// Repeated named rejections merge (each control once) and
    /// refresh the TTL.
    fn record_capability_strip(
        &self,
        key: &CapabilityStripKey,
        controls: &[&'static str],
        named: bool,
        now: Instant,
    ) {
        if !named || controls.is_empty() {
            return;
        }
        let mut guard = self.capability_strips.lock().unwrap();
        guard.retain(|_, (_, expiry)| *expiry > now);
        if !guard.contains_key(key) && guard.len() >= MAX_CAPABILITY_STRIPS {
            // Evict the soonest to expire; a fresh named rejection
            // is worth more than the stalest entry.
            if let Some(stalest) = guard
                .iter()
                .min_by_key(|(_, (_, expiry))| *expiry)
                .map(|(k, _)| k.clone())
            {
                guard.remove(&stalest);
            }
        }
        let entry = guard
            .entry(key.clone())
            .or_insert_with(|| (Vec::new(), now + CAPABILITY_STRIP_TTL));
        for control in controls {
            if !entry.0.contains(control) {
                entry.0.push(control);
            }
        }
        entry.1 = now + CAPABILITY_STRIP_TTL;
    }

    /// The chosen model and its stand-ins, without those that are resting.
    fn gemini_models(
        &self,
        account: Option<uuid::Uuid>,
        chosen: &str,
        free_key: bool,
    ) -> Vec<String> {
        let stand_ins = if free_key { gemini_stand_ins(chosen) } else { &[] };
        let resting = self.resting.lock().unwrap();
        let ready: Vec<String> = std::iter::once(&chosen)
            .chain(stand_ins)
            .filter(|m| {
                resting
                    .get(&(account, (*m).to_string()))
                    .is_none_or(|until| *until <= Instant::now())
            })
            .map(|m| m.to_string())
            .collect();
        if ready.is_empty() { vec![chosen.to_string()] } else { ready }
    }

    /// Cancels only this account+kind's in-flight turn and readiness
    /// probe; other scopes sharing the client are untouched.
    pub fn cancel_inflight(&self, account: Option<uuid::Uuid>, kind: &ProviderKind) {
        let state = self.scope_state(account, kind);
        state
            .cancel_generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        state.cancel_notify.notify_waiters();
        state.activity.notify_waiters();
    }

    pub async fn reset_session(&self, account: Option<uuid::Uuid>, kind: &ProviderKind) {
        self.sessions.lock().await.remove(&(account, kind.clone()));
    }

    /// Cancels every scope's in-flight turn/probe/compaction (shutdown).
    pub fn cancel_all(&self) {
        let scopes: Vec<Arc<ScopeState>> =
            self.scopes.lock().unwrap().values().cloned().collect();
        for state in scopes {
            state
                .cancel_generation
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            state.cancel_notify.notify_waiters();
            state.activity.notify_waiters();
        }
    }

    /// Background pre-compaction that never competes with a live turn
    /// (or a readiness probe) for the same account+kind quota pool:
    /// it waits for the scope to go idle before starting, yields
    /// mid-run the moment a turn/probe starts (dropping the sidecar
    /// future cancels its HTTP request), and retries in the next idle
    /// gap — so deferral delays compaction, never loses it. Only the
    /// total deadline (or an explicit `cancel_inflight` for the scope,
    /// or a provider error on an attempt that ran to completion)
    /// ends it early: deadline expiry returns `Ok(None)`, cancel and
    /// provider errors return `Err`. The live turn never waits on
    /// compaction: it only bumps an atomic and notifies.
    pub async fn run_compaction_prompt(
        &self,
        account: Option<uuid::Uuid>,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        system_prompt: &str,
        prompt: &str,
    ) -> Result<Option<String>> {
        self.run_compaction_prompt_within(
            account,
            kind,
            byok,
            model,
            system_prompt,
            prompt,
            Duration::from_secs(30),
            COMPACTION_TOTAL_DEADLINE,
        )
        .await
    }

    async fn run_compaction_prompt_within(
        &self,
        account: Option<uuid::Uuid>,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        system_prompt: &str,
        prompt: &str,
        attempt_budget: Duration,
        total_deadline: Duration,
    ) -> Result<Option<String>> {
        use std::sync::atomic::Ordering;
        let state = self.scope_state(account, kind);
        let cancel_baseline = state.cancel_generation.load(Ordering::SeqCst);
        // Latest wins: claim a new generation and wake the older
        // compaction so it drops (releasing the single-flight lock)
        // instead of finishing a stale summary first.
        let my_generation = state.compaction_generation.fetch_add(1, Ordering::SeqCst) + 1;
        state.activity.notify_waiters();
        let deadline = Instant::now() + total_deadline;
        let cancelled = |state: &ScopeState| {
            state.cancel_generation.load(Ordering::SeqCst) != cancel_baseline
        };
        let superseded = |state: &ScopeState| {
            state.compaction_generation.load(Ordering::SeqCst) != my_generation
        };
        // Single-flight per scope, but never past the deadline/cancel:
        // a queued compaction whose turn never comes is dropped, not
        // run stale after the caller stopped caring.
        let _claim = loop {
            if cancelled(&state) {
                return Err(anyhow!("compaction cancelled"));
            }
            if superseded(&state) {
                return Ok(None);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let activity = state.activity.notified();
            tokio::pin!(activity);
            let _ = activity.as_mut().enable();
            tokio::select! {
                biased;
                guard = state.compaction_lock.lock() => break guard,
                _ = &mut activity => continue,
                _ = tokio::time::sleep(remaining) => return Ok(None),
            }
        };
        let mut transient_retries = 0u32;
        loop {
            // Wait for an idle gap. The waiter is registered BEFORE the
            // busy check so a turn ending (or a cancel landing) between
            // check and wait still wakes us; `InflightTurn`/`InflightProbe`
            // drops notify `activity` for exactly this.
            while state.busy_for_compaction() {
                if cancelled(&state) {
                    return Err(anyhow!("compaction cancelled"));
                }
                if superseded(&state) {
                    return Ok(None);
                }
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    return Ok(None);
                };
                let activity = state.activity.notified();
                tokio::pin!(activity);
                let _ = activity.as_mut().enable();
                if !state.busy_for_compaction() && !cancelled(&state) && !superseded(&state) {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = &mut activity => {}
                    _ = tokio::time::sleep(remaining) => return Ok(None),
                }
            }
            if cancelled(&state) {
                return Err(anyhow!("compaction cancelled"));
            }
            if superseded(&state) {
                return Ok(None);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            // One attempt, capped by both budgets, racing scope activity:
            // a turn/probe starting (or a cancel) drops the attempt and
            // loops back to the idle wait instead of competing for quota.
            // A yielded attempt may already have spent provider quota
            // server-side; that is the price of never 429ing the live
            // turn, and the retry prompt is small.
            let work = self.run_sidecar_prompt_within(
                account,
                kind,
                byok,
                model,
                ReasoningEffort::None,
                system_prompt,
                prompt,
                attempt_budget.min(remaining),
            );
            tokio::pin!(work);
            enum Attempt {
                Yielded,
                Done(Result<String>),
            }
            let attempt = loop {
                let activity = state.activity.notified();
                tokio::pin!(activity);
                let _ = activity.as_mut().enable();
                if cancelled(&state) {
                    return Err(anyhow!("compaction cancelled"));
                }
                if superseded(&state) {
                    return Ok(None);
                }
                if state.busy_for_compaction() {
                    break Attempt::Yielded;
                }
                tokio::select! {
                    biased;
                    _ = &mut activity => continue,
                    res = &mut work => break Attempt::Done(res),
                }
            };
            match attempt {
                Attempt::Yielded => {
                    // Loop retries after the scope drains, until the
                    // total deadline — compaction is deferred, not lost.
                }
                Attempt::Done(Ok(text)) => return Ok(Some(text)),
                Attempt::Done(Err(e)) => {
                    // A transient overload/transport failure that
                    // exhausted the transport's own retries must not
                    // lose compaction until the next rollover cycle:
                    // retry in a later idle gap, bounded and paused
                    // so a struggling provider is not hammered.
                    // Quota/auth/bad-request errors surface at once.
                    if transient_retries >= 2 || !is_transient_sidecar_error(&e) {
                        return Err(e);
                    }
                    transient_retries += 1;
                    // The provider's Retry-After is a floor here too:
                    // it used to die inside the error string, so
                    // compaction retried after 600ms against a
                    // provider that had named a later instant.
                    let pause = compaction_pause(transient_retries, &e);
                    let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                        return Ok(None);
                    };
                    // The pause is a floor, not a suggestion: waking
                    // on any scope activity (a turn ending, a probe
                    // dropping) would retry at once and hammer the
                    // struggling provider. Slice it only so cancel /
                    // supersede still land promptly.
                    let pause_end = Instant::now() + pause.min(remaining);
                    while Instant::now() < pause_end
                        && !cancelled(&state)
                        && !superseded(&state)
                    {
                        let slice = pause_end
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_millis(50));
                        tokio::time::sleep(slice).await;
                    }
                    if cancelled(&state) {
                        return Err(anyhow!("compaction cancelled"));
                    }
                    if superseded(&state) {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// Sidecar with an explicit budget (readiness probes allow hosted
    /// models a longer cold start than background compaction does).
    pub(crate) async fn run_sidecar_prompt_within(
        &self,
        account: Option<uuid::Uuid>,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        _effort: ReasoningEffort,
        system_prompt: &str,
        prompt: &str,
        budget: Duration,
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
        // Background bookkeeping must never hang on a silent model: the
        // 60s stream-idle timeout alone would pin a compaction task (and
        // its HTTP connection) long past usefulness. Dropping the future
        // on expiry cancels the request.
        let work = async {
            match kind {
                ProviderKind::OpenAiByok | ProviderKind::NvidiaByok => {
                    let session = format!("ses_{}", uuid::Uuid::new_v4().simple());
                    self.send_openai(account, kind, byok, &req, &empty, &session, None, 1, false).await
                }
                ProviderKind::AnthropicByok => {
                    self.send_anthropic(byok, &req, &empty, None, 1).await
                }
                ProviderKind::FreebuffByok => {
                    let (t, th) = crate::freebuff::send(byok, &req, &empty).await?;
                    Ok((t, th, None))
                }
                ProviderKind::GeminiByok => self.send_gemini(account, byok, &req, &empty, None, 1, false).await,
                _ => Err(anyhow!("not a BYOK provider")),
            }
        };
        let (raw_text, _, _) = tokio::time::timeout(budget, work)
            .await
            .map_err(|_| anyhow!("sidecar prompt timed out after {budget:?}"))??;
        Ok(raw_text.trim().to_string())
    }

    /// Readiness probe that never competes with a live turn for the same
    /// account+kind quota pool: `Ok(None)` means deferred/yielded — either
    /// a turn was already in flight (probe request never sent, zero quota)
    /// or one started mid-probe (probe future dropped, cancelling its
    /// request). `cancel_inflight` for the scope also cancels the probe.
    /// The live turn never waits on the probe: it only bumps an atomic
    /// and notifies, so yielding adds no latency to the turn.
    pub(crate) async fn run_readiness_probe(
        &self,
        account: Option<uuid::Uuid>,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        system_prompt: &str,
        prompt: &str,
        budget: Duration,
    ) -> Result<Option<String>> {
        use std::sync::atomic::Ordering;
        let state = self.scope_state(account, kind);
        let cancel_baseline = state.cancel_generation.load(Ordering::SeqCst);
        if state.inflight_turns.load(Ordering::SeqCst) > 0 {
            return Ok(None);
        }
        // Mark the probe in flight BEFORE its request so a running
        // compaction yields to it (probe outranks bookkeeping); waking
        // activity is what makes that yield immediate. Single-flight
        // per scope: readiness coalescing is per key, so probes with
        // different model/effort keys for one account+kind would
        // otherwise both spend the same quota pool concurrently.
        let previous_probes = state.inflight_probes.fetch_add(1, Ordering::SeqCst);
        state.activity.notify_waiters();
        let _probe = InflightProbe(Arc::clone(&state));
        if previous_probes > 0 {
            return Ok(None);
        }
        let work = self.run_sidecar_prompt_within(
            account, kind, byok, model, ReasoningEffort::None, system_prompt, prompt, budget,
        );
        tokio::pin!(work);
        loop {
            // Register the waiter BEFORE re-checking, so a turn starting
            // (or a cancel landing) between check and wait still wakes us.
            let activity = state.activity.notified();
            tokio::pin!(activity);
            let _ = activity.as_mut().enable();
            if state.cancel_generation.load(Ordering::SeqCst) != cancel_baseline {
                return Err(anyhow!("readiness probe cancelled"));
            }
            if state.inflight_turns.load(Ordering::SeqCst) > 0 {
                return Ok(None);
            }
            tokio::select! {
                biased;
                _ = &mut activity => continue,
                res = &mut work => return res.map(Some),
            }
        }
    }

    pub async fn send_turn(
        &self,
        account: Option<uuid::Uuid>,
        kind: &ProviderKind,
        byok: &ByokConfig,
        req: &TurnRequest,
        delta_tx: Option<mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<TurnResponse> {
        let scope = (account, kind.clone());
        let state = self.scope_state(account, kind);
        // Cancels before this turn started are not aimed at it; any bump
        // after this baseline is.
        let cancel_baseline = state
            .cancel_generation
            .load(std::sync::atomic::Ordering::SeqCst);
        // A handover note belongs to the turn that recorded it; one
        // left by an errored turn must not be attributed to this one.
        self.handover.lock().unwrap().remove(&scope);
        // Mark in flight BEFORE any request so a readiness probe defers
        // instead of racing this turn for quota; waking probes lets one
        // already running yield. Neither step waits on the probe.
        state
            .inflight_turns
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        state.activity.notify_waiters();
        let _inflight = InflightTurn(Arc::clone(&state));
        let started = Instant::now();
        let fingerprint = crate::readiness::endpoint_fingerprint(kind, byok);
        let mut endpoint_changed = false;
        let (mut history, session_id, double_cap) = {
            let mut guard = self.sessions.lock().await;
            let entry = guard.entry(scope.clone()).or_default();
            if req.new_session
                || entry.model != req.model
                || entry.system_prompt != req.system_prompt
            {
                entry.model = req.model.clone();
                entry.system_prompt = req.system_prompt.clone();
                entry.turns.clear();
                entry.session_id.clear();
                entry.double_cap_next = false;
                entry.endpoint_fingerprint = Some(fingerprint);
            } else if entry.endpoint_fingerprint.is_some()
                && entry.endpoint_fingerprint != Some(fingerprint)
            {
                // Same model/system, new gateway or credential: the
                // stored conversation belongs to the old endpoint and
                // must not be replayed to the new one.
                endpoint_changed = !entry.turns.is_empty();
                entry.turns.clear();
                entry.session_id.clear();
                entry.double_cap_next = false;
                entry.endpoint_fingerprint = Some(fingerprint);
            } else {
                entry.endpoint_fingerprint = Some(fingerprint);
            }
            if entry.session_id.is_empty() {
                entry.session_id = format!("ses_{}", uuid::Uuid::new_v4().simple());
            }
            let double_cap = std::mem::take(&mut entry.double_cap_next);
            (entry.turns.clone(), entry.session_id.clone(), double_cap)
        };
        if endpoint_changed {
            self.record_handover(
                account,
                kind,
                "The provider endpoint or credentials changed, so prior conversation                  history was not sent to the new endpoint; this turn started fresh.",
            );
        }

        // Bounded retries, each at most once: a deadline expiry cancels the
        // attempt and retries at effort None; a length truncation retries
        // with a doubled output cap. Neither retry runs after text has
        // streamed, because streamed steps may already have executed.
        let mut effort = req.effort;
        let mut cap_mult: u32 = if double_cap { 2 } else { 1 };
        // Global turn budget: per-attempt deadlines alone let chained
        // retries (deadline/length/context) each restart a full clock —
        // minutes of silent Waiting from individually-correct deadlines.
        // A retry may only start inside this budget.
        let turn_budget = turn_deadlines(req.effort).1 + Duration::from_secs(15);
        let mut deadline_retried = false;
        let mut length_retried = false;
        let mut context_retried = false;
        let (raw_text, thoughts, finish) = loop {
            let mut attempt_req = req.clone();
            attempt_req.effort = effort;
            let (result, saw_text) = self
                .run_attempt(
                    account,
                    &state,
                    kind,
                    byok,
                    &attempt_req,
                    &history,
                    &session_id,
                    delta_tx.as_ref(),
                    cap_mult,
                    cancel_baseline,
                )
                .await;
            match result {
                Ok((text, thoughts, finish)) => {
                    if is_length_finish(finish.as_deref()) && looks_truncated(&text) {
                        if !saw_text && text.trim().is_empty() && !length_retried
                            && started.elapsed() < turn_budget {
                            length_retried = true;
                            cap_mult = cap_mult.saturating_mul(2);
                            continue;
                        }
                        if saw_text {
                            // Partial text already streamed; the harness
                            // recovery turn gets the doubled cap instead of
                            // replaying possibly-executed steps here. Only
                            // if this session is still the live one: a reset
                            // or model switch mid-flight must not inherit it.
                            let mut guard = self.sessions.lock().await;
                            if let Some(entry) = guard.get_mut(&scope) {
                                if entry.session_id == session_id {
                                    entry.double_cap_next = true;
                                }
                            }
                        } else if !length_retried && started.elapsed() < turn_budget {
                            length_retried = true;
                            cap_mult = cap_mult.saturating_mul(2);
                            continue;
                        }
                    }
                    break (text, thoughts, finish);
                }
                // Context-window rejection with history attached:
                // drop the stored history (locally and in the live
                // session, so it cannot poison the next turn either)
                // and resend once. With no history the prompt itself
                // is too large and the error surfaces honestly.
                Err(e)
                    if is_context_length_error(&e)
                        && !saw_text
                        && !context_retried
                        && started.elapsed() < turn_budget
                        && !history.is_empty() =>
                {
                    context_retried = true;
                    history.clear();
                    {
                        let mut guard = self.sessions.lock().await;
                        if let Some(entry) = guard.get_mut(&scope) {
                            if entry.session_id == session_id {
                                entry.turns.clear();
                            }
                        }
                    }
                    self.record_handover(
                        account,
                        kind,
                        "The provider rejected the turn for exceeding its context                          window, so stored conversation history was dropped and the                          turn was resent with only the current screen.",
                    );
                    continue;
                }
                Err(e) if is_length_truncation_error(&e) && !saw_text && !length_retried
                    && started.elapsed() < turn_budget => {
                    length_retried = true;
                    cap_mult = cap_mult.saturating_mul(2);
                    continue;
                }
                // Only when shedding effort actually changes the request:
                // at effort None (or on Freebuff, which ignores effort)
                // the retry is byte-identical work resubmitted to the
                // same silent model, doubling the stuck time for nothing.
                Err(e)
                    if format!("{e:#}").contains(DEADLINE_MARKER)
                        && !saw_text
                        && !deadline_retried
                        && started.elapsed() < turn_budget
                        && effort != ReasoningEffort::None
                        && *kind != ProviderKind::FreebuffByok =>
                {
                    deadline_retried = true;
                    effort = ReasoningEffort::None;
                    self.record_handover(
                        account,
                        kind,
                        "The model produced no content before the deadline, so the turn                          was retried with thinking off (effort None) instead of the                          selected effort.",
                    );
                    continue;
                }
                Err(e) => return Err(e),
            }
        };

        // Persist compact multi-turn record for KV-cache & action memory on
        // subsequent steps. A length-truncated partial is not recorded: the
        // recovery prompt already carries the last result, and a cut-off
        // JSON assistant turn in history teaches the model to continue or
        // imitate the truncation. A session reset / model switch that
        // landed mid-flight likewise must not inherit this turn.
        let truncated_partial =
            is_length_finish(finish.as_deref()) && looks_truncated(&raw_text);
        if !raw_text.trim().is_empty() && !truncated_partial {
            let mut guard = self.sessions.lock().await;
            if let Some(entry) = guard.get_mut(&scope) {
                if entry.session_id == session_id
                    && entry.model == req.model
                    && entry.system_prompt == req.system_prompt
                    && entry.endpoint_fingerprint == Some(fingerprint)
                {
                    let compact_user = compact_history_user(&req.prompt, req.images.len());
                    push_history_turn(&mut entry.turns, compact_user, &raw_text);
                }
            }
        }

        Ok(TurnResponse {
            raw_text,
            thoughts,
            elapsed_ms: started.elapsed().as_millis() as u64,
        })
    }

    /// One provider attempt under first-content + wall-clock deadlines.
    /// Expiry drops the attempt future, cancelling the HTTP request.
    /// Returns whether any text delta streamed (retry-safety signal).
    async fn run_attempt(
        &self,
        account: Option<uuid::Uuid>,
        state: &ScopeState,
        kind: &ProviderKind,
        byok: &ByokConfig,
        req: &TurnRequest,
        history: &[(String, String)],
        session_id: &str,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
        cap_mult: u32,
        cancel_baseline: u64,
    ) -> (Result<(String, String, Option<String>)>, bool) {
        use std::sync::atomic::{AtomicBool, Ordering};
        let saw_text = Arc::new(AtomicBool::new(false));
        // Everything streamed so far, so a wall-clock expiry after text
        // can return it as a partial success instead of an error.
        let partial = Arc::new(std::sync::Mutex::new((String::new(), String::new())));
        let (inner_tx, mut inner_rx) = mpsc::unbounded_channel::<TurnDelta>();
        let forward_to = delta_tx.cloned();
        let saw = Arc::clone(&saw_text);
        let captured = Arc::clone(&partial);
        let forwarder = tokio::spawn(async move {
            while let Some(delta) = inner_rx.recv().await {
                match &delta {
                    TurnDelta::Text(text) => {
                        saw.store(true, Ordering::SeqCst);
                        captured.lock().unwrap().0.push_str(text);
                    }
                    TurnDelta::Thought(thought) => {
                        captured.lock().unwrap().1.push_str(thought);
                    }
                }
                if let Some(tx) = &forward_to {
                    let _ = tx.send(delta);
                }
            }
        });

        let attempt_tx = inner_tx.clone();
        // Boxed so dropping it on deadline/cancel really cancels the
        // request (dropping a Pin<&mut _> would leave the future alive).
        let mut fut = Box::pin(async move {
            match kind {
                ProviderKind::OpenAiByok | ProviderKind::NvidiaByok => {
                    self.send_openai(account, kind, byok, req, history, session_id, Some(&attempt_tx), cap_mult, true).await
                }
                ProviderKind::AnthropicByok => {
                    self.send_anthropic(byok, req, history, Some(&attempt_tx), cap_mult).await
                }
                ProviderKind::FreebuffByok => {
                    let (t, th) = crate::freebuff::send(byok, req, history).await?;
                    Ok((t, th, None))
                }
                ProviderKind::GeminiByok => {
                    self.send_gemini(account, byok, req, history, Some(&attempt_tx), cap_mult, true).await
                }
                _ => Err(anyhow!("not a BYOK provider")),
            }
        });
        let (first_content, wall) = self
            .deadline_override
            .unwrap_or_else(|| turn_deadlines(req.effort));
        let first_sleep = tokio::time::sleep(first_content);
        let wall_sleep = tokio::time::sleep(wall);
        tokio::pin!(first_sleep, wall_sleep);
        let cancel = state.cancel_notify.notified();
        tokio::pin!(cancel);
        // Register the waiter BEFORE checking the latch: a cancel landing
        // after enable() wakes the select, one landing before it is caught
        // by the latch check. That ordering is what makes the old 100ms
        // latch poll (10 wakeups/sec/turn, up to 100ms cancel latency)
        // unnecessary.
        let _ = cancel.as_mut().enable();
        let mut first_armed = true;
        let mut cancelled = false;
        let result = loop {
            if state.cancel_generation.load(Ordering::SeqCst) != cancel_baseline {
                cancelled = true;
                break Err(anyhow!("BYOK request cancelled"));
            }
            tokio::select! {
                biased;
                _ = &mut cancel => {
                    if state.cancel_generation.load(Ordering::SeqCst) != cancel_baseline {
                        cancelled = true;
                        break Err(anyhow!("BYOK request cancelled"));
                    }
                    continue;
                }
                res = &mut fut => break res,
                _ = &mut first_sleep, if first_armed => {
                    if saw_text.load(Ordering::SeqCst) {
                        first_armed = false;
                        continue;
                    }
                    break Err(anyhow!(
                        "{DEADLINE_MARKER}: no content within {:?} (effort {:?}); cancelling",
                        first_content, req.effort
                    ));
                }
                _ = &mut wall_sleep => {
                    break Err(anyhow!(
                        "{DEADLINE_MARKER}: turn exceeded {:?} wall clock (effort {:?}); cancelling",
                        wall, req.effort
                    ));
                }
            }
        };
        // Dropping the attempt cancels the request; then flush queued deltas
        // so the harness sees everything that streamed before we return.
        drop(fut);
        drop(inner_tx);
        let _ = forwarder.await;
        // Any failure after text streamed (deadline, in-stream provider
        // error, transport drop): the streamed steps may already have
        // executed, so an error here would send the harness into a
        // recovery turn that replays them. Return what streamed as a
        // partial success (finish "length": a truncated tail earns the
        // doubled cap next turn, never a replay of this one). This covers
        // the first-content race too: text can sit queued in the forwarder
        // channel, unseen by saw_text, when the first-content sleep fires;
        // the flush above has since forwarded it to the harness. A user
        // cancel is the one exception: it must surface as a cancel.
        let result = if !cancelled && result.is_err() {
            let (text, thoughts) = partial.lock().unwrap().clone();
            if text.trim().is_empty() {
                result
            } else {
                Ok((text, thoughts, Some("length".to_string())))
            }
        } else {
            result
        };
        (result, saw_text.load(Ordering::SeqCst))
    }

    /// OpenAI chat-completions transport, shared by OpenAI and NVIDIA NIM.
    async fn send_openai(
        &self,
        account: Option<uuid::Uuid>,
        kind: &ProviderKind,
        byok: &ByokConfig,
        req: &TurnRequest,
        history: &[(String, String)],
        session_id: &str,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
        cap_mult: u32,
        // Live turns record capability fallbacks for the harness;
        // sidecar/probe/compaction must not attribute theirs to a turn.
        record_handover: bool,
    ) -> Result<(String, String, Option<String>)> {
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
        if req.images.is_empty() || !model_accepts_images(kind, &req.model) {
            // Text-only models (e.g. Nemotron Lightning) reject the whole turn
            // when a screenshot part is attached; the UIA text still grounds
            // it. Capture notes claiming a frame is attached are stripped too:
            // the model must never be told to inspect pixels it cannot see.
            let prompt = if model_accepts_images(kind, &req.model) {
                req.prompt.clone()
            } else {
                strip_capture_notes(&req.prompt)
            };
            messages.push(json!({ "role": "user", "content": prompt }));
        } else {
            let mut user_parts = vec![json!({ "type": "text", "text": req.prompt })];
            for img in &req.images {
                user_parts.push(image_url_part(kind, &req.model, img));
            }
            messages.push(json!({ "role": "user", "content": user_parts }));
        }

        let mut body = openai_chat_body_capped(kind, &req.model, req.effort, &req.prompt, messages, true, cap_mult);

        // Overload retry: 5xx/429 plus transport failures before any delta,
        // jittered 400ms then 900ms, honoring a bounded Retry-After.
        // Terminal errors and failures after a delta surface immediately —
        // a retry there could repeat actions the partial reply triggered.
        // Capability fallback, once each and pre-delta only: a gateway that
        // rejects the documented thinking controls (unknown NIM variant) or
        // the screenshot parts (text-only model behind a vision-looking id)
        // gets one resend without them instead of a dead turn. The output
        // cap stays either way, so stripped thinking cannot run unbounded.
        // Hoisted out of the retry loop: endpoint_url and
        // is_opencode_gateway each parse the base URL, and the body
        // (screenshot base64 included) was re-serialized by .json()
        // on every resend. Parse/serialize once; retries clone the
        // endpoint string and the Bytes.
        let endpoint = endpoint_url(base, "/chat/completions");
        let user_agent = buadive_user_agent();
        let opencode_gateway = is_opencode_gateway(base);
        // Pre-strip controls this provider already NAMED as rejected
        // for this account+gateway+model+effort, instead of paying
        // the same 400 round-trip every turn. Unnamed generic strips
        // are never in the cache (see record_capability_strip).
        let strip_key = capability_strip_key(account, kind, base, &req.model, req.effort, key);
        let mut stripped_thinking: Vec<&'static str> = Vec::new();
        if let Some(obj) = body.as_object_mut() {
            for control in self.cached_capability_strip(&strip_key, Instant::now()) {
                if obj.remove(control).is_some() {
                    stripped_thinking.push(control);
                }
            }
        }
        if record_handover && !stripped_thinking.is_empty() {
            let guard_kept = ["reasoning_effort", "reasoning_budget", "chat_template_kwargs"]
                .iter()
                .any(|c| body.get(c).is_some());
            self.record_handover(
                account,
                kind,
                if guard_kept {
                    "The provider previously rejected a thinking control for this model, so it was omitted; the remaining thinking control was kept."
                } else {
                    "The provider previously rejected the thinking controls for this model, so they were omitted (output cap kept; thinking may re-enable within that cap); the selected effort may not have applied."
                },
            );
        }
        let mut body_bytes = json_body_bytes(&body)?;
        let mut overloads = 0u32;
        let mut stripped_images = false;
        let mut stripped_detail = false;
        // The provider's own overload error outranks a later transport
        // failure during retries: quota/overload diagnosis must not be
        // replaced by "connection refused" from a dead retry endpoint.
        let mut last_overload: Option<anyhow::Error> = None;
        loop {
            let mut request = self
                .http
                .post(&endpoint)
                .bearer_auth(key)
                .header("User-Agent", user_agent)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body_bytes.clone());
            if opencode_gateway {
                request = request.header("x-opencode-session", session_id);
            }
            match request.send().await {
                Ok(resp) if resp.status().is_success() => {
                    let mut emitted = false;
                    match read_sse_or_json(resp, SseVendor::OpenAi, delta_tx, &mut emitted, key).await {
                        Ok(reply) => return Ok(reply),
                        Err(e) => {
                            let transport = e
                                .downcast_ref::<reqwest::Error>()
                                .is_some_and(|re| !re.is_timeout());
                            // A 200 that turns into an in-stream overload
                            // error before any delta is the same overload
                            // as an HTTP 503, just later.
                            let stream_overload = !transport && is_retryable_stream_error(&e);
                            // A wait named in the stream error body is
                            // honored like a header one; beyond the
                            // in-turn bound it surfaces instead of
                            // being slept through or ignored.
                            let retry_after = retry_after_of(&e);
                            if overloads < 2
                                && !emitted
                                && (transport || stream_overload)
                                && retry_after.is_none_or(|after| after <= MAX_RETRY_AFTER_IN_TURN)
                            {
                                overloads += 1;
                                tokio::time::sleep(overload_retry_delay(
                                    overloads,
                                    retry_after,
                                    jitter_ms(),
                                ))
                                .await;
                                if stream_overload {
                                    // Preserve the typed error, not a
                                    // flattened string: compaction's
                                    // pause reads its retry floor.
                                    last_overload = Some(e);
                                }
                                continue;
                            }
                            return Err(last_overload.filter(|_| transport).unwrap_or(e));
                        }
                    }
                }
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let err = match ensure_success(resp, key).await {
                        Ok(_) => unreachable!("non-success status checked above"),
                        Err(e) => e,
                    };
                    // Header and body waits, already merged typed by
                    // ensure_success — one source for every layer.
                    let retry_after = retry_after_of(&err);
                    let detail = format!("{err:#}");
                    if let Some(fix) = capability_rejection(status, &detail, &body) {
                        let applied = match fix {
                            CapabilityFix::StripThinking { ref controls, .. }
                                if controls
                                    .iter()
                                    .any(|c| !stripped_thinking.contains(c)) =>
                            {
                                // Only the named control(s) go: a
                                // second no-think guard the provider
                                // did not reject must keep guarding,
                                // or the strip silently re-enables
                                // server-default thinking. A later
                                // rejection naming another control
                                // strips that one too (each once).
                                if let Some(obj) = body.as_object_mut() {
                                    for control in controls.iter().copied() {
                                        obj.remove(control);
                                        if !stripped_thinking.contains(&control) {
                                            stripped_thinking.push(control);
                                        }
                                    }
                                }
                                true
                            }
                            CapabilityFix::StripDetail if !stripped_detail => {
                                stripped_detail = true;
                                if let Some(parts) = body
                                    .get_mut("messages")
                                    .and_then(|m| m.as_array_mut())
                                    .and_then(|m| m.last_mut())
                                    .and_then(|last| last.get_mut("content"))
                                    .and_then(|c| c.as_array_mut())
                                {
                                    for part in parts.iter_mut() {
                                        if let Some(img) = part
                                            .get_mut("image_url")
                                            .and_then(|v| v.as_object_mut())
                                        {
                                            img.remove("detail");
                                        }
                                    }
                                }
                                true
                            }
                            CapabilityFix::StripImages if !stripped_images => {
                                stripped_images = true;
                                if let Some(last) = body
                                    .get_mut("messages")
                                    .and_then(|m| m.as_array_mut())
                                    .and_then(|m| m.last_mut())
                                {
                                    last["content"] =
                                        json!(strip_capture_notes(&req.prompt));
                                }
                                true
                            }
                            _ => false,
                        };
                        if applied {
                            // The body mutated: re-serialize once for
                            // the resend (and any later overload
                            // retry of the stripped shape).
                            body_bytes = json_body_bytes(&body)?;
                            if let CapabilityFix::StripThinking { controls, named } = &fix {
                                self.record_capability_strip(
                                    &strip_key, controls, *named, Instant::now(),
                                );
                            }
                            if record_handover {
                                match fix {
                                    CapabilityFix::StripImages => self.record_handover(
                                        account,
                                        kind,
                                        "The model rejected screenshot input, so this turn                                          continued text-only without the attached frame.",
                                    ),
                                    CapabilityFix::StripThinking { .. } => {
                                        // Honesty about what remains: a
                                        // surviving guard keeps the mode;
                                        // none left means thinking may
                                        // re-enable, bounded only by the
                                        // output cap that stays.
                                        let guard_kept = [
                                            "reasoning_effort",
                                            "reasoning_budget",
                                            "chat_template_kwargs",
                                        ]
                                        .iter()
                                        .any(|c| body.get(c).is_some());
                                        self.record_handover(
                                            account,
                                            kind,
                                            if guard_kept {
                                                "The provider rejected a thinking control for this model, so the turn was resent without it; the remaining thinking control was kept."
                                            } else {
                                                "The provider rejected the thinking controls for this model, so the turn was resent without them (output cap kept; thinking may re-enable within that cap); the selected effort may not have applied."
                                            },
                                        )
                                    }
                                    CapabilityFix::StripDetail => {}
                                }
                            }
                            continue;
                        }
                    }
                    // A Retry-After beyond the in-turn bound is not slept
                    // through: it would outlive the first-content deadline,
                    // whose retry resends immediately — hammering the very
                    // overload the provider asked us to back off from.
                    // Surface it; the harness/user retries the turn later.
                    if overloads < 2
                        && retryable_overload_status(status, retry_after)
                        && !is_quota_error(&detail)
                        && retry_after.is_none_or(|after| after <= MAX_RETRY_AFTER_IN_TURN)
                    {
                        last_overload = Some(err);
                        overloads += 1;
                        tokio::time::sleep(overload_retry_delay(overloads, retry_after, jitter_ms()))
                            .await;
                        continue;
                    }
                    return Err(err);
                }
                Err(e) => {
                    if overloads < 2 && !e.is_timeout() {
                        overloads += 1;
                        tokio::time::sleep(overload_retry_delay(overloads, None, jitter_ms())).await;
                        continue;
                    }
                    return Err(last_overload.unwrap_or_else(|| transport_error(e)));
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
        cap_mult: u32,
    ) -> Result<(String, String, Option<String>)> {
        let key = byok.anthropic_api_key.trim();
        if key.is_empty() {
            return Err(anyhow!("Anthropic API key is empty — set it in Settings"));
        }
        let base = if byok.anthropic_base_url.trim().is_empty() {
            "https://api.anthropic.com"
        } else {
            byok.anthropic_base_url.trim_end_matches('/')
        };
        let endpoint = versioned_endpoint_url(base, "/messages");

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
        let max_tok = capped_output_tokens(
            if req.effort == ReasoningEffort::None {
                byok_max_output_tokens(&req.prompt)
            } else {
                4096
            },
            cap_mult,
        );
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

        // Endpoint already hoisted; the body never mutates in this
        // loop, so serialize once and clone the Bytes per retry.
        let body_bytes = json_body_bytes(&body)?;
        let mut overloads = 0u32;
        let mut last_overload: Option<anyhow::Error> = None;
        loop {
            let sent = self
                .http
                .post(&endpoint)
                .header("x-api-key", key)
                .header("anthropic-version", "2023-06-01")
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body_bytes.clone())
                .send()
                .await;
            match sent {
                Ok(resp) if resp.status().is_success() => {
                    let mut emitted = false;
                    match read_sse_or_json(resp, SseVendor::Anthropic, delta_tx, &mut emitted, key)
                        .await
                    {
                        Ok(reply) => return Ok(reply),
                        Err(e) => {
                            let transport = e
                                .downcast_ref::<reqwest::Error>()
                                .is_some_and(|re| !re.is_timeout());
                            let stream_overload = !transport && is_retryable_stream_error(&e);
                            let retry_after = retry_after_of(&e);
                            if overloads < 2
                                && !emitted
                                && (transport || stream_overload)
                                && retry_after.is_none_or(|after| after <= MAX_RETRY_AFTER_IN_TURN)
                            {
                                overloads += 1;
                                tokio::time::sleep(overload_retry_delay(
                                    overloads,
                                    retry_after,
                                    jitter_ms(),
                                ))
                                .await;
                                if stream_overload {
                                    last_overload = Some(e);
                                }
                                continue;
                            }
                            return Err(last_overload.filter(|_| transport).unwrap_or(e));
                        }
                    }
                }
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let err = match ensure_success(resp, key).await {
                        Ok(_) => unreachable!("non-success status checked above"),
                        Err(e) => e,
                    };
                    // Header and body waits, already merged typed by
                    // ensure_success — one source for every layer.
                    let retry_after = retry_after_of(&err);
                    let detail = format!("{err:#}");
                    if overloads < 2
                        && retryable_overload_status(status, retry_after)
                        && !is_quota_error(&detail)
                        && retry_after.is_none_or(|after| after <= MAX_RETRY_AFTER_IN_TURN)
                    {
                        last_overload = Some(err);
                        overloads += 1;
                        tokio::time::sleep(overload_retry_delay(
                            overloads,
                            retry_after,
                            jitter_ms(),
                        ))
                        .await;
                        continue;
                    }
                    return Err(err);
                }
                Err(e) => {
                    if overloads < 2 && !e.is_timeout() {
                        overloads += 1;
                        tokio::time::sleep(overload_retry_delay(overloads, None, jitter_ms()))
                            .await;
                        continue;
                    }
                    return Err(last_overload.unwrap_or_else(|| transport_error(e)));
                }
            }
        }
    }

    async fn send_gemini(
        &self,
        account: Option<uuid::Uuid>,
        byok: &ByokConfig,
        req: &TurnRequest,
        history: &[(String, String)],
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
        cap_mult: u32,
        // Sidecar/probe calls must not clear or set the live turn's
        // handover note: the harness would attribute a background
        // substitution to the turn it is actually running.
        record_handover: bool,
    ) -> Result<(String, String, Option<String>)> {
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

        let mut models = self.gemini_models(account, &req.model, byok.gemini_free_key).into_iter().peekable();
        let mut refusals: Vec<String> = Vec::new();
        // No handover clear here: send_turn clears once at turn
        // start, and a deadline-retry note recorded before this
        // attempt must survive into the harness report.
        loop {
            let model = models.next().unwrap_or_else(|| req.model.clone());
            let last = models.peek().is_none();
            body["generationConfig"] = gemini_generation_config(&model, req.effort);
            if req.effort == ReasoningEffort::None {
                body["generationConfig"]["responseMimeType"] = json!("application/json");
                // No-think cap applies to thinking-level models too: their
                // residual thinking counts as output against this ceiling.
                body["generationConfig"]["maxOutputTokens"] =
                    json!(capped_output_tokens(byok_max_output_tokens(&req.prompt), cap_mult));
            } else if cap_mult > 1 {
                // Length-truncation retry: doubled nominal thinking cap.
                body["generationConfig"]["maxOutputTokens"] = json!(capped_output_tokens(2048, cap_mult));
            }
            let url = gemini_model_url(base, &model, "streamGenerateContent", Some("alt=sse"));
            let patience = (!last).then_some(self.gemini_patience);
            let (answer, started) =
                self.ask_gemini(&url, key, json_body_bytes(&body)?, delta_tx, patience).await;
            let refusal = match &answer {
                Ok((text, _, _)) if text.trim().is_empty() => Some("empty answer".to_string()),
                // After the first word its actions may already run, so an error stands.
                Err(e) if !started => gemini_rest(e).map(|rest| {
                    self.resting.lock().unwrap().insert((account, model.clone()), Instant::now() + rest);
                    format!("{e:#}")
                }),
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
                if record_handover {
                    self.record_handover(account, &ProviderKind::GeminiByok, &note);
                }
            }
            return answer;
        }
    }

    /// Asks one model. Also tells whether it had started to answer.
    async fn ask_gemini(
        &self,
        url: &str,
        key: &str,
        body: bytes::Bytes,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
        patience: Option<Duration>,
    ) -> (Result<(String, String, Option<String>)>, bool) {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let answer = async {
            // reqwest errors include the URL, so the key must not be part of it.
            let resp = self.http.post(url).header("x-goog-api-key", key)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body).send().await.map_err(transport_error)?;
            read_sse_or_json(ensure_success(resp, key).await?, SseVendor::Gemini, Some(&tx), &mut false, key).await
        };
        let silence = tokio::time::sleep(patience.unwrap_or_default());
        tokio::pin!(answer, silence);
        // `started` means text streamed (actions may have run). A
        // thought-only stream executes nothing and must not block a
        // stand-in handover when the model then errors.
        let mut started = false;
        let mut forward = |delta| {
            if matches!(delta, TurnDelta::Text(_)) {
                started = true;
            }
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

/// An HTTP error status with the provider's `Retry-After` preserved
/// as data, not flattened into the message string. Every retry layer
/// (in-turn overload, compaction's transient retry) reads the same
/// floor from here; Display is exactly the old message, so diagnosis
/// text downstream is unchanged.
#[derive(Debug)]
pub(crate) struct HttpStatusError {
    /// Kept as data for diagnosis/retry classification.
    #[allow(dead_code)]
    pub status: Option<u16>,
    pub retry_after: Option<Duration>,
    message: String,
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpStatusError {}

/// The `Retry-After` floor carried by an error, if any layer kept it.
pub(crate) fn retry_after_of(error: &anyhow::Error) -> Option<Duration> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<HttpStatusError>())
        .and_then(|e| e.retry_after)
}

/// The HTTP status carried by an error, if any layer kept it typed.
pub(crate) fn http_status_of(error: &anyhow::Error) -> Option<u16> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<HttpStatusError>())
        .and_then(|e| e.status)
}

/// Pause before a compaction transient retry: exponential-ish base,
/// floored by the provider's Retry-After.
fn compaction_pause(transient_retries: u32, error: &anyhow::Error) -> Duration {
    let base = Duration::from_millis(600 * u64::from(transient_retries));
    match retry_after_of(error) {
        Some(after) => base.max(after),
        None => base,
    }
}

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
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(parse_retry_after);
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
    // Redact on the raw body, before extraction/truncation: a secret
    // straddling the snippet cut would otherwise survive in part.
    let body = redact_secret(&String::from_utf8_lossy(&raw), secret);
    // The provider may name its wait in the body instead of (or
    // longer than) the header — Gemini's `retryDelay` is body-only.
    // The typed floor is the later of the two: honoring the earlier
    // one retries against an explicit instruction to wait.
    let retry_after = match (retry_after, error_body_retry_after(&body)) {
        (Some(header), Some(body_wait)) => Some(header.max(body_wait)),
        (header, body_wait) => header.or(body_wait),
    };
    let detail = extract_error_detail(&body, secret);
    let reason = status.canonical_reason().unwrap_or("Error");
    let message = if detail.is_empty() {
        format!("HTTP {} {}", status.as_u16(), reason)
    } else {
        format!("HTTP {} {}: {}", status.as_u16(), reason, detail)
    };
    Err(HttpStatusError { status: Some(status.as_u16()), retry_after, message }.into())
}

/// Replace every occurrence of a credential in provider-echoed text.
/// Short secrets are left alone (redacting "abc" would mangle prose);
/// real API keys are far longer.
pub(crate) fn redact_secret(text: &str, secret: &str) -> String {
    let secret = secret.trim();
    if secret.len() < 4 {
        // No exact secret to chase, but credential shapes in
        // provider-echoed text are still scrubbed below.
        return buadive_core::redact_secrets(text);
    }
    let mut out = text.replace(secret, "[REDACTED]");
    // A gateway that echoes the credential inside a URL/query echoes
    // its percent-encoded (or form-encoded) spelling, not the raw
    // one; redact those spellings too, hex case-insensitively.
    for encoded in [percent_encode(secret, false), percent_encode(secret, true)] {
        if encoded != secret {
            out = replace_ascii_case_insensitive(&out, &encoded, "[REDACTED]");
        }
    }
    // Inside a JSON string the echo is JSON-escaped (quote,
    // backslash, slash, control and non-ASCII \u forms); the raw
    // spelling never appears there.
    for escaped in json_escaped_spellings(secret) {
        if escaped != secret {
            out = replace_ascii_case_insensitive(&out, &escaped, "[REDACTED]");
        }
    }
    // Exact-secret spellings are not the only leak: a gateway
    // echoing a DIFFERENT credential (api_key=…, Bearer …,
    // URL userinfo) passed through verbatim. The core shape
    // scrubber is the one root implementation for those.
    buadive_core::redact_secrets(&out)
}

/// The spellings a credential takes inside a JSON string: standard
/// escapes, the slash-escaped form some encoders emit, and the
/// \u-escaped non-ASCII form.
fn json_escaped_spellings(secret: &str) -> Vec<String> {
    let quoted = serde_json::to_string(secret).unwrap_or_default();
    let inner = quoted
        .strip_prefix('"')
        .and_then(|q| q.strip_suffix('"'))
        .unwrap_or_default()
        .to_string();
    let slash = inner.replace('/', "\\/");
    let mut unicode = String::with_capacity(inner.len());
    for ch in inner.chars() {
        if ch.is_ascii() {
            unicode.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                unicode.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    let mut out = vec![inner, slash, unicode];
    out.sort();
    out.dedup();
    out
}

fn percent_encode(secret: &str, form: bool) -> String {
    let mut out = String::with_capacity(secret.len());
    for b in secret.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            b' ' if form => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn replace_ascii_case_insensitive(text: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() || text.len() < needle.len() {
        return text.to_string();
    }
    let hay = text.as_bytes();
    let pin = needle.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < hay.len() {
        if i + pin.len() <= hay.len()
            && hay[i..i + pin.len()].eq_ignore_ascii_case(pin)
        {
            out.push_str(replacement);
            i += pin.len();
        } else {
            // Copy one UTF-8 char verbatim (needle is ASCII, so a
            // match can only start on a char boundary).
            let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&text[i..i + ch_len]);
            i += ch_len;
        }
    }
    out
}

/// Redact, then truncate: truncating first can leave the first half
/// of a credential straddling the snippet cut in the error.
fn redacted_snippet(text: &str, secret: &str) -> String {
    truncate_snippet(&redact_secret(text, secret))
}

fn extract_error_detail(body: &str, secret: &str) -> String {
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
        // The limit suffix rides every return path below: a
        // details-only error (no message parts) previously fell
        // through to the raw snippet and lost its reset time.
        let limit_suffix = root
            .get("error")
            .and_then(|v| v.as_object())
            .map_or_else(String::new, gemini_limit);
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
                return redacted_snippet(&parts.join(": "), secret) + &limit_suffix;
            }
            if !limit_suffix.is_empty() {
                return limit_suffix.trim_start().to_string();
            }
        }
        // FastAPI validation shape: {"detail":[{"loc":[...,"detail"],
        // "msg":"Extra inputs are not permitted"}]}. Flatten loc+msg so
        // capability detection sees the named field even when the raw
        // body would truncate before it.
        if let Some(items) = root.get("detail").and_then(|v| v.as_array()) {
            let parts: Vec<String> = items
                .iter()
                .filter_map(|item| {
                    let loc = item.get("loc").and_then(|v| v.as_array()).map(|loc| {
                        loc.iter()
                            .map(|part| match part {
                                Value::String(s) => format!("\"{s}\""),
                                other => other.to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join(",")
                    });
                    let msg = item.get("msg").and_then(|v| v.as_str()).unwrap_or("");
                    match (loc, msg.is_empty()) {
                        (Some(loc), false) => Some(format!("[{loc}] {msg}")),
                        (Some(loc), true) => Some(format!("[{loc}]")),
                        (None, false) => Some(msg.to_string()),
                        (None, true) => None,
                    }
                })
                .collect();
            if !parts.is_empty() {
                return redacted_snippet(&parts.join("; "), secret) + &limit_suffix;
            }
        }
        for key in ["error", "message", "detail"] {
            if let Some(s) = root.get(key).and_then(|v| v.as_str()) {
                let s = s.trim();
                if !s.is_empty() {
                    return redacted_snippet(s, secret) + &limit_suffix;
                }
            }
        }
    }
    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    redacted_snippet(&collapsed, secret)
}

/// Which limit was reached and when it ends, from the details of a Google error.
fn gemini_limit(error: &serde_json::Map<String, Value>) -> String {
    let Some(details) = error.get("details") else { return String::new() };
    let (delay, daily) = google_error_limit(details);
    if daily {
        return format!(" {DAILY_LIMIT}");
    }
    match delay {
        Some(wait) => format!(" Resets in {}s.", wait.as_secs_f64().ceil().max(1.0)),
        None => String::new(),
    }
}

/// `(retry delay, is-daily-limit)` from a Google error's `details`.
fn google_error_limit(details: &Value) -> (Option<Duration>, bool) {
    let daily = details.to_string().contains("PerDay");
    let delay = details
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|d| d.get("retryDelay").and_then(parse_retry_delay_value));
    (delay, daily)
}

/// A provider-named wait in an error body, as typed data: Google's
/// `error.details[].retryDelay`, or the generic
/// `retry_after`/`retryDelay`/`retry_after_ms` fields other
/// gateways emit. A daily limit folds to an hour here, so no retry
/// layer can read its short `retryDelay` as permission to retry
/// into the same daily quota.
fn error_body_retry_after(body: &str) -> Option<Duration> {
    let val: Value = serde_json::from_str(body.trim()).ok()?;
    let root = val.as_array().and_then(|arr| arr.first()).unwrap_or(&val);
    let err_obj = root.get("error").and_then(|v| v.as_object());
    let mut wait: Option<Duration> = None;
    if let Some(details) = err_obj.and_then(|e| e.get("details")) {
        let (delay, daily) = google_error_limit(details);
        wait = delay;
        if daily {
            wait = Some(wait.unwrap_or_default().max(Duration::from_secs(3600)));
        }
    }
    for holder in [err_obj, root.as_object()].into_iter().flatten() {
        for key in ["retry_after", "retryAfter", "retry_delay", "retryDelay"] {
            if let Some(parsed) = holder.get(key).and_then(parse_retry_delay_value) {
                wait = Some(wait.map_or(parsed, |w| w.max(parsed)));
            }
        }
        for key in ["retry_after_ms", "retryAfterMs"] {
            // Gateways emit the ms wait as a string as often as a
            // number; reading only the numeric form dropped it.
            let ms = holder.get(key).and_then(|v| match v {
                Value::Number(_) => v.as_f64(),
                Value::String(text) => text.trim().parse::<f64>().ok(),
                _ => None,
            });
            if let Some(ms) = ms
                && ms.is_finite()
                && (0.0..=86_400_000.0).contains(&ms)
            {
                let parsed = Duration::from_secs_f64(ms / 1000.0);
                wait = Some(wait.map_or(parsed, |w| w.max(parsed)));
            }
        }
    }
    wait
}

/// A retry delay as a duration, not any f64: a number of seconds, or
/// a unit string (`"23.4s"`, `"1m30s"`, `"500ms"`, spaced
/// `"5 s"`, trailing-bare-seconds `"1m30"`). Negative,
/// non-finite, unparseable, or over-a-day values from a broken
/// gateway are rejected whole — never printed as a reset time and
/// never fed into a resting/retry clock.
fn parse_retry_delay_value(value: &Value) -> Option<Duration> {
    let secs = match value {
        Value::Number(n) => n.as_f64()?,
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return None;
            }
            if let Ok(bare) = text.parse::<f64>() {
                bare
            } else {
                let mut total = 0.0f64;
                let mut rest = text;
                let mut components = 0u32;
                while !rest.is_empty() {
                    let split = rest
                        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
                        .unwrap_or(rest.len());
                    if split == 0 {
                        return None;
                    }
                    let amount: f64 = rest[..split].parse().ok()?;
                    // "5 s": whitespace may sit between amount and
                    // unit. "1m30": a trailing bare component after
                    // a unit component is seconds. Both spellings
                    // previously read as "no wait named", so the
                    // retry ignored the provider's backoff.
                    let after_amount = rest[split..].trim_start();
                    if after_amount.is_empty() {
                        if components == 0 {
                            return None;
                        }
                        total += amount;
                        break;
                    }
                    let lower = after_amount.to_ascii_lowercase();
                    // Longest unit first: "1min30sec" / "2 minutes"
                    // are the same wait as "90s", and reading only
                    // the single-letter units rejected them whole
                    // ("no wait named") and retried immediately.
                    const UNITS: [(&str, f64); 18] = [
                        ("milliseconds", 0.001),
                        ("millisecond", 0.001),
                        ("seconds", 1.0),
                        ("second", 1.0),
                        ("minutes", 60.0),
                        ("minute", 60.0),
                        ("hours", 3600.0),
                        ("hour", 3600.0),
                        ("secs", 1.0),
                        ("sec", 1.0),
                        ("mins", 60.0),
                        ("min", 60.0),
                        ("hrs", 3600.0),
                        ("hr", 3600.0),
                        ("ms", 0.001),
                        ("s", 1.0),
                        ("m", 60.0),
                        ("h", 3600.0),
                    ];
                    let Some((unit, unit_secs)) = UNITS
                        .iter()
                        .find(|(unit, _)| lower.starts_with(unit))
                    else {
                        return None;
                    };
                    let (unit_secs, unit_len) = (*unit_secs, unit.len());
                    total += amount * unit_secs;
                    components += 1;
                    rest = after_amount[unit_len..].trim_start();
                }
                total
            }
        }
        _ => return None,
    };
    (secs.is_finite() && (0.0..=86_400.0).contains(&secs))
        .then(|| Duration::from_secs_f64(secs))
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
pub(crate) enum SseVendor {
    OpenAi,
    Anthropic,
    Gemini,
}

/// Hard caps so a buggy/hostile gateway cannot grow memory without bound:
/// one SSE line / pending multi-line event, and the whole reply. Real
/// replies are output-capped at a few thousand tokens, far below these.
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;
const MAX_REPLY_BYTES: usize = 1024 * 1024;

/// Which channel the answer arrived on. One reply, one channel:
/// gateways mirror the same answer into content and tool-call
/// arguments, and concatenating both doubled every action in it.
/// The first non-empty channel wins (non-stream extraction already
/// prefers exactly one spelling); the other is a mirror, ignored.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AnswerChannel {
    Content,
    Tool,
}

struct SseState {
    answer_channel: Option<AnswerChannel>,
    /// Credential to redact from provider-echoed error detail.
    secret: String,
    /// A `data:` payload was discarded unparseable; if nothing usable
    /// arrived either, the stream was malformed, not an empty reply.
    malformed: bool,
    text: String,
    thoughts: String,
    finish_reason: Option<String>,
    /// `data:` payload that did not parse yet: SSE allows one event's JSON
    /// to span several `data:` lines, joined with newlines.
    pending_data: String,
    saw_data: bool,
    /// `[DONE]` seen: the reply is complete and any further delta a
    /// gateway/proxy appends is not part of this turn.
    done: bool,
    /// Non-`data:` lines seen before any data event, kept (bounded) so a
    /// plain JSON body served with an SSE content type still parses.
    non_data: String,
}

impl SseState {
    fn new(secret: &str) -> Self {
        Self {
            answer_channel: None,
            secret: secret.to_string(),
            malformed: false,
            text: String::new(),
            thoughts: String::new(),
            finish_reason: None,
            pending_data: String::new(),
            saw_data: false,
            done: false,
            non_data: String::new(),
        }
    }

    fn push(
        &mut self,
        thought: bool,
        chunk: &str,
        emitted: &mut bool,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        if self.text.len() + self.thoughts.len() + chunk.len() > MAX_REPLY_BYTES {
            return Err(anyhow!("provider reply exceeded {MAX_REPLY_BYTES} bytes; cancelling"));
        }
        // `emitted` is the retry-safety signal: only text can have
        // dispatched actions. Thought-only streaming executes nothing, so
        // it must not block an overload retry or a Gemini handover.
        if !thought {
            *emitted = true;
        }
        if thought {
            self.thoughts.push_str(chunk);
            if let Some(tx) = delta_tx {
                let _ = tx.send(TurnDelta::Thought(chunk.to_string()));
            }
        } else {
            self.text.push_str(chunk);
            if let Some(tx) = delta_tx {
                let _ = tx.send(TurnDelta::Text(chunk.to_string()));
            }
        }
        Ok(())
    }

    fn push_answer(
        &mut self,
        channel: AnswerChannel,
        chunk: &str,
        emitted: &mut bool,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        match self.answer_channel {
            None => self.answer_channel = Some(channel),
            Some(active) if active != channel => return Ok(()),
            _ => {}
        }
        self.push(false, chunk, emitted, delta_tx)
    }

    fn consume(
        &mut self,
        evt: &Value,
        vendor: SseVendor,
        emitted: &mut bool,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<()> {
        // A 200 stream can still carry the provider's error (overload
        // after headers, Anthropic `error` event, Gemini error object).
        // Swallowing it read as an empty successful reply.
        if let Some(err) = stream_error(evt, &self.secret) {
            return Err(err);
        }
        // Gemini prompt block: no candidates, just the block reason.
        // Returning empty here read as a successful empty reply.
        if let Some(reason) = evt
            .pointer("/promptFeedback/blockReason")
            .and_then(|v| v.as_str())
            .filter(|r| !r.is_empty() && *r != "BLOCK_REASON_UNSPECIFIED")
        {
            return Err(anyhow!(
                "{STREAM_ERROR_MARKER}: prompt blocked by the provider ({reason})"
            ));
        }
        // A non-empty finish/stop reason is the protocol's
        // terminal marker: the delta in this same event is the
        // last one. Marking done after consuming it stops the
        // reader here instead of waiting for a [DONE]/EOF a
        // gateway may omit or a proxy may hold open — which
        // pinned the completed reply to the wall deadline and
        // then resent the whole turn.
        let terminal = extract_finish_reason(evt, vendor)
            .filter(|reason| !reason.trim().is_empty());
        if let Some(reason) = &terminal {
            self.finish_reason = Some(reason.clone());
        }
        match vendor {
            SseVendor::OpenAi => {
                // `choices/0/text` is a fallback spelling of the same
                // content, never an addition to it: gateways mirror the
                // delta there, and whole-message extraction already falls
                // back to it, so pushing it unconditionally doubled the
                // reply (and every action in it).
                let mut got_text = false;
                if let Some(delta) = evt.pointer("/choices/0/delta") {
                    // NIM sends `reasoning_content`; other gateways send
                    // `reasoning` (string, object, or part array) or
                    // OpenRouter-style `reasoning_details`. All are
                    // thought, never answer text.
                    let th = delta
                        .get("reasoning_content")
                        .or_else(|| delta.get("reasoning"))
                        .map(reasoning_text)
                        .filter(|t| !t.is_empty())
                        .or_else(|| {
                            delta.get("reasoning_details").map(reasoning_text)
                        })
                        .unwrap_or_default();
                    self.push(true, &th, emitted, delta_tx)?;
                    if let Some(content) = delta.get("content") {
                        let c = content_parts_text(content);
                        got_text = !c.is_empty();
                        self.push_answer(AnswerChannel::Content, &c, emitted, delta_tx)?;
                    }
                    // A refusal is the reply, not an empty success.
                    if !got_text {
                        if let Some(r) = delta.get("refusal").and_then(|v| v.as_str()) {
                            got_text = !r.is_empty();
                            self.push_answer(AnswerChannel::Content, r, emitted, delta_tx)?;
                        }
                    }
                    // Some NIM/gateway models answer through tool calls
                    // even though no tools were offered: the arguments
                    // JSON arrives in fragments across deltas and is the
                    // reply. Dropping it read as an empty success with
                    // finish_reason=tool_calls.
                    let tool_args = tool_call_arguments(delta);
                    if !tool_args.is_empty() {
                        got_text = true;
                        self.push_answer(AnswerChannel::Tool, &tool_args, emitted, delta_tx)?;
                    }
                } else if self.text.is_empty() {
                    // Some gateways send one whole-message chunk instead of
                    // deltas; only take it before any delta text so a final
                    // echo cannot duplicate the streamed reply.
                    let (text, thoughts) = extract_non_stream(evt, vendor);
                    got_text = !text.is_empty();
                    self.push(true, &thoughts, emitted, delta_tx)?;
                    self.push_answer(AnswerChannel::Content, &text, emitted, delta_tx)?;
                }
                if !got_text {
                    if let Some(c) = evt.pointer("/choices/0/text").and_then(|v| v.as_str()) {
                        self.push_answer(AnswerChannel::Content, c, emitted, delta_tx)?;
                    }
                }
            }
            SseVendor::Anthropic => {
                if evt.get("type").and_then(|v| v.as_str()) == Some("message_stop") {
                    // Terminal event, like OpenAI [DONE]: the reader
                    // stops here instead of waiting for EOF on a
                    // connection a proxy holds open.
                    self.done = true;
                }
                if evt.get("type").and_then(|v| v.as_str()) == Some("content_block_delta") {
                    if let Some(delta) = evt.get("delta") {
                        match delta.get("type").and_then(|v| v.as_str()).unwrap_or("") {
                            "thinking_delta" => {
                                if let Some(th) = delta.get("thinking").and_then(|v| v.as_str()) {
                                    self.push(true, th, emitted, delta_tx)?;
                                }
                            }
                            "text_delta" => {
                                if let Some(c) = delta.get("text").and_then(|v| v.as_str()) {
                                    self.push_answer(AnswerChannel::Content, c, emitted, delta_tx)?;
                                }
                            }
                            // Tool-use answer streamed as JSON fragments.
                            "input_json_delta" => {
                                if let Some(c) =
                                    delta.get("partial_json").and_then(|v| v.as_str())
                                {
                                    self.push_answer(AnswerChannel::Tool, c, emitted, delta_tx)?;
                                }
                            }
                            _ => {}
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
                        if let Some(txt) = part.get("text").and_then(|v| v.as_str()) {
                            let thought =
                                part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false);
                            if thought {
                                self.push(true, txt, emitted, delta_tx)?;
                            } else {
                                self.push_answer(AnswerChannel::Content, txt, emitted, delta_tx)?;
                            }
                        } else if let Some(args) =
                            part.pointer("/functionCall/args").filter(|a| !a.is_null())
                        {
                            // A function-call answer is still an answer.
                            self.push_answer(AnswerChannel::Tool, &args.to_string(), emitted, delta_tx)?;
                        }
                    }
                }
            }
        }
        if terminal.is_some() {
            self.done = true;
        }
        Ok(())
    }

    fn handle_line(
        &mut self,
        line: &str,
        vendor: SseVendor,
        emitted: &mut bool,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<()> {
        if self.done {
            return Ok(());
        }
        // A BOM (some gateways/proxies prepend one) is not whitespace:
        // without stripping it the first event line is unrecognizable.
        let line = line.trim().trim_start_matches('\u{feff}').trim_start();
        if line.is_empty() {
            // Blank line terminates an SSE event: flush a pending payload
            // that only parses whole (or drop one that never will).
            if !self.pending_data.is_empty() {
                let pending = std::mem::take(&mut self.pending_data);
                match serde_json::from_str::<Value>(&pending) {
                    Ok(evt) => self.consume(&evt, vendor, emitted, delta_tx)?,
                    Err(_) => self.malformed = true,
                }
            }
            return Ok(());
        }
        let Some(data) = line.strip_prefix("data:").map(str::trim) else {
            if !self.saw_data
                && !line.starts_with("event:")
                && !line.starts_with("id:")
                && !line.starts_with("retry:")
                && !line.starts_with(':')
                && self.non_data.len() + line.len() < MAX_SSE_LINE_BYTES / 4
            {
                self.non_data.push_str(line);
                self.non_data.push('\n');
            }
            return Ok(());
        };
        self.saw_data = true;
        if data.is_empty() {
            return Ok(());
        }
        if data.eq_ignore_ascii_case("[DONE]") {
            // [DONE] ends the stream: a multi-line event still pending
            // (no blank-line separator before [DONE]) must flush now,
            // not poison whatever follows or wait for EOF.
            if !self.pending_data.is_empty() {
                let pending = std::mem::take(&mut self.pending_data);
                match serde_json::from_str::<Value>(&pending) {
                    Ok(evt) => self.consume(&evt, vendor, emitted, delta_tx)?,
                    Err(_) => self.malformed = true,
                }
            }
            self.done = true;
            return Ok(());
        }
        // Dispatch as soon as the payload parses: providers that omit the
        // blank-line separator must not have their deltas held back, and
        // providers that split one event over `data:` lines accumulate
        // until it does parse.
        if self.pending_data.is_empty() {
            // Hot path: parse in place, allocate only if this payload is
            // the first line of a multi-line event.
            return match serde_json::from_str::<Value>(data) {
                Ok(evt) => self.consume(&evt, vendor, emitted, delta_tx),
                Err(_) => {
                    if data.len() > MAX_SSE_LINE_BYTES {
                        return Err(anyhow!("provider stream event exceeded {MAX_SSE_LINE_BYTES} bytes; cancelling"));
                    }
                    self.pending_data = data.to_string();
                    Ok(())
                }
            };
        }
        let candidate = format!("{}\n{}", self.pending_data, data);
        match serde_json::from_str::<Value>(&candidate) {
            Ok(evt) => {
                self.pending_data.clear();
                self.consume(&evt, vendor, emitted, delta_tx)
            }
            Err(_) => {
                // A garbage/heartbeat line must not poison every later
                // event: if this line alone is a complete event, the
                // pending bytes were never part of it — drop them.
                if let Ok(evt) = serde_json::from_str::<Value>(data) {
                    self.pending_data.clear();
                    self.malformed = true;
                    return self.consume(&evt, vendor, emitted, delta_tx);
                }
                if candidate.len() > MAX_SSE_LINE_BYTES {
                    return Err(anyhow!("provider stream event exceeded {MAX_SSE_LINE_BYTES} bytes; cancelling"));
                }
                self.pending_data = candidate;
                Ok(())
            }
        }
    }

    fn finish(
        mut self,
        vendor: SseVendor,
        emitted: &mut bool,
        delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<(String, String, Option<String>)> {
        if !self.pending_data.is_empty() {
            let pending = std::mem::take(&mut self.pending_data);
            match serde_json::from_str::<Value>(&pending) {
                Ok(evt) => self.consume(&evt, vendor, emitted, delta_tx)?,
                Err(_) => self.malformed = true,
            }
        }
        if self.text.is_empty() && self.thoughts.is_empty() && self.finish_reason.is_none() {
            // Body-shape fallback: a plain JSON reply served as
            // text/event-stream (gateway ignored `stream`) has no data:
            // lines; parse what arrived instead of returning empty.
            match serde_json::from_str::<Value>(self.non_data.trim()) {
                Ok(body) => {
                    if let Some(err) = stream_error(&body, &self.secret) {
                        return Err(err);
                    }
                    self.finish_reason = extract_finish_reason(&body, vendor);
                    let (text, thoughts) = extract_non_stream(&body, vendor);
                    self.push(true, &thoughts, emitted, delta_tx)?;
                    self.push(false, &text, emitted, delta_tx)?;
                }
                // Garbage in, nothing usable out: that is a malformed
                // stream, not a successful empty reply. A clean
                // [DONE]-only stream (no malformed payload, no stray
                // body) still returns empty as before.
                Err(_) if self.malformed || !self.non_data.trim().is_empty() => {
                    return Err(anyhow!(
                        "{STREAM_ERROR_MARKER}: malformed provider stream with no usable content"
                    ));
                }
                Err(_) => {}
            }
        }
        ensure_reply_shape(self.finish_reason.as_deref(), &self.text, &self.thoughts)?;
        Ok((self.text, self.thoughts, self.finish_reason))
    }
}

/// The provider error inside an event/body, if any (`{"error": {...}}`,
/// Anthropic `{"type":"error","error":{...}}`). `error: null` is not one.
fn stream_error_detail(evt: &Value, secret: &str) -> Option<String> {
    let err = evt.get("error").filter(|e| !e.is_null())?;
    if let Some(s) = err.as_str() {
        let s = s.trim();
        return (!s.is_empty()).then(|| redacted_snippet(s, secret));
    }
    let obj = err.as_object()?;
    let mut parts: Vec<String> = Vec::new();
    for field in ["code", "status", "type", "message"] {
        let value = match obj.get(field) {
            Some(Value::String(s)) => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            _ => continue,
        };
        if !value.is_empty() && !parts.iter().any(|p| p.eq_ignore_ascii_case(&value)) {
            parts.push(value);
        }
    }
    if parts.is_empty() {
        Some("unknown provider error".to_string())
    } else {
        Some(redacted_snippet(&parts.join(": "), secret))
    }
}

/// The provider error inside an event/body as a typed error: when
/// the error object names an HTTP status (`code`), it and any
/// body-named retry delay ride as data exactly like an HTTP error
/// status does, so a 429 delivered inside a 200 stream rests a
/// Gemini model / pauses compaction for the named wait instead of
/// flattening to a string only the message reader could parse.
/// The display text keeps the stream-error marker classification
/// downstream already keys on.
fn stream_error(evt: &Value, secret: &str) -> Option<anyhow::Error> {
    let detail = stream_error_detail(evt, secret)?;
    let status = evt
        .pointer("/error/code")
        .and_then(|code| match code {
            Value::Number(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
            Value::String(s) => s.trim().parse::<u16>().ok(),
            _ => None,
        })
        .filter(|status| (100..=599).contains(status))
        // Gemini/Anthropic name the status as a string without a
        // numeric code; the typed status must not depend on which
        // spelling the provider chose.
        .or_else(|| {
            let named = evt
                .pointer("/error/status")
                .or_else(|| evt.pointer("/error/type"))
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            match named.as_str() {
                "resource_exhausted" | "rate_limit_error" | "rate_limit_exceeded" => Some(429),
                "unavailable" | "overloaded_error" | "overloaded" => Some(503),
                "not_found" | "not_found_error" => Some(404),
                _ => None,
            }
        });
    let retry_after = error_body_retry_after(&evt.to_string());
    if status.is_some() || retry_after.is_some() {
        // The wait rides as data even with no status at all:
        // flattening it to a string lost the floor every retry
        // layer (handover rest, compaction pause) reads.
        Some(
            HttpStatusError {
                status,
                retry_after,
                message: format!("{STREAM_ERROR_MARKER}: {detail}"),
            }
            .into(),
        )
    } else {
        Some(anyhow!("{STREAM_ERROR_MARKER}: {detail}"))
    }
}

/// Text of a content value that may be a plain string or an array of parts
/// (`[{"type":"text","text":...}]`, as several gateways emit).
fn content_parts_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(parts) = content.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for part in parts {
        // A thinking/reasoning part inside the content array is thought,
        // not answer: taking its `text` would let the harness parse
        // actions out of the model's reasoning.
        let part_type = part.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if part_type.contains("think")
            || part_type.contains("reason")
            || part.get("thought").and_then(|v| v.as_bool()) == Some(true)
        {
            continue;
        }
        if let Some(s) = part
            .get("text")
            .or_else(|| part.get("output_text"))
            .or_else(|| part.get("refusal"))
            .and_then(|v| v.as_str())
        {
            out.push_str(s);
        }
    }
    out
}

/// Thought text in any spelling a gateway uses: a plain string, an
/// object (`{"text": ...}` / `{"summary": ...}`), or an array of such
/// parts (`reasoning_details` entries carry `text` or `summary`).
fn reasoning_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().map(reasoning_text).collect(),
        Value::Object(_) => value
            .get("text")
            .or_else(|| value.get("summary"))
            .or_else(|| value.get("content"))
            .map(reasoning_text)
            .unwrap_or_default(),
        _ => String::new(),
    }
}

/// Tool-call argument fragments in one delta/message: modern
/// `tool_calls[].function.arguments` (string fragments, occasionally a
/// whole object) and the legacy `function_call.arguments`.
fn tool_call_arguments(delta: &Value) -> String {
    let mut out = String::new();
    if let Some(calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
        for call in calls {
            match call.pointer("/function/arguments") {
                Some(Value::String(s)) => out.push_str(s),
                Some(other) if !other.is_null() => out.push_str(&other.to_string()),
                _ => {}
            }
        }
    }
    match delta.pointer("/function_call/arguments") {
        Some(Value::String(s)) => out.push_str(s),
        Some(other) if !other.is_null() => out.push_str(&other.to_string()),
        _ => {}
    }
    out
}

/// `(text, thoughts)` of a whole non-streamed body. Every text part counts:
/// Anthropic puts a thinking block before the text block, Gemini a thought
/// part before the answer, and either may split the answer over parts —
/// reading only part 0 returned empty or truncated replies.
pub(crate) fn extract_non_stream(resp: &Value, vendor: SseVendor) -> (String, String) {
    match vendor {
        SseVendor::OpenAi => {
            let message = resp.pointer("/choices/0/message");
            let thoughts = message
                .and_then(|m| {
                    m.get("reasoning_content")
                        .or_else(|| m.get("reasoning"))
                        .or_else(|| m.get("reasoning_details"))
                })
                .map(reasoning_text)
                .unwrap_or_default();
            let text = message
                .and_then(|m| m.get("content"))
                .map(content_parts_text)
                .filter(|t| !t.is_empty())
                .or_else(|| {
                    message
                        .and_then(|m| m.get("refusal"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .or_else(|| {
                    resp.pointer("/choices/0/text")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                })
                .or_else(|| {
                    message
                        .map(tool_call_arguments)
                        .filter(|t| !t.is_empty())
                })
                .unwrap_or_default();
            (text, thoughts)
        }
        SseVendor::Anthropic => {
            let (mut text, mut thoughts) = (String::new(), String::new());
            if let Some(blocks) = resp.get("content").and_then(|c| c.as_array()) {
                for block in blocks {
                    match block.get("type").and_then(|v| v.as_str()) {
                        Some("thinking") => {
                            if let Some(s) = block.get("thinking").and_then(|v| v.as_str()) {
                                thoughts.push_str(s);
                            }
                        }
                        Some("tool_use") => {
                            if let Some(input) =
                                block.get("input").filter(|i| !i.is_null())
                            {
                                text.push_str(&input.to_string());
                            }
                        }
                        _ => {
                            if let Some(s) = block.get("text").and_then(|v| v.as_str()) {
                                text.push_str(s);
                            }
                        }
                    }
                }
            }
            (text, thoughts)
        }
        SseVendor::Gemini => {
            let (mut text, mut thoughts) = (String::new(), String::new());
            if let Some(parts) = resp
                .pointer("/candidates/0/content/parts")
                .and_then(|v| v.as_array())
            {
                for part in parts {
                    if let Some(s) = part.get("text").and_then(|v| v.as_str()) {
                        if part.get("thought").and_then(|v| v.as_bool()).unwrap_or(false) {
                            thoughts.push_str(s);
                        } else {
                            text.push_str(s);
                        }
                    } else if let Some(args) =
                        part.pointer("/functionCall/args").filter(|a| !a.is_null())
                    {
                        text.push_str(&args.to_string());
                    }
                }
            }
            (text, thoughts)
        }
    }
}

/// Split on SSE line terminators (CR, LF, CRLF) without inventing a
/// blank line inside a CRLF pair — `str::lines` misses CR-only
/// streams entirely, buffering the reply as one unparseable line.
fn sse_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&text[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&text[start..i]);
                i += if bytes.get(i + 1) == Some(&b'\n') { 2 } else { 1 };
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Reads a streamed or plain reply. `emitted` flips true on the first
/// content/thought delta, so callers can tell a pre-delta transport failure
/// (safe to retry) from a mid-reply one (not). The content type is a hint,
/// not truth: gateways serve SSE as JSON and JSON as SSE, so the body
/// shape decides. A reply that ends on the output-token limit with no
/// content is a distinct error, never an indistinguishable empty answer.
async fn read_sse_or_json(
    mut resp: reqwest::Response,
    vendor: SseVendor,
    delta_tx: Option<&mpsc::UnboundedSender<TurnDelta>>,
    emitted: &mut bool,
    secret: &str,
) -> Result<(String, String, Option<String>)> {
    let is_sse = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    if !is_sse {
        // Bounded read, then shape-sniff: plain JSON, or SSE lines a
        // gateway labelled application/json.
        let mut raw: Vec<u8> = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(transport_error)? {
            if raw.len() + chunk.len() > MAX_REPLY_BYTES {
                return Err(anyhow!("provider reply exceeded {MAX_REPLY_BYTES} bytes; cancelling"));
            }
            raw.extend_from_slice(&chunk);
        }
        let body_text = String::from_utf8_lossy(&raw);
        let trimmed = body_text.trim_start().trim_start_matches('\u{feff}').trim_start();
        if trimmed.starts_with("data:") || trimmed.starts_with("event:") || trimmed.starts_with(':') {
            let mut state = SseState::new(secret);
            for line in sse_lines(&body_text) {
                state.handle_line(line, vendor, emitted, delta_tx)?;
            }
            return state.finish(vendor, emitted, delta_tx);
        }
        let body: Value = serde_json::from_str(trimmed)
            .map_err(|e| anyhow!("provider returned a non-JSON reply: {e}"))?;
        if let Some(err) = stream_error(&body, secret) {
            return Err(err);
        }
        // Gemini prompt block in a plain body: no candidates at all.
        if let Some(reason) = body
            .pointer("/promptFeedback/blockReason")
            .and_then(|v| v.as_str())
            .filter(|r| !r.is_empty() && *r != "BLOCK_REASON_UNSPECIFIED")
        {
            return Err(anyhow!(
                "{STREAM_ERROR_MARKER}: prompt blocked by the provider ({reason})"
            ));
        }
        let finish = extract_finish_reason(&body, vendor);
        let (text, thoughts) = extract_non_stream(&body, vendor);
        ensure_reply_shape(finish.as_deref(), &text, &thoughts)?;
        // Emit as deltas too: streaming action parsing and the retry-safety
        // signal must see a non-streamed reply exactly like a streamed one.
        let mut state = SseState::new(secret);
        state.push(true, &thoughts, emitted, delta_tx)?;
        state.push(false, &text, emitted, delta_tx)?;
        return Ok((text, thoughts, finish));
    }

    let mut state = SseState::new(secret);
    // Keep raw bytes until a line is complete: a chunk can end inside a
    // multi-byte character. Lines are scanned by offset and the consumed
    // prefix drained once per chunk, not memmoved per line.
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(transport_error)? {
        buf.extend_from_slice(&chunk);
        let mut start = 0;
        // SSE line terminators are CR, LF or CRLF. A CR at the very
        // end of the buffer waits for the next chunk: it may be half
        // of a CRLF split across chunks, and dispatching the blank
        // line early would flush a multi-line event mid-payload.
        while let Some(off) = buf[start..].iter().position(|&b| b == b'\n' || b == b'\r') {
            let end = start + off;
            if buf[end] == b'\r' && end + 1 == buf.len() {
                break;
            }
            let line = String::from_utf8_lossy(&buf[start..end]);
            state.handle_line(&line, vendor, emitted, delta_tx)?;
            start = if buf[end] == b'\r' && buf[end + 1] == b'\n' {
                end + 2
            } else {
                end + 1
            };
            if state.done {
                // [DONE] / message_stop is terminal: stop reading
                // instead of waiting for EOF on a connection a
                // gateway/proxy holds open (or drip-feeds trailing
                // junk into) after the reply is already complete.
                break;
            }
        }
        if state.done {
            break;
        }
        buf.drain(..start);
        if buf.len() > MAX_SSE_LINE_BYTES {
            return Err(anyhow!("provider stream line exceeded {MAX_SSE_LINE_BYTES} bytes; cancelling"));
        }
    }
    if !buf.is_empty() {
        let tail = String::from_utf8_lossy(&buf);
        state.handle_line(&tail, vendor, emitted, delta_tx)?;
    }
    state.finish(vendor, emitted, delta_tx)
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
    let lowered = reason.to_ascii_lowercase();
    // Safety/content blocks with no content are a refusal to answer,
    // not an empty success the harness should retry blindly.
    if text.trim().is_empty()
        && matches!(
            lowered.as_str(),
            "content_filter" | "safety" | "recitation" | "blocklist"
                | "prohibited_content" | "spii" | "image_safety" | "image_recitation"
        )
    {
        return Err(anyhow!(
            "The provider blocked this reply (finish_reason={reason}) before producing \
             any content."
        ));
    }
    let hit_limit = matches!(
        lowered.as_str(),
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

/// The empty-reply contract, identical on every transport shape
/// (SSE, plain JSON served as either content type, non-streamed):
/// a clean reply with no text and no thoughts is `Ok(empty)` — the
/// harness's one effort-None recovery signal (see `TurnResponse`) —
/// while thinking with no answer and a tool-call finish with no
/// arguments are errors. The same reply must not flip meaning
/// because a gateway labelled it with the other content type.
fn ensure_reply_shape(finish_reason: Option<&str>, text: &str, thoughts: &str) -> Result<()> {
    ensure_not_length_truncated(finish_reason, text)?;
    if text.trim().is_empty() && !thoughts.trim().is_empty() {
        return Err(anyhow!(
            "{STREAM_ERROR_MARKER}: model returned thinking but no answer"
        ));
    }
    if text.trim().is_empty()
        && finish_reason.is_some_and(|r| r.eq_ignore_ascii_case("tool_calls"))
    {
        return Err(anyhow!(
            "{STREAM_ERROR_MARKER}: model ended in a tool call with no usable arguments"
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

/// A whole non-streamed reply body, with the same honesty checks as
/// the streaming path: an `error` object or a Gemini prompt block in
/// a 200 body is an error, never an empty successful reply, and a
/// length/safety stop with no content surfaces as itself.
pub(crate) fn non_stream_reply(
    body: &Value,
    vendor: SseVendor,
    secret: &str,
) -> Result<(String, String)> {
    if let Some(err) = stream_error(body, secret) {
        return Err(err);
    }
    if let Some(reason) = body
        .pointer("/promptFeedback/blockReason")
        .and_then(|v| v.as_str())
        .filter(|r| !r.is_empty() && *r != "BLOCK_REASON_UNSPECIFIED")
    {
        return Err(anyhow!(
            "{STREAM_ERROR_MARKER}: prompt blocked by the provider ({reason})"
        ));
    }
    let (text, thoughts) = extract_non_stream(body, vendor);
    ensure_reply_shape(
        extract_finish_reason(body, vendor).as_deref(),
        &text,
        &thoughts,
    )?;
    Ok((text, thoughts))
}

/// Bounded JSON body read: `resp.json()` buffers without limit, so a
/// buggy/hostile gateway could grow memory until the process dies.
pub(crate) async fn read_json_bounded(resp: reqwest::Response) -> Result<Value> {
    Ok(serde_json::from_slice(&read_body_bounded(resp).await?)?)
}

pub(crate) async fn read_body_bounded(mut resp: reqwest::Response) -> Result<Vec<u8>> {
    let mut raw: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(transport_error)? {
        if raw.len() + chunk.len() > MAX_REPLY_BYTES {
            return Err(anyhow!(
                "provider reply exceeded {MAX_REPLY_BYTES} bytes; cancelling"
            ));
        }
        raw.extend_from_slice(&chunk);
    }
    Ok(raw)
}

/// NVIDIA routing gate: the NVIDIA provider kind, or an `nvidia/…` model id
/// reached through another OpenAI-compatible gateway.
pub(crate) fn is_nvidia_model(kind: &ProviderKind, model: &str) -> bool {
    if *kind == ProviderKind::NvidiaByok {
        return true;
    }
    // The model identity, not the spelling that carried it: a bare
    // `nemotron-…` id through an OpenAI gateway, a `models/nvidia/…`
    // path, or an `nvidia-…` prefix is the same NIM model and must
    // get the same thinking controls and image gate — previously a
    // bare id at effort None sent no no-think control at all.
    let m = model.trim().to_ascii_lowercase();
    m.split('/').any(|segment| {
        segment == "nvidia"
            || segment.starts_with("nvidia-")
            || segment.starts_with("nemotron")
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NvidiaControls {
    /// Nemotron Super VL: documented control is `reasoning_effort` only.
    SuperVl,
    /// Nemotron Lightning: documented controls are `enable_thinking` +
    /// `reasoning_budget` only.
    Lightning,
}

/// A name token delimited by non-alphanumerics: "super" in
/// nemotron-super-vl, never the "super" inside supernova.
fn has_name_token(model_lower: &str, token: &str) -> bool {
    model_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part == token)
}

/// The VL marker as a token in any position: -vl, vl-, _vl, vl_
/// are one vision family; a substring test missed the leading and
/// underscore spellings and sent them Lightning controls (and
/// stripped their screenshots at the image gate).
fn has_vl_token(model_lower: &str) -> bool {
    has_name_token(model_lower, "vl") || has_name_token(model_lower, "supervl")
}

fn nvidia_controls(kind: &ProviderKind, model: &str) -> Option<NvidiaControls> {
    if !is_nvidia_model(kind, model) {
        return None;
    }
    let m = model.trim().to_ascii_lowercase();
    if m.contains("lightning") {
        Some(NvidiaControls::Lightning)
    } else if has_vl_token(&m) || m.contains("vision") || has_name_token(&m, "super") {
        Some(NvidiaControls::SuperVl)
    } else if m.split('/').any(|segment| {
        segment == "nvidia" || segment.starts_with("nvidia-") || segment.starts_with("nemotron")
    }) {
        // Other nvidia/… Nemotron ids take the Lightning-style
        // controls — bare `nemotron-…` spellings included: the
        // same model through another gateway must not fall into
        // the foreign branch and send both control families.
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
    openai_chat_body_capped(kind, model, effort, prompt, messages, stream, 1)
}

/// Hard ceiling on any BYOK output cap sent on the wire. The largest
/// nominal cap anywhere below is 4096 (Super VL / Anthropic High), so one
/// length-retry doubling reaches 8192 — already far beyond a single JSON
/// planner step. But `double_cap_next` (2x, earned by a truncated partial)
/// stacks with the in-turn length retry (another 2x) for cap_mult 4, i.e.
/// 16384 on Super VL High: past the `max_tokens` several NIM endpoints
/// accept, turning a recoverable truncation into a 400, and reserving
/// quota the reply will never use. Clamping here kills the whole class:
/// every transport computes its cap through `capped_output_tokens`.
const MAX_BYOK_OUTPUT_TOKENS: u32 = 8192;

fn capped_output_tokens(nominal: u32, cap_mult: u32) -> u32 {
    nominal
        .saturating_mul(cap_mult.max(1))
        .min(MAX_BYOK_OUTPUT_TOKENS)
}

/// `cap_mult` > 1 is the length-truncation retry: every output cap in the
/// body doubles (branches with no cap get a doubled nominal 2048 ceiling),
/// clamped to `MAX_BYOK_OUTPUT_TOKENS`.
pub(crate) fn openai_chat_body_capped(
    kind: &ProviderKind,
    model: &str,
    effort: ReasoningEffort,
    prompt: &str,
    messages: Vec<Value>,
    stream: bool,
    cap_mult: u32,
) -> Value {
    let cap_mult = cap_mult.max(1);
    let mut body = json!({ "model": model, "messages": messages, "stream": stream });
    match nvidia_controls(kind, model) {
        Some(NvidiaControls::SuperVl) => {
            body["temperature"] = json!(0.1);
            body["max_tokens"] = json!(capped_output_tokens(match effort {
                ReasoningEffort::High | ReasoningEffort::XHigh => 4096,
                ReasoningEffort::None => byok_max_output_tokens(prompt),
                _ => 2048,
            }, cap_mult));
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
            body["temperature"] = json!(0.1);
            body["chat_template_kwargs"] = json!({ "enable_thinking": budget > 0 });
            body["reasoning_budget"] = json!(budget);
            body["max_tokens"] = json!(capped_output_tokens(
                if budget == 0 { byok_max_output_tokens(prompt) } else { budget + 1536 },
                cap_mult,
            ));
        }
        None if is_nvidia_model(kind, model) => {
            // Unknown/foreign id under NVIDIA: never send zero controls —
            // unbounded server-default thinking was the largest latency
            // hole. But the shown effort still applies: Low/High send
            // their level (capability-strip fallback covers variants
            // that reject these controls), only None is no-think.
            body["temperature"] = json!(0.1);
            body["reasoning_effort"] = json!(match effort {
                ReasoningEffort::None => "none",
                ReasoningEffort::High | ReasoningEffort::XHigh => "high",
                _ => "low",
            });
            body["chat_template_kwargs"] =
                json!({ "enable_thinking": effort != ReasoningEffort::None });
            body["max_tokens"] = json!(capped_output_tokens(
                if effort == ReasoningEffort::None {
                    byok_max_output_tokens(prompt)
                } else {
                    2048
                },
                cap_mult
            ));
        }
        None if is_openai_reasoning_model(model) => {
            body["reasoning_effort"] = json!(openai_reasoning_effort(model, effort));
            if effort == ReasoningEffort::None {
                body["max_completion_tokens"] = json!(capped_output_tokens(byok_max_output_tokens(prompt), cap_mult));
            } else if cap_mult > 1 {
                body["max_completion_tokens"] = json!(capped_output_tokens(2048, cap_mult));
            }
        }
        None => {
            body["temperature"] = json!(0.1);
            if effort == ReasoningEffort::None {
                body["max_tokens"] = json!(capped_output_tokens(byok_max_output_tokens(prompt), cap_mult));
            } else if cap_mult > 1 {
                body["max_tokens"] = json!(capped_output_tokens(2048, cap_mult));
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
    // NIM overload arrives as bare 429 too; bounded attempts cap
    // quota waste. 408 (request timeout) and 425 (too early) are
    // the provider asking for the same request again, not a
    // rejection of its shape.
    (500..=599).contains(&status) || matches!(status, 408 | 425 | 429)
}

/// Longest provider `Retry-After` slept through inside one turn. Beyond
/// this the overload error surfaces instead (see `send_openai`).
const MAX_RETRY_AFTER_IN_TURN: Duration = Duration::from_secs(6);

/// Marker for a provider error delivered inside a 200 SSE stream.
const STREAM_ERROR_MARKER: &str = "provider stream error";

/// A sidecar failure worth one later retry: provider overload or a
/// transport drop, never quota/billing (retrying burns goodwill) and
/// never a request the provider rejected as malformed/unauthorized.
fn is_transient_sidecar_error(error: &anyhow::Error) -> bool {
    let d = format!("{error:#}").to_ascii_lowercase();
    !is_quota_error(&d)
        && ["http 429", "http 500", "http 502", "http 503", "http 504",
            "overload", "rate limit", "rate_limit", "too many requests",
            "temporarily unavailable", "capacity", "error sending request",
            "connection", "timed out", "timeout"]
            .iter()
            .any(|kw| d.contains(kw))
}

/// Quota/billing refusals do not clear in 400ms; retrying them only burns
/// the turn's deadline budget and the provider's goodwill.
fn is_quota_error(detail: &str) -> bool {
    let d = detail.to_ascii_lowercase();
    [
        "quota",
        "insufficient credit",
        "insufficient balance",
        "insufficient_quota",
        "billing",
        "payment required",
        "out of credits",
        "credit balance",
    ]
    .iter()
    .any(|kw| d.contains(kw))
}

/// An in-stream error that is really overload (429/5xx/rate-limit wording)
/// and arrived before any delta: safe to retry like an HTTP overload.
fn is_retryable_stream_error(error: &anyhow::Error) -> bool {
    let d = format!("{error:#}").to_ascii_lowercase();
    // A context-capacity refusal is about THIS prompt's size:
    // resending the identical body cannot clear it, whatever
    // overload-shaped words it carries.
    let context_refusal = d.contains("context")
        && ["capacity", "length", "window", "too long"]
            .iter()
            .any(|kw| d.contains(kw));
    // Status codes match as whole numbers: "429" inside a longer
    // number (a model build id) is not a rate limit.
    let code_named = ["429", "500", "502", "503", "504"].iter().any(|code| {
        d.match_indices(code).any(|(i, _)| {
            let before_ok = i == 0 || !d.as_bytes()[i - 1].is_ascii_digit();
            let after = i + code.len();
            let after_ok = after >= d.len() || !d.as_bytes()[after].is_ascii_digit();
            before_ok && after_ok
        })
    });
    d.contains(STREAM_ERROR_MARKER)
        && !is_quota_error(&d)
        && !context_refusal
        && (code_named
            || ["overload", "rate limit", "rate_limit", "too many requests", "temporarily unavailable", "capacity"]
                .iter()
                .any(|kw| d.contains(kw)))
}

#[derive(Clone, PartialEq, Eq, Debug)]
enum CapabilityFix {
    /// Remove exactly these thinking controls — never a guard the
    /// provider did not reject. `named` is true only when the
    /// provider named the control(s); an unnamed generic rejection
    /// strips all present for this turn but is NEVER cached,
    /// because the rejected field may not be a thinking control.
    StripThinking { controls: Vec<&'static str>, named: bool },
    StripImages,
    StripDetail,
}

/// Whole-token occurrences of `token` in lowercased `d`: neither
/// neighbour may be alphanumeric or `_`, so a longer field name
/// (`reasoning_budget_exceeded`, `xreasoning_budget`) never counts
/// as the control it merely contains.
fn token_occurrences(d: &str, token: &str) -> Vec<(usize, usize)> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(rel) = d[from..].find(token) {
        let start = from + rel;
        let end = start + token.len();
        let before_ok = d[..start].chars().next_back().is_none_or(|c| !word(c));
        let after_ok = d[end..].chars().next().is_none_or(|c| !word(c));
        if before_ok && after_ok {
            out.push((start, end));
        }
        from = start + 1;
    }
    out
}

/// Is a refusal phrase actually about one of `names`? The phrase
/// must sit within a short gap of a whole-token name occurrence,
/// with no clause boundary in between: a refusal of temperature
/// in a neighbouring clause (comma, sentence, conjunction, JSON
/// sibling error) must not strip a capability the provider
/// accepted — the strip is cached, so a false positive silently
/// re-enables thinking / blinds later turns for the TTL. The one
/// comma that is not a boundary is the JSON loc/msg link
/// (`"reasoning_budget"],"msg":"extra inputs…"`), where the gap
/// carries the structural `"msg"`/`"loc"` key. A negated refusal
/// ("is not unsupported") is an acceptance, not a refusal.
fn refusal_near(d: &str, names: &[&str], phrases: &[&str]) -> bool {
    // Longest legitimate gap is a FastAPI loc/msg link or
    // "the <name> parameter is not supported" (~17 chars); a
    // neighbouring clause's refusal sits further away or across
    // a boundary.
    const MAX_GAP: usize = 24;
    for name in names {
        for (ns, ne) in token_occurrences(d, name) {
            for phrase in phrases {
                for (ps, pe) in token_occurrences(d, phrase) {
                    if ps < ne && ns < pe {
                        return true; // phrase contains the name ("invalid image")
                    }
                    // Negated refusal: "not unsupported".
                    let prev_word = d[..ps]
                        .trim_end_matches(|c: char| !c.is_alphanumeric() && c != '_')
                        .rsplit(|c: char| !c.is_alphanumeric() && c != '_')
                        .next()
                        .unwrap_or("");
                    if matches!(prev_word, "not" | "never")
                        && !phrase.starts_with("not ")
                        && !phrase.starts_with("no ")
                    {
                        continue;
                    }
                    let gap = if pe <= ns { &d[pe..ns] } else { &d[ne..ps] };
                    if gap.len() > MAX_GAP {
                        continue;
                    }
                    let json_link = gap.contains("\"msg\"") || gap.contains("\"loc\"");
                    let boundary = gap.char_indices().any(|(i, c)| match c {
                        // Braces: a JSON sibling error object is a
                        // different clause however short the gap.
                        ';' | '\n' | '!' | '?' | '|' | '{' | '}' => true,
                        ',' => !json_link,
                        // Sentence dot, not a dotted field path
                        // ("body.reasoning_budget").
                        '.' => gap[i + 1..].starts_with(char::is_whitespace),
                        _ => false,
                    });
                    if boundary {
                        continue;
                    }
                    if gap
                        .split(|c: char| !c.is_alphanumeric() && c != '_')
                        .any(|w| {
                            matches!(
                                w,
                                "and" | "but" | "while" | "whereas" | "however" | "accepted"
                            )
                        })
                    {
                        continue;
                    }
                    return true;
                }
            }
        }
    }
    false
}

/// A generic rejection ("unknown parameter", "extra inputs are
/// not permitted") that actually names a different parameter —
/// after a colon, in quotes, or as a FastAPI loc field — is about
/// that parameter. Attributing it to the thinking controls
/// strips guards the provider never refused and still fails.
fn generic_names_other(d: &str) -> bool {
    const GENERIC: [&str; 6] = [
        "extra inputs are not permitted",
        "unsupported parameter",
        "unknown parameter",
        "unrecognized parameter",
        "unexpected keyword",
        "additional properties are not allowed",
    ];
    for phrase in GENERIC {
        for (_, pe) in token_occurrences(d, phrase) {
            let rest = d[pe..].trim_start();
            let rest = rest.strip_prefix("argument").map_or(rest, str::trim_start);
            // Explicit naming syntax only: `: foo`, `= 'foo'`, `'foo'`.
            let named = if let Some(after) = rest.strip_prefix([':', '=']) {
                Some(after.trim_start())
            } else if rest.starts_with(['\'', '"']) {
                Some(rest)
            } else {
                None
            };
            if let Some(named) = named {
                let token: String = named
                    .trim_start_matches(['\'', '"'])
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || *c == '_')
                    .collect();
                if !token.is_empty() {
                    return true;
                }
            }
        }
    }
    // FastAPI loc: the last path element is the rejected field.
    let mut from = 0;
    while let Some(rel) = d[from..].find("\"loc\"") {
        let start = from + rel;
        from = start + 5;
        let Some(open) = d[start..].find('[').map(|i| start + i) else { continue };
        let Some(close) = d[open..].find(']').map(|i| open + i) else { continue };
        let path = &d[open..close];
        let fields: Vec<&str> = path.split('"').skip(1).step_by(2).collect();
        if let Some(field) = fields.last() {
            if !matches!(
                *field,
                "body" | "reasoning_effort" | "reasoning_budget" | "chat_template_kwargs"
                    | "enable_thinking"
            ) && field.chars().any(|c| c.is_alphabetic())
            {
                return true;
            }
        }
    }
    false
}

/// A 400/422 that names a capability we sent — thinking controls the model
/// variant does not document, or screenshot parts a text-only model cannot
/// take — rather than a genuinely bad request. Only fires when the body
/// actually carries the named capability.
fn capability_rejection(status: u16, detail: &str, body: &Value) -> Option<CapabilityFix> {
    if status != 400 && status != 422 {
        return None;
    }
    let d = detail.to_ascii_lowercase();
    let last_parts = body
        .pointer("/messages")
        .and_then(|m| m.as_array())
        .and_then(|m| m.last())
        .and_then(|last| last.get("content"))
        .and_then(|c| c.as_array());
    let sent_images = last_parts.is_some_and(|parts| {
        parts.iter().any(|part| part.get("type").and_then(|t| t.as_str()) == Some("image_url"))
    });
    let sent_detail = last_parts.is_some_and(|parts| {
        parts.iter().any(|part| {
            part.pointer("/image_url/detail").is_some()
        })
    });
    // A strict gateway rejecting the optional detail hint: drop only
    // the hint and keep the screenshot. Checked before StripImages —
    // blinding the turn over an optional field is the failure this
    // exists to prevent. The provider must name detail as the
    // problem (a FastAPI loc path ends in "detail"), not merely
    // carry a top-level "detail" error envelope.
    // The refusal phrase must sit next to the detail field name
    // (see `refusal_near`): "invalid messages; the detail field
    // was accepted" dropped the hint over an unrelated error.
    // A top-level `"detail":` error envelope is not the field, so
    // it is renamed away before matching.
    if sent_detail {
        let d_detail = d.replace("\"detail\":", "\"envelope\":").replace("\"detail\" :", "\"envelope\" :");
        if refusal_near(
            &d_detail,
            &["detail", "image_url/detail"],
            &[
                "extra inputs are not permitted",
                "unsupported",
                "not supported",
                "unknown parameter",
                "unrecognized parameter",
                "unexpected keyword",
                "additional properties are not allowed",
                "not permitted",
                "not allowed",
                "invalid",
            ],
        ) {
            return Some(CapabilityFix::StripDetail);
        }
    }
    // Merely mentioning an image is not a capability rejection ("image
    // exceeds the maximum size" must surface, not silently blind the
    // turn); the provider must say it cannot take image input, in
    // the same clause as the image name.
    if sent_images
        && refusal_near(
            &d,
            &["image", "images", "image_url"],
            &[
                "not supported",
                "not support",
                "unsupported",
                "does not accept",
                "doesn't accept",
                "cannot accept",
                "can't accept",
                "not accepted",
                "not accept",
                "text-only",
                "text only",
                "invalid image",
                "image_url is not",
                "no image input",
            ],
        )
    {
        return Some(CapabilityFix::StripImages);
    }
    const CONTROLS: [&str; 3] = [
        "reasoning_effort",
        "reasoning_budget",
        "chat_template_kwargs",
    ];
    let present: Vec<&'static str> = CONTROLS
        .iter()
        .copied()
        .filter(|k| body.get(k).is_some())
        .collect();
    if present.is_empty() {
        return None;
    }
    // Controls the provider actually REFUSED (`enable_thinking`
    // is the field inside `chat_template_kwargs`). Only these
    // strip: removing an unnamed second guard silently re-enables
    // server-default thinking the selected effort forbade. A bare
    // mention is not a refusal — a value error ("reasoning_budget
    // must be positive"), an unrelated clause, a longer field
    // name (reasoning_budget_exceeded), or a FastAPI loc whose msg
    // is a value error stripped AND cached the strip for the TTL.
    // The refusal phrase must sit next to the whole-token control
    // name in the same clause (see `refusal_near`); a loc element
    // counts only through its msg refusal next to it.
    const REFUSALS: [&str; 16] = [
        "extra inputs are not permitted",
        "unsupported",
        "not supported",
        "not a supported",
        "does not support",
        "doesn't support",
        "unknown parameter",
        "unknown field",
        "unrecognized",
        "unexpected keyword",
        "additional properties are not allowed",
        "not permitted",
        "not allowed",
        "invalid parameter",
        "invalid field",
        "does not accept",
    ];
    let refused = |name: &str| refusal_near(&d, &[name], &REFUSALS);
    let named: Vec<&'static str> = present
        .iter()
        .copied()
        .filter(|control| {
            refused(control)
                || (*control == "chat_template_kwargs" && refused("enable_thinking"))
        })
        .collect();
    if !named.is_empty() {
        return Some(CapabilityFix::StripThinking { controls: named, named: true });
    }
    let generic = [
        "extra inputs are not permitted",
        "unsupported parameter",
        "unknown parameter",
        "unrecognized parameter",
        "unexpected keyword",
        "additional properties are not allowed",
    ]
    .iter()
    .any(|k| !token_occurrences(&d, k).is_empty());
    // A generic rejection that names a different parameter is about that
    // parameter: stripping thinking controls would re-enable unbounded
    // thinking and still fail. Only an unnamed generic rejection (the
    // FastAPI "extra inputs" shape, whose field path is truncated away)
    // is attributed to the controls. A control merely mentioned
    // without a refusal next to it ("unknown parameter;
    // reasoning_budget was accepted") likewise blocks attribution:
    // had the generic rejection been about that control, the named
    // check above would have caught it.
    let other_named = [
        "temperature",
        "max_tokens",
        "max_completion_tokens",
        "top_p",
        "stream",
        "messages",
        "detail",
    ]
    .iter()
    .any(|k| !token_occurrences(&d, k).is_empty())
        || generic_names_other(&d)
        || present
            .iter()
            .any(|c| !token_occurrences(&d, c).is_empty())
        || !token_occurrences(&d, "enable_thinking").is_empty();
    // An unnamed generic rejection cannot be attributed to one
    // control, so all present strip — bounded by the output cap
    // that stays, and named as such in the handover note.
    (generic && !other_named)
        .then_some(CapabilityFix::StripThinking { controls: present, named: false })
}

fn parse_retry_after(value: &str) -> Option<Duration> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    parse_retry_after_at(value, now)
}

/// `Retry-After` is delta-seconds OR an HTTP-date (RFC 9110); reading
/// only the numeric form retried after 400ms against a provider that
/// had named a later instant. IMF-fixdate only — the form senders
/// must generate — computed without a date library.
fn parse_retry_after_at(value: &str, now_unix: i64) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<f64>() {
        // No 30s cap here: the value is data, and each retry layer
        // bounds its own sleep (in-turn surfaces past 6s, compaction
        // by its total deadline). Capping at parse silently retried
        // early against a provider that asked for minutes. One day
        // is the sanity bound for a broken gateway.
        return (secs.is_finite() && secs >= 0.0)
            .then(|| Duration::from_secs_f64(secs.min(86_400.0)));
    }
    // "Wed, 21 Oct 2015 07:28:00 GMT"
    let rest = value.split_once(", ")?.1;
    let mut parts = rest.split_whitespace();
    let day: i64 = parts.next()?.parse().ok()?;
    let month = match parts.next()? {
        "Jan" => 1, "Feb" => 2, "Mar" => 3, "Apr" => 4, "May" => 5, "Jun" => 6,
        "Jul" => 7, "Aug" => 8, "Sep" => 9, "Oct" => 10, "Nov" => 11, "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts.next()?.parse().ok()?;
    let mut hms = parts.next()?.split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let minute: i64 = hms.next()?.parse().ok()?;
    let second: i64 = hms.next()?.parse().ok()?;
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if parts.next() != Some("GMT")
        || !(1970..=2100).contains(&year)
        || !(1..=days_in_month).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }
    // Days since epoch (Howard Hinnant's civil algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let target = days * 86_400 + hour * 3_600 + minute * 60 + second;
    let delta = target - now_unix;
    (delta >= 0).then(|| Duration::from_secs((delta as u64).min(86_400)))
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

/// Remove capture-claim lines (auto-vision / visual-verify / missing-check
/// notes and sparse-tree screenshot offers) from a prompt bound for a
/// text-only model.
pub(crate) fn strip_capture_notes(prompt: &str) -> String {
    prompt
        .lines()
        .filter(|line| {
            let t = line.trim_start();
            !(t.starts_with("[AUTO-VISION")
                || t.starts_with("[VISUAL VERIFY")
                || t.starts_with("[VISUAL CHECK")
                || t.starts_with("An identical frame was omitted")
                || t.starts_with("Selected region had sparse UIA")
                || (t.starts_with("[Note: UIA tree is sparse") && t.contains("screenshot")))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// OpenAI `detail` hint for one attached frame, chosen by the
/// frame's pixel size. `detail: "low"` makes the provider view the
/// image inside a 512x512 box: for a frame already inside that box
/// (360p/240p/96p screenshots, chess-board crops) low loses NOTHING
/// versus auto/high — the pixels are identical — while skipping the
/// auto tiling path that raises vision latency/token cost. A larger
/// frame (the standard 854x480 auto-vision frame, 720p) would be
/// downscaled by low and lose the text/icon detail grounding needs,
/// so it stays `auto` (never `high`: tiling a screen frame further
/// buys latency, not grounding). Unknown dimensions (unparseable
/// header, other formats) stay `auto`, the previous behaviour. The
/// image itself is always sent; only the detail hint changes.
/// One `image_url` content part, shaped truthfully per gateway.
/// NVIDIA NIM documents `image_url: {url}` only — no `detail`
/// field — so sending one is at best ignored (the size-chosen hint
/// never applied there) and at worst a strict-validation 400 that
/// kills the turn. NIM parts therefore omit `detail` entirely;
/// gateways that document it (OpenAI) keep the size-chosen hint.
/// The image itself is always sent either way.
pub(crate) fn image_url_part(kind: &ProviderKind, model: &str, img: &ChatImage) -> Value {
    let url = format!("data:{};base64,{}", img.mime_type, img.base64_data);
    if is_nvidia_model(kind, model) {
        json!({ "type": "image_url", "image_url": { "url": url } })
    } else {
        json!({
            "type": "image_url",
            "image_url": { "url": url, "detail": image_detail(img) }
        })
    }
}

pub(crate) fn image_detail(img: &ChatImage) -> &'static str {
    match image_dimensions(&img.base64_data) {
        Some((w, h)) if w <= 512 && h <= 512 => "low",
        _ => "auto",
    }
}

/// Pixel dimensions from a JPEG/PNG header in base64, without decoding
/// the whole frame: only a bounded prefix is decoded (headers sit at
/// the front; a JPEG whose SOF hides behind >48KB of APP segments is
/// treated as unknown rather than decoded in full on the turn path).
fn image_dimensions(base64_data: &str) -> Option<(u32, u32)> {
    use base64::Engine;
    // Multiple of 4 so the prefix decodes cleanly; ignore any padding
    // oddity by falling back to unknown on decode error.
    let prefix_len = base64_data.len().min(64 * 1024) / 4 * 4;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(base64_data.get(..prefix_len)?)
        .ok()?;
    // PNG: 8-byte signature, then IHDR with big-endian width/height.
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        return (w > 0 && h > 0).then_some((w, h));
    }
    // JPEG: walk segments to a Start-Of-Frame marker (C0-CF except
    // C4/C8/CC), whose payload is precision(1) height(2) width(2).
    if bytes.starts_with(&[0xFF, 0xD8]) {
        let mut i = 2usize;
        while i + 4 <= bytes.len() {
            if bytes[i] != 0xFF {
                return None;
            }
            let marker = bytes[i + 1];
            // Standalone markers carry no length (SOI/EOI/RSTn/TEM).
            if marker == 0x01 || (0xD0..=0xD9).contains(&marker) {
                i += 2;
                continue;
            }
            let seg_len = u16::from_be_bytes([bytes[i + 2], bytes[i + 3]]) as usize;
            if seg_len < 2 {
                return None;
            }
            if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                if i + 9 > bytes.len() {
                    return None;
                }
                let h = u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]) as u32;
                let w = u16::from_be_bytes([bytes[i + 7], bytes[i + 8]]) as u32;
                return (w > 0 && h > 0).then_some((w, h));
            }
            i += 2 + seg_len;
        }
    }
    None
}

/// NVIDIA NIM hosts text-only and vision models behind one endpoint; only the
/// VL/vision ids accept `image_url` parts. The gate is kind-aware, matching
/// `nvidia_controls`: a bare `nemotron-…-lightning…` id under the NVIDIA kind
/// (or any foreign id hosted there) is text-only until its name says
/// otherwise, because attaching a screenshot to a text-only NIM model
/// rejects the whole turn, while stripping it still grounds on UIA text.
/// Other gateways keep their images; an image rejection there is handled by
/// the one-shot text-only fallback in `send_openai`.
pub(crate) fn model_accepts_images(kind: &ProviderKind, model: &str) -> bool {
    if !is_nvidia_model(kind, model) {
        return true;
    }
    let m = model.trim().to_ascii_lowercase();
    // Multimodal NIM ids that carry no vl/vision marker. Stripping is the
    // silent failure (the model acts blind); a false positive here is
    // recovered by the one-shot StripImages capability fallback, so bias
    // toward sending to anything plausibly multimodal.
    has_vl_token(&m)
        || m.contains("vision")
        || m.contains("multimodal")
        || m.contains("llama-4")
        || m.contains("gemma-3")
        || m.contains("mistral-small-3.1")
        || m.contains("mistral-medium-3")
        || m.contains("pixtral")
        || m.contains("minicpm-v")
        || m.contains("llava")
        || m.contains("internvl")
        || m.contains("cosmos")
        || m.contains("fuyu")
        || m.contains("vlm")
        || m.contains("vila")
        || m.contains("moondream")
        || m.contains("paligemma")
        || m.contains("blip")
        || m.contains("idefics")
}

fn is_openai_reasoning_model(model: &str) -> bool {
    // Segment-aware like the NVIDIA gate: a gateway prefix
    // (openai/gpt-5…, models/openai/o3…) is the same reasoning
    // model, and treating it generic sent temperature +
    // max_tokens — exactly what it rejects — with no effort.
    let m = model.trim().to_ascii_lowercase();
    m.split('/').any(|segment| {
        segment.starts_with("o1")
            || segment.starts_with("o3")
            || segment.starts_with("o4")
            || segment.starts_with("gpt-5")
            || segment.starts_with("gpt-6")
    })
}

/// No-think output cap: 1024 by default, 2048 for long goals and
/// type/write/draw goals whose JSON payload is legitimately large.
/// Judged on the goal line only — DOM text mentioning "essay" must not
/// inflate every turn's ceiling.
pub(crate) fn byok_max_output_tokens(prompt: &str) -> u32 {
    let goal = extract_goal(prompt).to_ascii_lowercase();
    let long = goal.chars().count() > 240 || goal.split_whitespace().count() > 40;
    // Devanagari tokenizes far denser than English in these models, so a
    // Hindi goal that fits the char budget can still blow the tight cap
    // when the reply must carry the Hindi text back in a type_text step.
    let devanagari = goal.chars().any(|c| ('\u{0900}'..='\u{097f}').contains(&c));
    let bulky = devanagari
        || [
            "type ", "write ", "dictat", "essay", "story", "letter", "email", "message",
            "draw", "paint", "blender", "excalidraw", "clipboard_write", "paste",
            // Hinglish spellings of the same asks.
            "likho", "likh do", "likhna", "bhejo", "bhej do", "sandesh", "type karo",
            "type karke",
        ]
        .iter()
        .any(|kw| goal.contains(kw));
    if long || bulky { 2048 } else { 1024 }
}

/// o1/o3/o4 have no "none" level: shown Off floors at Low there
/// (the output cap still applies). Every other reasoning model
/// receives the shown level verbatim.
fn openai_reasoning_effort(model: &str, effort: ReasoningEffort) -> &'static str {
    if effort == ReasoningEffort::None {
        let m = model.trim().to_ascii_lowercase();
        if m.split('/').any(|segment| {
            segment.starts_with("o1")
                || segment.starts_with("o3")
                || segment.starts_with("o4")
        }) {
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
        assert!(!model_accepts_images(&ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-lightning-30b-a3b"));
        assert!(model_accepts_images(&ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-super-vl-120b-a12b"));
        assert!(model_accepts_images(&ProviderKind::OpenAiByok, "gpt-5.4-mini"));
        // Bare ids under the NVIDIA kind gate the same way their thinking
        // controls do; foreign NIM-hosted ids are text-only until named VL.
        assert!(!model_accepts_images(&ProviderKind::NvidiaByok, "nemotron-3.5-lightning-30b-a3b"));
        assert!(model_accepts_images(&ProviderKind::NvidiaByok, "nemotron-3.5-super-vl-120b-a12b"));
        assert!(!model_accepts_images(&ProviderKind::NvidiaByok, "meta/llama-3.1-70b-instruct"));
        assert!(model_accepts_images(&ProviderKind::NvidiaByok, "meta/llama-3.2-90b-vision-instruct"));
        // Multimodal NIM ids without a -vl/vision marker still get frames;
        // a false positive is recovered by the StripImages fallback.
        for m in ["nvidia/nvila-lite-15b", "moondream/moondream2", "google/paligemma-3b-mix-448",
                  "Salesforce/blip-image-captioning-large", "HuggingFaceM4/idefics3-8b",
                  "HuggingFaceTB/SmolVLM-256M-Instruct"] {
            assert!(model_accepts_images(&ProviderKind::NvidiaByok, m), "{m}");
        }
        // An nvidia/ id through another gateway keeps the NIM gate.
        assert!(!model_accepts_images(&ProviderKind::OpenAiByok, "nvidia/nemotron-3.5-lightning-30b-a3b"));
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
            .send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, None)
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
            .send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, None)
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
            .send_turn(None, &ProviderKind::OpenAiByok,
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
            .await;
        // Credential clients no longer follow cross-origin redirects
        // at all (reqwest strips Authorization but not x-api-key, so
        // following was only safe for this one header spelling).
        assert!(r.is_err(), "cross-host redirect must not be followed: {r:?}");
        let first_req = first.await.unwrap().to_ascii_lowercase();
        assert!(first_req.contains("authorization: bearer sk-test"));
        assert!(
            tokio::time::timeout(Duration::from_millis(200), other_srv).await.is_err(),
            "redirect target was contacted"
        );
    }

    #[tokio::test]
    async fn anthropic_key_is_not_forwarded_on_a_cross_host_redirect() {
        // reqwest strips Authorization cross-host but not x-api-key:
        // following a cross-host redirect would hand the Anthropic key
        // to whatever host the first endpoint named.
        let sse = "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".to_string();
        let (other, other_srv) = spawn_mock_http(vec![("text/event-stream", sse)]).await;
        let other_port = other.rsplit(':').next().unwrap().to_string();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let resp = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://localhost:{other_port}/v1/messages\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = sock.write_all(resp.as_bytes()).await;
            let _ = sock.shutdown().await;
        });
        let cfg = ByokConfig {
            anthropic_api_key: "sk-ant-secret".into(),
            anthropic_base_url: base,
            ..Default::default()
        };
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::AnthropicByok, &cfg,
                &TurnRequest {
                    system_prompt: String::new(), prompt: "hi".into(), images: vec![],
                    model: "claude-sonnet-5-6".into(), effort: ReasoningEffort::Low,
                    codex_fast: false, new_session: true,
                }, None)
            .await;
        assert!(r.is_err(), "cross-host redirect must not be followed with the key: {r:?}");
        // And the named host must never have been contacted at all.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), other_srv).await.is_err(),
            "redirect target was contacted"
        );
    }

    #[tokio::test]
    async fn same_origin_redirect_is_still_followed() {
        // The credential policy stops cross-origin hops only: a
        // same-origin path redirect (trailing-slash / version move)
        // keeps working, key included.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let srv = tokio::spawn(async move {
            let mut reqs = Vec::new();
            for resp in [
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: /v1/messages/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n".to_string(),
            ] {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 8192];
                let n = sock.read(&mut buf).await.unwrap();
                reqs.push(String::from_utf8_lossy(&buf[..n]).to_string());
                sock.write_all(resp.as_bytes()).await.unwrap();
                let _ = sock.shutdown().await;
            }
            reqs
        });
        let cfg = ByokConfig {
            anthropic_api_key: "sk-ant-secret".into(),
            anthropic_base_url: base,
            ..Default::default()
        };
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::AnthropicByok, &cfg,
                &TurnRequest {
                    system_prompt: String::new(), prompt: "hi".into(), images: vec![],
                    model: "claude-sonnet-5-6".into(), effort: ReasoningEffort::Low,
                    codex_fast: false, new_session: true,
                }, None)
            .await
            .unwrap();
        assert_eq!(r.raw_text, "hi");
        let reqs = srv.await.unwrap();
        assert!(reqs[1].starts_with("POST /v1/messages/ "), "{}", reqs[1]);
        assert!(reqs[1].to_ascii_lowercase().contains("x-api-key: sk-ant-secret"));
    }

    #[tokio::test]
    async fn gemini_model_is_one_encoded_path_segment() {
        // A model id is one path segment: a pasted "models/…" prefix is
        // stripped, and '/', '?', '#', spaces cannot reshape the URL
        // (path traversal / query injection into the keyed request).
        let sse = "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ok\"}]}}]}\n\n".to_string();
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", sse)]).await;
        let cfg = ByokConfig {
            gemini_api_key: "AIza-test".into(),
            gemini_base_url: base,
            ..Default::default()
        };
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::GeminiByok, &cfg,
                &TurnRequest {
                    system_prompt: String::new(), prompt: "hi".into(), images: vec![],
                    model: "models/gemini 2.5/flash?key=evil#x".into(),
                    effort: ReasoningEffort::Low, codex_fast: false, new_session: true,
                }, None)
            .await
            .unwrap();
        assert_eq!(r.raw_text, "ok");
        let reqs = srv.await.unwrap();
        let line = reqs[0].lines().next().unwrap();
        assert_eq!(
            line,
            "POST /v1beta/models/gemini%202.5%2Fflash%3Fkey%3Devil%23x:streamGenerateContent?alt=sse HTTP/1.1",
            "{line}"
        );
    }

    #[tokio::test]
    async fn base_url_query_survives_after_the_appended_path() {
        // Azure-style bases carry ?api-version=…; appending the path
        // after the query produced /v1?api-version=x/chat/completions.
        let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n".to_string();
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", sse)]).await;
        let cfg = ByokConfig {
            openai_api_key: "sk-test".into(),
            openai_base_url: format!("{base}/v1?api-version=2024-02-01#frag"),
            ..Default::default()
        };
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::OpenAiByok, &cfg,
                &TurnRequest {
                    system_prompt: String::new(), prompt: "hi".into(), images: vec![],
                    model: "gpt-5.4-mini".into(), effort: ReasoningEffort::Low,
                    codex_fast: false, new_session: true,
                }, None)
            .await
            .unwrap();
        assert_eq!(r.raw_text, "ok");
        let reqs = srv.await.unwrap();
        let line = reqs[0].lines().next().unwrap();
        assert_eq!(line, "POST /v1/chat/completions?api-version=2024-02-01 HTTP/1.1", "{line}");
    }

    #[tokio::test]
    async fn sse_cr_only_line_endings_still_stream() {
        // SSE allows CR, LF and CRLF terminators; a CR-only gateway
        // previously buffered the whole reply as one unparseable line.
        for ctype in ["text/event-stream", "application/json"] {
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\r\rdata: [DONE]\r\r".to_string();
            let (base, _srv) = spawn_mock_http(vec![(ctype, body)]).await;
            let (cfg, mut req) = openai_turn(base);
            req.new_session = true;
            let r = WarmByokClient::new()
                .send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, None)
                .await
                .unwrap_or_else(|e| panic!("{ctype}: {e:#}"));
            assert_eq!(r.raw_text, "ok", "{ctype}");
        }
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
            .send_turn(None, &ProviderKind::OpenAiByok,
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
            .send_turn(None, &ProviderKind::OpenAiByok,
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
            .send_turn(None, &ProviderKind::AnthropicByok,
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
            .send_turn(None, &ProviderKind::GeminiByok,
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
            .send_turn(None, &ProviderKind::GeminiByok, &config(base.clone()), &request, None)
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
            .send_turn(None, &ProviderKind::GeminiByok, &config(base.clone()), &request, None)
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
            let reply = client.send_turn(None, &ProviderKind::GeminiByok, &cfg, &turn, None).await.unwrap();
            assert_eq!(reply.raw_text, "done");
        }
        let note = client.take_handover(None).unwrap();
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
        assert!(WarmByokClient::new().send_turn(None, &ProviderKind::GeminiByok, &cfg, &turn, None).await.is_err());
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
        let reply = client.send_turn(None, &ProviderKind::GeminiByok, &cfg, &turn, None).await.unwrap();
        assert_eq!(reply.raw_text, "done");
        let seen = seen.lock().await;
        let models: Vec<&str> = seen.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(models, ["gemini-helium", "gemini-3.8-flash", "gemini-3.6-flash"]);
    }

    #[tokio::test]
    async fn a_refused_gemini_key_is_not_tried_on_other_models() {
        let (cfg, seen) = gemini_server(|_| Some(("403 Forbidden", "{}"))).await;
        let turn = gemini_turn("gemini-helium", true);
        assert!(WarmByokClient::new().send_turn(None, &ProviderKind::GeminiByok, &cfg, &turn, None).await.is_err());
        assert_eq!(seen.lock().await.len(), 1);
    }

    #[test]
    fn google_errors_say_which_limit_was_reached() {
        let detail = |details: &str| {
            extract_error_detail(&format!(r#"[{{"error":{{"code":429,"message":"Quota exceeded","details":[{details}]}}}}]"#), "")
        };
        let minute = detail(r#"{"quotaId":"GenerateRequestsPerMinutePerProjectPerModel-FreeTier"},{"retryDelay":"23.4s"}"#);
        assert!(minute.ends_with("Quota exceeded Resets in 24s."), "{minute}");
        let typed = |retry_after: Option<Duration>, message: String| {
            anyhow::Error::new(HttpStatusError { status: Some(429), retry_after, message })
        };
        assert_eq!(
            gemini_rest(&typed(Some(Duration::from_millis(23_400)), minute.clone())),
            Some(Duration::from_secs(24))
        );
        let day = detail(r#"{"violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]},{"retryDelay":"9s"}"#);
        assert!(day.ends_with("Daily limit."), "{day}");
        assert_eq!(
            gemini_rest(&typed(Some(Duration::from_secs(3600)), day)),
            Some(Duration::from_secs(3600))
        );
        let forbidden = anyhow::Error::new(HttpStatusError {
            status: Some(403),
            retry_after: None,
            message: "HTTP 403 Forbidden".into(),
        });
        assert_eq!(gemini_rest(&forbidden), None);
    }

    #[tokio::test]
    async fn gemini_retry_delay_body_is_typed_not_stringly() {
        // retryDelay lives in the error BODY, not a Retry-After
        // header: every retry layer (handover rest, compaction
        // pause, in-turn overload) must read it as data. A
        // details-only error (no message) and a shorter header must
        // not lose it, and a daily limit must not read as its short
        // retryDelay.
        let cfg_for = |base: String| ByokConfig {
            gemini_api_key: "AIza-test".into(),
            gemini_base_url: base,
            gemini_free_key: false,
            ..Default::default()
        };
        let turn = gemini_turn("gemini-3.5-flash-lite", true);

        let body = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"23.4s"}]}}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("429 Too Many Requests", "Retry-After: 2\r\n", body),
        ]).await;
        let err = WarmByokClient::new()
            .send_turn(None, &ProviderKind::GeminiByok, &cfg_for(base), &turn, None)
            .await.unwrap_err();
        srv.await.unwrap();
        assert_eq!(retry_after_of(&err), Some(Duration::from_millis(23_400)), "{err:#}");
        assert!(format!("{err:#}").contains("Resets in 24s."), "{err:#}");

        let daily = r#"{"error":{"code":429,"message":"Quota exceeded","details":[{"violations":[{"quotaId":"GenerateRequestsPerDayPerProjectPerModel-FreeTier"}]},{"retryDelay":"9s"}]}}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("429 Too Many Requests", "", daily),
        ]).await;
        let err = WarmByokClient::new()
            .send_turn(None, &ProviderKind::GeminiByok, &cfg_for(base), &turn, None)
            .await.unwrap_err();
        srv.await.unwrap();
        assert_eq!(retry_after_of(&err), Some(Duration::from_secs(3600)), "{err:#}");
        assert!(format!("{err:#}").contains("Daily limit."), "{err:#}");

        // Absurd delays from a broken gateway are bounded, never
        // slept through as named.
        for bad in ["1e30s", "inf", "-5s", "soon", ""] {
            let body = format!(
                r#"{{"error":{{"code":429,"message":"Quota","details":[{{"retryDelay":"{bad}"}}]}}}}"#
            );
            let (base, srv) = spawn_status_mock_http(vec![
                ("429 Too Many Requests", "", body),
            ]).await;
            let err = WarmByokClient::new()
                .send_turn(None, &ProviderKind::GeminiByok, &cfg_for(base), &turn, None)
                .await.unwrap_err();
            srv.await.unwrap();
            assert!(
                retry_after_of(&err).is_none_or(|d| d <= Duration::from_secs(86_400)),
                "{bad}: {err:#} {:?}",
                retry_after_of(&err)
            );
        }
    }

    #[tokio::test]
    async fn capability_strip_removes_only_the_named_control_and_can_repeat() {
        // Lightning at effort None carries TWO no-think guards.
        // Rejecting one must keep the other (stripping both silently
        // re-enables server-default thinking); rejecting the second
        // on the resend strips it too, bounded by the kept cap, and
        // the handover note must say thinking may re-enable.
        let reject_budget = r#"{"detail":[{"loc":["body","reasoning_budget"],"msg":"Extra inputs are not permitted"}]}"#.to_string();
        let reject_kwargs = r#"{"detail":[{"loc":["body","chat_template_kwargs"],"msg":"Extra inputs are not permitted"}]}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("400 Bad Request", "", reject_budget),
            ("400 Bad Request", "", reject_kwargs),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let client = WarmByokClient::new();
        client
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None), None)
            .await.unwrap();
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 3, "each named control strips once");
        let second = body_of(&reqs[1]);
        assert!(second.get("reasoning_budget").is_none(), "{second}");
        assert_eq!(second["chat_template_kwargs"]["enable_thinking"], false,
            "remaining no-think guard must survive the first strip: {second}");
        assert_eq!(second["max_tokens"], 1024);
        let third = body_of(&reqs[2]);
        assert!(third.get("reasoning_budget").is_none(), "{third}");
        assert!(third.get("chat_template_kwargs").is_none(), "{third}");
        assert_eq!(third["max_tokens"], 1024, "cap bounds re-enabled thinking");
        let note = client.take_handover(None).unwrap_or_default();
        assert!(note.contains("may re-enable"), "handover must not hide it: {note}");
    }

    #[tokio::test]
    async fn named_capability_strip_is_cached_per_effort_but_generic_is_not() {
        // A control the provider NAMED is a fact about that
        // account+gateway+model+effort: the next turn must not pay
        // the same 400 round-trip. A different effort is a different
        // body shape and must re-probe. An UNNAMED generic rejection
        // is unattributable (the rejected field may not be a
        // thinking control at all), so it must never be cached:
        // caching it would silently strip every guard on every
        // later turn for the TTL.
        let model = "nvidia/nemotron-3.5-lightning-30b-a3b";
        let reject_budget = r#"{"detail":[{"loc":["body","reasoning_budget"],"msg":"Extra inputs are not permitted"}]}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("400 Bad Request", "", reject_budget),
            ("200 OK", "", OK_SSE.to_string()),
            ("200 OK", "", OK_SSE.to_string()),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let client = WarmByokClient::new();
        let cfg = nvidia_cfg(base);
        for effort in [ReasoningEffort::None, ReasoningEffort::None, ReasoningEffort::Low] {
            client
                .send_turn(None, &ProviderKind::NvidiaByok, &cfg,
                    &nvidia_turn(model, effort), None)
                .await.unwrap();
            let _ = client.take_handover(None);
        }
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 4, "cached turn pays no 400 round-trip: {reqs:?}");
        let cached = body_of(&reqs[2]);
        assert!(cached.get("reasoning_budget").is_none(),
            "named strip pre-applied on the next same-effort turn: {cached}");
        assert_eq!(cached["chat_template_kwargs"]["enable_thinking"], false,
            "the guard the provider did not name stays: {cached}");
        let other_effort = body_of(&reqs[3]);
        assert_eq!(other_effort["reasoning_budget"], 256,
            "cache key includes effort; Low re-probes: {other_effort}");
        // Pre-serialized retry bodies keep the JSON content type and
        // the client user agent on every attempt.
        for req in &reqs {
            let head = req.split("\r\n\r\n").next().unwrap().to_ascii_lowercase();
            assert!(head.contains("content-type: application/json"), "{head}");
            assert!(head.contains("user-agent: buadive/"), "{head}");
        }

        let generic = r#"{"detail":[{"loc":["body"],"msg":"Extra inputs are not permitted"}]}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("400 Bad Request", "", generic.clone()),
            ("200 OK", "", OK_SSE.to_string()),
            ("400 Bad Request", "", generic),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let client = WarmByokClient::new();
        let cfg = nvidia_cfg(base);
        for _ in 0..2 {
            client
                .send_turn(None, &ProviderKind::NvidiaByok, &cfg,
                    &nvidia_turn(model, ReasoningEffort::None), None)
                .await.unwrap();
            let _ = client.take_handover(None);
        }
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 4, "generic strip re-probes every turn");
        let reprobe = body_of(&reqs[2]);
        assert!(reprobe.get("reasoning_budget").is_some()
            && reprobe.get("chat_template_kwargs").is_some(),
            "unnamed generic strip must never be cached: {reprobe}");
    }

    #[test]
    fn capability_strip_cache_expires_and_merges_named_controls() {
        let client = WarmByokClient::new();
        let key = capability_strip_key(
            None, &ProviderKind::NvidiaByok, "https://gw.example/v1/",
            "nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None, "nvapi-a",
        );
        let t0 = Instant::now();
        // Unnamed records are refused at the cache boundary itself,
        // not merely by caller discipline.
        client.record_capability_strip(&key, &["reasoning_budget"], false, t0);
        assert!(client.cached_capability_strip(&key, t0).is_empty());
        client.record_capability_strip(&key, &["reasoning_budget"], true, t0);
        client.record_capability_strip(
            &key, &["chat_template_kwargs", "reasoning_budget"], true, t0);
        assert_eq!(
            client.cached_capability_strip(&key, t0 + Duration::from_secs(14 * 60)),
            ["reasoning_budget", "chat_template_kwargs"],
            "named controls merge without duplicates inside the TTL"
        );
        assert!(
            client.cached_capability_strip(&key, t0 + Duration::from_secs(15 * 60 + 1)).is_empty(),
            "~15m TTL: a gateway that gains the control is re-probed"
        );
        // Base spelling (trailing slash) is one gateway; effort and
        // model are not.
        client.record_capability_strip(&key, &["reasoning_budget"], true, t0);
        // Canonical spellings of one gateway (trailing slash, host
        // case, default port) share the entry.
        for spelling in ["https://gw.example/v1", "https://GW.example:443/v1/"] {
            let same_base = capability_strip_key(
                None, &ProviderKind::NvidiaByok, spelling,
                "nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None, "nvapi-a",
            );
            assert_eq!(client.cached_capability_strip(&same_base, t0),
                ["reasoning_budget"], "{spelling}");
        }
        for other in [
            capability_strip_key(None, &ProviderKind::NvidiaByok, "https://gw.example/v1",
                "nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::Low, "nvapi-a"),
            capability_strip_key(None, &ProviderKind::NvidiaByok, "https://other.example/v1",
                "nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None, "nvapi-a"),
            capability_strip_key(None, &ProviderKind::OpenAiByok, "https://gw.example/v1",
                "nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None, "nvapi-a"),
            // A rotated key is a different entitlement surface.
            capability_strip_key(None, &ProviderKind::NvidiaByok, "https://gw.example/v1",
                "nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None, "nvapi-b"),
        ] {
            assert!(client.cached_capability_strip(&other, t0).is_empty(), "{other:?}");
        }
    }

    #[test]
    fn retry_delay_accepts_spaced_and_trailing_bare_components() {
        // Gateways emit "5 s" and "1m30" (trailing bare seconds) in
        // the wild; rejecting them read as "no wait named" and the
        // retry hammered the overload it was told to back off from.
        for (raw, want_ms) in [
            ("5 s", 5_000),
            ("5  s", 5_000),
            ("1m30", 90_000),
            ("1m 30", 90_000),
            ("1m30s", 90_000),
            ("1h30m", 5_400_000),
            ("500 ms", 500),
            ("23.4s", 23_400),
            ("90", 90_000),
            ("1m30.5", 90_500),
        ] {
            assert_eq!(
                parse_retry_delay_value(&json!(raw)),
                Some(Duration::from_millis(want_ms)),
                "{raw:?}"
            );
        }
        // Still rejected whole: junk units, signs, trailing prose.
        for raw in ["5 x", "1m30x", "-5s", "5 s later", "s", "1m30s junk", "", "inf", "1e30s"] {
            assert_eq!(parse_retry_delay_value(&json!(raw)), None, "{raw:?}");
        }
    }

    #[test]
    fn nvidia_no_think_is_sent_for_every_model_spelling() {
        // The no-think control must ride on the model identity, not
        // on which provider kind / prefix spelling carried it: a
        // bare nemotron id through an OpenAI gateway previously got
        // NO thinking control at all at effort None.
        let msgs = || vec![json!({ "role": "user", "content": "Go" })];
        for (kind, model) in [
            (ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-lightning-30b-a3b"),
            (ProviderKind::OpenAiByok, "nvidia/nemotron-3.5-lightning-30b-a3b"),
            (ProviderKind::OpenAiByok, "nemotron-3.5-lightning-30b-a3b"),
            (ProviderKind::OpenAiByok, "models/nvidia/nemotron-3.5-lightning-30b-a3b"),
            (ProviderKind::OpenAiByok, "NVIDIA/Nemotron-3.5-Lightning-30B-A3B"),
            (ProviderKind::NvidiaByok, "nemotron-3.5-super-vl-120b-a12b"),
            (ProviderKind::OpenAiByok, "nemotron-3.5-super-vl-120b-a12b"),
            (ProviderKind::OpenAiByok, "nvidia/nemotron-3.5-super-vl-120b-a12b"),
        ] {
            for effort in ReasoningEffort::ALL {
                let body = openai_chat_body_capped(
                    &kind, model, effort, "Go", msgs(), true, 4,
                );
                let cap = body["max_tokens"].as_u64().unwrap_or(0);
                assert!(cap > 0 && cap <= 8192, "{model} {effort:?} cap {cap}: {body}");
                if effort == ReasoningEffort::None {
                    let no_think = body["reasoning_effort"] == "none"
                        || (body["chat_template_kwargs"]["enable_thinking"] == false
                            && body["reasoning_budget"] == 0);
                    assert!(no_think, "{kind:?} {model} effort None sent no no-think control: {body}");
                }
            }
            let ping = openai_ping_body(&kind, model);
            assert_eq!(ping["max_tokens"], 64, "{model} ping: {ping}");
        }
        // A non-Nemotron model that merely contains "super" is not
        // NVIDIA and must not claim its controls.
        let body = openai_chat_body(
            &ProviderKind::OpenAiByok, "super-llama-70b",
            ReasoningEffort::None, "Go", msgs(), true,
        );
        assert!(body.get("reasoning_budget").is_none(), "{body}");
        assert!(body.get("chat_template_kwargs").is_none(), "{body}");
        // Image gate agrees with the control gate on bare ids.
        assert!(!model_accepts_images(&ProviderKind::OpenAiByok, "nemotron-3.5-lightning-30b-a3b"));
        assert!(model_accepts_images(&ProviderKind::OpenAiByok, "nemotron-3.5-super-vl-120b-a12b"));
    }

    #[test]
    fn empty_ok_is_the_no_answer_signal_and_thinking_only_is_an_error() {
        // Contract (see TurnResponse): a clean reply with no text
        // and no thoughts is Ok(empty) — the harness's one
        // effort-None recovery signal — on EVERY transport shape.
        // Thinking with no answer, or a tool-call finish with no
        // arguments, is an error on every shape too; the reply
        // shape must not flip meaning with the content-type label.
        let empty = json!({"choices":[{"message":{"content":""},"finish_reason":"stop"}]});
        assert_eq!(non_stream_reply(&empty, SseVendor::OpenAi, "").unwrap(), ("".into(), "".into()));
        let thinking = json!({"choices":[{"message":{"content":"","reasoning_content":"plan"},
            "finish_reason":"stop"}]});
        assert!(non_stream_reply(&thinking, SseVendor::OpenAi, "").is_err(),
            "thinking-only non-stream reply must error like the SSE shape");
        let tool = json!({"choices":[{"message":{"content":"",
            "tool_calls":[{"function":{"arguments":""}}]},"finish_reason":"tool_calls"}]});
        assert!(non_stream_reply(&tool, SseVendor::OpenAi, "").is_err(),
            "tool-call finish with no arguments must error like the SSE shape");
        let gemini_empty = json!({"candidates":[{"finishReason":"STOP"}]});
        assert_eq!(
            non_stream_reply(&gemini_empty, SseVendor::Gemini, "").unwrap(),
            ("".into(), "".into())
        );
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
                    .send_turn(None, &kind, &cfg, &request, Some(delta_tx))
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
                .send_turn(None, &kind, &cfg, &request, None)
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
            assert_eq!(body["max_tokens"], if budget==0 {1024} else {budget+1536}, "{effort:?}");
            assert_eq!(body["temperature"], 0.1, "NVIDIA temperature");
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
        assert_eq!(user, "GOAL: Open WhatsApp");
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
        // HTTP-date form: Wed, 21 Oct 2015 07:28:00 GMT == 1445412480.
        assert_eq!(
            parse_retry_after_at("Wed, 21 Oct 2015 07:28:00 GMT", 1445412480 - 10),
            Some(Duration::from_secs(10))
        );
        assert_eq!(
            parse_retry_after_at("Wed, 21 Oct 2015 07:28:00 GMT", 1445412480 - 3600),
            Some(Duration::from_secs(3600)),
            "far dates are preserved; sleep bounds live at use sites"
        );
        assert_eq!(parse_retry_after("120"), Some(Duration::from_secs(120)));
        assert_eq!(
            parse_retry_after_at("Wed, 21 Oct 2015 07:28:00 GMT", 1445412480 + 10),
            None
        );
        assert_eq!(parse_retry_after_at("Wed, 99 Oct 2015 07:28:00 GMT", 0), None);
    }

    #[test]
    fn nim_stream_edge_cases_tool_fragments_reasoning_shapes_and_done_variants() {
        // Tool-call arguments arrive in fragments; reasoning_content and
        // content coexist; [done] lowercase still ends the stream.
        let mut state = SseState::new("");
        let mut emitted = false;
        for line in [
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"}}]}",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"name\":\"act\",\"arguments\":\"{\\\"done\\\":\\\"o\"}}]}}]}",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"k\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}",
            "data: [done]",
        ] {
            state.handle_line(line, SseVendor::OpenAi, &mut emitted, None).unwrap();
        }
        let (text, thoughts, finish) = state.finish(SseVendor::OpenAi, &mut emitted, None).unwrap();
        assert_eq!(text, "{\"done\":\"ok\"}");
        assert_eq!(thoughts, "thinking");
        assert_eq!(finish.as_deref(), Some("tool_calls"));

        // BOM before the first event, reasoning as part array, and a
        // thinking part inside content must not leak into the answer.
        let mut state = SseState::new("");
        let mut emitted = false;
        state.handle_line(
            "\u{feff}data: {\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"why\"}],\"content\":[{\"type\":\"thinking\",\"text\":\"secret plan\"},{\"type\":\"text\",\"text\":\"{\\\"done\\\":\\\"ok\\\"}\"}]},\"finish_reason\":\"stop\"}]}",
            SseVendor::OpenAi, &mut emitted, None,
        ).unwrap();
        let (text, thoughts, _) = state.finish(SseVendor::OpenAi, &mut emitted, None).unwrap();
        assert_eq!(text, "{\"done\":\"ok\"}");
        assert_eq!(thoughts, "why");

        // Thinking with no answer is an error, not an empty success.
        let mut state = SseState::new("");
        let mut emitted = false;
        state.handle_line(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"hmm\"},\"finish_reason\":\"stop\"}]}",
            SseVendor::OpenAi, &mut emitted, None,
        ).unwrap();
        assert!(state.finish(SseVendor::OpenAi, &mut emitted, None).is_err());

        // Hostile Retry-After dates cannot overflow or invent a date.
        assert_eq!(parse_retry_after_at("Wed, 21 Oct 99999999999 07:28:00 GMT", 0), None);
        assert_eq!(parse_retry_after_at("Sun, 31 Feb 2030 07:28:00 GMT", 0), None);
        assert_eq!(parse_retry_after("inf"), None);
        assert_eq!(parse_retry_after("NaN"), None);
    }

    #[test]
    fn handover_notes_are_scoped_by_kind_not_just_account() {
        let client = WarmByokClient::new();
        client.record_handover(None, &ProviderKind::NvidiaByok, "nvidia note");
        client.record_handover(None, &ProviderKind::GeminiByok, "gemini note");
        // Precise take leaves the other kind's note in place.
        assert_eq!(
            client.take_handover_for(None, &ProviderKind::GeminiByok).as_deref(),
            Some("gemini note")
        );
        assert_eq!(client.take_handover(None).as_deref(), Some("nvidia note"));
        assert!(client.take_handover(None).is_none());
    }

    #[test]
    fn malformed_blocked_and_refusal_replies_are_not_empty_successes() {
        // Garbage SSE with nothing usable is an error, not Ok("").
        let mut state = SseState::new("sk-secret-1234");
        let mut emitted = false;
        state
            .handle_line("data: {not json", SseVendor::OpenAi, &mut emitted, None)
            .unwrap();
        state
            .handle_line("", SseVendor::OpenAi, &mut emitted, None)
            .unwrap();
        let err = state.finish(SseVendor::OpenAi, &mut emitted, None).unwrap_err();
        assert!(format!("{err:#}").contains("malformed"), "{err:#}");

        // A clean [DONE]-only stream still returns empty as before.
        let mut state = SseState::new("");
        state
            .handle_line("data: [DONE]", SseVendor::OpenAi, &mut emitted, None)
            .unwrap();
        assert_eq!(state.finish(SseVendor::OpenAi, &mut emitted, None).unwrap().0, "");

        // In-stream error detail never echoes the credential back.
        let mut state = SseState::new("sk-secret-1234");
        let err = state
            .consume(
                &json!({"error": {"message": "bad key sk-secret-1234 rejected"}}),
                SseVendor::OpenAi,
                &mut emitted,
                None,
            )
            .unwrap_err();
        assert!(!format!("{err:#}").contains("sk-secret-1234"), "{err:#}");
        assert!(format!("{err:#}").contains("[REDACTED]"), "{err:#}");

        // Gemini prompt block and safety finish surface; refusal is text.
        let blocked = json!({"promptFeedback": {"blockReason": "SAFETY"}});
        assert!(non_stream_reply(&blocked, SseVendor::Gemini, "").is_err());
        let safety = json!({"choices": [{"message": {"content": ""},
            "finish_reason": "content_filter"}]});
        assert!(non_stream_reply(&safety, SseVendor::OpenAi, "").is_err());
        let refusal = json!({"choices": [{"message": {"content": null,
            "refusal": "I cannot help with that."}, "finish_reason": "stop"}]});
        assert_eq!(
            non_stream_reply(&refusal, SseVendor::OpenAi, "").unwrap().0,
            "I cannot help with that."
        );
        // FastAPI detail arrays flatten to the named field.
        let detail = extract_error_detail(
            r#"{"detail":[{"loc":["body","messages",1,"image_url","detail"],"msg":"Extra inputs are not permitted"}]}"#,
            "",
        );
        assert!(detail.contains("\"detail\"]"), "{detail}");
        assert!(detail.contains("Extra inputs"), "{detail}");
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
        client.send_turn(None, &ProviderKind::NvidiaByok, &cfg,
            &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        client.send_turn(None, &ProviderKind::NvidiaByok, &cfg,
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
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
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
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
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
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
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
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", sse.clone()),
            ("text/event-stream", sse),
        ]).await;
        let err = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::High), None)
            .await.unwrap_err();
        assert!(format!("{err:#}").contains("finish_reason=length"), "{err:#}");
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 2, "one doubled-cap retry");
        assert_eq!(body_of(&reqs[0])["max_tokens"], 2048 + 1536);
        assert_eq!(body_of(&reqs[1])["max_tokens"], 2 * (2048 + 1536));
    }

    #[tokio::test]
    async fn sidecar_and_readiness_are_no_think() {
        // Sidecar: caller asks High, wire must still be no-think.
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", OK_SSE.to_string())]).await;
        WarmByokClient::new()
            .run_compaction_prompt(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                "nvidia/nemotron-3.5-lightning-30b-a3b", "SYS", "compact")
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
    #[test]
    fn no_think_cap_is_1024_default_2048_for_long_or_type_goals() {
        assert_eq!(byok_max_output_tokens("USER GOAL: Open YouTube\nCURRENT SCREEN UIA DOM:\nessay story draw"), 1024,
            "DOM keywords must not inflate the cap");
        assert_eq!(byok_max_output_tokens("USER GOAL: Type this message to Ana"), 2048);
        assert_eq!(byok_max_output_tokens("GOAL: Write an essay about monsoon"), 2048);
        let long = format!("USER GOAL: {}", "word ".repeat(50));
        assert_eq!(byok_max_output_tokens(&long), 2048);
        assert_eq!(byok_max_output_tokens("Go"), 1024);
        // Doubled retry multiplies the cap in the wire body.
        let body = openai_chat_body_capped(
            &ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-super-vl-120b-a12b",
            ReasoningEffort::None, "USER GOAL: Open YouTube",
            vec![json!({"role":"user","content":"x"})], true, 2);
        assert_eq!(body["max_tokens"], 2048);
        assert_eq!(body["temperature"], 0.1);
    }

    #[test]
    fn history_user_is_goal_and_result_only() {
        let prompt = "[LIVE EYES] stuff\nUSER GOAL: Open WhatsApp and send hi\nLAST RESULT:\nClicked WhatsApp (ok)\n[RECOVERY]: secret note\n[AUTO-VISION 480p FRAME]: blah\n\nCURRENT SCREEN UIA DOM:\nWIN: x\nReply with ONE JSON object";
        let user = compact_history_user(prompt, 2);
        assert_eq!(user, "GOAL: Open WhatsApp and send hi\nLAST RESULT: Clicked WhatsApp (ok)");
        assert!(!user.contains("RECOVERY") && !user.contains("AUTO-VISION") && !user.contains("screenshot"));
    }

    #[tokio::test]
    async fn text_only_model_gets_no_capture_note_and_vision_detail_is_auto() {
        // Lightning: image stripped, capture note stripped.
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", OK_SSE.to_string())]).await;
        let mut req = nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None);
        req.prompt = "USER GOAL: Click Save\n[AUTO-VISION 480p FRAME (854x480, 40KB)]: origin=(0,0)\nCURRENT SCREEN UIA DOM:\ne1 btn \"Save\"".into();
        req.images = vec![ChatImage { mime_type: "image/jpeg".into(), base64_data: "QUJD".into() }];
        WarmByokClient::new().send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base), &req, None)
            .await.unwrap();
        let body = body_of(&srv.await.unwrap()[0]);
        let content = body["messages"][1]["content"].as_str().unwrap();
        assert!(!content.contains("AUTO-VISION"), "{content}");
        assert!(content.contains("Click Save"));

        // Super VL (NIM): image sent, but NO detail field — NIM's
        // documented image_url shape is {url} only, so detail is at
        // best ignored and at worst a strict-validation 400.
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", OK_SSE.to_string())]).await;
        let mut req = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        req.images = vec![ChatImage { mime_type: "image/jpeg".into(), base64_data: "QUJD".into() }];
        WarmByokClient::new().send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base), &req, None)
            .await.unwrap();
        let body = body_of(&srv.await.unwrap()[0]);
        assert!(body["messages"][1]["content"][1]["image_url"].get("detail").is_none(), "{body}");

        // Super VL small frame: still no detail on NIM. The size-chosen
        // detail hint only goes to gateways that document it (OpenAI).
        use base64::Engine;
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&360u32.to_be_bytes());
        png.extend_from_slice(&360u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]);
        let (base, srv) = spawn_mock_http(vec![("text/event-stream", OK_SSE.to_string())]).await;
        let mut req = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        req.images = vec![ChatImage {
            mime_type: "image/png".into(),
            base64_data: base64::engine::general_purpose::STANDARD.encode(&png),
        }];
        WarmByokClient::new().send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base), &req, None)
            .await.unwrap();
        let body = body_of(&srv.await.unwrap()[0]);
        assert!(body["messages"][1]["content"][1]["image_url"].get("detail").is_none(), "{body}");
        assert!(body["messages"][1]["content"][1]["image_url"]["url"]
            .as_str().unwrap().starts_with("data:image/png;base64,"));
    }

    #[tokio::test]
    async fn first_content_deadline_cancels_and_retries_once_at_none() {
        // First request hangs with no content; the retry answers.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let mut captured = Vec::new();
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let n = sock.read(&mut buf).await.unwrap();
            captured.push(String::from_utf8_lossy(&buf[..n]).to_string());
            // Hold the first connection open, silent.
            let held = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(5)).await;
                drop(sock);
            });
            let (mut sock2, _) = listener.accept().await.unwrap();
            let n = sock2.read(&mut buf).await.unwrap();
            captured.push(String::from_utf8_lossy(&buf[..n]).to_string());
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                OK_SSE.len(), OK_SSE);
            sock2.write_all(resp.as_bytes()).await.unwrap();
            held.abort();
            captured
        });
        let mut client = WarmByokClient::new();
        client.deadline_override = Some((Duration::from_millis(300), Duration::from_secs(5)));
        let cfg = ByokConfig { openai_api_key: "sk-test".into(), openai_base_url: base, ..Default::default() };
        let req = TurnRequest {
            system_prompt: "SYS".into(), prompt: "USER GOAL: Go".into(), images: vec![],
            model: "gpt-5.4-mini".into(), effort: ReasoningEffort::High,
            codex_fast: false, new_session: true,
        };
        let started = Instant::now();
        let r = client.send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, None).await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        assert!(started.elapsed() < Duration::from_secs(3), "{:?}", started.elapsed());
        let reqs = server.await.unwrap();
        assert_eq!(reqs.len(), 2, "exactly one retry");
        assert_eq!(body_of(&reqs[0])["reasoning_effort"], "high");
        assert_eq!(body_of(&reqs[1])["reasoning_effort"], "none", "retry at effort None");
    }

    #[tokio::test]
    async fn wall_clock_deadline_after_text_returns_partial_success_without_retry() {
        // Text streams, then the reply stalls past the wall clock: cancel
        // the request, but return the partial reply as success — an error
        // (or a retry) would replay steps that may already have executed.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&accepts);
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await;
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").await.unwrap();
            sock.write_all(b"data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"steps\\\":[]}\"}}]}\n\n").await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let mut client = WarmByokClient::new();
        client.deadline_override = Some((Duration::from_secs(5), Duration::from_millis(600)));
        let cfg = ByokConfig { openai_api_key: "sk-test".into(), openai_base_url: base, ..Default::default() };
        let req = TurnRequest {
            system_prompt: "SYS".into(), prompt: "USER GOAL: Go".into(), images: vec![],
            model: "gpt-5.4-mini".into(), effort: ReasoningEffort::Low,
            codex_fast: false, new_session: true,
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let reply = client.send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, Some(tx)).await.unwrap();
        assert_eq!(reply.raw_text, "{\"steps\":[]}", "partial text is the result, not an error");
        assert!(matches!(rx.try_recv(), Ok(TurnDelta::Text(_))), "streamed text was forwarded");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1, "no retry after text");
    }

    #[tokio::test]
    async fn length_truncation_retries_once_with_doubled_cap_then_succeeds() {
        let truncated = concat!(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n").to_string();
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", truncated),
            ("text/event-stream", OK_SSE.to_string()),
        ]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        let reqs = srv.await.unwrap();
        assert_eq!(body_of(&reqs[0])["max_tokens"], 1024);
        assert_eq!(body_of(&reqs[1])["max_tokens"], 2048);
    }


    #[test]
    fn overload_classification_quota_capability_and_stream_errors() {
        assert!(is_quota_error("HTTP 429: insufficient_quota"));
        assert!(is_quota_error("HTTP 402: credit balance too low"));
        assert!(!is_quota_error("HTTP 429: rate limit, slow down"));
        let body = json!({
            "reasoning_budget": 256,
            "messages": [{ "role": "user", "content": [
                { "type": "text", "text": "x" },
                { "type": "image_url", "image_url": { "url": "data:," } }
            ]}]
        });
        assert_eq!(
            capability_rejection(400, "Extra inputs are not permitted: reasoning_budget", &body),
            Some(CapabilityFix::StripThinking { controls: vec!["reasoning_budget"], named: true })
        );
        assert_eq!(
            capability_rejection(422, "image_url is not supported by this model", &body),
            Some(CapabilityFix::StripImages)
        );
        // A plain bad request, and a capability we did not send, never strip.
        assert_eq!(capability_rejection(400, "messages is required", &body), None);
        assert_eq!(capability_rejection(401, "reasoning_budget", &body), None);
        let plain = json!({ "messages": [{ "role": "user", "content": "x" }] });
        assert_eq!(capability_rejection(400, "image not supported", &plain), None);

        let overload = anyhow!("{STREAM_ERROR_MARKER}: 503: overloaded");
        assert!(is_retryable_stream_error(&overload));
        let quota = anyhow!("{STREAM_ERROR_MARKER}: 429: quota exceeded");
        assert!(!is_retryable_stream_error(&quota));
        assert!(!is_retryable_stream_error(&anyhow!("HTTP 503 overloaded")));
    }

    #[test]
    fn non_stream_extraction_joins_all_text_parts_and_thoughts() {
        let openai = json!({ "choices": [{ "message": {
            "reasoning_content": "plan",
            "content": [{ "type": "text", "text": "{\"done\":" }, { "type": "text", "text": "\"ok\"}" }]
        }}]});
        assert_eq!(
            extract_non_stream(&openai, SseVendor::OpenAi),
            ("{\"done\":\"ok\"}".to_string(), "plan".to_string())
        );
        let anthropic = json!({ "content": [
            { "type": "thinking", "thinking": "plan" },
            { "type": "text", "text": "{\"done\":" },
            { "type": "text", "text": "\"ok\"}" }
        ]});
        assert_eq!(
            extract_non_stream(&anthropic, SseVendor::Anthropic),
            ("{\"done\":\"ok\"}".to_string(), "plan".to_string())
        );
        let gemini = json!({ "candidates": [{ "content": { "parts": [
            { "text": "plan", "thought": true },
            { "text": "{\"done\":" },
            { "text": "\"ok\"}" }
        ]}}]});
        assert_eq!(
            extract_non_stream(&gemini, SseVendor::Gemini),
            ("{\"done\":\"ok\"}".to_string(), "plan".to_string())
        );
        assert_eq!(stream_error_detail(&json!({ "error": null }), ""), None);
        assert_eq!(
            stream_error_detail(&json!({ "error": { "code": 503, "message": "overloaded" } }), ""),
            Some("503: overloaded".to_string())
        );
    }

    #[tokio::test]
    async fn capability_rejections_resend_once_without_the_rejected_capability() {
        // Thinking controls rejected by an unknown NIM variant.
        let reject = r#"{"detail":[{"loc":["body","reasoning_budget"],"msg":"Extra inputs are not permitted"}]}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("400 Bad Request", "", reject),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::Low), None)
            .await.unwrap();
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 2);
        let resent = body_of(&reqs[1]);
        assert!(resent.get("reasoning_budget").is_none(), "{resent}");
        // Only the named control strips: the enable_thinking guard
        // the provider did not reject stays.
        assert_eq!(resent["chat_template_kwargs"]["enable_thinking"], true, "{resent}");
        assert!(resent.get("reasoning_effort").is_none(), "{resent}");
        assert_eq!(resent["max_tokens"], 256 + 1536, "output cap survives the strip");

        // Screenshot parts rejected by a text-only model behind a VL id.
        let reject = r#"{"error":{"message":"image_url is not supported by this model"}}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("400 Bad Request", "", reject),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let mut req = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        req.prompt = "USER GOAL: Click Save\n[AUTO-VISION 480p FRAME]: x\nCURRENT SCREEN UIA DOM:\ne1".into();
        req.images = vec![ChatImage { mime_type: "image/jpeg".into(), base64_data: "QUJD".into() }];
        WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base), &req, None)
            .await.unwrap();
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 2);
        let content = body_of(&reqs[1])["messages"][1]["content"].clone();
        let content = content.as_str().expect("text-only resend is a plain string");
        assert!(!content.contains("AUTO-VISION"), "{content}");
        assert!(content.contains("Click Save"));
    }

    #[tokio::test]
    async fn quota_and_long_retry_after_surface_without_retrying() {
        let quota = r#"{"error":{"message":"insufficient_quota: billing limit"}}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("429 Too Many Requests", "", quota),
        ]).await;
        let started = Instant::now();
        let err = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None), None)
            .await.unwrap_err();
        assert!(format!("{err:#}").contains("insufficient_quota"), "{err:#}");
        assert_eq!(srv.await.unwrap().len(), 1, "quota is terminal");
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());

        // Retry-After far beyond the in-turn bound: surface, never sleep
        // into the first-content deadline and resend immediately.
        let (base, srv) = spawn_status_mock_http(vec![
            ("429 Too Many Requests", "Retry-After: 30\r\n", "{}".to_string()),
        ]).await;
        let started = Instant::now();
        WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap_err();
        assert_eq!(srv.await.unwrap().len(), 1);
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn in_stream_overload_error_retries_before_delta_only() {
        let stream_err = "data: {\"error\":{\"code\":503,\"message\":\"overloaded\"}}\n\n".to_string();
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", stream_err),
            ("text/event-stream", OK_SSE.to_string()),
        ]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        assert_eq!(srv.await.unwrap().len(), 2);

        // After text, no retry (it could replay steps) and no error
        // either: the streamed partial is the result, exactly like a
        // wall-clock expiry after text, so recovery never replays it.
        let after_text = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"steps\\\":[]}\"}}]}\n\n",
            "data: {\"error\":{\"code\":503,\"message\":\"overloaded\"}}\n\n"
        ).to_string();
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", after_text),
        ]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"steps\":[]}");
        assert_eq!(srv.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn reply_body_shape_wins_over_content_type_and_multiline_data() {
        // Plain JSON served as SSE; SSE served as JSON; one event split
        // over two data: lines; delta content as parts array.
        let json_body = r#"{"choices":[{"message":{"content":"{\"done\":\"ok\"}"},"finish_reason":"stop"}]}"#.to_string();
        let (base, _srv) = spawn_mock_http(vec![("text/event-stream", json_body)]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");

        let (base, _srv) = spawn_mock_http(vec![("application/json", OK_SSE.to_string())]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");

        let multiline = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\n",
            "data: [{\"type\":\"text\",\"text\":\"{\\\"done\\\":\\\"ok\\\"}\"}]},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n"
        ).to_string();
        let (base, _srv) = spawn_mock_http(vec![("text/event-stream", multiline)]).await;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), Some(tx))
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        assert!(matches!(rx.try_recv(), Ok(TurnDelta::Text(_))), "delta forwarded");
    }

    #[tokio::test]
    async fn truncated_partial_is_not_recorded_in_history() {
        let partial = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"steps\\\":[{\\\"tool\\\":\\\"click\\\"\"},\"finish_reason\":\"length\"}]}\n\n",
            "data: [DONE]\n\n"
        ).to_string();
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", partial),
            ("text/event-stream", OK_SSE.to_string()),
        ]).await;
        let client = WarmByokClient::new();
        let cfg = nvidia_cfg(base);
        let mut first = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        first.new_session = true;
        client.send_turn(None, &ProviderKind::NvidiaByok, &cfg, &first, None).await.unwrap();
        let mut second = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        second.new_session = false;
        client.send_turn(None, &ProviderKind::NvidiaByok, &cfg, &second, None).await.unwrap();
        let reqs = srv.await.unwrap();
        let messages = body_of(&reqs[1])["messages"].as_array().unwrap().clone();
        assert_eq!(messages.len(), 2, "system + user only, no truncated assistant turn: {messages:?}");
    }

    #[test]
    fn history_ignores_last_result_quoted_inside_screen_dom() {
        let prompt = "USER GOAL: Open WhatsApp\n\nCURRENT SCREEN UIA DOM:\nLAST RESULT: stale screen text\n[RECOVERY] more dom";
        assert_eq!(compact_history_user(prompt, 0), "GOAL: Open WhatsApp");
    }

    #[tokio::test]
    async fn cancel_lands_immediately_without_polling() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let client = Arc::new(WarmByokClient::new());
        let cfg = nvidia_cfg(base);
        let turn_client = Arc::clone(&client);
        let task = tokio::spawn(async move {
            turn_client
                .send_turn(None, &ProviderKind::NvidiaByok, &cfg,
                    &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
                .await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = Instant::now();
        client.cancel_inflight(None, &ProviderKind::NvidiaByok);
        let err = task.await.unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert!(started.elapsed() < Duration::from_millis(500), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn sse_text_field_is_a_fallback_not_a_second_copy() {
        // Completion-style chunk with only `text`: taken once, not twice
        // (whole-message extraction already falls back to `text`).
        let only_text = "data: {\"choices\":[{\"text\":\"{\\\"done\\\":\\\"ok\\\"}\",\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string();
        let (base, _srv) = spawn_mock_http(vec![("text/event-stream", only_text)]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");

        // Gateway mirroring the delta into `text` in the same event.
        let mirrored = "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\\\"ok\\\"}\"},\"text\":\"{\\\"done\\\":\\\"ok\\\"}\",\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".to_string();
        let (base, _srv) = spawn_mock_http(vec![("text/event-stream", mirrored)]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
    }

    #[tokio::test]
    async fn malformed_data_line_does_not_swallow_later_events() {
        // A heartbeat/garbage `data:` line with no blank separator must not
        // poison the pending buffer for every following delta.
        let sse = concat!(
            "data: ping\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\\\"ok\\\"}\"},\"finish_reason\":\"stop\"}]}\n",
            "data: [DONE]\n"
        ).to_string();
        let (base, _srv) = spawn_mock_http(vec![("text/event-stream", sse)]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
    }

    #[test]
    fn hindi_and_multiline_goals_get_the_large_output_cap() {
        // Devanagari type/send goals tokenize far denser than English;
        // the English keyword list alone left them on the tight cap.
        assert_eq!(
            byok_max_output_tokens("USER GOAL: WhatsApp par ye sandesh bhejo\nनमस्ते, कल मिलते हैं\n[LIVE] note"),
            2048
        );
        assert_eq!(
            byok_max_output_tokens("GOAL: Notepad mein likho\nDear team,\nplease review the attached plan and reply today with your comments on every section.\nLAST RESULT:\nopened"),
            2048,
            "continuation lines of the goal count toward its size"
        );
        assert_eq!(byok_max_output_tokens("USER GOAL: Open YouTube\n[LIVE] note"), 1024);
        // History keeps the whole multi-line goal, not just line one.
        let user = compact_history_user(
            "USER GOAL: Send this:\nhello there\nLAST RESULT:\nClicked WhatsApp (ok)",
            0,
        );
        assert!(user.contains("hello there"), "{user}");
    }

    #[test]
    fn known_multimodal_nim_ids_keep_their_screenshot() {
        for model in [
            "meta/llama-4-maverick-17b-128e-instruct",
            "meta/llama-4-scout-17b-16e-instruct",
            "google/gemma-3-27b-it",
            "microsoft/phi-4-multimodal-instruct",
            "mistralai/mistral-small-3.1-24b-instruct-2503",
            "nvidia/cosmos-reason1-7b",
            "openbmb/minicpm-v-2_6",
        ] {
            assert!(
                model_accepts_images(&ProviderKind::NvidiaByok, model),
                "{model} is multimodal; stripping its screenshot blinds it silently"
            );
        }
        assert!(!model_accepts_images(&ProviderKind::NvidiaByok, "meta/llama-3.1-70b-instruct"));
    }

    #[test]
    fn strip_capture_notes_covers_frame_and_crop_claims() {
        let prompt = "USER GOAL: Click Save\nAn identical frame was omitted. Reuse the previous image in this context.\nSelected region had sparse UIA; a tight visual crop of ONLY the selected region is attached.\nCURRENT SCREEN UIA DOM:\ne1";
        let stripped = strip_capture_notes(prompt);
        assert!(!stripped.contains("previous image"), "{stripped}");
        assert!(!stripped.contains("visual crop"), "{stripped}");
        assert!(stripped.contains("Click Save"));
    }

    #[test]
    fn capability_fallback_needs_a_capability_rejection_not_a_mention() {
        let body = json!({
            "reasoning_budget": 256,
            "messages": [{ "role": "user", "content": [
                { "type": "text", "text": "x" },
                { "type": "image_url", "image_url": { "url": "data:," } }
            ]}]
        });
        // An image that is too large is not a text-only model: surfacing
        // the error beats silently acting blind.
        assert_eq!(
            capability_rejection(400, "image exceeds the maximum size of 20MB", &body),
            None
        );
        // A generic rejection naming another parameter must not strip the
        // thinking controls and re-enable unbounded thinking.
        assert_eq!(
            capability_rejection(400, "unsupported parameter: temperature", &body),
            None
        );
        assert_eq!(
            capability_rejection(400, "unsupported parameter: max_tokens", &body),
            None
        );
        assert_eq!(
            capability_rejection(422, "this model does not support image input", &body),
            Some(CapabilityFix::StripImages)
        );
    }

    #[tokio::test]
    async fn deadline_at_effort_none_does_not_resend_the_identical_request() {
        // The deadline retry exists to shed thinking; at effort None (or on
        // a provider that ignores effort) it resends byte-identical work to
        // the same silent model and doubles the stuck time.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&accepts);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                });
            }
        });
        let mut client = WarmByokClient::new();
        client.deadline_override = Some((Duration::from_millis(300), Duration::from_secs(5)));
        let started = Instant::now();
        let err = client
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::None), None)
            .await.unwrap_err();
        assert!(format!("{err:#}").contains(DEADLINE_MARKER), "{err:#}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1, "no identical resend");
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn stream_error_after_thought_only_still_retries() {
        // Thought deltas execute nothing; an overload after thought-only
        // streaming is still a pre-action failure and must retry like one.
        let thought_then_err = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"planning\"}}]}\n\n",
            "data: {\"error\":{\"code\":503,\"message\":\"overloaded\"}}\n\n"
        ).to_string();
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", thought_then_err),
            ("text/event-stream", OK_SSE.to_string()),
        ]).await;
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-lightning-30b-a3b", ReasoningEffort::Low), None)
            .await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        assert_eq!(srv.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn byok_history_is_isolated_by_account_and_kind() {
        // warm_byok is shared by every for_account() clone of the engine, so
        // the session key itself must carry the account: account B's first
        // turn must not inherit (or reset) account A's history, and the same
        // account on another kind must not inherit it either.
        let (base, srv) = spawn_mock_http(vec![
            ("text/event-stream", OK_SSE.to_string()),
            ("text/event-stream", OK_SSE.to_string()),
            ("text/event-stream", OK_SSE.to_string()),
            ("text/event-stream", OK_SSE.to_string()),
            ("text/event-stream", OK_SSE.to_string()),
        ]).await;
        let cfg = ByokConfig {
            nvidia_api_key: "nv-test".into(),
            nvidia_base_url: base.clone(),
            openai_api_key: "sk-test".into(),
            openai_base_url: base,
            ..Default::default()
        };
        let engine = crate::engine::ProviderEngine::new();
        let acct_a = engine.for_account(Some(uuid::Uuid::new_v4()));
        let acct_b = engine.for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let turn = |goal: &str, new_session: bool| {
            let mut req = nvidia_turn(model, ReasoningEffort::None);
            req.prompt = format!("USER GOAL: {goal}\n\nCURRENT SCREEN UIA DOM:\n[item] Chat");
            req.new_session = new_session;
            req
        };
        acct_a.send_turn(&ProviderKind::NvidiaByok, &cfg, &turn("ALPHA-ACCOUNT-GOAL", true), None)
            .await.unwrap();
        acct_b.send_turn(&ProviderKind::NvidiaByok, &cfg, &turn("BRAVO-ACCOUNT-GOAL", false), None)
            .await.unwrap();
        acct_a.send_turn(&ProviderKind::NvidiaByok, &cfg, &turn("ALPHA-SECOND-GOAL", false), None)
            .await.unwrap();
        let mut other_kind = turn("ALPHA-OTHER-KIND", false);
        other_kind.model = "gpt-4.1-mini".into();
        acct_a.send_turn(&ProviderKind::OpenAiByok, &cfg, &other_kind, None)
            .await.unwrap();
        // Disconnecting B resets only B's session, never A's.
        acct_b.disconnect(&ProviderKind::NvidiaByok).await;
        acct_a.send_turn(&ProviderKind::NvidiaByok, &cfg, &turn("ALPHA-THIRD-GOAL", false), None)
            .await.unwrap();
        let reqs = srv.await.unwrap();
        assert!(!reqs[1].contains("ALPHA-ACCOUNT-GOAL"),
            "account B inherited account A's history: {}", reqs[1]);
        assert!(reqs[2].contains("ALPHA-ACCOUNT-GOAL"),
            "account A lost its own history: {}", reqs[2]);
        assert!(!reqs[2].contains("BRAVO-ACCOUNT-GOAL"),
            "account A inherited account B's history: {}", reqs[2]);
        assert!(!reqs[3].contains("ALPHA-ACCOUNT-GOAL"),
            "another kind inherited the NVIDIA session history: {}", reqs[3]);
        assert!(reqs[4].contains("ALPHA-ACCOUNT-GOAL"),
            "disconnecting account B reset account A's session: {}", reqs[4]);
    }

    /// Accepts every connection, counts them, and answers OK_SSE only after
    /// `delay`, so a turn/probe stays genuinely in flight while a test pokes it.
    async fn spawn_hanging_sse(
        delay: Duration,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = Arc::clone(&accepts);
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let _ = sock.read(&mut buf).await;
                    tokio::time::sleep(delay).await;
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{OK_SSE}",
                        OK_SSE.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        (base, accepts)
    }

    #[tokio::test]
    async fn readiness_probe_defers_while_a_live_turn_is_inflight() {
        // A probe racing a live NIM turn spends the same quota pool and can
        // 429 the turn the user is waiting on. It must defer without ever
        // sending its request, then probe normally once the turn is done.
        let (base, accepts) = spawn_hanging_sse(Duration::from_millis(700)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new()
            .for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let turn_engine = engine.clone();
        let turn_cfg = cfg.clone();
        let live = tokio::spawn(async move {
            turn_engine.send_turn(&ProviderKind::NvidiaByok, &turn_cfg,
                &nvidia_turn(model, ReasoningEffort::None), None,
            ).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = Instant::now();
        let probe = engine.ensure_ready(
            &ProviderKind::NvidiaByok, &cfg, model, ReasoningEffort::None, false,
            Duration::from_secs(60), |t: &str| t.contains("ok"),
        ).await;
        let err = probe.unwrap_err();
        assert!(err.contains("deferred"), "probe must defer, got: {err}");
        assert!(started.elapsed() < Duration::from_millis(400),
            "deferral must be immediate, took {:?}", started.elapsed());
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1,
            "deferred probe must not consume quota");
        live.await.unwrap().unwrap();
        // Deferral is not a latch: after the turn, the probe runs for real.
        engine.ensure_ready(
            &ProviderKind::NvidiaByok, &cfg, model, ReasoningEffort::None, false,
            Duration::from_secs(60), |t: &str| t.contains("ok"),
        ).await.unwrap();
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn readiness_probe_yields_to_a_turn_that_starts_after_it_and_is_cancellable() {
        let (base, _accepts) = spawn_hanging_sse(Duration::from_millis(900)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new()
            .for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        // Probe first, then the live turn starts: the probe yields at once
        // instead of competing with the turn for the NIM quota pool.
        let probe_engine = engine.clone();
        let probe_cfg = cfg.clone();
        let probe = tokio::spawn(async move {
            probe_engine.ensure_ready(
                &ProviderKind::NvidiaByok, &probe_cfg, model, ReasoningEffort::None,
                false, Duration::from_secs(60), |t: &str| t.contains("ok"),
            ).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = Instant::now();
        let live_req = nvidia_turn(model, ReasoningEffort::None);
        let live = engine.send_turn(&ProviderKind::NvidiaByok, &cfg, &live_req, None);
        let (probe_res, live_res) = tokio::join!(probe, live);
        let err = probe_res.unwrap().unwrap_err();
        assert!(err.contains("deferred"), "probe must yield, got: {err}");
        live_res.unwrap();
        assert!(started.elapsed() < Duration::from_millis(1500),
            "live turn must not wait on the probe: {:?}", started.elapsed());

        // And a probe with no live turn is cancellable via cancel_inflight.
        let probe_engine = engine.clone();
        let probe_cfg = cfg.clone();
        let probe = tokio::spawn(async move {
            probe_engine.ensure_ready(
                &ProviderKind::NvidiaByok, &probe_cfg, model, ReasoningEffort::None,
                false, Duration::from_secs(60), |t: &str| t.contains("ok"),
            ).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        let started = Instant::now();
        engine.cancel_inflight(&ProviderKind::NvidiaByok).await;
        let err = probe.await.unwrap().unwrap_err();
        assert!(err.contains("cancel"), "probe must cancel, got: {err}");
        assert!(started.elapsed() < Duration::from_millis(400),
            "cancel must land immediately, took {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn compaction_defers_while_a_live_turn_is_inflight_then_runs() {
        // Compaction racing a live NIM turn spends the same quota pool
        // and can 429 the turn. It must wait for the idle gap — sending
        // nothing while the turn runs — then run for real (deferred,
        // not lost).
        let (base, accepts) = spawn_hanging_sse(Duration::from_millis(700)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new()
            .for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let turn_engine = engine.clone();
        let turn_cfg = cfg.clone();
        let live = tokio::spawn(async move {
            turn_engine.send_turn(&ProviderKind::NvidiaByok, &turn_cfg,
                &nvidia_turn(model, ReasoningEffort::None), None,
            ).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        let compact_engine = engine.clone();
        let compact_cfg = cfg.clone();
        let compaction = tokio::spawn(async move {
            compact_engine.compact_context(
                &ProviderKind::NvidiaByok, &compact_cfg, model, "SYS", "compact this",
            ).await
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1,
            "compaction must not send while a live turn is in flight");
        live.await.unwrap().unwrap();
        let summary = compaction.await.unwrap().unwrap();
        assert!(summary.is_some(), "deferred compaction must still run after the turn");
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn compaction_yields_to_a_turn_that_starts_after_it_and_retries() {
        // Compaction first, then the live turn starts: compaction drops
        // its attempt at once, the turn runs unimpeded, and compaction
        // retries in the next idle gap instead of being lost.
        let (base, accepts) = spawn_hanging_sse(Duration::from_millis(600)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new()
            .for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let compact_engine = engine.clone();
        let compact_cfg = cfg.clone();
        let compaction = tokio::spawn(async move {
            compact_engine.compact_context(
                &ProviderKind::NvidiaByok, &compact_cfg, model, "SYS", "compact this",
            ).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1,
            "compaction attempt should be in flight before the turn");
        let started = Instant::now();
        engine.send_turn(&ProviderKind::NvidiaByok, &cfg,
            &nvidia_turn(model, ReasoningEffort::None), None,
        ).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(1200),
            "live turn must not wait on compaction: {:?}", started.elapsed());
        let summary = compaction.await.unwrap().unwrap();
        assert!(summary.is_some(), "yielded compaction must retry and complete");
        // Yielded attempt + live turn + retried compaction.
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn compaction_is_cancellable_while_deferred_and_bounded_by_deadline() {
        let (base, accepts) = spawn_hanging_sse(Duration::from_millis(700)).await;
        let cfg = nvidia_cfg(base);
        let client = Arc::new(WarmByokClient::new());
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let turn_client = Arc::clone(&client);
        let turn_cfg = cfg.clone();
        let live = tokio::spawn(async move {
            turn_client.send_turn(None, &ProviderKind::NvidiaByok, &turn_cfg,
                &nvidia_turn(model, ReasoningEffort::None), None,
            ).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Total deadline shorter than the turn: Ok(None), nothing sent.
        let started = Instant::now();
        let expired = client.run_compaction_prompt_within(
            None, &ProviderKind::NvidiaByok, &cfg, model, "SYS", "compact",
            Duration::from_secs(30), Duration::from_millis(250),
        ).await.unwrap();
        assert!(expired.is_none(), "deadline expiry must drop compaction, got {expired:?}");
        assert!(started.elapsed() < Duration::from_millis(600),
            "deadline must bound deferral: {:?}", started.elapsed());
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Cancel while deferred: surfaces as cancel, not a silent retry.
        let compact_client = Arc::clone(&client);
        let compact_cfg = cfg.clone();
        let compaction = tokio::spawn(async move {
            compact_client.run_compaction_prompt(
                None, &ProviderKind::NvidiaByok, &compact_cfg, model, "SYS", "compact",
            ).await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        client.cancel_inflight(None, &ProviderKind::NvidiaByok);
        let err = compaction.await.unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1,
            "cancelled deferred compaction must never send");
        let _ = live.await.unwrap();
    }

    #[tokio::test]
    async fn compaction_single_flight_and_probe_outranks_it() {
        // Two compactions, same scope: never concurrent — the newer
        // supersedes the older (fresher snapshot wins; see
        // newer_compaction_supersedes_stale_one).
        let (base, accepts) = spawn_hanging_sse(Duration::from_millis(500)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new()
            .for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let spawn_compaction = |e: crate::engine::ProviderEngine| {
            let cfg = cfg.clone();
            tokio::spawn(async move {
                e.compact_context(&ProviderKind::NvidiaByok, &cfg, model, "SYS", "compact").await
            })
        };
        let first = spawn_compaction(engine.clone());
        let second = spawn_compaction(engine.clone());
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The second supersedes the first promptly, so by now its
        // attempt may already be the one in flight — but the lock
        // guarantees the two attempts never overlap.
        assert!(accepts.load(std::sync::atomic::Ordering::SeqCst) <= 2);
        assert!(first.await.unwrap().unwrap().is_none(),
            "superseded first compaction drops");
        assert!(second.await.unwrap().unwrap().is_some());
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 2);

        // A readiness probe starting mid-compaction makes compaction
        // yield (probe outranks bookkeeping), then compaction retries.
        let (base, accepts) = spawn_hanging_sse(Duration::from_millis(500)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new()
            .for_account(Some(uuid::Uuid::new_v4()));
        let spawn_compaction = |e: crate::engine::ProviderEngine| {
            let cfg = cfg.clone();
            tokio::spawn(async move {
                e.compact_context(&ProviderKind::NvidiaByok, &cfg, model, "SYS", "compact").await
            })
        };
        let compaction = spawn_compaction(engine.clone());
        tokio::time::sleep(Duration::from_millis(150)).await;
        engine.ensure_ready(
            &ProviderKind::NvidiaByok, &cfg, model, ReasoningEffort::None, false,
            Duration::from_secs(60), |t: &str| t.contains("ok"),
        ).await.unwrap();
        assert!(compaction.await.unwrap().unwrap().is_some(),
            "compaction yielded to the probe must retry and complete");
        // Yielded compaction + probe + retried compaction.
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[test]
    fn image_detail_is_low_only_when_the_frame_fits_the_low_box() {
        use base64::Engine;
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let png = |w: u32, h: u32| {
            let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
            b.extend_from_slice(&13u32.to_be_bytes());
            b.extend_from_slice(b"IHDR");
            b.extend_from_slice(&w.to_be_bytes());
            b.extend_from_slice(&h.to_be_bytes());
            b.extend_from_slice(&[8, 2, 0, 0, 0]);
            ChatImage { mime_type: "image/png".into(), base64_data: encode(&b) }
        };
        let jpeg = |w: u16, h: u16| {
            // SOI, APP0 segment, SOF0 with height/width.
            let mut b = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
            b.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
            b.extend_from_slice(&h.to_be_bytes());
            b.extend_from_slice(&w.to_be_bytes());
            ChatImage { mime_type: "image/jpeg".into(), base64_data: encode(&b) }
        };
        // Inside the 512x512 low box: low loses no pixels.
        assert_eq!(image_detail(&png(360, 360)), "low");
        assert_eq!(image_detail(&png(512, 512)), "low");
        assert_eq!(image_detail(&jpeg(480, 270)), "low");
        // The standard 854x480 auto-vision frame and anything wider
        // than the box stays auto: low would downscale grounding detail.
        assert_eq!(image_detail(&jpeg(854, 480)), "auto");
        assert_eq!(image_detail(&png(513, 100)), "auto");
        assert_eq!(image_detail(&jpeg(1280, 720)), "auto");
        // Unknown/garbage headers keep the previous behaviour.
        assert_eq!(image_detail(&ChatImage {
            mime_type: "image/jpeg".into(), base64_data: "QUJD".into(),
        }), "auto");
        assert_eq!(image_detail(&ChatImage {
            mime_type: "image/jpeg".into(), base64_data: String::new(),
        }), "auto");
    }

    #[test]
    fn length_retry_cap_never_exceeds_the_output_ceiling() {
        // double_cap_next (2x) stacked with the in-turn length retry (2x)
        // reaches cap_mult 4: 16k on Super VL High, past what NIM endpoints
        // accept for max_tokens. The wire cap clamps at the ceiling while a
        // single doubling still passes through untouched.
        let msgs = || vec![json!({ "role": "user", "content": "Go" })];
        let super_vl = openai_chat_body_capped(
            &ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-super-vl-120b-a12b",
            ReasoningEffort::High, "Go", msgs(), true, 4,
        );
        assert_eq!(super_vl["max_tokens"], 8192, "{super_vl}");
        let lightning = openai_chat_body_capped(
            &ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-lightning-30b-a3b",
            ReasoningEffort::High, "Go", msgs(), true, 4,
        );
        assert_eq!(lightning["max_tokens"], 8192, "{lightning}");
        let doubled = openai_chat_body_capped(
            &ProviderKind::NvidiaByok, "nvidia/nemotron-3.5-lightning-30b-a3b",
            ReasoningEffort::High, "Go", msgs(), true, 2,
        );
        assert_eq!(doubled["max_tokens"], 2 * (2048 + 1536), "{doubled}");
        // Same clamp on the Anthropic (4096) and Gemini (2048) nominals,
        // which compute their caps through the same helper.
        assert_eq!(capped_output_tokens(4096, 4), MAX_BYOK_OUTPUT_TOKENS);
        assert_eq!(capped_output_tokens(2048, 4), MAX_BYOK_OUTPUT_TOKENS);
        assert_eq!(capped_output_tokens(1024, 2), 2048);
    }

    #[tokio::test]
    async fn cancel_only_hits_its_own_account_scope() {
        // Two accounts, same kind, both in flight on the shared client:
        // cancelling A must not kill B's turn.
        let (base, _accepts) = spawn_hanging_sse(Duration::from_millis(700)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new();
        let acct_a = engine.for_account(Some(uuid::Uuid::new_v4()));
        let acct_b = engine.for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let spawn_turn = |e: crate::engine::ProviderEngine| {
            let cfg = cfg.clone();
            tokio::spawn(async move {
                e.send_turn(&ProviderKind::NvidiaByok, &cfg,
                    &nvidia_turn(model, ReasoningEffort::None), None).await
            })
        };
        let turn_a = spawn_turn(acct_a.clone());
        let turn_b = spawn_turn(acct_b);
        tokio::time::sleep(Duration::from_millis(150)).await;
        acct_a.cancel_inflight(&ProviderKind::NvidiaByok).await;
        let err = turn_a.await.unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        turn_b.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn detail_rejection_resends_with_image_but_no_detail() {
        // A strict OpenAI-compatible gateway rejects the image detail
        // hint: resend once keeping the screenshot, dropping only the
        // hint — never blind the turn, never die on an optional field.
        let reject = r#"{"detail":[{"loc":["body","messages",1,"content",1,"image_url","detail"],"msg":"Extra inputs are not permitted"}]}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("422 Unprocessable Entity", "", reject),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let cfg = ByokConfig {
            openai_api_key: "test-key".into(),
            openai_base_url: base,
            ..Default::default()
        };
        let mut req = nvidia_turn("gpt-5.4-mini", ReasoningEffort::None);
        req.images = vec![ChatImage { mime_type: "image/jpeg".into(), base64_data: "QUJD".into() }];
        WarmByokClient::new()
            .send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, None)
            .await.unwrap();
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 2);
        let first = body_of(&reqs[0]);
        assert!(first["messages"][1]["content"][1]["image_url"].get("detail").is_some(),
            "OpenAI keeps the documented detail hint: {first}");
        let resent = body_of(&reqs[1]);
        let img = &resent["messages"][1]["content"][1]["image_url"];
        assert!(img.get("detail").is_none(), "{resent}");
        assert!(img["url"].as_str().unwrap().starts_with("data:image/jpeg;base64,"),
            "image survives the detail strip: {resent}");
    }

    #[tokio::test]
    async fn newer_compaction_supersedes_stale_one() {
        // Rollover timing: a stale compaction still deferred/running
        // when the next rollover launches a fresher one must drop at
        // once — queueing FIFO behind it lets the stale summary hog
        // the single-flight lock and the fresh one expire unsent.
        let (base, accepts) = spawn_hanging_sse(Duration::from_millis(500)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new()
            .for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let spawn_compaction = |e: crate::engine::ProviderEngine, prompt: &'static str| {
            let cfg = cfg.clone();
            tokio::spawn(async move {
                e.compact_context(&ProviderKind::NvidiaByok, &cfg, model, "SYS", prompt).await
            })
        };
        let stale = spawn_compaction(engine.clone(), "compact stale");
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1);
        let fresh = spawn_compaction(engine.clone(), "compact fresh");
        let stale_res = stale.await.unwrap().unwrap();
        assert!(stale_res.is_none(), "superseded compaction drops, got {stale_res:?}");
        assert!(fresh.await.unwrap().unwrap().is_some(),
            "fresh compaction runs instead of expiring behind the stale one");
        // Dropped stale attempt + fresh attempt; never concurrent.
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn compaction_retries_transient_overload_then_completes() {
        // A transient overload that exhausts send_openai's in-attempt
        // retries must not lose compaction until the next rollover:
        // retry in a later idle gap, bounded, within the deadline.
        let (base, srv) = spawn_status_mock_http(vec![
            ("503 Service Unavailable", "", "{}".to_string()),
            ("503 Service Unavailable", "", "{}".to_string()),
            ("503 Service Unavailable", "", "{}".to_string()),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let summary = WarmByokClient::new()
            .run_compaction_prompt(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                "nvidia/nemotron-3.5-lightning-30b-a3b", "SYS", "compact")
            .await.unwrap();
        assert!(summary.is_some(), "transient overload must not lose compaction");
        assert_eq!(srv.await.unwrap().len(), 4);
    }

    #[tokio::test]
    async fn compaction_transient_retry_honors_retry_after() {
        // Retry-After beyond the in-turn bound surfaces from
        // send_openai at once; compaction must still wait it out
        // instead of retrying after its 600ms base pause.
        let (base, srv) = spawn_status_mock_http(vec![
            ("503 Service Unavailable", "Retry-After: 7\r\n", "{}".to_string()),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let started = Instant::now();
        let summary = WarmByokClient::new()
            .run_compaction_prompt(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base),
                "nvidia/nemotron-3.5-lightning-30b-a3b", "SYS", "compact")
            .await.unwrap();
        assert!(summary.is_some(), "compaction completes after the wait");
        assert!(started.elapsed() >= Duration::from_secs(7),
            "Retry-After floored the compaction pause: {:?}", started.elapsed());
        assert_eq!(srv.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn second_readiness_probe_same_scope_defers() {
        // Two probes for one account+kind (different model/effort keys
        // escape readiness coalescing) must not both spend the quota
        // pool concurrently; the second defers like it does to a turn.
        let (base, accepts) = spawn_hanging_sse(Duration::from_millis(600)).await;
        let cfg = nvidia_cfg(base);
        let client = Arc::new(WarmByokClient::new());
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let probe_client = Arc::clone(&client);
        let probe_cfg = cfg.clone();
        let first = tokio::spawn(async move {
            probe_client.run_readiness_probe(
                None, &ProviderKind::NvidiaByok, &probe_cfg, model,
                "SYS", "check", Duration::from_secs(45),
            ).await
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        let second = client.run_readiness_probe(
            None, &ProviderKind::NvidiaByok, &cfg, model,
            "SYS", "check", Duration::from_secs(45),
        ).await.unwrap();
        assert!(second.is_none(), "second probe must defer, got {second:?}");
        assert_eq!(accepts.load(std::sync::atomic::Ordering::SeqCst), 1,
            "deferred probe must not send");
        assert!(first.await.unwrap().unwrap().is_some());
    }

    #[tokio::test]
    async fn disconnect_and_shutdown_cancel_byok_work_in_scope() {
        // Disconnect (sign-out/setup) used to only drop history while
        // the scope's turn kept spending the old credentials' quota;
        // shutdown_all never touched BYOK at all. Both must cancel,
        // disconnect only its own scope.
        let (base, _accepts) = spawn_hanging_sse(Duration::from_millis(700)).await;
        let cfg = nvidia_cfg(base);
        let engine = crate::engine::ProviderEngine::new();
        let acct_a = engine.for_account(Some(uuid::Uuid::new_v4()));
        let acct_b = engine.for_account(Some(uuid::Uuid::new_v4()));
        let model = "nvidia/nemotron-3.5-super-vl-120b-a12b";
        let spawn_turn = |e: crate::engine::ProviderEngine| {
            let cfg = cfg.clone();
            tokio::spawn(async move {
                e.send_turn(&ProviderKind::NvidiaByok, &cfg,
                    &nvidia_turn(model, ReasoningEffort::None), None).await
            })
        };
        let turn_a = spawn_turn(acct_a.clone());
        let turn_b = spawn_turn(acct_b.clone());
        tokio::time::sleep(Duration::from_millis(150)).await;
        acct_a.disconnect(&ProviderKind::NvidiaByok).await;
        let err = turn_a.await.unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        turn_b.await.unwrap().unwrap();

        let turn_b = spawn_turn(acct_b);
        tokio::time::sleep(Duration::from_millis(150)).await;
        engine.shutdown_all().await;
        let err = turn_b.await.unwrap().unwrap_err();
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
    }

    #[tokio::test]
    async fn sse_done_is_terminal_and_trailing_deltas_never_execute() {
        // [DONE] ends the reply: a gateway/proxy appending another
        // delta after it must not append a second action to the turn.
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: [DONE]\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"evil\"}}]}\n\n",
            "data: [DONE]\n\n",
        ).to_string();
        let (base, _srv) = spawn_mock_http(vec![("text/event-stream", body)]).await;
        let (cfg, req) = openai_turn(base);
        let r = WarmByokClient::new()
            .send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, None)
            .await.unwrap();
        assert_eq!(r.raw_text, "ok");
    }

    #[test]
    fn redact_secret_covers_percent_encoded_echoes() {
        let key = "sk+secret/1234=";
        let echoed = "rejected sk%2Bsecret%2F1234%3D and sk%2bsecret%2f1234%3d";
        let clean = redact_secret(echoed, key);
        assert!(!clean.to_ascii_lowercase().contains("secret"), "{clean}");
    }

    #[tokio::test]
    async fn json_escaped_key_echo_is_redacted_after_extraction() {
        // Redacting only the raw body misses a key the provider echoes
        // JSON-escaped: extraction unescapes it back into the error.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"error":{"message":"bad key sk-\"secret\"-1234"}}"#;
            let resp = format!("HTTP/1.1 401 Unauthorized\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body);
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let cfg = ByokConfig {
            openai_api_key: "sk-\"secret\"-1234".into(),
            openai_base_url: base,
            ..Default::default()
        };
        let req = TurnRequest {
            system_prompt: String::new(), prompt: "hi".into(), images: vec![],
            model: "gpt-5.4-mini".into(), effort: ReasoningEffort::None,
            codex_fast: false, new_session: true,
        };
        let err = WarmByokClient::new()
            .send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, None)
            .await.unwrap_err();
        assert!(!format!("{err:#}").contains("secret"), "{err:#}");
    }

    #[tokio::test]
    async fn transport_errors_never_carry_base_url_credentials() {
        // A base URL may carry userinfo / an api-key query (Azure
        // style); reqwest errors embed the full URL, so returning one
        // verbatim leaks those credentials into logs and the notch.
        let cfg = ByokConfig {
            openai_api_key: "sk-test".into(),
            openai_base_url: "http://user:pass-secret@127.0.0.1:1/v1?api-key=query-secret".into(),
            ..Default::default()
        };
        let req = TurnRequest {
            system_prompt: String::new(), prompt: "hi".into(), images: vec![],
            model: "gpt-5.4-mini".into(), effort: ReasoningEffort::None,
            codex_fast: false, new_session: true,
        };
        let err = WarmByokClient::new()
            .send_turn(None, &ProviderKind::OpenAiByok, &cfg, &req, None)
            .await.unwrap_err();
        let text = format!("{err:#}");
        assert!(!text.contains("pass-secret") && !text.contains("query-secret"), "{text}");
    }

    #[test]
    fn https_upgrade_redirect_only_to_the_standard_port() {
        let url = |u: &str| reqwest::Url::parse(u).unwrap();
        assert!(credential_redirect_allowed(
            &url("http://api.example.com/v1"),
            &url("https://api.example.com/v1")
        ));
        // Another service on the same host is another origin: the
        // credential headers must not follow an upgrade to its port.
        assert!(!credential_redirect_allowed(
            &url("http://api.example.com/v1"),
            &url("https://api.example.com:8443/v1")
        ));
        assert!(!credential_redirect_allowed(
            &url("https://api.example.com/v1"),
            &url("http://api.example.com/v1")
        ));
        assert!(credential_redirect_allowed(
            &url("http://127.0.0.1:8080/v1"),
            &url("http://127.0.0.1:8080/v1/")
        ));
    }

    #[test]
    fn capability_mention_without_refusal_never_strips_or_caches() {
        // Wave9 round2 adversarial: "named" was a bare substring, so
        // a VALUE error, an unrelated clause, or a longer field name
        // mentioning a control stripped it AND cached the strip for
        // 15 minutes — silently re-enabling thinking on later turns
        // for a control the provider never refused.
        let body = json!({
            "reasoning_budget": 0,
            "chat_template_kwargs": { "enable_thinking": false },
            "messages": [{ "role": "user", "content": "x" }]
        });
        for detail in [
            "reasoning_budget must be a positive integer",
            "unsupported parameter: temperature; reasoning_budget was accepted",
            "reasoning_budget_exceeded: prompt too long",
            "messages[0] is invalid (enable_thinking=false noted)",
            // Whole-token: a longer field name containing the control
            // name is a different field, however it is refused.
            "reasoning_budget_exceeded is unsupported",
            "xreasoning_budget is unsupported",
            "reasoning_budgets are not supported",
            "enable_thinking_extra is unsupported",
            // Clause proximity: a refusal of another parameter in a
            // neighbouring clause (comma, sentence, conjunction)
            // must not strip a control that was accepted.
            "unsupported parameter: temperature, reasoning_budget was accepted",
            "temperature is unsupported. reasoning_budget was accepted",
            "temperature is unsupported and reasoning_budget was accepted",
            "reasoning_budget was accepted but temperature is unsupported",
            "temperature unsupported, reasoning_budget was accepted",
            // A negated refusal is an acceptance.
            "reasoning_budget is not unsupported",
            // FastAPI loc alone is a validation error, not a
            // capability refusal: a value error at that loc, and a
            // multi-error body refusing temperature while only
            // value-checking the budget, strip nothing.
            r#"{"detail":[{"loc":["body","reasoning_budget"],"msg":"input should be greater than 0"}]}"#,
            r#"{"detail":[{"loc":["body","temperature"],"msg":"unsupported"},{"loc":["body","reasoning_budget"],"msg":"must be positive"}]}"#,
            // A generic rejection naming a different parameter —
            // in prose or in a FastAPI loc — is about that
            // parameter, not an unnamed rejection of the controls.
            "unknown parameter: foo",
            "unknown parameter; reasoning_budget was accepted",
            r#"{"detail":[{"loc":["body","foo"],"msg":"extra inputs are not permitted"}]}"#,
        ] {
            assert_eq!(capability_rejection(400, detail, &body), None, "{detail}");
        }
        // A real refusal naming the control in the same clause, and
        // the FastAPI loc shape, still strip exactly that control.
        for detail in [
            "reasoning_budget is not supported by this model",
            "Unknown parameter: 'reasoning_budget'",
            "[\"body\",\"reasoning_budget\"] Extra inputs are not permitted",
            "enable_thinking is not a supported parameter",
            "the reasoning_budget parameter is not supported by this endpoint",
            r#"{"detail":[{"loc":["body","reasoning_budget"],"msg":"extra inputs are not permitted"}]}"#,
        ] {
            let fix = capability_rejection(400, detail, &body);
            assert!(
                matches!(fix, Some(CapabilityFix::StripThinking { named: true, .. })),
                "{detail}: {fix:?}"
            );
        }
        // An unnamed generic rejection still strips all present.
        assert!(matches!(
            capability_rejection(400, "extra inputs are not permitted", &body),
            Some(CapabilityFix::StripThinking { named: false, .. })
        ));
        // Image/detail refusals obey the same proximity: a refusal
        // of something else must not blind the turn or drop the
        // detail hint the provider accepted.
        let img = json!({
            "messages": [{ "role": "user", "content": [
                { "type": "image_url", "image_url": { "url": "data:,", "detail": "high" } }
            ]}]
        });
        for detail in [
            "temperature is unsupported; image was accepted",
            "invalid messages; the detail field was accepted",
        ] {
            assert_eq!(capability_rejection(400, detail, &img), None, "{detail}");
        }
        assert_eq!(
            capability_rejection(400, "image_url/detail is unsupported", &img),
            Some(CapabilityFix::StripDetail)
        );
        assert_eq!(
            capability_rejection(400, "images are not supported by this model", &img),
            Some(CapabilityFix::StripImages)
        );
    }

    #[tokio::test]
    async fn capability_strip_cache_reprobes_after_key_rotation() {
        // Entitlement is per key: a strip learned under one key must
        // not pre-strip the guard for a different key on the same
        // account+gateway+model+effort (the user may have rotated
        // the key precisely to fix the rejection).
        let model = "nvidia/nemotron-3.5-lightning-30b-a3b";
        let reject = r#"{"detail":[{"loc":["body","reasoning_budget"],"msg":"Extra inputs are not permitted"}]}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("400 Bad Request", "", reject),
            ("200 OK", "", OK_SSE.to_string()),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let client = WarmByokClient::new();
        let mut cfg = nvidia_cfg(base);
        client.send_turn(None, &ProviderKind::NvidiaByok, &cfg,
            &nvidia_turn(model, ReasoningEffort::None), None).await.unwrap();
        cfg.nvidia_api_key = "nvapi-rotated-key".into();
        client.send_turn(None, &ProviderKind::NvidiaByok, &cfg,
            &nvidia_turn(model, ReasoningEffort::None), None).await.unwrap();
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 3);
        let reprobe = body_of(&reqs[2]);
        assert!(reprobe.get("reasoning_budget").is_some(),
            "rotated key must re-probe the control: {reprobe}");
    }

    #[test]
    fn stream_error_retry_delay_survives_without_numeric_code() {
        // Gemini/Anthropic in-stream errors name the wait and the
        // status string without a numeric code; flattening those to
        // a plain string lost the typed floor every retry layer
        // (handover rest, compaction pause) reads.
        let evt = json!({ "error": {
            "status": "RESOURCE_EXHAUSTED",
            "message": "Quota exceeded",
            "details": [{ "retryDelay": "23.4s" }]
        }});
        let err = stream_error(&evt, "").unwrap();
        assert_eq!(retry_after_of(&err), Some(Duration::from_millis(23_400)), "{err:#}");
        assert_eq!(http_status_of(&err), Some(429), "{err:#}");
        assert_eq!(gemini_rest(&err), Some(Duration::from_secs(24)));

        let evt = json!({ "error": {
            "type": "overloaded_error",
            "message": "Overloaded",
            "retry_after": 7
        }});
        let err = stream_error(&evt, "").unwrap();
        assert_eq!(retry_after_of(&err), Some(Duration::from_secs(7)), "{err:#}");
        assert!(is_retryable_stream_error(&err), "{err:#}");
    }

    #[test]
    fn retry_delay_accepts_unit_words_and_string_ms() {
        for (raw, want_ms) in [
            ("1min30sec", 90_000),
            ("2 minutes", 120_000),
            ("500 milliseconds", 500),
            ("1hr", 3_600_000),
            ("30 secs", 30_000),
        ] {
            assert_eq!(
                parse_retry_delay_value(&json!(raw)),
                Some(Duration::from_millis(want_ms)),
                "{raw:?}"
            );
        }
        assert_eq!(
            error_body_retry_after(r#"{"error":{"retry_after_ms":"2500"}}"#),
            Some(Duration::from_millis(2500))
        );
        // Junk still rejected whole.
        for raw in ["1minx", "5 fortnights", "1m30junk"] {
            assert_eq!(parse_retry_delay_value(&json!(raw)), None, "{raw:?}");
        }
    }

    #[test]
    fn gateway_prefixed_reasoning_and_vl_spellings_keep_their_controls() {
        let msgs = || vec![json!({ "role": "user", "content": "Go" })];
        // A gateway prefix must not turn a reasoning model generic:
        // temperature + max_tokens is exactly what it rejects, and
        // effort None must still send its no-think level.
        for model in ["openai/gpt-5.4-mini", "models/openai/gpt-5.4-mini"] {
            let body = openai_chat_body(
                &ProviderKind::OpenAiByok, model, ReasoningEffort::None, "Go", msgs(), true,
            );
            assert_eq!(body["reasoning_effort"], "none", "{model}: {body}");
            assert!(body.get("temperature").is_none(), "{model}: {body}");
            assert!(body.get("max_tokens").is_none(), "{model}: {body}");
            assert!(body.get("max_completion_tokens").is_some(), "{model}: {body}");
        }
        // o-series behind a prefix floors None at low, like the bare id.
        let body = openai_chat_body(
            &ProviderKind::OpenAiByok, "openai/o3-mini", ReasoningEffort::None, "Go", msgs(), true,
        );
        assert_eq!(body["reasoning_effort"], "low", "{body}");
        // VL as a leading token is the same vision model: Super VL
        // controls and the screenshot gate must agree.
        for model in ["nvidia/vl-nemotron-120b", "nvidia/nemotron_vl_120b"] {
            let body = openai_chat_body(
                &ProviderKind::NvidiaByok, model, ReasoningEffort::None, "Go", msgs(), true,
            );
            assert_eq!(body["reasoning_effort"], "none", "{model}: {body}");
            assert!(body.get("reasoning_budget").is_none(), "{model}: {body}");
            assert!(model_accepts_images(&ProviderKind::NvidiaByok, model), "{model}");
        }
        // "super" inside another word is not the Super VL family.
        let body = openai_chat_body(
            &ProviderKind::NvidiaByok, "nvidia/supernova-70b", ReasoningEffort::None, "Go", msgs(), true,
        );
        assert!(body.get("chat_template_kwargs").is_some(),
            "unknown NVIDIA id keeps both guards: {body}");
    }

    #[test]
    fn overload_status_and_stream_code_boundaries_are_exact() {
        assert!(retryable_overload_status(408, None), "request timeout is retryable");
        assert!(retryable_overload_status(425, None), "too early is retryable");
        assert!(!retryable_overload_status(400, None));
        // A code-shaped substring inside a longer number, or a
        // context-capacity refusal, is not overload: retrying the
        // identical body cannot clear either.
        assert!(!is_retryable_stream_error(
            &anyhow!("{STREAM_ERROR_MARKER}: model build 4290 is invalid")
        ));
        assert!(!is_retryable_stream_error(
            &anyhow!("{STREAM_ERROR_MARKER}: context capacity exceeded for this prompt")
        ));
        assert!(is_retryable_stream_error(
            &anyhow!("{STREAM_ERROR_MARKER}: 503 overloaded")
        ));
    }

    #[tokio::test]
    async fn finish_reason_is_terminal_even_without_done() {
        // A gateway that omits [DONE] (or a proxy holding the
        // connection open after the finish chunk) pinned the
        // completed reply until the wall deadline, then the
        // deadline path resent the whole turn. finish_reason is
        // the protocol's terminal marker, like [DONE].
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await;
            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let r = tokio::time::timeout(
            Duration::from_secs(2),
            WarmByokClient::new().send_turn(
                None,
                &ProviderKind::NvidiaByok,
                &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None),
                None,
            ),
        )
        .await
        .expect("completed reply waited for EOF after finish_reason")
        .unwrap();
        assert_eq!(r.raw_text, "ok");

        // Bare vs prefixed spelling of the same generic Nemotron
        // id must carry identical thinking controls: the bare id
        // fell into the foreign-model branch and sent both control
        // families while the prefixed id sent Lightning's only.
        let msgs = || vec![json!({ "role": "user", "content": "Go" })];
        for effort in ReasoningEffort::ALL {
            let bare = openai_chat_body(
                &ProviderKind::OpenAiByok, "nemotron-3.5-30b-a3b", effort, "Go", msgs(), true,
            );
            let prefixed = openai_chat_body(
                &ProviderKind::OpenAiByok, "nvidia/nemotron-3.5-30b-a3b", effort, "Go", msgs(), true,
            );
            for key in ["reasoning_effort", "reasoning_budget", "chat_template_kwargs"] {
                assert_eq!(bare.get(key), prefixed.get(key), "{effort:?} {key}: {bare} vs {prefixed}");
            }
        }
        // Provider-echoed error text is scrubbed for credential
        // SHAPES too, not only the exact key we sent: a gateway
        // echoing another credential leaked it verbatim.
        let clean = redact_secret(
            "upstream said api_key=other-secret-123456 and Bearer bearer-secret-123456",
            "nvapi-our-own-key-123456",
        );
        assert!(!clean.contains("other-secret-123456"), "{clean}");
        assert!(!clean.contains("bearer-secret-123456"), "{clean}");
    }

    #[tokio::test]
    async fn done_is_terminal_even_when_gateway_holds_stream_open() {
        // [DONE] is the reply's end, not a hint: a proxy that holds
        // the connection open (or drip-feeds trailing junk) after it
        // must not pin the completed turn until the wall deadline.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let _ = sock.read(&mut buf).await;
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n",
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let r = tokio::time::timeout(
            Duration::from_secs(2),
            WarmByokClient::new().send_turn(
                None,
                &ProviderKind::NvidiaByok,
                &nvidia_cfg(base),
                &nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None),
                None,
            ),
        )
        .await
        .expect("completed reply waited for EOF after [DONE]")
        .unwrap();
        assert_eq!(r.raw_text, "ok");
    }

    #[test]
    fn one_answer_channel_wins_content_and_tool_mirrors_never_double() {
        // Gateways mirror the same answer into delta.content AND
        // tool_calls[].function.arguments; concatenating both doubled
        // the reply (and every action in it). The first answer
        // channel wins, matching non-stream extraction precedence.
        let mut state = SseState::new("");
        let mut emitted = false;
        for line in [
            "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\",\"tool_calls\":[{\"function\":{\"arguments\":\"{\\\"done\\\":\\\"ok\\\"}\"}}]}}]}",
            "data: {\"choices\":[{\"delta\":{\"content\":\"\\\"ok\\\"}\",\"tool_calls\":[{\"function\":{\"arguments\":\"extra\"}}]},\"finish_reason\":\"stop\"}]}",
            "data: [DONE]",
        ] {
            state.handle_line(line, SseVendor::OpenAi, &mut emitted, None).unwrap();
        }
        let (text, _, _) = state.finish(SseVendor::OpenAi, &mut emitted, None).unwrap();
        assert_eq!(text, "{\"done\":\"ok\"}");

        // Tool-first: fragments keep flowing, a later content mirror
        // of the same answer is not appended.
        let mut state = SseState::new("");
        let mut emitted = false;
        for line in [
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"{\\\"done\\\":\"}}]}}]}",
            "data: {\"choices\":[{\"delta\":{\"content\":\"{\\\"done\\\":\\\"ok\\\"}\",\"tool_calls\":[{\"function\":{\"arguments\":\"\\\"ok\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}",
            "data: [DONE]",
        ] {
            state.handle_line(line, SseVendor::OpenAi, &mut emitted, None).unwrap();
        }
        let (text, _, _) = state.finish(SseVendor::OpenAi, &mut emitted, None).unwrap();
        assert_eq!(text, "{\"done\":\"ok\"}");

        // Gemini text + functionCall in one candidate is one answer.
        let mut state = SseState::new("");
        let mut emitted = false;
        state.handle_line(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"{\\\"done\\\":\\\"ok\\\"}\"},{\"functionCall\":{\"args\":{\"done\":\"ok\"}}}]},\"finishReason\":\"STOP\"}]}",
            SseVendor::Gemini, &mut emitted, None,
        ).unwrap();
        let (text, _, _) = state.finish(SseVendor::Gemini, &mut emitted, None).unwrap();
        assert_eq!(text, "{\"done\":\"ok\"}");
    }

    #[tokio::test]
    async fn context_length_rejection_drops_poisoned_history_and_retries_once() {
        // History is capped, but history + a large screen prompt can
        // still exceed a small-context NIM model. The stored history
        // then poisons every later turn identically: the rejection
        // must drop it and resend once, not fail the task forever.
        let context_err = r#"{"error":{"message":"This model maximum context length is 8192 tokens; the prompt exceeds the context window.","code":"context_length_exceeded"}}"#.to_string();
        let (base, srv) = spawn_status_mock_http(vec![
            ("200 OK", "", OK_SSE.to_string()),
            ("400 Bad Request", "", context_err),
            ("200 OK", "", OK_SSE.to_string()),
        ]).await;
        let client = WarmByokClient::new();
        let cfg = nvidia_cfg(base);
        let mut first = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        first.prompt = "USER GOAL: first unique goal\n\nCURRENT SCREEN UIA DOM:\n[item] Chat".into();
        client.send_turn(None, &ProviderKind::NvidiaByok, &cfg, &first, None).await.unwrap();
        let mut second = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        second.new_session = false;
        second.prompt = "USER GOAL: second goal\n\nCURRENT SCREEN UIA DOM:\n[item] Chat".into();
        let r = client.send_turn(None, &ProviderKind::NvidiaByok, &cfg, &second, None).await.unwrap();
        assert_eq!(r.raw_text, "{\"done\":\"ok\"}");
        let reqs = srv.await.unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(reqs[1].contains("first unique goal"), "history rides turn 2: {}", reqs[1]);
        assert!(!reqs[2].contains("first unique goal"), "retry must drop history: {}", reqs[2]);
        let note = client.take_handover(None).unwrap_or_default();
        assert!(note.to_ascii_lowercase().contains("context"), "handover must name the drop: {note}");
    }

    #[tokio::test]
    async fn endpoint_or_key_change_never_inherits_session_history() {
        // Same account+kind+model+system, new gateway (or new key at
        // the same gateway): the stored conversation was spoken to
        // the old endpoint/credential and must not be replayed to
        // the new one.
        let (base_a, srv_a) = spawn_mock_http(vec![
            ("text/event-stream", OK_SSE.to_string()),
        ]).await;
        let (base_b, srv_b) = spawn_mock_http(vec![
            ("text/event-stream", OK_SSE.to_string()),
            ("text/event-stream", OK_SSE.to_string()),
        ]).await;
        let client = WarmByokClient::new();
        let mut first = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        first.prompt = "USER GOAL: private first goal\n\nCURRENT SCREEN UIA DOM:\n[item] Chat".into();
        client.send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base_a), &first, None)
            .await.unwrap();
        srv_a.await.unwrap();
        let mut second = nvidia_turn("nvidia/nemotron-3.5-super-vl-120b-a12b", ReasoningEffort::None);
        second.new_session = false;
        client.send_turn(None, &ProviderKind::NvidiaByok, &nvidia_cfg(base_b.clone()), &second, None)
            .await.unwrap();
        // Key rotation at the same gateway is a new credential too.
        let mut rotated = nvidia_cfg(base_b);
        rotated.nvidia_api_key = "nvapi-rotated".into();
        client.send_turn(None, &ProviderKind::NvidiaByok, &rotated, &second, None)
            .await.unwrap();
        let reqs_b = srv_b.await.unwrap();
        for req in &reqs_b {
            assert!(!req.contains("private first goal"), "history leaked across endpoint/key: {req}");
            let messages = body_of(req)["messages"].as_array().unwrap().clone();
            assert_eq!(messages.len(), 2, "system + user only: {messages:?}");
        }
        let note = client.take_handover(None).unwrap_or_default();
        assert!(!note.is_empty(), "history drop must be named, not silent");
    }

    #[test]
    fn redact_secret_covers_json_escaped_echo() {
        // A gateway echoing the key inside a JSON string escapes it;
        // the raw/percent spellings alone left that echo readable.
        let key = "sk-test\"slash/key-123456";
        let echoed = format!(r#"{{"error":"bad key sk-test\"slash\/key-123456 end"}}"#);
        let clean = redact_secret(&echoed, key);
        assert!(!clean.contains("slash"), "{clean}");
        assert!(clean.contains("[REDACTED]"), "{clean}");
    }
}
