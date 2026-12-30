use chrono::{DateTime, Utc};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::sync::Arc;
use tokio::sync::broadcast;
use uuid::Uuid;

/// Additive versioned schema counter for `RunTrace` (legacy V2/V3 JSON traces default to 1).
pub const TRACE_SCHEMA_VERSION: u32 = 2;
/// Hard per-run retention cap so long multi-hour sessions keep O(1) memory & fast flushes (#63).
pub const MAX_EVENTS_PER_RUN: usize = 600;
const MAX_ATTEMPTS_PER_RUN: usize = 200;
const MAX_IMAGE_TELEMETRY_PER_RUN: usize = 200;

fn default_schema_version() -> u32 {
    1
}

/// Stable FNV-1a 64-bit hash used to deduplicate and identify images within a run without storing pixels.
pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Correlation IDs tying together speech, planning, action dispatch, and target generations (D4.0).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrelationIds {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utterance_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub intent_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_generation: Option<u64>,
}

/// Provenance of any visual frame captured or sent to a model provider (D4.0).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageSourceKind {
    ExplicitScreenshot,
    AutoVisualVerify,
    AutoCanvasFrame,
    MissingVisualCheck,
    DirtyCrop,
    LensCrop,
    Snippet,
}

/// Detailed accounting for every image captured or handed to a provider — never stores raw pixels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageTelemetry {
    pub source: ImageSourceKind,
    pub step: usize,
    pub width: u32,
    pub height: u32,
    pub encoded_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_bytes: Option<u64>,
    pub hash_fnv64: u64,
    pub encode_ms: u64,
    pub provider_delivered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monotonic_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    #[default]
    InProgress,
    Completed,
    Cancelled,
    TimedOut,
    Blocked,
    Failed,
    Unknown,
    Incomplete,
}

/// Separate per-utterance / per-attempt critical-path timing span (D4.0).
/// Every setter preserves the earliest monotonic timestamp (`record_earliest`) so retries or
/// later steps never overwrite the true first dispatch or observation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptSpan {
    pub attempt_id: u64,
    #[serde(default)]
    pub correlation: CorrelationIds,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_cue_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_voiced_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder_start_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decoder_end_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_emitted_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usable_intent_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_received_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_cached: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planner_request_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_ms: Option<u64>,
    #[serde(default)]
    pub thinking_chars: usize,
    #[serde(default)]
    pub thinking_stall: bool,
    #[serde(default)]
    pub speculative_prefetches: usize,
    #[serde(default)]
    pub local_reflex_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_token_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_complete_action_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_decision_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_input_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_effect_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_ms: Option<u64>,
    #[serde(default)]
    pub outcome: AttemptOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl AttemptSpan {
    pub fn record_earliest(slot: &mut Option<u64>, ms: u64) {
        match slot {
            Some(prev) => *prev = (*prev).min(ms),
            None => *slot = Some(ms),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationState {
    #[default]
    Executed,
    Checking,
    Verified,
    Blocked,
    Uncertain,
}

impl VerificationState {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Executed => "executed",
            Self::Checking => "checking",
            Self::Verified => "verified",
            Self::Blocked => "blocked",
            Self::Uncertain => "uncertain",
        }
    }
}

/// Structured milestone latencies and execution counters tracked on every run and Arena replay.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunMetrics {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_onset_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_intent_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_transcript_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_output_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_valid_command_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_dispatch_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_effect_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_ack_ms: Option<u64>,
    #[serde(default)]
    pub model_calls: usize,
    #[serde(default)]
    pub local_actions: usize,
    #[serde(default)]
    pub streamed_actions: usize,
    #[serde(default)]
    pub screenshot_bytes: u64,
    /// Actual number of images delivered to a model provider (including auto verify/canvas/SoM/Lens frames).
    #[serde(default)]
    pub provider_images_count: usize,
    /// Encoded base64 bytes of all images actually handed to a model provider.
    #[serde(default)]
    pub provider_image_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readiness_cached: Option<bool>,
    #[serde(default)]
    pub full_uia_count: usize,
    #[serde(default)]
    pub targeted_uia_count: usize,
    #[serde(default)]
    pub local_cv_checks: usize,
    #[serde(default)]
    pub queue_depth_max: usize,
    #[serde(default)]
    pub dropped_audio_frames: usize,
    #[serde(default)]
    pub observation_wait_ms: u64,
    #[serde(default)]
    pub stale_rejected: usize,
    #[serde(default)]
    pub duplicate_rejected: usize,
    #[serde(default)]
    pub started_before_speech_end: bool,
    #[serde(default)]
    pub verification_state: VerificationState,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_telemetry: Vec<ImageTelemetry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempts: Vec<AttemptSpan>,
}

impl RunMetrics {
    pub fn record_earliest_dispatch(&mut self, ms: u64) {
        AttemptSpan::record_earliest(&mut self.first_dispatch_ms, ms);
    }

    pub fn record_earliest_effect(&mut self, ms: u64) {
        AttemptSpan::record_earliest(&mut self.first_effect_ms, ms);
    }

