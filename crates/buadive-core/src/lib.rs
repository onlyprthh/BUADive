pub mod app_command;
pub mod app_notes;
pub mod config;
pub mod hindi;
pub mod indonesian;
pub mod memory;
pub mod network;
pub mod paths;
pub mod redact;
pub mod arabic;
pub mod romanian;
pub mod russian;
pub mod segments;
pub mod steer;
pub mod supervisor;
pub mod trace;

pub use app_command::AppCommand;
pub use app_notes::{sanitize_note_line, AppNoteEntry, AppNotesStore};
pub use config::{
    default_excluded_apps, find_moonshine_medium, is_excluded_app, moonshine_medium_installed,
    AppConfig, ByokConfig, Dive4ExperimentsConfig, HotkeyConfig, NotchMode, ProviderKind,
    ReasoningEffort, SpeechModel, VoiceConfig, VoiceFeedbackMode,
};
pub use redact::{redact_secrets, redact_tool_args};
pub use memory::{MemoryHit, MemoryStore, RecentVisit};
pub use network::{
    detect_quota_or_rate_limit, diagnose_provider_error, diagnose_slow_turn, FailureDiagnosis,
    NetworkMonitor, NetworkSnapshot, NetworkStatus,
};
pub use steer::{chat_needs_screen, classify_intent, decide_route, intent_brain_system_prompt, intent_brain_user_prompt, parse_intent_verdict, BrainRoute, ControlPriority, Intent, IntentVerdict, SteerEvent, SteerSignal, SteerSource, SteeringHub};
pub use trace::{
    fnv1a_64, AttemptOutcome, AttemptSpan, CorrelationIds, ImageSourceKind, ImageTelemetry,
    LatencyStats, RunMetrics, RunTrace, TraceEvent, TraceEventKind, TraceStore, VerificationState,
    TRACE_SCHEMA_VERSION,
};

pub use uuid::Uuid;

/// The English phrase the local matchers know for a Russian, Arabic, Hindi, Indonesian or Romanian one.
pub fn to_english(raw: &str) -> Option<String> {
    russian::interpret(raw)
        .or_else(|| arabic::interpret(raw))
        .or_else(|| hindi::interpret(raw))
        .or_else(|| indonesian::command(raw).map(Into::into))
        .or_else(|| romanian::interpret(raw))
}

#[cfg(target_os = "linux")]
pub mod linux;