    /// Count frames in assembled provider requests, never just a local capture.
    /// This metric is not a transport or server acknowledgment.
    pub fn mark_image_requested(&mut self, hash: u64) {
        if let Some(image) = self.image_telemetry.iter_mut().rev()
            .find(|i| i.hash_fnv64 == hash && !i.provider_delivered)
        {
            image.provider_delivered = true;
            image.request_bytes = Some(image.encoded_bytes);
            self.provider_images_count += 1;
            self.provider_image_bytes = self.provider_image_bytes.saturating_add(image.encoded_bytes);
        }
    }

    pub fn record_image(&mut self, entry: ImageTelemetry) {
        self.screenshot_bytes = self.screenshot_bytes.saturating_add(entry.encoded_bytes);
        if entry.provider_delivered {
            self.provider_images_count += 1;
            self.provider_image_bytes = self
                .provider_image_bytes
                .saturating_add(entry.request_bytes.unwrap_or(entry.encoded_bytes));
        }
        self.image_telemetry.push(entry);
    }

    pub fn has_any_timing(&self) -> bool {
        self.readiness_ms.is_some()
            || self.first_dispatch_ms.is_some()
            || self.first_effect_ms.is_some()
            || self.execution_ms.is_some()
            || self.verification_ms.is_some()
            || self.cancel_ack_ms.is_some()
            || self.model_calls > 0
            || self.local_actions > 0
            || self.streamed_actions > 0
            || self.provider_images_count > 0
    }
}

/// Summary percentiles computed across repeated Dive Arena benchmark trials.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub count: usize,
    pub min_ms: u64,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub max_ms: u64,
}

impl LatencyStats {
    pub fn from_samples(samples: &[u64]) -> Option<Self> {
        if samples.is_empty() {
            return None;
        }
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let n = sorted.len();
        let at_pct = |num: usize, den: usize| -> u64 {
            let idx = ((n * num).div_ceil(den)).saturating_sub(1).min(n - 1);
            sorted[idx]
        };
        Some(Self {
            count: n,
            min_ms: sorted[0],
            p50_ms: at_pct(50, 100),
            p95_ms: at_pct(95, 100),
            max_ms: sorted[n - 1],
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TraceEventKind {
    RunStarted,
    ContextHandoff,
    ReadinessCheck,
    LocalDecision,
    UserUtterance,
    WordSteer,
    DomChangeSteer,
    DomSnapshot,
    ModelThought,
    StreamAction,
    ToolCall,
    ToolResult,
    Verification,
    LensSelection,
    StatusUpdate,
    Error,
    RunCompleted,
    RunCancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    pub id: String,
    pub step: usize,
    pub kind: TraceEventKind,
    pub title: String,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_args: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monotonic_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correlation: Option<CorrelationIds>,
    pub timestamp: DateTime<Utc>,
}

impl TraceEvent {
    pub fn new(step: usize, kind: TraceEventKind, title: impl Into<String>, content: impl Into<String>) -> Self {
        // Redact at construction: titles/content echo goals, typed
        // payloads and URLs, and every sink (memory, broadcast,
        // latest-trace.md) reads from here — scrubbing one sink
        // would leave the others holding the credential.
        Self {
            id: Uuid::new_v4().to_string(),
            step,
            kind,
            title: crate::redact::redact_secrets(&title.into()),
            content: crate::redact::redact_secrets(&content.into()),
            tool_name: None,
            tool_args: None,
            duration_ms: None,
            monotonic_ms: None,
            correlation: None,
            timestamp: Utc::now(),
        }
    }

    pub fn with_duration(mut self, ms: u64) -> Self {
        self.duration_ms = Some(ms);
        self
    }

    pub fn with_monotonic_ms(mut self, ms: u64) -> Self {
        self.monotonic_ms = Some(ms);
        self
    }

    pub fn with_correlation(mut self, corr: CorrelationIds) -> Self {
        self.correlation = Some(corr);
        self
    }

    pub fn with_tool(mut self, name: impl Into<String>, args: serde_json::Value) -> Self {
        self.tool_name = Some(name.into());
        self.tool_args = Some(crate::redact::redact_tool_args(&args));
        self
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::with_capacity(self.title.len() + self.content.len() + 128);
        self.write_markdown(&mut out);
        out
    }

    /// Same bytes as `to_markdown`, written into a reused buffer.
    pub fn write_markdown(&self, out: &mut String) {
        let _ = write!(
            out,
            "### [Step {}] {} ({:?})\n- Time: `{}`\n",
            self.step,
            self.title,
            self.kind,
            self.timestamp.format("%H:%M:%S%.3f")
        );
        if let Some(ms) = self.duration_ms {
            let _ = write!(out, "- Duration: `{ms} ms`\n");
        }
        if let Some(tool) = &self.tool_name {
            let _ = write!(out, "- Tool: `{tool}`\n");
        }
        if let Some(args) = &self.tool_args {
            out.push_str("```json\n");
            out.push_str(&serde_json::to_string_pretty(args).unwrap_or_default());
            out.push_str("\n```\n");
        }
        let content = self.content.trim();
        if !content.is_empty() {
            out.push('\n');
            out.push_str(content);
            out.push('\n');
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTrace {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub run_id: String,
    pub goal: String,
    pub provider: String,
    pub model: String,
    pub reasoning_effort: String,
    pub started_at: DateTime<Utc>,
    pub finished_at: Option<DateTime<Utc>>,
    pub total_ms: Option<u64>,
    pub success: Option<bool>,
    pub summary: Option<String>,
    #[serde(default)]
    pub metrics: RunMetrics,
    #[serde(default)]
    pub dropped_events: usize,
    pub events: Vec<TraceEvent>,
}

impl RunTrace {
    pub fn new(
        goal: impl Into<String>,
        provider: impl Into<String>,
        model: impl Into<String>,
        reasoning_effort: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: TRACE_SCHEMA_VERSION,
            run_id: Uuid::new_v4().to_string(),
            goal: crate::redact::redact_secrets(&goal.into()),
            provider: provider.into(),
            model: model.into(),
            reasoning_effort: reasoning_effort.into(),
            started_at: Utc::now(),
            finished_at: None,
            total_ms: None,
            success: None,
            summary: None,
            metrics: RunMetrics::default(),
            dropped_events: 0,
            events: Vec::new(),
        }
    }

    pub fn header_markdown(&self) -> String {
        let mut out = String::with_capacity(self.goal.len() + 384);
        self.write_header_markdown(&mut out);
        out
    }

    /// Same bytes as `header_markdown`, written into a reused buffer.
    pub fn write_header_markdown(&self, out: &mut String) {
        let _ = write!(
            out,
            "# BUA Dive Run Trace\n\n- **Run ID**: `{}`\n- **Goal**: {}\n- **Model**: `{} / {} ({})`\n- **Started**: `{}`\n",
            self.run_id,
            self.goal,
            self.provider,
            self.model,
            self.reasoning_effort,
            self.started_at.to_rfc3339()
        );
        if let Some(ms) = self.total_ms {
            let _ = write!(out, "- **Total Duration**: `{ms} ms`\n");
        }
        if let Some(ok) = self.success {
            let _ = write!(out, "- **Outcome**: {}\n", if ok { "SUCCESS" } else { "FAILED" });
        }
        if let Some(summary) = &self.summary {
            let _ = write!(out, "- **Summary**: {summary}\n");
        }
        if self.dropped_events > 0 {
            let _ = write!(out, "- **Compacted Older Events**: `{}`\n", self.dropped_events);
        }
        if self.metrics.has_any_timing() {
            let m = &self.metrics;
            let mut parts = Vec::new();
            if let Some(v) = m.readiness_ms { parts.push(format!("readiness={}ms", v)); }
            if let Some(v) = m.first_output_ms { parts.push(format!("first_output={}ms", v)); }
            if let Some(v) = m.first_valid_command_ms { parts.push(format!("first_cmd={}ms", v)); }
            if let Some(v) = m.first_dispatch_ms { parts.push(format!("first_dispatch={}ms", v)); }
            if let Some(v) = m.first_effect_ms { parts.push(format!("first_effect={}ms", v)); }
            if let Some(v) = m.execution_ms { parts.push(format!("exec={}ms", v)); }
            if let Some(v) = m.verification_ms { parts.push(format!("verify={}ms", v)); }
            if let Some(v) = m.cancel_ack_ms { parts.push(format!("cancel_ack={}ms", v)); }
            parts.push(format!("calls={}", m.model_calls));
            if m.local_actions > 0 { parts.push(format!("local={}", m.local_actions)); }
            if m.streamed_actions > 0 { parts.push(format!("streamed={}", m.streamed_actions)); }
            if m.provider_images_count > 0 {
                parts.push(format!("provider_imgs={}({}B)", m.provider_images_count, m.provider_image_bytes));
            } else if m.screenshot_bytes > 0 {
                parts.push(format!("screenshots={}B", m.screenshot_bytes));
            }
            if m.full_uia_count > 0 || m.targeted_uia_count > 0 {
                parts.push(format!("uia={}/{}", m.full_uia_count, m.targeted_uia_count));
            }
            if m.local_cv_checks > 0 { parts.push(format!("cv={}", m.local_cv_checks)); }
            if m.started_before_speech_end { parts.push("pre_speech_end=true".into()); }
            parts.push(format!("state={}", m.verification_state.label()));
            let _ = write!(out, "- **Metrics**: `{}`\n", parts.join(" | "));
        }
        out.push_str("\n---\n\n");
    }

    pub fn to_markdown(&self) -> String {
        let cap = self
            .events
            .iter()
            .fold(self.goal.len() + 384, |acc, ev| {
                acc.saturating_add(ev.title.len() + ev.content.len() + 160)
            });
        let mut out = String::with_capacity(cap);
        self.write_markdown(&mut out);
        out
    }

    /// Same bytes as `to_markdown`, written into a reused buffer.
    pub fn write_markdown(&self, out: &mut String) {
        self.write_header_markdown(out);
        for ev in &self.events {
            ev.write_markdown(out);
            out.push('\n');
        }
    }

    pub fn to_json_pretty(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".to_string())
    }
}

/// Runs plus a per-run version stamp. Every mutating `TraceStore` method
/// bumps the touched run's version, so a UI sync can reuse its previous
/// clone of every unchanged run instead of deep-cloning all of them.
#[derive(Default)]
struct TraceInner {
    runs: Vec<RunTrace>,
    versions: Vec<u64>,
    next_version: u64,
}

impl TraceInner {
    fn find_rev(&self, run_id: &str) -> Option<usize> {
        self.runs.iter().rposition(|r| r.run_id == run_id)
    }

    fn bump(&mut self, idx: usize) {
        self.next_version += 1;
        self.versions[idx] = self.next_version;
    }

    fn fresh_version(&mut self) -> u64 {
        self.next_version += 1;
        self.next_version
    }
}

/// Cached append handle for `latest-trace.md`: the path is resolved once,
/// the directory created and the file opened once (retried only after an
/// I/O error drops the handle), and each event is rendered into a reused
/// scratch buffer and flushed through a `BufWriter` as one batched write.
/// Flushing per event keeps the file as fresh as the old
/// open-append-close-per-event writer.
struct TraceFileWriter {
    path: std::path::PathBuf,
    file: Option<std::io::BufWriter<std::fs::File>>,
    scratch: String,
}

impl TraceFileWriter {
    #[cfg(not(test))]
    fn new() -> Self {
        let log_dir = crate::AppConfig::config_path()
            .parent()
            .map(|p| p.join("logs"))
            .unwrap_or_else(|| std::env::temp_dir().join("buadive-logs"));
        Self::with_path(log_dir.join("latest-trace.md"))
    }

    fn with_path(path: std::path::PathBuf) -> Self {
        Self { path, file: None, scratch: String::new() }
    }

    fn ensure_open(&mut self) -> bool {
        if self.file.is_some() {
            return true;
        }
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match std::fs::OpenOptions::new().create(true).append(true).open(&self.path) {
            Ok(f) => {
                self.file = Some(std::io::BufWriter::with_capacity(16 * 1024, f));
                true
            }
            Err(_) => false,
        }
    }

    /// Append one event (with the run header first when `header` is set).
    fn append_event(&mut self, header: Option<&str>, event: &TraceEvent) {
        self.scratch.clear();
        if let Some(header) = header {
            self.scratch.push_str(header);
        }
        event.write_markdown(&mut self.scratch);
        self.scratch.push('\n');
        self.flush_scratch(false);
    }

    /// Replace the file with the finished run's full markdown.
    fn overwrite_run(&mut self, run: &RunTrace) {
        self.scratch.clear();
        run.write_markdown(&mut self.scratch);
        self.flush_scratch(true);
    }

    fn flush_scratch(&mut self, truncate: bool) {
        use std::io::{Seek, SeekFrom, Write};
        if !self.ensure_open() {
            return;
        }
        // Take the scratch so its capacity survives for the next event
        // while the file handle is borrowed.
        let scratch = std::mem::take(&mut self.scratch);
        let file = self.file.as_mut().expect("ensure_open");
        let result = (|| -> std::io::Result<()> {
            if truncate {
                file.flush()?;
                file.seek(SeekFrom::Start(0))?;
                file.get_mut().set_len(0)?;
            }
            file.write_all(scratch.as_bytes())?;
            file.flush()
        })();
        self.scratch = scratch;
        if result.is_err() {
            // Drop the broken handle; the next event reopens (and
            // recreates the directory) exactly like the old writer.
            self.file = None;
        }
    }
}

fn redact_event(event: &mut TraceEvent) {
    event.title = crate::redact::redact_secrets(&event.title);
    event.content = crate::redact::redact_secrets(&event.content);
    if let Some(args) = &mut event.tool_args {
        *args = crate::redact::redact_tool_args(args);
    }
}

#[derive(Clone)]
pub struct TraceStore {
    inner: Arc<RwLock<TraceInner>>,
    tx: broadcast::Sender<(String, TraceEvent)>,
    #[cfg(not(test))]
    writer: Arc<parking_lot::Mutex<TraceFileWriter>>,
}

impl Default for TraceStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TraceStore {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(512);
        Self {
            inner: Arc::new(RwLock::new(TraceInner::default())),
            tx,
            #[cfg(not(test))]
            writer: Arc::new(parking_lot::Mutex::new(TraceFileWriter::new())),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<(String, TraceEvent)> {
        self.tx.subscribe()
    }

    pub fn start_run(&self, mut trace: RunTrace) -> String {
        // Store entry is the choke point: a trace built by direct
        // field writes or deserialized from a legacy file must not
        // carry credentials into memory, broadcast, or disk either.
        trace.goal = crate::redact::redact_secrets(&trace.goal);
        if let Some(summary) = &mut trace.summary {
            *summary = crate::redact::redact_secrets(summary);
        }
        for event in &mut trace.events {
            redact_event(event);
        }
        let id = trace.run_id.clone();
        let mut guard = self.inner.write();
        let version = guard.fresh_version();
        guard.runs.push(trace);
        guard.versions.push(version);
        if guard.runs.len() > 50 {
            let drain = guard.runs.len() - 50;
            guard.runs.drain(0..drain);
            guard.versions.drain(0..drain);
        }
        id
    }

    /// Resume the active continuous session trace (even after Stop/Cancel or model switches),
    /// accumulating active work time while keeping all prior steps in one single conversation.
    pub fn resume(&self, id: &str, goal: &str) -> Option<usize> {
        let mut guard = self.inner.write();
        let idx = guard.runs.len().checked_sub(1).filter(|&i| guard.runs[i].run_id == id)?;
        let run = &mut guard.runs[idx];
        run.finished_at = None;
        run.success = None;
        run.summary = None;
        run.goal = crate::redact::redact_secrets(goal);
        let next_step = run.events.last().map_or(0, |e| e.step + 1);
        guard.bump(idx);
        Some(next_step)
    }

    pub fn update_model_info(&self, id: &str, provider: &str, model: &str, effort: &str) {
        let mut guard = self.inner.write();
        if let Some(idx) = guard.find_rev(id) {
            let run = &mut guard.runs[idx];
            run.provider = provider.to_string();
            run.model = model.to_string();
            run.reasoning_effort = effort.to_string();
            guard.bump(idx);
        }
    }

    pub fn push_event(&self, run_id: &str, mut event: TraceEvent) {
        redact_event(&mut event);
        let header_if_new: Option<String> = {
            let mut guard = self.inner.write();
            if let Some(idx) = guard.find_rev(run_id) {
                let run = &mut guard.runs[idx];
                let is_first = run.events.is_empty() && run.dropped_events == 0;
                run.events.push(event.clone());
                if run.events.len() > MAX_EVENTS_PER_RUN {
                    let overflow = run.events.len() - MAX_EVENTS_PER_RUN;
                    run.events.drain(0..overflow);
                    run.dropped_events += overflow;
                }
                let header = if is_first { Some(run.header_markdown()) } else { None };
                guard.bump(idx);
                header
            } else {
                None
            }
        };
        // Broadcast and flush strictly OUTSIDE `inner.write()` using O(1) append-only writes (#63)!
        let _ = self.tx.send((run_id.to_string(), event.clone()));
        #[cfg(not(test))]
        self.writer.lock().append_event(header_if_new.as_deref(), &event);
        #[cfg(test)]
        let _ = header_if_new;
    }

    pub fn update_goal(&self, run_id: &str, goal: impl Into<String>) {
        let mut guard = self.inner.write();
        if let Some(idx) = guard.find_rev(run_id) {
            guard.runs[idx].goal = crate::redact::redact_secrets(&goal.into());
            guard.bump(idx);
        }
    }

    pub fn update_metrics(&self, run_id: &str, update: impl FnOnce(&mut RunMetrics)) {
        let mut guard = self.inner.write();
        if let Some(idx) = guard.find_rev(run_id) {
            update(&mut guard.runs[idx].metrics);
            guard.bump(idx);
        }
    }

    pub fn start_attempt(&self, run_id: &str, correlation: CorrelationIds) -> u64 {
        let mut guard = self.inner.write();
        let Some(idx) = guard.find_rev(run_id) else {
            return 0;
        };
        let run = &mut guard.runs[idx];
        let next_id = run.metrics.attempts.last().map_or(1, |a| a.attempt_id + 1);
        run.metrics.attempts.push(AttemptSpan {
            attempt_id: next_id,
            correlation,
            outcome: AttemptOutcome::InProgress,
            ..Default::default()
        });
        if run.metrics.attempts.len() > MAX_ATTEMPTS_PER_RUN {
            let drop_n = run.metrics.attempts.len() - MAX_ATTEMPTS_PER_RUN;
            run.metrics.attempts.drain(0..drop_n);
        }
        guard.bump(idx);
        next_id
    }

    pub fn update_attempt(
        &self,
        run_id: &str,
        attempt_id: u64,
        update: impl FnOnce(&mut AttemptSpan),
    ) {
        let mut guard = self.inner.write();
        if let Some(idx) = guard.find_rev(run_id) {
            if let Some(span) = guard.runs[idx]
                .metrics
                .attempts
                .iter_mut()
                .rev()
                .find(|a| a.attempt_id == attempt_id)
            {
                update(span);
                guard.bump(idx);
            }
        }
    }

    pub fn finish_attempt(
        &self,
        run_id: &str,
        attempt_id: u64,
        outcome: AttemptOutcome,
        completed_ms: u64,
        note: Option<String>,
    ) {
        self.update_attempt(run_id, attempt_id, |span| {
            if span.outcome == AttemptOutcome::InProgress {
                span.outcome = outcome;
                span.completed_ms = Some(completed_ms);
                if note.is_some() {
                    span.note = note;
                }
            }
        });
    }

    /// Marks any still-open attempt spans as `Incomplete` or `Cancelled` when a run stops early,
    /// guaranteeing every started attempt terminates explicitly (D4.0).
    pub fn close_open_attempts(&self, run_id: &str, outcome: AttemptOutcome, completed_ms: u64, note: &str) {
        let mut guard = self.inner.write();
        if let Some(idx) = guard.find_rev(run_id) {
            let mut changed = false;
            for span in &mut guard.runs[idx].metrics.attempts {
                if span.outcome == AttemptOutcome::InProgress {
                    span.outcome = outcome;
                    span.completed_ms = Some(completed_ms);
                    if span.note.is_none() && !note.is_empty() {
                        span.note = Some(note.to_string());
                    }
                    changed = true;
                }
            }
            if changed {
                guard.bump(idx);
            }
        }
    }

    pub fn record_image_telemetry(&self, run_id: &str, entry: ImageTelemetry) {
        self.update_metrics(run_id, |m| {
            m.record_image(entry);
            if m.image_telemetry.len() > MAX_IMAGE_TELEMETRY_PER_RUN {
                let drop_n = m.image_telemetry.len() - MAX_IMAGE_TELEMETRY_PER_RUN;
                m.image_telemetry.drain(0..drop_n);
            }
        });
    }

    pub fn finish_run(&self, run_id: &str, success: bool, summary: impl Into<String>) {
        // Snapshot the run under the write lock and render markdown strictly OUTSIDE the lock (#63)!
        let snapshot = {
            let mut guard = self.inner.write();
            if let Some(idx) = guard.find_rev(run_id) {
                let run = &mut guard.runs[idx];
                let now = Utc::now();
                run.finished_at = Some(now);
                let start = run.events.iter().rev().find(|e| e.kind == TraceEventKind::RunStarted)
                    .map_or(run.started_at, |e| e.timestamp);
                run.total_ms = Some(run.total_ms.unwrap_or(0) + (now - start).num_milliseconds().max(0) as u64);
                run.success = Some(success);
                run.summary = Some(crate::redact::redact_secrets(&summary.into()));
                let snapshot = run.clone();
                guard.bump(idx);
                Some(snapshot)
            } else {
                None
            }
        };
        #[cfg(not(test))]
        if let Some(run) = snapshot {
            self.writer.lock().overwrite_run(&run);
        }
        #[cfg(test)]
        let _ = snapshot;
    }

    pub fn runs(&self) -> Vec<RunTrace> {
        self.inner.read().runs.clone()
    }

    /// Incremental UI sync: brings `dst` (the output of a previous sync,
    /// with its `seen_versions`) up to date, deep-cloning only runs whose
    /// version changed since then and reusing the existing clone of every
    /// unchanged run. New, drained, and reordered runs are reconciled by
    /// run id. A `dst`/`seen_versions` pair that did not come from a
    /// previous sync simply re-clones whatever does not match.
    pub fn sync_runs_into(&self, dst: &mut Vec<RunTrace>, seen_versions: &mut Vec<u64>) {
        let guard = self.inner.read();
        if dst.len() == guard.runs.len()
            && seen_versions.len() == dst.len()
            && seen_versions.as_slice() == guard.versions.as_slice()
            && dst.iter().zip(&guard.runs).all(|(d, s)| d.run_id == s.run_id)
        {
            return;
        }
        let mut old: Vec<Option<RunTrace>> = dst.drain(..).map(Some).collect();
        let old_versions = std::mem::take(seen_versions);
        dst.reserve(guard.runs.len().saturating_sub(dst.capacity()));
        for (run, &version) in guard.runs.iter().zip(&guard.versions) {
            let reuse = old.iter().enumerate().position(|(i, slot)| {
                old_versions.get(i) == Some(&version)
                    && slot.as_ref().is_some_and(|r| r.run_id == run.run_id)
            });
            match reuse {
                Some(i) => dst.push(old[i].take().expect("position found a run")),
                None => dst.push(run.clone()),
            }
        }
        seen_versions.extend_from_slice(&guard.versions);
    }

    pub fn latest_run(&self) -> Option<RunTrace> {
        self.inner.read().runs.last().cloned()
    }

    pub fn get_run(&self, run_id: &str) -> Option<RunTrace> {
        let guard = self.inner.read();
        guard.find_rev(run_id).map(|idx| guard.runs[idx].clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn four_phrases_share_one_trace_and_keep_their_steps() {
        let store = TraceStore::new();
        let id = store.start_run(RunTrace::new("open", "test", "model", "low"));
        for i in 0..4 {
            if i > 0 { assert_eq!(store.resume(&id, "next"), Some(i)); }
            store.push_event(&id, TraceEvent::new(i, TraceEventKind::RunStarted, "Command", ""));
            store.finish_run(&id, true, "done");
        }
        assert_eq!(store.runs().len(), 1);
        assert_eq!(store.latest_run().unwrap().events.len(), 4);
        store.start_run(RunTrace::new("new", "test", "model", "low"));
        assert!(store.resume(&id, "old").is_none());
    }

    #[test]
    fn trace_store_records_and_exports_markdown_and_json() {
        let store = TraceStore::new();
        let run_id = store.start_run(RunTrace::new(
            "Open YouTube and go to MrBeast",
            "antigravity",
            "gemini-helium-low",
            "low",
        ));
        store.push_event(
            &run_id,
            TraceEvent::new(1, TraceEventKind::ToolCall, "open_url", "Opening YouTube")
                .with_tool("open_url", serde_json::json!({"url": "https://www.youtube.com/@MrBeast/videos"}))
                .with_duration(42),
        );
        store.finish_run(&run_id, true, "Navigated to MrBeast videos");

        let run = store.get_run(&run_id).expect("run should exist");
        assert_eq!(run.events.len(), 1);
        assert_eq!(run.success, Some(true));
        let md = run.to_markdown();
        assert!(md.contains("Open YouTube and go to MrBeast"));
        assert!(md.contains("open_url"));
        assert!(md.contains("42 ms"));
        let json = run.to_json_pretty();
        assert!(json.contains("gemini-helium-low"));
    }

    #[test]
    fn traces_never_persist_goal_summary_or_tool_payload_secrets() {
        let store = TraceStore::new();
        let run_id = store.start_run(RunTrace::new(
            "login password=hunter2pw at https://user:pw2secret@example.com/?token=toksecret",
            "nvidia", "model", "none",
        ));
        store.push_event(&run_id, TraceEvent::new(1, TraceEventKind::ToolCall, "type_text", "typed password=hunter2pw")
            .with_tool("type_text", serde_json::json!({"text": "hunter2pw typed"})));
        store.finish_run(&run_id, true, "done token=toksecret");
        let run = store.get_run(&run_id).unwrap();
        let rendered = format!("{}{}", run.to_markdown(), run.to_json_pretty());
        for secret in ["hunter2pw", "pw2secret", "toksecret"] {
            assert!(!rendered.contains(secret), "{secret} in {rendered}");
        }
        assert!(rendered.contains("example.com"), "{rendered}");
    }

    #[test]
    fn metrics_and_percentile_stats_export_cleanly() {
        let store = TraceStore::new();
        let run_id = store.start_run(RunTrace::new("Open YouTube", "antigravity", "gemini-helium", "low"));
        store.update_metrics(&run_id, |m| {
            m.readiness_ms = Some(12);
            m.first_dispatch_ms = Some(64);
            m.execution_ms = Some(70);
            m.verification_ms = Some(28);
            m.local_actions = 1;
            m.started_before_speech_end = true;
            m.verification_state = VerificationState::Verified;
        });
        let run = store.get_run(&run_id).unwrap();
        let md = run.to_markdown();
        assert!(md.contains("readiness=12ms"));
        assert!(md.contains("first_dispatch=64ms"));
        assert!(md.contains("verify=28ms"));
        assert!(md.contains("pre_speech_end=true"));
        assert!(md.contains("state=verified"));

        let stats = LatencyStats::from_samples(&[90, 10, 40, 20, 50, 30, 80, 60, 70, 100]).unwrap();
        assert_eq!(stats.count, 10);
        assert_eq!(stats.min_ms, 10);
        assert_eq!(stats.p50_ms, 50);
        assert_eq!(stats.p95_ms, 100);
        assert_eq!(stats.max_ms, 100);
        assert!(LatencyStats::from_samples(&[]).is_none());
    }

    #[test]
    fn d40_spans_preserve_earliest_timestamps_count_all_images_and_read_legacy_json() {
        let store = TraceStore::new();
        let run_id = store.start_run(RunTrace::new("Scroll list", "antigravity", "gemini-helium", "low"));
        let a1 = store.start_attempt(
            &run_id,
            CorrelationIds {
                session_id: Some(1),
                utterance_id: Some(2),
                transcript_revision: Some(3),
                intent_generation: Some(1),
                ..Default::default()
            },
        );
        store.update_attempt(&run_id, a1, |s| {
            AttemptSpan::record_earliest(&mut s.native_input_ms, 140);
            AttemptSpan::record_earliest(&mut s.native_input_ms, 520);
            AttemptSpan::record_earliest(&mut s.first_effect_ms, 210);
            AttemptSpan::record_earliest(&mut s.first_effect_ms, 880);
        });
        store.record_image_telemetry(
            &run_id,
            ImageTelemetry {
                source: ImageSourceKind::AutoVisualVerify,
                step: 2,
                width: 640,
                height: 360,
                encoded_bytes: 14_000,
                request_bytes: Some(14_200),
                hash_fnv64: fnv1a_64(b"frame-a"),
                encode_ms: 19,
                provider_delivered: true,
                monotonic_ms: Some(250),
            },
        );
        // Stop while attempt is still in flight -> closes explicitly as Incomplete/Cancelled.
        store.close_open_attempts(&run_id, AttemptOutcome::Cancelled, 300, "stopped mid-action");

        let run = store.get_run(&run_id).unwrap();
        assert_eq!(run.schema_version, TRACE_SCHEMA_VERSION);
        assert_eq!(run.metrics.provider_images_count, 1);
        assert_eq!(run.metrics.provider_image_bytes, 14_200);
        assert_eq!(run.metrics.attempts.len(), 1);
        assert_eq!(run.metrics.attempts[0].native_input_ms, Some(140));
        assert_eq!(run.metrics.attempts[0].first_effect_ms, Some(210));
        assert_eq!(run.metrics.attempts[0].outcome, AttemptOutcome::Cancelled);

        // Legacy V3 JSON without schema_version or D4.0 fields must still deserialize cleanly!
        let legacy_json = r#"{
            "run_id": "legacy-1",
            "goal": "Open YouTube",
            "provider": "antigravity",
            "model": "gemini-helium",
            "reasoning_effort": "low",
            "started_at": "2026-12-28T00:00:00Z",
            "finished_at": null,
            "total_ms": null,
            "success": null,
            "summary": null,
            "metrics": {"model_calls": 1},
            "events": []
        }"#;
        let parsed: RunTrace = serde_json::from_str(legacy_json).expect("legacy trace must parse");
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.metrics.model_calls, 1);
        assert_eq!(parsed.metrics.provider_images_count, 0);
    }
}

#[test]
fn discarded_frames_do_not_count_as_requested() {
    let mut m = RunMetrics::default();
    let frame = ImageTelemetry {source: ImageSourceKind::ExplicitScreenshot, step:1,
        width:20,height:20, encoded_bytes:1234,request_bytes:None,hash_fnv64:17,
        encode_ms:5,provider_delivered:false,monotonic_ms:None};
    m.record_image(frame.clone());
    m.record_image(frame);
    assert_eq!(m.provider_images_count, 0);
    m.mark_image_requested(17);
    assert_eq!((m.provider_images_count,m.provider_image_bytes), (1,1234));
    assert!(!m.image_telemetry[0].provider_delivered);
    assert!(m.image_telemetry[1].provider_delivered);
}

#[test]
fn trace_store_caps_events_and_renders_linearly_for_1k_tool_results() {
    let store = TraceStore::new();
    let id = store.start_run(RunTrace::new("Stress test", "codex", "gpt-6-luna", "low"));
    let mut appended_bytes = 0usize;
    for i in 0..1000usize {
        let ev = TraceEvent::new(i, TraceEventKind::ToolResult, format!("Step {i}"), "ok")
            .with_tool("click", serde_json::json!({"id": format!("e{i}")}))
            .with_duration(12);
        appended_bytes += ev.to_markdown().len();
        store.push_event(&id, ev);
    }
    let run = store.get_run(&id).unwrap();
    assert_eq!(run.events.len(), MAX_EVENTS_PER_RUN);
    assert_eq!(run.dropped_events, 1000 - MAX_EVENTS_PER_RUN);
    // Append-only chunk bytes grow linearly O(N), never O(N^2)!
    assert!(appended_bytes < 512 * 1024, "unexpectedly huge linear trace: {appended_bytes}");
    assert!(run.to_markdown().contains("Compacted Older Events"));
}

#[test]
fn sync_runs_into_reuses_unchanged_runs_and_clones_only_changed() {
    let store = TraceStore::new();
    let a = store.start_run(RunTrace::new("a", "test", "model", "low"));
    let b = store.start_run(RunTrace::new("b", "test", "model", "low"));
    store.push_event(&a, TraceEvent::new(0, TraceEventKind::RunStarted, "A", ""));
    store.push_event(&b, TraceEvent::new(0, TraceEventKind::RunStarted, "B", ""));

    let (mut dst, mut seen) = (Vec::new(), Vec::new());
    store.sync_runs_into(&mut dst, &mut seen);
    assert_eq!(dst.len(), 2);
    let a_events_ptr = dst[0].events.as_ptr();
    let b_goal_ptr = dst[1].goal.as_ptr();

    // No change: fast path keeps the very same allocations.
    store.sync_runs_into(&mut dst, &mut seen);
    assert_eq!(dst[0].events.as_ptr(), a_events_ptr);
    assert_eq!(dst[1].goal.as_ptr(), b_goal_ptr);

    // Event on A only: A is refreshed, B's clone is reused untouched.
    store.push_event(&a, TraceEvent::new(1, TraceEventKind::ToolCall, "A2", ""));
    store.sync_runs_into(&mut dst, &mut seen);
    assert_eq!(dst[0].events.len(), 2);
    assert_eq!(dst[1].goal.as_ptr(), b_goal_ptr);

    // Metrics-only and finish mutations also invalidate exactly that run.
    store.update_metrics(&b, |m| m.model_calls = 3);
    store.finish_run(&a, true, "done");
    store.sync_runs_into(&mut dst, &mut seen);
    assert_eq!(dst[1].metrics.model_calls, 3);
    assert_eq!(dst[0].success, Some(true));

    // A hand-cleared dst with stale versions re-clones instead of trusting.
    dst.clear();
    store.sync_runs_into(&mut dst, &mut seen);
    assert_eq!(dst.len(), 2);
    assert_eq!(dst[0].events.len(), 2);
}

#[test]
fn trace_file_writer_appends_overwrites_and_reuses_handle() {
    let dir = std::env::temp_dir().join(format!("buadive-trace-writer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("nested").join("latest-trace.md");
    let mut writer = TraceFileWriter::with_path(path.clone());

    let mut run = RunTrace::new("goal", "test", "model", "low");
    let ev1 = TraceEvent::new(0, TraceEventKind::RunStarted, "First", "one");
    let ev2 = TraceEvent::new(1, TraceEventKind::ToolCall, "Second", "two");
    writer.append_event(Some(&run.header_markdown()), &ev1);
    writer.append_event(None, &ev2);
    let expected = format!("{}{}\n{}\n", run.header_markdown(), ev1.to_markdown(), ev2.to_markdown());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);

    // Cached handle: renaming the file away does not reopen/recreate it;
    // the next append lands in the renamed file through the same handle.
    #[cfg(unix)]
    {
        let moved = dir.join("moved.md");
        std::fs::rename(&path, &moved).unwrap();
        let ev3 = TraceEvent::new(2, TraceEventKind::ToolResult, "Third", "three");
        writer.append_event(None, &ev3);
        assert!(!path.exists(), "writer must not reopen per event");
        assert_eq!(
            std::fs::read_to_string(&moved).unwrap(),
            format!("{expected}{}\n", ev3.to_markdown())
        );
        std::fs::rename(&moved, &path).unwrap();
    }

    // Overwrite truncates through the same handle, then appends continue.
    run.events.push(ev1);
    run.success = Some(true);
    writer.overwrite_run(&run);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), run.to_markdown());
    writer.append_event(None, &ev2);
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{}{}\n", run.to_markdown(), ev2.to_markdown())
    );
    let _ = std::fs::remove_dir_all(&dir);
}
