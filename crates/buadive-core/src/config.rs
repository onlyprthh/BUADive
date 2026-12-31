use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub enum ProviderKind {
    #[default]
    Antigravity,
    Codex,
    Claude,
    Cursor,
    OpenCode,
    Grok,
    Kiro,
    Pi,
    OpenAiByok,
    NvidiaByok,
    AnthropicByok,
    GeminiByok,
    FreebuffByok,
}

impl Serialize for ProviderKind {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Canonical id, not the derived kebab-case variant name: derived
        // serialization wrote OpenCode as "open-code" and OpenAiByok as
        // "open-ai-byok", neither of which `from_id` (or a hand edit) uses.
        serializer.serialize_str(self.id())
    }
}

impl<'de> Deserialize<'de> for ProviderKind {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        ProviderKind::from_id(&raw)
            .ok_or_else(|| serde::de::Error::custom(format!("unknown provider: {raw}")))
    }
}

impl ProviderKind {
    pub fn all_byos() -> &'static [ProviderKind] {
        &[
            ProviderKind::Antigravity,
            ProviderKind::Codex,
            ProviderKind::Claude,
            ProviderKind::Cursor,
            ProviderKind::OpenCode,
            ProviderKind::Grok,
            ProviderKind::Kiro,
            ProviderKind::Pi,
        ]
    }

    pub fn all() -> &'static [ProviderKind] {
        &[
            ProviderKind::Antigravity,
            ProviderKind::Codex,
            ProviderKind::Claude,
            ProviderKind::Cursor,
            ProviderKind::OpenCode,
            ProviderKind::Grok,
            ProviderKind::Kiro,
            ProviderKind::Pi,
            ProviderKind::OpenAiByok,
            ProviderKind::NvidiaByok,
            ProviderKind::AnthropicByok,
            ProviderKind::GeminiByok,
            ProviderKind::FreebuffByok,
        ]
    }

    pub fn id(&self) -> &'static str {
        match self {
            ProviderKind::Antigravity => "antigravity",
            ProviderKind::Codex => "codex",
            ProviderKind::Claude => "claude",
            ProviderKind::Cursor => "cursor",
            ProviderKind::OpenCode => "opencode",
            ProviderKind::Grok => "grok",
            ProviderKind::Kiro => "kiro",
            ProviderKind::Pi => "pi",
            ProviderKind::OpenAiByok => "openai-byok",
            ProviderKind::NvidiaByok => "nvidia-byok",
            ProviderKind::AnthropicByok => "anthropic-byok",
            ProviderKind::GeminiByok => "gemini-byok",
            ProviderKind::FreebuffByok => "freebuff-byok",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            ProviderKind::Antigravity => "Antigravity (Gemini)",
            ProviderKind::Codex => "ChatGPT / Codex",
            ProviderKind::Claude => "Claude Code",
            ProviderKind::Cursor => "Cursor",
            ProviderKind::OpenCode => "OpenCode",
            ProviderKind::Grok => "Grok",
            ProviderKind::Kiro => "Kiro",
            ProviderKind::Pi => "Pi",
            ProviderKind::OpenAiByok => "OpenAI (BYOK)",
            ProviderKind::NvidiaByok => "NVIDIA (BYOK)",
            ProviderKind::AnthropicByok => "Anthropic (BYOK)",
            ProviderKind::GeminiByok => "Gemini (BYOK)",
            ProviderKind::FreebuffByok => "Freebuff (Codebuff SDK)",
        }
    }

    pub fn short_name(&self) -> &'static str {
        match self {
            ProviderKind::Antigravity => "Antigravity",
            ProviderKind::Codex => "Codex",
            ProviderKind::Claude => "Claude",
            ProviderKind::Cursor => "Cursor",
            ProviderKind::OpenCode => "OpenCode",
            ProviderKind::Grok => "Grok",
            ProviderKind::Kiro => "Kiro",
            ProviderKind::Pi => "Pi",
            ProviderKind::OpenAiByok => "OpenAI",
            ProviderKind::NvidiaByok => "NVIDIA",
            ProviderKind::AnthropicByok => "Anthropic",
            ProviderKind::GeminiByok => "Gemini",
            ProviderKind::FreebuffByok => "Freebuff",
        }
    }

    /// Loose parse for hand-edited configs and CLI input: case, surrounding
    /// space, and `-`/`_`/space separators do not matter, and the short
    /// names people actually type ("NVIDIA", "opencode", "open-code",
    /// "claude-code") resolve. Legacy serialized forms ("open-code",
    /// "open-ai-byok") keep loading.
    pub fn from_id(s: &str) -> Option<Self> {
        let norm = s
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' ', '.'], "-");
        let norm = norm.trim_matches('-');
        match norm {
            "antigravity" | "agy" | "google-antigravity" => Some(ProviderKind::Antigravity),
            "codex" | "openai-codex" => Some(ProviderKind::Codex),
            "claude" | "claude-code" => Some(ProviderKind::Claude),
            "cursor" => Some(ProviderKind::Cursor),
            "opencode" | "open-code" => Some(ProviderKind::OpenCode),
            "grok" | "xai-grok" => Some(ProviderKind::Grok),
            "kiro" => Some(ProviderKind::Kiro),
            "pi" => Some(ProviderKind::Pi),
            "openai" | "open-ai" | "openai-byok" | "open-ai-byok" => {
                Some(ProviderKind::OpenAiByok)
            }
            "nvidia" | "nvidia-byok" | "nvidia-nim" | "nim" => Some(ProviderKind::NvidiaByok),
            "anthropic" | "anthropic-byok" | "claude-byok" => Some(ProviderKind::AnthropicByok),
            "freebuff" | "freebuff-byok" | "codebuff" => Some(ProviderKind::FreebuffByok),
            "gemini" | "gemini-byok" | "google-gemini" => Some(ProviderKind::GeminiByok),
            _ => None,
        }
    }

    /// Model used when a config (or an account/default entry) names this
    /// provider but leaves the model empty. Mirrors the first fallback
    /// model discovery offers for the provider, except Claude/Anthropic
    /// keep the long-standing repair choice instead of the priciest model.
    pub fn default_model(&self) -> &'static str {
        match self {
            ProviderKind::Antigravity => "gemini-helium",
            ProviderKind::Codex => "gpt-6.3-astra",
            ProviderKind::Claude => "claude-sonnet-5-6",
            ProviderKind::Cursor => "auto",
            ProviderKind::OpenCode => "default",
            ProviderKind::Grok => "grok-4.7",
            ProviderKind::Kiro => "auto",
            ProviderKind::Pi => "default",
            ProviderKind::OpenAiByok => "gpt-5.4-mini",
            ProviderKind::NvidiaByok => "nvidia/nemotron-3.5-super-vl-120b-a12b",
            ProviderKind::AnthropicByok => "claude-sonnet-5-6",
            ProviderKind::GeminiByok => "gemini-3.5-flash-lite",
            ProviderKind::FreebuffByok => "google/gemini-3.1-flash-lite",
        }
    }

    /// Efforts this provider can actually honour, in ascending order.
    /// Empty means no effort control is offered (the stored value is left
    /// alone rather than destroyed). Mirrors discovery's effort levels.
    pub fn supported_efforts(&self) -> &'static [ReasoningEffort] {
        use ReasoningEffort::*;
        match self {
            ProviderKind::Codex
            | ProviderKind::Claude
            | ProviderKind::OpenAiByok
            | ProviderKind::GeminiByok => &[None, Low, Medium, High, XHigh],
            // No off switch we can send, so "none" shown would not be
            // "none" sent and Low is the honest floor: Grok omitting
            // --reasoning-effort leaves default thinking on, and the
            // ACP providers (Antigravity/OpenCode) floor None at Low
            // in acp::apply_model_and_effort when the server offers
            // no none/off variant (Antigravity has no -none model
            // variant at all). Pi is not ACP: --thinking off is real.
            ProviderKind::Grok | ProviderKind::Antigravity => &[Low, Medium, High, XHigh],
            ProviderKind::OpenCode => &[Low, Medium, High],
            ProviderKind::Pi => &[None, Low, Medium, High],
            ProviderKind::NvidiaByok => &[None, Low, High],
            // Anthropic BYOK: None sends thinking:disabled, Low sends
            // no thinking field (provider default). Those are the two
            // states the wire actually distinguishes, so they are the
            // two shown — a stored High must not silently run as Low.
            ProviderKind::AnthropicByok => &[None, Low],
            ProviderKind::Cursor | ProviderKind::Kiro | ProviderKind::FreebuffByok => &[],
        }
    }

    /// Nearest supported effort (ties go to the lower, faster level), so a
    /// stored Medium/XHigh on NVIDIA becomes Low/High instead of resetting
    /// to the first entry or being sent to a provider that rejects it.
    pub fn clamp_effort(&self, effort: ReasoningEffort) -> ReasoningEffort {
        effort.clamp_to(self.supported_efforts())
    }

    /// Effort assumed when none was ever chosen for this provider:
    /// NVIDIA defaults to no-think (thinking-on was the slow/empty
    /// default), every other provider to Low clamped to what it can
    /// honour. The generic `ReasoningEffort::default()` is Low, so a
    /// missing/invalid stored effort must resolve through here —
    /// never through the generic default — or NVIDIA silently thinks.
    pub fn default_effort(&self) -> ReasoningEffort {
        if *self == ProviderKind::NvidiaByok {
            ReasoningEffort::None
        } else {
            self.clamp_effort(ReasoningEffort::Low)
        }
    }

    pub fn is_byok(&self) -> bool {
        matches!(
            self,
            ProviderKind::OpenAiByok | ProviderKind::NvidiaByok | ProviderKind::AnthropicByok | ProviderKind::GeminiByok | ProviderKind::FreebuffByok
        )
    }

    pub fn supports_cli_isolation(&self) -> bool {
        matches!(self, Self::Codex | Self::Claude)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum ReasoningEffort {
    None,
    #[default]
    Low,
    Medium,
    High,
    XHigh,
}

impl Serialize for ReasoningEffort {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ReasoningEffort {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Hand edits write "off"/"Off"/"x-high", sometimes a bare number or
        // boolean; all of those must load instead of voiding the config.
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Number(u64),
            Bool(bool),
        }
        match Raw::deserialize(deserializer)? {
            Raw::Text(s) => ReasoningEffort::from_str_loose(&s)
                .ok_or_else(|| serde::de::Error::custom(format!("unknown effort: {s}"))),
            Raw::Number(0) => Ok(ReasoningEffort::None),
            Raw::Number(1) => Ok(ReasoningEffort::Low),
            Raw::Number(2) => Ok(ReasoningEffort::Medium),
            Raw::Number(3) => Ok(ReasoningEffort::High),
            Raw::Number(4) => Ok(ReasoningEffort::XHigh),
            // Outside the 0..=4 ladder is garbled, not "maximum":
            // it must fail like a garbled string so stored-effort
            // resolution lands on the provider default (NVIDIA
            // no-think) instead of silently thinking at XHigh.
            Raw::Number(n) => Err(serde::de::Error::custom(format!(
                "effort out of range: {n}"
            ))),
            Raw::Bool(false) => Ok(ReasoningEffort::None),
            Raw::Bool(true) => Ok(ReasoningEffort::Low),
        }
    }
}

impl ReasoningEffort {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReasoningEffort::None => "none",
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::XHigh => "xhigh",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ReasoningEffort::None => "Off",
            ReasoningEffort::Low => "Low",
            ReasoningEffort::Medium => "Medium",
            ReasoningEffort::High => "High",
            ReasoningEffort::XHigh => "XHigh",
        }
    }

    pub const ALL: [ReasoningEffort; 5] = [
        ReasoningEffort::None,
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
    ];

    fn rank(self) -> i32 {
        self as i32
    }

    /// Nearest entry in `supported`; ties go to the lower level. An empty
    /// list means "no known restriction", so the value is kept as-is.
    pub fn clamp_to(self, supported: &[ReasoningEffort]) -> ReasoningEffort {
        supported
            .iter()
            .copied()
            .min_by_key(|e| ((e.rank() - self.rank()).abs(), e.rank()))
            .unwrap_or(self)
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        let norm = s.trim().to_ascii_lowercase().replace(['_', ' '], "-");
        match norm.trim_matches('-') {
            "none" | "off" | "no" | "disabled" | "no-think" | "nothink" | "0" => {
                Some(ReasoningEffort::None)
            }
            "low" | "minimal" | "1" => Some(ReasoningEffort::Low),
            "medium" | "med" | "moderate" | "2" => Some(ReasoningEffort::Medium),
            "high" | "3" => Some(ReasoningEffort::High),
            "xhigh" | "x-high" | "extra-high" | "max" | "maximum" | "highest" | "extra"
            | "4" => Some(ReasoningEffort::XHigh),
            _ => None,
        }
    }
}

fn default_lens_hotkey() -> String {
    "Alt+Shift+L".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyConfig {
    /// Default: "Alt+Shift+Space" (non-conflicting with Handy's Alt+Space & Ctrl+Shift+Space)
    #[serde(deserialize_with = "de_string")]
    pub toggle_notch: String,
    /// Emergency stop key (always Escape during active execution)
    #[serde(deserialize_with = "de_string")]
    pub emergency_stop: String,
    /// Hold-to-select Dive Lens visual selection hotkey (default: "Alt+Shift+L")
    #[serde(deserialize_with = "de_string")]
    pub dive_lens: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            toggle_notch: "Alt+Shift+Space".to_string(),
            emergency_stop: "Escape".to_string(),
            dive_lens: default_lens_hotkey(),
        }
    }
}

fn default_pointer_protection() -> bool {
    // Visible real-pointer movement is the product: pointer-independent
    // default made the mouse invisible and clicks UIA-only (often blocked).
    false
}

fn default_speaker_threshold() -> f32 {
    0.72
}

fn default_readiness_ttl_secs() -> u64 {
    120
}

fn default_voice_idle_unload_secs() -> u64 {
    300
}

// ---------------------------------------------------------------------------
// Tolerant per-field deserialization.
//
// A config is hand-edited on purpose (that is how NVIDIA was configured
// before it had a card), so one missing, mistyped, or unknown field must
// fall back to that field's default instead of voiding the whole file —
// voiding it also voided every stored API key on the next save. Structs
// below carry `#[serde(default)]` for missing fields; these helpers cover
// present-but-wrong values ("true", "0", null, an unknown provider, ...).
// ---------------------------------------------------------------------------

fn take_value<'de, D: Deserializer<'de>>(d: D) -> Result<serde_json::Value, D::Error> {
    serde_json::Value::deserialize(d)
}

fn coerce_bool(v: &serde_json::Value, fallback: bool) -> bool {
    match v {
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => true,
            "false" | "no" | "off" | "0" => false,
            _ => fallback,
        },
        serde_json::Value::Number(n) => n.as_i64().map(|i| i != 0).unwrap_or(fallback),
        _ => fallback,
    }
}

fn de_bool_false<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(coerce_bool(&take_value(d)?, false))
}

fn de_bool_true<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(coerce_bool(&take_value(d)?, true))
}

fn coerce_u64(v: &serde_json::Value, fallback: u64) -> u64 {
    match v {
        serde_json::Value::Number(n) => n
            .as_u64()
            .or_else(|| n.as_i64().map(|i| i.max(0) as u64))
            .or_else(|| n.as_f64().filter(|f| f.is_finite()).map(|f| f.max(0.0) as u64))
            .unwrap_or(fallback),
        serde_json::Value::String(s) => s
            .trim()
            .parse::<u64>()
            .or_else(|_| {
                // "inf"/"1e30" parse as f64 but are not settings: a
                // non-finite or absurd magnitude falls back instead of
                // saturating to u64::MAX (a TTL/glide that never ends).
                s.trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite() && *f <= 1e12)
                    .map(|f| f.max(0.0) as u64)
                    .ok_or(())
            })
            .unwrap_or(fallback),
        _ => fallback,
    }
}

macro_rules! de_num {
    ($name:ident, $ty:ty, $fallback:expr) => {
        fn $name<'de, D: Deserializer<'de>>(d: D) -> Result<$ty, D::Error> {
            let v = take_value(d)?;
            Ok(match &v {
                serde_json::Value::Number(n) => n
                    .as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f as $ty)
                    .unwrap_or($fallback),
                serde_json::Value::String(s) => s
                    .trim()
                    .parse::<f64>()
                    .ok()
                    .filter(|f| f.is_finite())
                    .map(|f| f as $ty)
                    .unwrap_or($fallback),
                _ => $fallback,
            })
        }
    };
}
de_num!(de_threads, i32, 4);
de_num!(de_f32, f32, default_speaker_threshold());

fn de_usize<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    Ok(coerce_u64(&take_value(d)?, 0) as usize)
}

fn de_u64<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(coerce_u64(&take_value(d)?, 0))
}

fn de_steer_stride<'de, D: Deserializer<'de>>(d: D) -> Result<usize, D::Error> {
    Ok(coerce_u64(&take_value(d)?, 3) as usize)
}

fn de_vad_silence<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(coerce_u64(&take_value(d)?, 450))
}

fn de_readiness_ttl<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(coerce_u64(&take_value(d)?, default_readiness_ttl_secs()))
}

fn de_voice_idle<'de, D: Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    Ok(coerce_u64(&take_value(d)?, default_voice_idle_unload_secs()))
}

fn coerce_string(v: serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s,
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

fn de_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(coerce_string(take_value(d)?))
}

fn de_opt_string<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    Ok(match take_value(d)? {
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s),
        _ => None,
    })
}

fn de_provider<'de, D: Deserializer<'de>>(d: D) -> Result<ProviderKind, D::Error> {
    Ok(match take_value(d)? {
        serde_json::Value::String(s) => ProviderKind::from_id(&s).unwrap_or_default(),
        _ => ProviderKind::default(),
    })
}

fn de_effort<'de, D: Deserializer<'de>>(d: D) -> Result<ReasoningEffort, D::Error> {
    Ok(serde_json::from_value(take_value(d)?).unwrap_or_default())
}

/// Whether a stored effort value names a real effort. Missing/invalid
/// values resolve to the provider's `default_effort`, not the generic
/// Low — the distinction `de_effort` alone cannot make, because it
/// never sees which provider the effort belongs to.
fn stored_effort(value: Option<&serde_json::Value>) -> Option<ReasoningEffort> {
    value.and_then(|v| serde_json::from_value::<ReasoningEffort>(v.clone()).ok())
}

fn de_uuid<'de, D: Deserializer<'de>>(d: D) -> Result<uuid::Uuid, D::Error> {
    Ok(serde_json::from_value(take_value(d)?).unwrap_or_else(|_| uuid::Uuid::new_v4()))
}

/// A stable UUID derived from non-secret seed material. Account identity
/// repairs must be reproducible: the save merge re-derives the identity
/// load assigned from the on-disk entry, so a random repair would make
/// the repaired account unmatchable and its unknown fields would be
/// dropped (or the raw entry duplicated beside it). FNV-1a + SplitMix64
/// expansion; uniqueness among accounts is enforced by the caller, and
/// an account id is a selection key, not a credential.
fn derived_uuid(domain: &str, parts: &[&[u8]]) -> uuid::Uuid {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    let mut mix = |bytes: &[u8]| {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    mix(domain.as_bytes());
    for part in parts {
        mix(&(part.len() as u64).to_le_bytes());
        mix(part);
    }
    let mut state = hash;
    let mut next = || {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    };
    let mut bytes = [0u8; 16];
    bytes[..8].copy_from_slice(&next().to_le_bytes());
    bytes[8..].copy_from_slice(&next().to_le_bytes());
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    uuid::Uuid::from_bytes(bytes)
}

/// Give an account whose stored id is missing or unusable (a hand-typed
/// slug, a number, null) a deterministic id derived from its position,
/// kind, name and raw id spelling — never from its API key. The same
/// on-disk entry therefore loads with the same id every time, which is
/// what lets the save merge match it and preserve its unknown fields.
fn account_with_stable_id(mut value: serde_json::Value, position: usize) -> serde_json::Value {
    if let serde_json::Value::Object(obj) = &mut value {
        let usable = obj
            .get("id")
            .and_then(|id| id.as_str())
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
        if !usable {
            let seed = |key: &str| {
                obj.get(key).map_or_else(String::new, |v| v.to_string())
            };
            let id = derived_uuid(
                "buadive-account-missing-id",
                &[
                    position.to_string().as_bytes(),
                    seed("kind").as_bytes(),
                    seed("name").as_bytes(),
                    seed("id").as_bytes(),
                ],
            );
            obj.insert("id".into(), id.to_string().into());
        }
    }
    value
}

/// Bad entries are dropped, good ones kept: one hand-broken account must
/// not take the other accounts (and their keys) down with it.
fn de_accounts<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<ProviderAccount>, D::Error> {
    // An account naming an unknown provider is dropped rather than
    // silently relabelled as the default provider; a missing kind
    // still defaults.
    let known = |v: &serde_json::Value| {
        v.get("kind")
            .and_then(|k| k.as_str())
            .is_none_or(|k| ProviderKind::from_id(k).is_some())
    };
    Ok(match take_value(d)? {
        serde_json::Value::Array(items) => items
            .into_iter()
            .enumerate()
            .filter(|(_, v)| known(v))
            .filter_map(|(position, v)| {
                let effort = stored_effort(v.get("effort"));
                let mut account: ProviderAccount =
                    serde_json::from_value(account_with_stable_id(v, position)).ok()?;
                if effort.is_none() {
                    account.effort = account.kind.default_effort();
                }
                Some(account)
            })
            .collect(),
        v @ serde_json::Value::Object(_) => {
            if known(&v) {
                let effort = stored_effort(v.get("effort"));
                serde_json::from_value::<ProviderAccount>(account_with_stable_id(v, 0))
                    .map(|mut a| {
                        if effort.is_none() {
                            a.effort = a.kind.default_effort();
                        }
                        vec![a]
                    })
                    .unwrap_or_default()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    })
}

/// One `default_models` value in any stored shape: the `[model, effort]`
/// pair, a bare model string, or `{model, effort}`.
fn parse_default_model_entry(
    kind: &ProviderKind,
    value: serde_json::Value,
) -> Option<(String, ReasoningEffort)> {
    let default_effort = kind.default_effort();
    match value {
        serde_json::Value::String(model) => Some((model, default_effort)),
        serde_json::Value::Object(mut obj) => obj
            .remove("model")
            .and_then(|m| m.as_str().map(str::to_string))
            .map(|model| {
                let effort = obj
                    .remove("effort")
                    .and_then(|e| serde_json::from_value(e).ok())
                    .unwrap_or(default_effort);
                (model, effort)
            }),
        // `[model, effort]` pair with an invalid effort is dropped
        // whole (the save merge relies on unloadable entries staying
        // absent); selection then falls back to the provider default
        // effort, so NVIDIA still lands on no-think.
        other => serde_json::from_value(other).ok(),
    }
}

/// Keys are provider names in any alias/case; values may be the stored
/// `[model, effort]` pair, a bare model string, or `{model, effort}`.
fn de_default_models<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<std::collections::HashMap<ProviderKind, (String, ReasoningEffort)>, D::Error> {
    let mut out = std::collections::HashMap::new();
    if let serde_json::Value::Object(map) = take_value(d)? {
        for (key, value) in map {
            let Some(kind) = ProviderKind::from_id(&key) else { continue };
            if let Some(entry) = parse_default_model_entry(&kind, value) {
                out.insert(kind, entry);
            }
        }
    }
    Ok(out)
}

fn de_notch_pos<'de, D: Deserializer<'de>>(d: D) -> Result<Option<(i32, i32)>, D::Error> {
    let v = take_value(d)?;
    if let Ok(pos) = serde_json::from_value::<Option<(i32, i32)>>(v.clone()) {
        return Ok(pos);
    }
    Ok(match v {
        // Array form with out-of-i32 values: clamp, never wrap or drop.
        serde_json::Value::Array(items) if items.len() == 2 => {
            let coord = |v: &serde_json::Value| {
                v.as_i64()
                    .or_else(|| v.as_f64().filter(|f| f.is_finite()).map(|f| f as i64))
                    .map(|n| n.clamp(-1_000_000, 1_000_000) as i32)
            };
            match (coord(&items[0]), coord(&items[1])) {
                (Some(x), Some(y)) => Some((x, y)),
                _ => None,
            }
        }
        serde_json::Value::Object(obj) => {
            let get = |keys: &[&str]| {
                keys.iter()
                    .find_map(|k| obj.get(*k))
                    .and_then(|n| n.as_i64())
                    .map(|n| n.clamp(-1_000_000, 1_000_000) as i32)
            };
            match (get(&["center_x", "x"]), get(&["top_y", "y"])) {
                (Some(x), Some(y)) => Some((x, y)),
                _ => None,
            }
        }
        _ => None,
    })
}

fn de_excluded_apps<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match take_value(d)? {
        // An explicit empty list is a choice (no exclusions) and stays empty.
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect(),
        serde_json::Value::String(s) if !s.trim().is_empty() => vec![s],
        _ => default_excluded_apps(),
    })
}

macro_rules! de_or_default {
    ($name:ident, $ty:ty) => {
        fn $name<'de, D: Deserializer<'de>>(d: D) -> Result<$ty, D::Error> {
            Ok(serde_json::from_value(take_value(d)?).unwrap_or_default())
        }
    };
}
de_or_default!(de_hotkeys, HotkeyConfig);
de_or_default!(de_voice, VoiceConfig);
de_or_default!(de_byok, ByokConfig);
de_or_default!(de_dive4, Dive4ExperimentsConfig);
de_or_default!(de_notch_mode, NotchMode);
de_or_default!(de_feedback_mode, VoiceFeedbackMode);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VoiceFeedbackMode {
    #[default]
    Silent,
    Brief,
    Conversational,
}

impl Serialize for VoiceFeedbackMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            VoiceFeedbackMode::Silent => "silent",
            VoiceFeedbackMode::Brief => "brief",
            VoiceFeedbackMode::Conversational => "conversational",
        })
    }
}

impl<'de> Deserialize<'de> for VoiceFeedbackMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer).unwrap_or_default();
        Ok(match raw.trim().to_ascii_lowercase().as_str() {
            "brief" => VoiceFeedbackMode::Brief,
            "conversational" => VoiceFeedbackMode::Conversational,
            _ => VoiceFeedbackMode::Silent,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NotchMode {
    /// Sleek single-row monotone Dynamic Island pill with expandable/hideable output drawer.
    #[default]
    Compact,
    /// Full original multi-row notch showing live speech, plan, tools, and reply.
    Detailed,
}

impl NotchMode {
    pub fn label(self) -> &'static str {
        match self {
            NotchMode::Compact => "Compact",
            NotchMode::Detailed => "Detailed",
        }
    }

    pub fn toggled(self) -> Self {
        match self {
            NotchMode::Compact => NotchMode::Detailed,
            NotchMode::Detailed => NotchMode::Compact,
        }
    }
}

impl Serialize for NotchMode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            NotchMode::Compact => "compact",
            NotchMode::Detailed => "detailed",
        })
    }
}

impl<'de> Deserialize<'de> for NotchMode {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer).unwrap_or_default();
        Ok(match raw.trim().to_ascii_lowercase().as_str() {
            "detailed" | "full" => NotchMode::Detailed,
            _ => NotchMode::Compact,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct VoiceConfig {
    #[serde(deserialize_with = "de_bool_true")]
    pub enabled: bool,
    /// Auto-start always-on mic on app launch (pressing Alt+Shift+Space always toggles always-on mic ON/OFF)
    #[serde(deserialize_with = "de_bool_false")]
    pub always_listening: bool,
    /// Preferred microphone device name (`None` = system default input device)
    #[serde(deserialize_with = "de_opt_string")]
    pub input_device: Option<String>,
    /// Windows: take the microphone's sound before the driver's noise removal, when the driver allows it
    #[serde(deserialize_with = "de_bool_false")]
    pub raw_microphone: bool,
    #[serde(deserialize_with = "de_string")]
    pub transcribe_dll_path: String,
    #[serde(deserialize_with = "de_string")]
    pub stt_model_path: String,
    /// Pin the source language for Cohere Transcribe 2. Other backends ignore this.
    #[serde(deserialize_with = "de_bool_false")]
    pub cohere_vietnamese: bool,
    /// Write what Parakeet Ultra hears with Romanian letters. It picks an alphabet by itself, even Cyrillic.
    #[serde(deserialize_with = "de_bool_false")]
    pub romanian_speech: bool,
    /// Pin the source language to Hindi where the model supports a tag (Qwen3-ASR, generic
    /// Whisper), so Hindi/Hinglish is transcribed as spoken instead of translated or guessed.
    /// On by default: this build's user speaks Hindi/Hinglish mixed with English, and models
    /// without a language tag ignore it. Set false in config to leave detection to the model.
    #[serde(deserialize_with = "de_bool_true")]
    pub hindi_speech: bool,
    #[serde(deserialize_with = "de_string")]
    pub vad_model_path: String,
    /// Number of new words before firing an incremental mid-flight steer
    #[serde(deserialize_with = "de_steer_stride")]
    pub steer_word_stride: usize,
    #[serde(deserialize_with = "de_vad_silence")]
    pub vad_silence_ms: u64,
    #[serde(deserialize_with = "de_threads")]
    pub n_threads: i32,
    #[serde(deserialize_with = "de_bool_false")]
    pub use_vulkan: bool,
    /// Context-aware phonetic normalization for app names & visible controls (never rewrites quoted/dictated text)
    #[serde(deserialize_with = "de_bool_true")]
    pub contextual_correction: bool,
    /// Opt-in on-device speaker filtering (off by default; Stop always bypasses speaker checks)
    #[serde(deserialize_with = "de_bool_false")]
    pub speaker_filter_enabled: bool,
    /// Cosine similarity threshold for enrolled speaker verification (0.50..0.95)
    #[serde(deserialize_with = "de_f32")]
    pub speaker_threshold: f32,
    /// Optional spoken feedback mode (defaults to Silent)
    #[serde(deserialize_with = "de_feedback_mode")]
    pub feedback_mode: VoiceFeedbackMode,
    /// Automatically unload the local STT model from RAM after this many idle seconds (0 = never unload)
    #[serde(deserialize_with = "de_voice_idle")]
    pub idle_unload_secs: u64,
}

/// Speech library, speech model and voice detector.
#[cfg(not(windows))]
fn default_voice_paths() -> [String; 3] {
    let pack = crate::paths::local_data_root()
        .unwrap_or_default()
        .join("BUADive-Computer")
        .join("voice-0.6");
    let file = |name: &str| pack.join(name).to_string_lossy().into_owned();
    [
        file(crate::paths::TRANSCRIBE_LIB),
        find_moonshine_medium().unwrap_or_else(|| file("moonshine-streaming-medium-Q8_0.gguf")),
        file("silero_vad.onnx"),
    ]
}

/// Speech library, speech model and voice detector.
#[cfg(windows)]
fn default_voice_paths() -> [String; 3] {
    let base = crate::paths::local_data_root().unwrap_or_default();
    let pack = base.join("BUADive-Computer").join("voice-0.6");
    let cohere_pack = pack.join("cohere-transcribe-2.0-nano-Q4_K_M.gguf");
    let moonshine_pack = pack.join("moonshine-streaming-medium-Q8_0.gguf");
    let legacy_model = pack.join("nemotron-3.5-asr-streaming-0.6b-Q5_K_M.gguf");
    let vad = pack.join("silero_vad.onnx");
    let dll = pack.join("transcribe.dll");
    let pack_runtime = dll.is_file() && vad.is_file() && pack.join("onnxruntime.dll").is_file();
    let installed =
        pack_runtime && (cohere_pack.is_file() || moonshine_pack.is_file() || legacy_model.is_file());

    // Default cleanly to the per-user voice-0.6 pack directory (never hardcoded maintainer paths!).
    // Probe Handy's installed DLL only if it actually exists on this machine.
    let handy_dll = base.join("Handy").join("transcribe.dll");
    let transcribe_dll_path = if pack_runtime || dll.is_file() {
        dll.to_string_lossy().into_owned()
    } else if handy_dll.is_file() {
        handy_dll.to_string_lossy().into_owned()
    } else {
        dll.to_string_lossy().into_owned()
    };
    let stt_model_path = if let Some(cohere) = find_cohere_2_nano() {
        cohere
    } else if let Some(ms) = find_moonshine_medium() {
        ms
    } else if let Some(q8) = find_handy_q8_nemotron() {
        q8
    } else if installed && legacy_model.is_file() {
        legacy_model.to_string_lossy().into_owned()
    } else {
        cohere_pack.to_string_lossy().into_owned()
    };
    [
        transcribe_dll_path,
        stt_model_path,
        vad.to_string_lossy().into_owned(),
    ]
}

impl Default for VoiceConfig {
    fn default() -> Self {
        let [transcribe_dll_path, stt_model_path, vad_model_path] = default_voice_paths();
        Self {
            enabled: true,
            always_listening: false,
            input_device: None,
            raw_microphone: false,
            transcribe_dll_path,
            stt_model_path,
            cohere_vietnamese: false,
            romanian_speech: false,
            hindi_speech: true,
            vad_model_path,
            steer_word_stride: 3,
            vad_silence_ms: 450,
            n_threads: 4,
            use_vulkan: false,
            contextual_correction: true,
            speaker_filter_enabled: false,
            speaker_threshold: default_speaker_threshold(),
            feedback_mode: VoiceFeedbackMode::Silent,
            idle_unload_secs: default_voice_idle_unload_secs(),
        }
    }
}

/// Speech models offered in Settings. The configured `stt_model_path` decides which one is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SpeechModel {
    #[default]
    Cohere2Nano,
    Moonshine,
    GigaAm,
    Qwen3Asr,
    WhisperUrdu,
    ParakeetUltra,
}

impl SpeechModel {
    pub const ALL: [Self; 6] = [
        Self::Cohere2Nano,
        Self::Moonshine,
        Self::GigaAm,
        Self::Qwen3Asr,
        Self::WhisperUrdu,
        Self::ParakeetUltra,
    ];
    /// Active speech models shown prominently in Voice settings (Cohere 2 Nano is the primary default).
    pub const PRIMARY: [Self; 5] = [
        Self::Cohere2Nano,
        Self::GigaAm,
        Self::Qwen3Asr,
        Self::WhisperUrdu,
        Self::ParakeetUltra,
    ];
    /// Retired speech models kept accessible via the Legacy models dropdown for existing users.
    pub const LEGACY: [Self; 1] = [Self::Moonshine];

    pub fn is_legacy(self) -> bool {
        matches!(self, Self::Moonshine)
    }

    pub fn from_path(path: &str) -> Self {
        let name = path.rsplit(['\\', '/']).next().unwrap_or(path).to_ascii_lowercase();
        if name.eq_ignore_ascii_case(Self::WhisperUrdu.file_name()) {
            Self::WhisperUrdu
        } else if name.contains("cohere") {
            Self::Cohere2Nano
        } else if name.contains("gigaam") {
            Self::GigaAm
        } else if name.contains("qwen3-asr") {
            Self::Qwen3Asr
        } else if name.contains("parakeet-ultra") {
            Self::ParakeetUltra
        } else if name.contains("moonshine") {
            Self::Moonshine
        } else {
            Self::Cohere2Nano
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Cohere2Nano => "Cohere Transcribe 2 Nano",
            Self::Moonshine => "Moonshine Medium",
            Self::GigaAm => "GigaAM v4",
            Self::Qwen3Asr => "Qwen3-ASR",
            Self::WhisperUrdu => "Whisper Small",
            Self::ParakeetUltra => "Parakeet Ultra",
        }
    }

    pub fn language_summary(self) -> &'static str {
        match self {
            Self::Cohere2Nano => "14 languages",
            Self::Moonshine => "English",
            Self::GigaAm => "Russian + English",
            Self::Qwen3Asr => "Hindi + Indonesian + English",
            Self::WhisperUrdu => "Urdu",
            Self::ParakeetUltra => "Romanian + 24 languages",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Cohere2Nano => "Cohere Transcribe 2 Nano (14 languages)",
            Self::Moonshine => "Moonshine Medium (English)",
            Self::GigaAm => "GigaAM v4 (Russian + English)",
            Self::Qwen3Asr => "Qwen3-ASR (Hindi + Indonesian + English)",
            Self::WhisperUrdu => "Whisper Small (Urdu)",
            Self::ParakeetUltra => "Parakeet Ultra (Romanian + 24 languages)",
        }
    }

    pub fn languages(self) -> &'static str {
        match self {
            Self::Cohere2Nano => "Cohere 2 (14 lang)",
            Self::Moonshine => "Moonshine (EN)",
            Self::GigaAm => "GigaAM (RU+EN)",
            Self::Qwen3Asr => "Qwen3 (HI+ID+EN)",
            Self::WhisperUrdu => "Urdu (PK)",
            Self::ParakeetUltra => "Parakeet (25 lang)",
        }
    }

    pub fn quant_label(self) -> &'static str {
        match self {
            Self::Cohere2Nano | Self::Qwen3Asr | Self::ParakeetUltra => "Q4_K_M",
            Self::WhisperUrdu => "Q5_K_M",
            Self::Moonshine | Self::GigaAm => "Q8_0",
        }
    }

    pub fn file_name(self) -> &'static str {
        match self {
            Self::Cohere2Nano => "cohere-transcribe-2.0-nano-Q4_K_M.gguf",
            Self::Moonshine => "moonshine-streaming-medium-Q8_0.gguf",
            Self::GigaAm => "gigaam-v4-e2e-rnnt-Q8_0.gguf",
            Self::Qwen3Asr => "Qwen3-ASR-0.6B-Q4_K_M.gguf",
            Self::WhisperUrdu => "whisper-small-Q5_K_M.gguf",
            Self::ParakeetUltra => "parakeet-ultra-Q4_K_M.gguf",
        }
    }

    pub fn installed_path(self) -> Option<String> {
        match self {
            Self::Cohere2Nano => find_cohere_2_nano(),
            Self::Moonshine => find_moonshine_medium(),
            Self::GigaAm | Self::Qwen3Asr | Self::WhisperUrdu | Self::ParakeetUltra => {
                let base = crate::paths::local_data_root()?.join("BUADive-Computer");
                ["models", "voice-0.6"]
                    .iter()
                    .map(|dir| base.join(dir).join(self.file_name()))
                    .find(|p| p.is_file())
                    .map(|p| p.to_string_lossy().into_owned())
            }
        }
    }
}

pub fn find_cohere_2_nano() -> Option<String> {
    if let Some(local) = crate::paths::local_data_root() {
        let base = local.join("BUADive-Computer");
        for rel in [
            "models/cohere-transcribe-2.0-nano-Q4_K_M.gguf",
            "voice-0.6/cohere-transcribe-2.0-nano-Q4_K_M.gguf",
            "models/cohere-transcribe-2.0-nano-Q8_0.gguf",
            "voice-0.6/cohere-transcribe-2.0-nano-Q8_0.gguf",
            r"models\cohere-transcribe-2.0-nano-Q5_K_M.gguf",
            r"models\cohere-transcribe-2.0-nano-Q6_K.gguf",
        ] {
            let p = base.join(rel);
            if p.is_file() {
                return Some(p.to_string_lossy().into_owned());
            }
        }
    }
    let profile = std::env::var("USERPROFILE").ok()?;
    let snapshots = PathBuf::from(profile)
        .join(r".cache\huggingface\hub\models--handy-computer--cohere-transcribe-2.0-nano-gguf\snapshots");
    let entries = std::fs::read_dir(snapshots).ok()?;
    for entry in entries.flatten() {
        for fname in [
            "cohere-transcribe-2.0-nano-Q4_K_M.gguf",
            "cohere-transcribe-2.0-nano-Q8_0.gguf",
        ] {
            let candidate = entry.path().join(fname);
            if candidate.is_file() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    None
}

pub fn find_moonshine_medium() -> Option<String> {
    if let Some(local) = crate::paths::local_data_root() {
        let base = local.join("BUADive-Computer");
        for (folder, file) in [
            ("models", "moonshine-streaming-medium-Q8_0.gguf"),
            ("voice-0.6", "moonshine-streaming-medium-Q8_0.gguf"),
            ("models", "moonshine-streaming-medium-F16.gguf"),
        ] {
            let p = base.join(folder).join(file);
            if p.is_file() {
                return Some(p.to_string_lossy().into_owned());
            }
        }
    }
    let snapshots = huggingface_snapshots("models--handy-computer--moonshine-streaming-medium-gguf")?;
    let entries = std::fs::read_dir(snapshots).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path().join("moonshine-streaming-medium-Q8_0.gguf");
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

fn huggingface_snapshots(repo: &str) -> Option<PathBuf> {
    Some(crate::paths::home_dir()?.join(".cache").join("huggingface").join("hub").join(repo).join("snapshots"))
}

pub fn moonshine_medium_installed() -> bool {
    find_moonshine_medium().is_some()
}

fn find_handy_q8_nemotron() -> Option<String> {
    let snapshots = huggingface_snapshots("models--handy-computer--nemotron-3.5-asr-streaming-0.6b-gguf")?;
    let entries = std::fs::read_dir(snapshots).ok()?;
    for entry in entries.flatten() {
        let candidate = entry.path().join("nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf");
        if candidate.is_file() {
            return Some(candidate.to_string_lossy().into_owned());
        }
    }
    None
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ByokConfig {
    #[serde(deserialize_with = "de_string")]
    pub openai_api_key: String,
    #[serde(deserialize_with = "de_string")]
    pub openai_base_url: String,
    #[serde(deserialize_with = "de_string")]
    pub nvidia_api_key: String,
    /// Empty means NVIDIA's hosted endpoint (see `openai_compatible`).
    #[serde(deserialize_with = "de_string")]
    pub nvidia_base_url: String,
    #[serde(deserialize_with = "de_string")]
    pub anthropic_api_key: String,
    #[serde(deserialize_with = "de_string")]
    pub anthropic_base_url: String,
    #[serde(deserialize_with = "de_string")]
    pub gemini_api_key: String,
    #[serde(deserialize_with = "de_string")]
    pub freebuff_api_key: String,
    #[serde(deserialize_with = "de_string")]
    pub gemini_base_url: String,
    /// The key has the small limits of Google's free tier, so requests are saved
    #[serde(deserialize_with = "de_bool_false")]
    pub gemini_free_key: bool,
}

impl std::fmt::Debug for ByokConfig {
    /// Keys are never printed: a derived Debug put every credential
    /// (in every account, and in AppConfig's load-base copy) into
    /// any log line or panic that formatted the config.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = |k: &str| if k.trim().is_empty() { "<empty>" } else { "<redacted>" };
        f.debug_struct("ByokConfig")
            .field("openai_api_key", &key(&self.openai_api_key))
            .field("openai_base_url", &self.openai_base_url)
            .field("nvidia_api_key", &key(&self.nvidia_api_key))
            .field("nvidia_base_url", &self.nvidia_base_url)
            .field("anthropic_api_key", &key(&self.anthropic_api_key))
            .field("anthropic_base_url", &self.anthropic_base_url)
            .field("gemini_api_key", &key(&self.gemini_api_key))
            .field("freebuff_api_key", &key(&self.freebuff_api_key))
            .field("gemini_base_url", &self.gemini_base_url)
            .field("gemini_free_key", &self.gemini_free_key)
            .finish()
    }
}

pub const NVIDIA_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";

/// NVIDIA keys are recognisable by prefix whatever case they were pasted in.
pub(crate) fn is_nvapi_key(key: &str) -> bool {
    key.trim().to_ascii_lowercase().starts_with("nvapi-")
}

/// True when the URL's host is NVIDIA's, in any case. Host-based, so a
/// lookalike path on another host does not count and a custom NIM host
/// is not claimed either (that case is recognised by the key instead).
pub(crate) fn is_nvidia_endpoint(url: &str) -> bool {
    let rest = url.trim();
    let rest = rest.split_once("://").map_or(rest, |(_, r)| r);
    let host = rest
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default()
        .rsplit('@')
        .next()
        .unwrap_or_default()
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    host == "nvidia.com" || host.ends_with(".nvidia.com")
}

fn trimmed_url(url: &str) -> &str {
    let url = url.trim().trim_end_matches('/');
    // "https://" alone would trim to "https:"; treat a bare scheme as empty.
    if url.ends_with(':') { "" } else { url }
}

impl ByokConfig {
    /// `(key, base_url, label)` for providers speaking the OpenAI chat-completions
    /// protocol. NVIDIA NIM is one: same transport, its own key and endpoint.
    pub fn openai_compatible(&self, kind: &ProviderKind) -> Option<(&str, &str, &'static str)> {
        match kind {
            ProviderKind::OpenAiByok => Some((
                self.openai_api_key.trim(),
                if trimmed_url(&self.openai_base_url).is_empty() {
                    "https://api.openai.com/v1"
                } else {
                    trimmed_url(&self.openai_base_url)
                },
                "OpenAI",
            )),
            ProviderKind::NvidiaByok => Some((
                // A key pasted into the OpenAI card before NVIDIA had its own
                // card (recognisable by the `nvapi-` prefix, any case) still
                // counts, and its endpoint travels with it.
                if self.nvidia_api_key.trim().is_empty() && is_nvapi_key(&self.openai_api_key) {
                    self.openai_api_key.trim()
                } else {
                    self.nvidia_api_key.trim()
                },
                if !trimmed_url(&self.nvidia_base_url).is_empty() {
                    trimmed_url(&self.nvidia_base_url)
                } else if is_nvidia_endpoint(&self.openai_base_url) {
                    trimmed_url(&self.openai_base_url)
                } else {
                    NVIDIA_BASE_URL
                },
                "NVIDIA",
            )),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderAccount {
    #[serde(deserialize_with = "de_uuid")]
    pub id: uuid::Uuid,
    #[serde(deserialize_with = "de_string")]
    pub name: String,
    #[serde(deserialize_with = "de_provider")]
    pub kind: ProviderKind,
    #[serde(deserialize_with = "de_bool_false")]
    pub selected: bool,
    #[serde(deserialize_with = "de_string")]
    pub model: String,
    #[serde(deserialize_with = "de_effort")]
    pub effort: ReasoningEffort,
    #[serde(deserialize_with = "de_byok")]
    pub api: ByokConfig,
}

impl Default for ProviderAccount {
    fn default() -> Self {
        Self {
            id: uuid::Uuid::new_v4(),
            name: String::new(),
            kind: ProviderKind::default(),
            selected: false,
            model: String::new(),
            effort: ReasoningEffort::default(),
            api: ByokConfig::default(),
        }
    }
}

/// Opt-in Dive 4 Phase D4.6 experimental optimizations — ALL default OFF until paired
/// measurements beat D4.5 without regressions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dive4ExperimentsConfig {
    /// Opt-in compact RIL action dialect (`«click!e12>scroll!down,4»`); JSON remains default.
    #[serde(deserialize_with = "de_bool_false")]
    pub compact_ril_dialect: bool,
    /// Opt-in guarded streaming draft text into verified local scratch editors only.
    #[serde(deserialize_with = "de_bool_false")]
    pub streaming_draft_text: bool,
    /// Opt-in watermarked visual history downscaling / omission on replacement sessions.
    #[serde(deserialize_with = "de_bool_false")]
    pub visual_history_compaction: bool,
    /// Shadow-mode rollout logging without duplicate provider calls or inputs.
    #[serde(deserialize_with = "de_bool_false")]
    pub shadow_routing_mode: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(deserialize_with = "de_accounts")]
    pub accounts: Vec<ProviderAccount>,
    #[serde(deserialize_with = "de_default_models")]
    pub default_models: std::collections::HashMap<ProviderKind, (String, ReasoningEffort)>,
    #[serde(deserialize_with = "de_provider")]
    pub provider: ProviderKind,
    #[serde(deserialize_with = "de_string")]
    pub model: String,
    #[serde(deserialize_with = "de_effort")]
    pub reasoning_effort: ReasoningEffort,
    /// Request priority processing for Codex tasks. Otherwise inherit the CLI setting.
    #[serde(deserialize_with = "de_bool_false")]
    pub codex_fast: bool,
    /// Disable skills and MCP only for Codex CLI and Claude Code sessions launched by BUA Dive.
    #[serde(deserialize_with = "de_bool_false")]
    pub cli_isolation: bool,
    /// Master one-click Ultra-Fast preset enabling zero-think Off effort, 0 ms glide, CLI isolation,
    /// Codex Fast, early navigation, and guarded local Dive-Reflex-0.6B + OneJev-0.8B models.
    #[serde(deserialize_with = "de_bool_false")]
    pub ultra_fast_mode: bool,
    /// Enable local sub-1B CPU reflex model (`Dive-Reflex-0.6B`) before cloud LLM calls when installed.
    #[serde(deserialize_with = "de_bool_false")]
    pub local_reflex_enabled: bool,
    /// Enable local offline `OneJev-0.8B` multimodal judge (voice aside/nav + visual verification).
    #[serde(deserialize_with = "de_bool_false")]
    pub onejev_enabled: bool,
    /// Real-time low-latency profile (0ms cursor glide, steps-first streaming, zero precautionary waits).
    #[serde(deserialize_with = "de_bool_false")]
    pub realtime_mode: bool,
    /// Allow guarded reversible navigation (`open_url`/`switch_tab`/`open_app`) from non-hedged cloud thought streams.
    #[serde(deserialize_with = "de_bool_false")]
    pub speculative_thought_nav: bool,
    /// Zero uses the no-progress guard. Positive custom values remain hard turn limits.
    #[serde(deserialize_with = "de_usize")]
    pub max_steps: usize,
    #[serde(deserialize_with = "de_bool_true")]
    pub animate_cursor: bool,
    #[serde(deserialize_with = "de_u64")]
    pub cursor_glide_ms: u64,
    #[serde(deserialize_with = "de_bool_true")]
    pub dom_event_steering: bool,
    #[serde(deserialize_with = "de_u64")]
    pub dom_debounce_ms: u64,
    #[serde(deserialize_with = "de_bool_false")]
    pub human_override_enabled: bool,
    /// Execute validated streamed actions incrementally as tokens arrive (can be toggled off per-user)
    #[serde(deserialize_with = "de_bool_true")]
    pub streaming_execution: bool,
    /// Strict pointer-independent mode: never move the physical OS cursor; explain when foreground pointer is required
    #[serde(deserialize_with = "de_bool_false")]
    pub pointer_independent_mode: bool,
    /// Log local decision controller choices alongside the planner without double-dispatching
    #[serde(deserialize_with = "de_bool_false")]
    pub controller_observation_mode: bool,
    /// Short TTL for scoped provider readiness cache (seconds)
    #[serde(deserialize_with = "de_readiness_ttl")]
    pub readiness_ttl_secs: u64,
    /// Monitor network reachability & latency to distinguish weak internet from slow providers
    #[serde(deserialize_with = "de_bool_true")]
    pub network_health_monitoring: bool,
    /// Dynamic Notch presentation style (`compact` animated pill or `detailed` 4-row HUD)
    #[serde(deserialize_with = "de_notch_mode")]
    pub notch_mode: NotchMode,
    /// Show a rounded panel with a gap below the top of the usable display.
    #[serde(deserialize_with = "de_bool_false")]
    pub floating_notch: bool,
    /// Keep the notch off screen. Shortcuts, the tray icon and Esc keep working.
    #[serde(deserialize_with = "de_bool_false")]
    pub hide_notch: bool,
    /// Where the user dragged the notch: `(center_x, top_y)` in physical screen
    /// pixels. `None` keeps the default top-center dock. The panel grows
    /// symmetrically around `center_x`, so expanding never jumps sideways.
    #[serde(skip_serializing_if = "Option::is_none", deserialize_with = "de_notch_pos")]
    pub notch_pos: Option<(i32, i32)>,
    /// One-time: an existing NVIDIA key was made the selected provider (the
    /// stock Antigravity default was unavailable). Set once so switching back
    /// to Antigravity afterwards sticks across restarts.
    #[serde(skip_serializing_if = "std::ops::Not::not", deserialize_with = "de_bool_false")]
    pub nvidia_default_applied: bool,
    /// One-time: NVIDIA effort was reset to no-think (None) everywhere it was
    /// stored, because thinking-on was the slow/empty-content default. Set
    /// once so a later manual Low/High choice sticks across restarts.
    #[serde(skip_serializing_if = "std::ops::Not::not", deserialize_with = "de_bool_false")]
    pub nvidia_no_think_default_applied: bool,
    #[serde(skip_serializing_if = "std::ops::Not::not", deserialize_with = "de_bool_false")]
    pub visible_pointer_default_applied: bool,
    /// Write replies on a blank part of the screen instead of in the
    /// notch, as large outlined text with no background. On by
    /// default on every platform; the notch drawer is the fallback
    /// for users who turn this off.
    #[serde(deserialize_with = "de_bool_true")]
    pub answers_on_screen: bool,
    /// One-time: the on-screen-answers default was applied to a config
    /// written while the feature was unreachable (Windows) or off by
    /// default. Set once so a later manual opt-out sticks.
    #[serde(skip_serializing_if = "std::ops::Not::not", deserialize_with = "de_bool_false")]
    pub answers_on_screen_default_applied: bool,
    /// Closing the companion window hides it to the system tray and keeps the Dynamic Notch & hotkeys active
    #[serde(deserialize_with = "de_bool_true")]
    pub close_to_tray: bool,
    /// Launch BUA Dive quietly in the background (notch + tray) when Windows starts
    #[serde(deserialize_with = "de_bool_false")]
    pub launch_at_startup: bool,
    /// Apps excluded from UIA reads and screenshot capture for privacy (password managers, etc.)
    #[serde(deserialize_with = "de_excluded_apps")]
    pub excluded_apps: Vec<String>,
    /// Stamp crisp `#1..#48` Set-of-Mark badges onto model-bound screenshots for accurate picking
    #[serde(deserialize_with = "de_bool_true")]
    pub set_of_mark_enabled: bool,
    /// Optional deep-model ID to escalate to for ONE recovery turn after repeated stuck/stale errors
    #[serde(deserialize_with = "de_string")]
    pub stuck_escalation_model: String,
    /// Show a native un-bypassable Windows Confirm dialog before consequential actions
    #[serde(deserialize_with = "de_bool_true")]
    pub confirm_dialog_enabled: bool,
    /// Opt-in Dive 4 Phase D4.6 experiments (all default OFF)
    #[serde(deserialize_with = "de_dive4")]
    pub dive4_experiments: Dive4ExperimentsConfig,
    #[serde(deserialize_with = "de_hotkeys")]
    pub hotkeys: HotkeyConfig,
    #[serde(deserialize_with = "de_voice")]
    pub voice: VoiceConfig,
    /// Ask TypeSafe Jev about ambiguous final transcripts. Credentials stay outside the profile.
    #[cfg(target_os = "linux")]
    #[serde(deserialize_with = "de_bool_false")]
    pub jev_voice_filter: bool,
    /// Independently opt into text-only navigation classification after local rules miss.
    #[cfg(target_os = "linux")]
    #[serde(deserialize_with = "de_bool_false")]
    pub jev_navigation: bool,
    #[serde(deserialize_with = "de_byok")]
    pub byok: ByokConfig,
    /// The config as loaded (post-repair), for three-way save merging:
    /// a field hand-edited on disk after load and untouched in memory
    /// must survive the next save, not be clobbered by the stale
    /// in-memory value. Interior-mutable so `save(&self)` can advance
    /// it to what was just written; never serialized.
    #[serde(skip)]
    load_base: LoadBase,
    /// The raw JSON as it stood on disk at load, for deletion
    /// detection in the save merge: a key present here, absent from
    /// the file at save time, and untouched in memory was deleted
    /// on disk and must not resurrect. Never serialized.
    #[serde(skip)]
    load_disk: LoadBase,
}

/// Interior-mutable config snapshot for the three-way save merge.
/// Debug is redacted: the snapshot is a whole config, keys included.
#[derive(Clone, Default)]
struct LoadBase(std::sync::Arc<std::sync::Mutex<Option<serde_json::Value>>>);

impl LoadBase {
    fn lock(&self) -> std::sync::MutexGuard<'_, Option<serde_json::Value>> {
        self.0.lock().unwrap()
    }
}

impl std::fmt::Debug for LoadBase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoadBase(<redacted>)")
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            accounts: Vec::new(),
            default_models: Default::default(),
            provider: ProviderKind::Antigravity,
            model: "gemini-helium".to_string(),
            reasoning_effort: ReasoningEffort::Low,
            codex_fast: false,
            cli_isolation: false,
            ultra_fast_mode: false,
            local_reflex_enabled: false,
            onejev_enabled: false,
            realtime_mode: false,
            speculative_thought_nav: false,
            max_steps: 0,
            animate_cursor: true,
            cursor_glide_ms: 180,
            dom_event_steering: true,
            dom_debounce_ms: 85,
            human_override_enabled: true,
            streaming_execution: true,
            pointer_independent_mode: default_pointer_protection(),
            controller_observation_mode: false,
            readiness_ttl_secs: default_readiness_ttl_secs(),
            network_health_monitoring: true,
            notch_mode: NotchMode::Compact,
            floating_notch: false,
            hide_notch: false,
            notch_pos: None,
            nvidia_default_applied: false,
            nvidia_no_think_default_applied: false,
            visible_pointer_default_applied: false,
            answers_on_screen: true,
            answers_on_screen_default_applied: false,
            close_to_tray: true,
            launch_at_startup: false,
            excluded_apps: default_excluded_apps(),
            set_of_mark_enabled: true,
            stuck_escalation_model: String::new(),
            confirm_dialog_enabled: true,
            dive4_experiments: Dive4ExperimentsConfig::default(),
            hotkeys: HotkeyConfig::default(),
            voice: VoiceConfig::default(),
            #[cfg(target_os = "linux")]
            jev_voice_filter: false,
            #[cfg(target_os = "linux")]
            jev_navigation: false,
            byok: ByokConfig::default(),
            load_base: Default::default(),
            load_disk: Default::default(),
        }
    }
}

impl AppConfig {
    pub fn codex_fast_enabled(&self) -> bool {
        self.provider == ProviderKind::Codex && self.codex_fast
    }

    /// Toggles the master Ultra-Fast preset across all low-latency settings at once.
    pub fn set_ultra_fast_mode(&mut self, enabled: bool) {
        self.ultra_fast_mode = enabled;
        if enabled {
            // Clamped: providers with no off switch (Grok/Antigravity
            // floor at Low on the wire) must not show Off while
            // sending Low — shown == sent.
            self.reasoning_effort = self.provider.clamp_effort(ReasoningEffort::None);
            self.realtime_mode = true;
            self.cli_isolation = true;
            self.speculative_thought_nav = true;
            self.local_reflex_enabled = true;
            self.onejev_enabled = true;
            if self.provider == ProviderKind::Codex {
                self.codex_fast = true;
            }
        } else {
            self.realtime_mode = false;
            self.speculative_thought_nav = false;
            self.local_reflex_enabled = false;
            self.onejev_enabled = false;
            // NVIDIA stays no-think: flipping None->Low here silently
            // re-enabled Nemotron thinking ("it was Off, now it thinks").
            if self.reasoning_effort == ReasoningEffort::None
                && self.provider != ProviderKind::NvidiaByok
            {
                self.reasoning_effort = ReasoningEffort::Low;
            }
        }
    }

    pub fn cli_isolation_enabled(&self) -> bool {
        self.provider.supports_cli_isolation() && self.cli_isolation
    }

    /// Whether replies are written on the screen. Every desktop
    /// platform has the caption surface now; this used to be gated
    /// to unix, which silently forced the small opaque notch reply
    /// on Windows no matter what the setting said.
    pub fn shows_answers_on_screen(&self) -> bool {
        self.answers_on_screen
    }

    /// Sends no request to check the model before a local command, and none for a sentence that is
    /// still being spoken.
    pub fn saves_model_requests(&self) -> bool {
        self.provider == ProviderKind::GeminiByok && self.api().gemini_free_key
    }

    /// The model that takes over single turns of complex or stuck tasks. Empty when there is none.
    pub fn strong_model(&self) -> &str {
        let chosen = self.stuck_escalation_model.trim();
        if chosen.is_empty() && self.saves_model_requests() && self.model.contains("flash-lite") {
            "gemini-helium"
        } else {
            chosen
        }
    }

    pub fn is_app_excluded(&self, process_name: &str, window_title: &str) -> bool {
        is_excluded_app(&self.excluded_apps, process_name, window_title)
    }

    pub fn account(&self, kind: &ProviderKind) -> Option<&ProviderAccount> {
        self.accounts.iter().find(|a| &a.kind == kind && a.selected)
    }

    pub fn account_id(&self, kind: &ProviderKind) -> Option<uuid::Uuid> {
        self.account(kind).map(|a| a.id)
    }

    pub fn api(&self) -> &ByokConfig {
        self.account(&self.provider).filter(|a| a.kind.is_byok()).map_or(&self.byok, |a| &a.api)
    }

    pub fn api_mut(&mut self) -> &mut ByokConfig {
        let account = self.accounts.iter_mut().find(|a| a.kind.is_byok() && a.kind == self.provider && a.selected);
        account.map_or(&mut self.byok, |a| &mut a.api)
    }

    pub fn save_model(&mut self) {
        // Never persist an empty model or an effort the provider cannot
        // honour over a previously good entry.
        if self.model.trim().is_empty() {
            self.model = self.provider.default_model().to_string();
        } else {
            self.model = self.model.trim().to_string();
        }
        self.reasoning_effort = self.provider.clamp_effort(self.reasoning_effort);
        if let Some(a) = self.accounts.iter_mut().find(|a| a.kind == self.provider && a.selected) {
            a.model = self.model.clone();
            a.effort = self.reasoning_effort;
        } else {
            self.default_models.insert(self.provider.clone(), (self.model.clone(), self.reasoning_effort));
        }
    }

    pub fn select_account(&mut self, kind: ProviderKind, id: Option<uuid::Uuid>, fallback: &str) {
        self.save_model();
        for a in self.accounts.iter_mut().filter(|a| a.kind == kind) {
            a.selected = Some(a.id) == id;
        }
        // NVIDIA defaults to no-think: a first selection (no saved account or
        // default model) must not inherit another provider's thinking effort.
        let fallback_effort = if kind == ProviderKind::NvidiaByok {
            ReasoningEffort::None
        } else {
            self.reasoning_effort
        };
        let (model, effort) = self.account(&kind).map(|a| (a.model.clone(), a.effort))
            .or_else(|| self.default_models.get(&kind).cloned())
            .unwrap_or((fallback.to_string(), fallback_effort));
        // An empty saved/fallback model must not become the active model:
        // fall back to the provider's default instead of failing requests.
        let model = if model.trim().is_empty() {
            if fallback.trim().is_empty() {
                kind.default_model().to_string()
            } else {
                fallback.trim().to_string()
            }
        } else {
            model.trim().to_string()
        };
        self.reasoning_effort = kind.clamp_effort(effort);
        self.provider = kind;
        self.model = model;
        if let Some(a) = self.accounts.iter_mut().find(|a| a.kind == self.provider && a.selected) {
            if a.model.trim().is_empty() {
                a.model = self.model.clone();
            }
            a.effort = a.kind.clamp_effort(a.effort);
        }
    }

    pub fn add_account(&mut self, kind: ProviderKind, name: &str, model: &str) -> Result<()> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty() && name.chars().count() <= 40, "Enter a name of up to 40 characters.");
        anyhow::ensure!(!name.eq_ignore_ascii_case("Default") && !self.accounts.iter()
            .any(|a| a.kind == kind && a.name.eq_ignore_ascii_case(name)), "Choose another account name.");
        let id = uuid::Uuid::new_v4();
        let model = if model.trim().is_empty() { kind.default_model() } else { model.trim() };
        self.accounts.push(ProviderAccount {
            id, name: name.into(), kind: kind.clone(), selected: false, model: model.into(),
            effort: kind.clamp_effort(if kind == ProviderKind::NvidiaByok {
                ReasoningEffort::None
            } else {
                self.reasoning_effort
            }),
            api: ByokConfig::default(),
        });
        self.select_account(kind, Some(id), model);
        Ok(())
    }

    pub fn config_path() -> PathBuf {
        crate::paths::config_root().join("BUADive-Computer").join("config.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::config_path())
    }

    /// Load from an explicit path (tests, recovery tooling).
    ///
    /// A file that cannot be parsed is never silently replaced by defaults:
    /// the original bytes are quarantined next to it, the last-good backup
    /// (`config.json.bak`, refreshed by every successful save) is loaded
    /// instead when present, and only then do defaults apply. The next
    /// save therefore cannot destroy a hand-edited config that merely had
    /// a typo in it — the original survives in the quarantine file.
    pub fn load_from(path: &Path) -> Self {
        match std::fs::read(path) {
            Ok(bytes) => match Self::parse_bytes(&bytes) {
                Ok(mut cfg) => {
                    let base = serde_json::to_value(&cfg).ok();
                    let disk = decode_config_bytes(&bytes).ok().and_then(|text| {
                        serde_json::from_str(text.trim_start_matches('\u{feff}').trim()).ok()
                    });
                    cfg.finalize_load();
                    cfg.remember_load_base(base);
                    *cfg.load_disk.lock() = disk;
                    cfg
                }
                Err(_) => {
                    // Preserve the original exactly; if even that fails the
                    // save path re-checks and refuses to overwrite it.
                    let _ = quarantine_file(path);
                    Self::load_backup(path).unwrap_or_default()
                }
            },
            // Missing main file (first run, or a previous quarantine moved
            // it aside): the backup is still the user's real config.
            Err(_) => Self::load_backup(path).unwrap_or_default(),
        }
    }

    fn load_backup(path: &Path) -> Option<Self> {
        let bytes = std::fs::read(backup_path_for(path)).ok()?;
        let mut cfg = Self::parse_bytes(&bytes).ok()?;
        let base = serde_json::to_value(&cfg).ok();
        let disk = decode_config_bytes(&bytes).ok().and_then(|text| {
            serde_json::from_str(text.trim_start_matches('\u{feff}').trim()).ok()
        });
        cfg.finalize_load();
        cfg.remember_load_base(base);
        *cfg.load_disk.lock() = disk;
        Some(cfg)
    }

    /// `base` is the coerced config BEFORE finalize_load repairs: a
    /// repair (vad 0 -> 380) must read as a deliberate change at save
    /// time, not as "unchanged, keep the raw disk form". Account ids
    /// are canonicalized to the repaired ones so merge matching by id
    /// still works for duplicate/missing-id accounts.
    fn remember_load_base(&self, base: Option<serde_json::Value>) {
        if let Some(mut base) = base {
            let repaired_ids: Vec<uuid::Uuid> =
                self.accounts.iter().map(|a| a.id).collect();
            let mut dummy = serde_json::Value::Null;
            canonicalize_account_identity(&mut base, &mut dummy, &repaired_ids);
            *self.load_base.lock() = Some(base);
        }
    }

    /// Parse config bytes, tolerating the encodings a hand edit produces:
    /// UTF-8 with or without BOM, and UTF-16 LE/BE with BOM (Notepad's
    /// "Unicode" save), which `read_to_string` used to reject outright.
    fn parse_bytes(bytes: &[u8]) -> Result<Self> {
        let text = decode_config_bytes(bytes)?;
        Self::parse_str(&text)
    }

    fn parse_str(raw: &str) -> Result<Self> {
        let raw = raw.trim_start_matches('\u{feff}').trim();
        anyhow::ensure!(!raw.is_empty(), "config is empty");
        let mut cfg: Self = serde_json::from_str(raw)?;
        // Active effort missing/invalid in the file parsed to the
        // generic Low; for NVIDIA that re-enables thinking after the
        // one-time no-think migration already ran. A deliberate stored
        // Low is indistinguishable post-parse, so probe the raw file:
        // only a missing/invalid value resolves to the provider
        // default, a chosen Low/High sticks exactly.
        #[derive(Deserialize)]
        struct EffortProbe {
            #[serde(default)]
            provider: Option<serde_json::Value>,
            #[serde(default)]
            reasoning_effort: Option<serde_json::Value>,
        }
        if let Ok(probe) = serde_json::from_str::<EffortProbe>(raw) {
            let provider = probe
                .provider
                .as_ref()
                .and_then(|v| v.as_str())
                .and_then(ProviderKind::from_id);
            if provider.as_ref() == Some(&cfg.provider)
                && stored_effort(probe.reasoning_effort.as_ref()).is_none()
            {
                cfg.reasoning_effort = cfg.provider.default_effort();
            }
        }
        Ok(cfg)
    }

    /// Migrations and repairs applied to every loaded config, in an order
    /// where later steps see the provider/model/account earlier steps chose.
    fn finalize_load(&mut self) {
        self.normalize_model_variant();
        // Retire the original 24-round default for existing installations.
        if self.max_steps == 24 { self.max_steps = 0; }
        // Upgrade legacy 512ms VAD silence (which chopped natural sentences mid-clause)
        if self.voice.vad_silence_ms == 780 {
            self.voice.vad_silence_ms = 450;
        }
        // Auto-upgrade legacy Nemotron GGUF paths to Cohere 2 Nano (or Moonshine)
        let model_lower = self.voice.stt_model_path.to_ascii_lowercase();
        if model_lower.contains("nemotron-3.5-asr-streaming") {
            if let Some(cohere) = find_cohere_2_nano() {
                self.voice.stt_model_path = cohere;
            } else if let Some(ms) = find_moonshine_medium() {
                self.voice.stt_model_path = ms;
            } else if model_lower.ends_with("q5_k_m.gguf") {
                if let Some(q8) = find_handy_q8_nemotron() {
                    self.voice.stt_model_path = q8;
                }
            }
        }
        // Retire deleted OpenCode free model from saved Dive 2 configs so upgrading users
        // don't immediately hit "model not found" or free-tier limits.
        if let Some((m, _)) = self.default_models.get_mut(&ProviderKind::OpenCode) {
            if m.eq_ignore_ascii_case("opencode/glm-5.3-flash-free") {
                *m = "default".to_string();
            }
        }
        if self.provider == ProviderKind::OpenCode
            && self.model.eq_ignore_ascii_case("opencode/glm-5.3-flash-free")
        {
            self.model = "default".to_string();
        }
        self.replace_retired_gemini_models();
        self.repair_accounts();
        self.migrate_stranded_nvidia_key();
        self.migrate_nvidia_no_think_default();
        self.migrate_visible_pointer_default();
        self.migrate_answers_on_screen_default();
        self.repair_legacy_voice_paths();
        self.repair_empty_voice_and_hotkeys();
        self.repair_models_and_efforts();
        self.repair_numeric_ranges();
        self.repair_string_bounds();
    }

    /// Extreme hand-edited strings must not become extreme behaviour
    /// either: a megabyte model id rides into every request and label,
    /// a megabyte excluded-app entry is scanned on every capture
    /// check. Bounds are far above any real value; an overlong model
    /// is not a model, so it falls back to the provider default
    /// instead of truncating into a different wrong id.
    fn repair_string_bounds(&mut self) {
        fn bound_model(kind: &ProviderKind, model: &mut String) {
            if model.chars().count() > 256 {
                *model = kind.default_model().to_string();
            }
        }
        fn bound_url(url: &mut String) {
            if url.chars().count() > 2048 {
                url.clear();
            }
        }
        bound_model(&self.provider.clone(), &mut self.model);
        if self.stuck_escalation_model.chars().count() > 256 {
            self.stuck_escalation_model.clear();
        }
        for (kind, (model, _)) in self.default_models.iter_mut() {
            bound_model(&kind.clone(), model);
        }
        for account in &mut self.accounts {
            bound_model(&account.kind.clone(), &mut account.model);
            if account.name.chars().count() > 80 {
                account.name = account.name.chars().take(80).collect();
            }
            bound_url(&mut account.api.openai_base_url);
            bound_url(&mut account.api.nvidia_base_url);
            bound_url(&mut account.api.anthropic_base_url);
            bound_url(&mut account.api.gemini_base_url);
        }
        bound_url(&mut self.byok.openai_base_url);
        bound_url(&mut self.byok.nvidia_base_url);
        bound_url(&mut self.byok.anthropic_base_url);
        bound_url(&mut self.byok.gemini_base_url);
        self.excluded_apps.truncate(512);
        for app in &mut self.excluded_apps {
            if app.chars().count() > 128 {
                *app = app.chars().take(128).collect();
            }
        }
    }

    /// Extreme hand-edited numbers must not become extreme behaviour:
    /// a u64::MAX readiness TTL never rechecks sign-in, a huge glide /
    /// debounce stalls every action. Ranges match what downstream
    /// actually honours (thread clamp 1..=16), so shown == sent.
    fn repair_numeric_ranges(&mut self) {
        self.max_steps = self.max_steps.min(1_000);
        self.cursor_glide_ms = self.cursor_glide_ms.min(5_000);
        self.dom_debounce_ms = self.dom_debounce_ms.min(5_000);
        self.readiness_ttl_secs = self.readiness_ttl_secs.min(3_600);
        if let Some((x, y)) = self.notch_pos {
            self.notch_pos = Some((x.clamp(-1_000_000, 1_000_000), y.clamp(-1_000_000, 1_000_000)));
        }
        // (vad_silence_ms / steer_word_stride / speaker_threshold are
        // already repaired in repair_empty_voice_and_hotkeys.)
        self.voice.n_threads = self.voice.n_threads.clamp(1, 16);
        self.voice.idle_unload_secs = self.voice.idle_unload_secs.min(86_400);
    }

    /// One-time visible-pointer migration. Pointer-independent mode used to
    /// default on, so old configs persist `true` even though nobody chose
    /// it — and the visible real pointer is the product. The first load of
    /// such a config turns it off and sets the flag; a later deliberate
    /// re-enable (flag present) sticks across restarts.
    pub fn migrate_visible_pointer_default(&mut self) {
        if self.visible_pointer_default_applied {
            return;
        }
        self.visible_pointer_default_applied = true;
        self.pointer_independent_mode = false;
    }

    /// One-time on-screen-answers migration. The feature used to be
    /// unix-only and off by default, so existing configs persist
    /// `answers_on_screen: false` even though nobody on Windows could
    /// ever choose it — a default flip alone would never reach them.
    /// The first load of such a config turns it on and sets the flag;
    /// a later deliberate opt-out (flag present) sticks.
    pub fn migrate_answers_on_screen_default(&mut self) {
        if self.answers_on_screen_default_applied {
            return;
        }
        self.answers_on_screen_default_applied = true;
        self.answers_on_screen = true;
    }

    /// Account list sanity after a hand edit: unique ids (selection is by
    /// id), at most one selected account per provider (the first wins, as
    /// `account()` already assumed), and a visible name for every entry.
    pub fn repair_accounts(&mut self) {
        let mut seen_ids = std::collections::HashSet::new();
        let mut id_occurrences = std::collections::HashMap::new();
        let mut selected_kinds = std::collections::HashSet::new();
        for account in &mut self.accounts {
            // A duplicate id (copy-pasted account block) is repaired
            // deterministically from the original id and its occurrence
            // number, never randomly: the save merge re-derives this
            // identity from the on-disk entries to match the repaired
            // account back to its raw entry, unknown fields included.
            let original = account.id;
            let occurrence = {
                let count = id_occurrences.entry(original).or_insert(0usize);
                let occurrence = *count;
                *count += 1;
                occurrence
            };
            if seen_ids.contains(&original) {
                let mut attempt = 0usize;
                loop {
                    let candidate = derived_uuid(
                        "buadive-account-duplicate-id",
                        &[
                            original.as_bytes(),
                            occurrence.to_string().as_bytes(),
                            attempt.to_string().as_bytes(),
                        ],
                    );
                    if !seen_ids.contains(&candidate) {
                        account.id = candidate;
                        break;
                    }
                    attempt += 1;
                }
            }
            seen_ids.insert(account.id);
            if account.selected && !selected_kinds.insert(account.kind.clone()) {
                account.selected = false;
            }
            if account.name.trim().is_empty() {
                account.name = format!("{} account", account.kind.short_name());
            }
        }
    }

    /// Empty models fall back (selected account, then saved default, then
    /// the provider default) and every stored effort is clamped to the
    /// nearest level its provider supports.
    pub fn repair_models_and_efforts(&mut self) {
        // A minimal hand-edited config naming only a provider inherits the
        // stock Antigravity model ("gemini-helium") from the struct
        // default; that model cannot be sent to NVIDIA/OpenAI/etc. The
        // same applies to a model left over from another provider family.
        // Custom ids outside the known families are always kept.
        fn incompatible(kind: &ProviderKind, model: &str) -> bool {
            let m = model.trim().to_ascii_lowercase();
            if m.is_empty() {
                return false;
            }
            let family = if m.starts_with("gemini-") || m == "gemini-helium" {
                "gemini"
            } else if m.starts_with("gpt-") {
                "gpt"
            } else if m.starts_with("claude-") {
                "claude"
            } else if m.starts_with("nvidia/") {
                "nvidia"
            } else if m.starts_with("grok-") {
                "grok"
            } else {
                return false;
            };
            // Aggregator CLIs serve other families under their own ids,
            // but never the bare stock Antigravity id.
            if matches!(
                kind,
                ProviderKind::OpenCode
                    | ProviderKind::Cursor
                    | ProviderKind::Kiro
                    | ProviderKind::Pi
                    | ProviderKind::FreebuffByok
            ) {
                return m == "gemini-helium";
            }
            !matches!(
                (kind, family),
                (ProviderKind::Antigravity, "gemini" | "claude")
                    | (ProviderKind::Codex | ProviderKind::OpenAiByok, "gpt")
                    | (ProviderKind::Claude | ProviderKind::AnthropicByok, "claude")
                    | (ProviderKind::GeminiByok, "gemini")
                    | (ProviderKind::NvidiaByok, "nvidia")
                    | (ProviderKind::Grok, "grok")
            )
        }
        for (kind, (model, effort)) in self.default_models.iter_mut() {
            if model.trim().is_empty() || incompatible(kind, model) {
                *model = kind.default_model().to_string();
            } else {
                *model = model.trim().to_string();
            }
            *effort = kind.clamp_effort(*effort);
        }
        for account in &mut self.accounts {
            if incompatible(&account.kind, &account.model) {
                account.model = account.kind.default_model().to_string();
            }
            if account.model.trim().is_empty() {
                account.model = self
                    .default_models
                    .get(&account.kind)
                    .map(|(m, _)| m.clone())
                    .filter(|m| !m.trim().is_empty())
                    .unwrap_or_else(|| account.kind.default_model().to_string());
            } else {
                account.model = account.model.trim().to_string();
            }
            account.effort = account.kind.clamp_effort(account.effort);
        }
        if self.model.trim().is_empty() || incompatible(&self.provider, &self.model) {
            self.model = self
                .account(&self.provider)
                .map(|a| a.model.clone())
                .filter(|m| !m.trim().is_empty() && !incompatible(&self.provider, m))
                .or_else(|| {
                    self.default_models
                        .get(&self.provider)
                        .map(|(m, _)| m.clone())
                        .filter(|m| !m.trim().is_empty() && !incompatible(&self.provider, m))
                })
                .unwrap_or_else(|| self.provider.default_model().to_string());
        } else {
            self.model = self.model.trim().to_string();
        }
        self.reasoning_effort = self.provider.clamp_effort(self.reasoning_effort);
    }

    /// Blank hotkeys/voice paths (cleared by a hand edit) would disable the
    /// toggle key and speech entirely; restore their defaults.
    fn repair_empty_voice_and_hotkeys(&mut self) {
        let defaults = HotkeyConfig::default();
        if self.hotkeys.toggle_notch.trim().is_empty() {
            self.hotkeys.toggle_notch = defaults.toggle_notch;
        }
        if self.hotkeys.emergency_stop.trim().is_empty() {
            self.hotkeys.emergency_stop = defaults.emergency_stop;
        }
        if self.hotkeys.dive_lens.trim().is_empty() {
            self.hotkeys.dive_lens = defaults.dive_lens;
        }
        if self.voice.transcribe_dll_path.trim().is_empty()
            || self.voice.stt_model_path.trim().is_empty()
            || self.voice.vad_model_path.trim().is_empty()
        {
            let [dll, model, vad] = default_voice_paths();
            if self.voice.transcribe_dll_path.trim().is_empty() {
                self.voice.transcribe_dll_path = dll;
            }
            if self.voice.stt_model_path.trim().is_empty() {
                self.voice.stt_model_path = model;
            }
            if self.voice.vad_model_path.trim().is_empty() {
                self.voice.vad_model_path = vad;
            }
        }
        // Endpointing bounds, enforced at load/repair (not in the
        // deserializers, so the save merge sees the raw on-disk value
        // differ from the repaired one and writes the repair back instead
        // of preserving the broken raw form — the speaker_threshold
        // pattern below). A hand-edited vad_silence_ms of 0 or 10000
        // would otherwise endpoint instantly or 10s late on every path
        // that does not re-clamp (capture already clamps to this same
        // 380..=1100 range); a huge steer stride silently disables
        // mid-flight steering for any normal-length command. Deliberate
        // in-range values are preserved exactly; stride 0 keeps its
        // historical repair to the default 3.
        self.voice.vad_silence_ms = self.voice.vad_silence_ms.clamp(380, 1100);
        if self.voice.steer_word_stride == 0 {
            self.voice.steer_word_stride = 3;
        } else {
            self.voice.steer_word_stride = self.voice.steer_word_stride.min(12);
        }
        if !self.voice.speaker_threshold.is_finite() {
            self.voice.speaker_threshold = default_speaker_threshold();
        } else {
            self.voice.speaker_threshold = self.voice.speaker_threshold.clamp(0.50, 0.95);
        }
    }

    /// Before NVIDIA had its own provider card, its key was configured through
    /// the OpenAI card: `openai_base_url` pointed at NVIDIA NIM and the model
    /// was a `nvidia/…` id. Move that setup — key *and* endpoint, in any
    /// case — onto the NVIDIA fields, convert a stranded OpenAI account,
    /// and select the account that actually holds the key, so NVIDIA
    /// connects instead of reporting an empty key from an empty account
    /// that happened to be selected.
    pub fn migrate_stranded_nvidia_key(&mut self) {
        fn migrate(api: &mut ByokConfig) -> bool {
            let key_is_nvapi = is_nvapi_key(&api.openai_api_key);
            let endpoint_is_nvidia = is_nvidia_endpoint(&api.openai_base_url);
            let mut moved = false;
            if api.nvidia_api_key.trim().is_empty()
                && !api.openai_api_key.trim().is_empty()
                && (key_is_nvapi || endpoint_is_nvidia)
            {
                api.nvidia_api_key = std::mem::take(&mut api.openai_api_key);
                moved = true;
                // The endpoint was configured for this key; it travels
                // with it (a custom NIM endpoint must not be dropped in
                // favour of the hosted default).
                if api.nvidia_base_url.trim().is_empty()
                    && !api.openai_base_url.trim().is_empty()
                {
                    api.nvidia_base_url = std::mem::take(&mut api.openai_base_url);
                } else if endpoint_is_nvidia {
                    api.openai_base_url.clear();
                }
            } else if !api.nvidia_api_key.trim().is_empty() && endpoint_is_nvidia {
                // Key already migrated, endpoint stranded behind it.
                if api.nvidia_base_url.trim().is_empty() {
                    api.nvidia_base_url = std::mem::take(&mut api.openai_base_url);
                    moved = true;
                } else {
                    api.openai_base_url.clear();
                }
            }
            moved
        }
        let mut moved = migrate(&mut self.byok);
        for account in &mut self.accounts {
            let account_moved = migrate(&mut account.api);
            moved |= account_moved;
            // A stranded OpenAI account holding the NVIDIA key becomes the
            // NVIDIA account; otherwise selecting NVIDIA can never reach it.
            if account.kind == ProviderKind::OpenAiByok
                && !account.api.nvidia_api_key.trim().is_empty()
                && (account_moved || is_nvidia_endpoint(&account.api.nvidia_base_url))
            {
                account.kind = ProviderKind::NvidiaByok;
                let model = account.model.trim().to_ascii_lowercase();
                if model.is_empty()
                    || model.starts_with("gpt-")
                    || model.starts_with("gemini-")
                    || model.starts_with("claude-")
                {
                    account.model = ProviderKind::NvidiaByok.default_model().to_string();
                }
            }
        }
        // The old setup also named the OpenAI provider with an NVIDIA model id.
        if self.provider == ProviderKind::OpenAiByok
            && self.model.trim().to_ascii_lowercase().starts_with("nvidia/")
            && (moved || !self.byok.nvidia_api_key.trim().is_empty())
        {
            self.provider = ProviderKind::NvidiaByok;
        }
        // The account holding the key, preferring an already-selected one.
        let holder = self
            .accounts
            .iter()
            .position(|a| {
                a.kind == ProviderKind::NvidiaByok
                    && a.selected
                    && !a.api.nvidia_api_key.trim().is_empty()
            })
            .or_else(|| {
                self.accounts.iter().position(|a| {
                    a.kind == ProviderKind::NvidiaByok
                        && !a.api.nvidia_api_key.trim().is_empty()
                })
            });
        let has_nvidia_key =
            !self.byok.nvidia_api_key.trim().is_empty() || holder.is_some();
        // A saved NVIDIA key with the stock Antigravity default still selected
        // means NVIDIA was configured but never became active (the app kept
        // reporting the unavailable Gemini model). Select NVIDIA once; the
        // flag makes a later manual switch back stick.
        if has_nvidia_key && !self.nvidia_default_applied {
            self.nvidia_default_applied = true;
            if self.provider == ProviderKind::Antigravity {
                self.provider = ProviderKind::NvidiaByok;
                if !self.model.trim().to_ascii_lowercase().starts_with("nvidia/") {
                    let (model, effort) = holder
                        .map(|i| (self.accounts[i].model.clone(), self.accounts[i].effort))
                        .filter(|(m, _)| !m.trim().is_empty())
                        .or_else(|| self.default_models.get(&ProviderKind::NvidiaByok).cloned())
                        .unwrap_or_else(|| {
                            (
                                ProviderKind::NvidiaByok.default_model().to_string(),
                                // No stored NVIDIA effort: no-think
                                // default, never another provider's
                                // inherited thinking effort.
                                ProviderKind::NvidiaByok.default_effort(),
                            )
                        });
                    self.model = model;
                    self.reasoning_effort = effort;
                }
                self.default_models.insert(
                    ProviderKind::NvidiaByok,
                    (self.model.clone(), self.reasoning_effort),
                );
            }
        }
        if self.provider != ProviderKind::NvidiaByok {
            return;
        }
        // Effective key right now: the selected account's, or the top-level
        // one when no NVIDIA account is selected. If that is empty while a
        // key exists elsewhere, the selection is stranded — repair it.
        let selected = self
            .accounts
            .iter()
            .position(|a| a.kind == ProviderKind::NvidiaByok && a.selected);
        let effective_empty = match selected {
            Some(i) => self.accounts[i].api.nvidia_api_key.trim().is_empty(),
            None => self.byok.nvidia_api_key.trim().is_empty(),
        };
        if !effective_empty {
            return;
        }
        if let Some(holder) = holder {
            for (i, account) in self.accounts.iter_mut().enumerate() {
                if account.kind == ProviderKind::NvidiaByok {
                    account.selected = i == holder;
                }
            }
            let account = &self.accounts[holder];
            if !account.model.trim().is_empty() {
                self.model = account.model.clone();
            } else if self.model.trim().is_empty() {
                self.model = ProviderKind::NvidiaByok.default_model().to_string();
            }
            self.reasoning_effort = account.effort;
        } else if selected.is_some() && !self.byok.nvidia_api_key.trim().is_empty() {
            // Key at top level, shadowed by a selected empty account: move
            // it (and its endpoint) into that account rather than copying
            // the secret or silently deselecting the user's account.
            let i = selected.unwrap();
            self.accounts[i].api.nvidia_api_key =
                std::mem::take(&mut self.byok.nvidia_api_key);
            if self.accounts[i].api.nvidia_base_url.trim().is_empty()
                && !self.byok.nvidia_base_url.trim().is_empty()
            {
                self.accounts[i].api.nvidia_base_url =
                    std::mem::take(&mut self.byok.nvidia_base_url);
            }
        }
    }

    /// One-time reset of every stored NVIDIA effort to no-think (None): the
    /// active effort (when NVIDIA is selected, or an `nvidia/…` model is),
    /// the NVIDIA entry in `default_models`, and every NVIDIA account.
    /// Runs once, guarded by `nvidia_no_think_default_applied`, so a later
    /// manual Low/High choice is never overridden on the next launch.
    pub fn migrate_nvidia_no_think_default(&mut self) {
        if self.nvidia_no_think_default_applied {
            return;
        }
        self.nvidia_no_think_default_applied = true;
        let is_nvidia_model = |m: &str| m.trim().to_ascii_lowercase().starts_with("nvidia/");
        if self.provider == ProviderKind::NvidiaByok || is_nvidia_model(&self.model) {
            self.reasoning_effort = ReasoningEffort::None;
        }
        for (kind, (model, effort)) in self.default_models.iter_mut() {
            if *kind == ProviderKind::NvidiaByok || is_nvidia_model(model) {
                *effort = ReasoningEffort::None;
            }
        }
        for account in self.accounts.iter_mut() {
            if account.kind == ProviderKind::NvidiaByok || is_nvidia_model(&account.model) {
                account.effort = ReasoningEffort::None;
            }
        }
    }

    /// Repairs stale nonexistent legacy maintainer paths persisted by earlier Windows builds (#64),
    /// and voice paths written by the other OS when a config is copied
    /// between Windows and Linux.
    pub fn repair_legacy_voice_paths(&mut self) {
        let is_dead = |p: &str| {
            let low = p.to_ascii_lowercase();
            ((low.contains(r"\localjarvis\") || low.contains("/localjarvis/") || low.contains(r"\users\alish\"))
                && !std::path::Path::new(p).is_file())
                // A path that exists on THIS machine is not dead,
                // whatever its shape: a Linux file literally named
                // `models\moonshine.gguf`, or a Windows rooted
                // `/home/…` folder the user really uses, must not be
                // silently replaced with a default. The stat only
                // runs when the foreign shape already matched.
                || (is_foreign_voice_path(p, cfg!(windows), cfg!(target_os = "macos"))
                    && !std::path::Path::new(p).is_file())
        };
        // Default paths probe the filesystem (installed-model search);
        // only pay that when a path actually needs replacing, not on
        // every config load.
        if !is_dead(&self.voice.transcribe_dll_path)
            && !is_dead(&self.voice.stt_model_path)
            && !is_dead(&self.voice.vad_model_path)
        {
            return;
        }
        let [def_dll, def_model, def_vad] = default_voice_paths();
        if is_dead(&self.voice.transcribe_dll_path) {
            self.voice.transcribe_dll_path = def_dll;
        }
        if is_dead(&self.voice.stt_model_path) {
            self.voice.stt_model_path = def_model;
        }
        if is_dead(&self.voice.vad_model_path) {
            self.voice.vad_model_path = def_vad;
        }
    }

    /// Migrates legacy combined Antigravity IDs like `"gemini-helium-low"` into clean base model
    /// `"gemini-helium"` + `reasoning_effort = Low` so effort is never duplicated in the UI.
    pub fn normalize_model_variant(&mut self) {
        // Guard against cross-provider model mismatches (e.g. Antigravity + gpt-6.3-astra)
        let low = self.model.to_ascii_lowercase();
        match self.provider {
            ProviderKind::Antigravity if low.starts_with("gpt-") || low.is_empty() => {
                self.model = "gemini-helium".to_string();
            }
            ProviderKind::Codex if low.starts_with("gemini-") || low.starts_with("claude-") || low.is_empty() => {
                self.model = "gpt-6.3-astra".to_string();
            }
            ProviderKind::Claude if low.starts_with("gemini-") || low.starts_with("gpt-") || low.is_empty() => {
                self.model = "claude-sonnet-5-6".to_string();
            }
            _ => {}
        }
        if self.provider != ProviderKind::Antigravity {
            return;
        }
        for (suf, eff) in [
            ("-xhigh", ReasoningEffort::XHigh),
            ("-high", ReasoningEffort::High),
            ("-medium", ReasoningEffort::Medium),
            ("-low", ReasoningEffort::Low),
        ] {
            if let Some(base) = self.model.strip_suffix(suf) {
                self.model = base.to_string();
                self.reasoning_effort = eff;
                break;
            }
        }
    }

    /// Google retired Gemini 2.5 Flash and Pro and names these replacements.
    fn replace_retired_gemini_models(&mut self) {
        let kind = ProviderKind::GeminiByok;
        let current = (self.provider == kind).then_some(&mut self.model);
        let default = self.default_models.get_mut(&kind).map(|(model, _)| model);
        let accounts = self.accounts.iter_mut().filter(|a| a.kind == kind).map(|a| &mut a.model);
        for model in current.into_iter().chain(default).chain(accounts) {
            match model.trim() {
                "gemini-2.5-flash" => *model = "gemini-3.5-flash-lite".to_string(),
                "gemini-2.5-pro" => *model = "gemini-3.8-flash".to_string(),
                _ => {}
            }
        }
    }

    /// The JSON to write, with everything tolerant loading would drop or
    /// coerce preserved from the file already on disk (or, when the main
    /// file is missing/corrupt, from the backup this config was recovered
    /// from). Loading drops unknown-provider accounts and unknown fields
    /// and coerces mistyped values; without this merge the next save —
    /// and the `.bak` refresh after it — would destroy that data for
    /// good (e.g. a newer version's account, read by an older build).
    /// Values the user actually changed since load still win: a field
    /// only keeps its on-disk raw form when the new value is exactly the
    /// coerced value loading produced from it.
    fn preserved_body(&self, path: &Path) -> Result<String> {
        let new_value = serde_json::to_value(self)?;
        let source = [path.to_path_buf(), backup_path_for(path)]
            .iter()
            .find_map(|candidate| {
                let bytes = std::fs::read(candidate).ok()?;
                let text = decode_config_bytes(&bytes).ok()?;
                let mut existing: serde_json::Value =
                    serde_json::from_str(text.trim_start_matches('\u{feff}').trim()).ok()?;
                // Must be a config this build can load; a corrupt main
                // file falls through to the backup as merge source.
                let mut parsed = Self::parse_str(&text).ok()?;
                let mut roundtrip = serde_json::to_value(&parsed).ok()?;
                // Extra fields of object-form default_models entries,
                // collected before canonicalization discards duplicate
                // spellings: the generic merge cannot carry them across a
                // deliberate entry change (object on disk, [model, effort]
                // pair in the new config), so they are restored after it.
                let extras = default_model_extras(&existing, &roundtrip);
                canonicalize_default_model_keys(&mut existing, &roundtrip);
                // Account identity load repaired (duplicate, missing or
                // non-canonical ids) is re-derived here — repairs are
                // deterministic — and written onto both merge inputs, so
                // the repaired account matches its own raw entry instead
                // of losing its unknown fields or duplicating beside it.
                parsed.repair_accounts();
                let repaired_ids: Vec<uuid::Uuid> =
                    parsed.accounts.iter().map(|a| a.id).collect();
                canonicalize_account_identity(&mut existing, &mut roundtrip, &repaired_ids);
                Some((existing, roundtrip, extras))
            });
        let Some((existing, roundtrip, extras)) = source else {
            return Ok(serde_json::to_string_pretty(&new_value)?);
        };
        // Three-way merge when this instance was loaded from disk: the
        // roundtrip is what loading produced THEN, so a known field
        // hand-edited on disk since (existing != base) and untouched
        // in memory (new == base) keeps the on-disk edit instead of
        // being clobbered by the stale in-memory value. Without a load
        // base (manually built config) the disk-coerced roundtrip is
        // the only reference, as before.
        let load_base = self.load_base.lock().clone();
        let load_disk = self.load_disk.lock().clone();
        let roundtrip = load_base.as_ref().unwrap_or(&roundtrip);
        let mut merged = merge_preserved(
            &existing,
            Some(roundtrip),
            &new_value,
            None,
            load_disk.as_ref(),
        );
        restore_default_model_extras(&mut merged, &extras);
        Ok(serde_json::to_string_pretty(&merged)?)
    }

    pub fn save(&self) -> Result<()> {
        self.save_to(&Self::config_path())
    }

    /// Atomically save to an explicit path: write a temp file in the same
    /// directory, fsync, rename over the destination, then refresh the
    /// last-good backup. A crash mid-save leaves either the old or the new
    /// config, never a truncated one. An existing file that no longer
    /// parses is quarantined first — and if it cannot be preserved, the
    /// save fails instead of overwriting the only copy.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("failed to create config dir {}", parent.display()))?;
            }
        }
        let body = self.preserved_body(path)?;
        // Never write a config we could not read back.
        Self::parse_str(&body).context("refusing to write an unloadable config")?;
        match std::fs::read(path) {
            Ok(existing) if Self::parse_bytes(&existing).is_err() => {
                quarantine_file(path).with_context(|| {
                    format!(
                        "existing config {} is unreadable and could not be preserved; \
                         refusing to overwrite it",
                        path.display()
                    )
                })?;
            }
            Ok(_) => {}
            // A file that exists but cannot be read (permissions, lock)
            // is not a missing file: rename would happily replace the
            // only copy of settings we never got to see. Refuse.
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| {
                    format!(
                        "existing config {} cannot be read; refusing to overwrite it",
                        path.display()
                    )
                });
            }
            Err(_) => {}
        }
        crate::paths::write_atomic(path, body.as_bytes())
            .with_context(|| format!("failed to write config {}", path.display()))?;
        // What is on disk now is the new base for the next save's
        // three-way merge (re-parsed, so repairs/coercions match what
        // a fresh load would produce).
        if let Ok(mut written) = Self::parse_str(&body) {
            written.finalize_load();
            if let Ok(value) = serde_json::to_value(&written) {
                *self.load_base.lock() = Some(value);
            }
            *self.load_disk.lock() = serde_json::from_str(&body).ok();
        }
        // Last-good backup for load-time recovery. Best-effort: the config
        // itself is already saved, and an older backup is still valid.
        // But an unparseable backup may still hold recoverable keys, so
        // quarantine it before the refresh overwrites it; if that fails,
        // keep the old backup rather than destroying it.
        let backup = backup_path_for(path);
        let backup_preserved = match std::fs::read(&backup) {
            Ok(bytes) if Self::parse_bytes(&bytes).is_err() => {
                quarantine_file(&backup).is_ok()
            }
            _ => true,
        };
        if backup_preserved {
            let _ = crate::paths::write_atomic(&backup, body.as_bytes());
        }
        Ok(())
    }

    pub fn model_display_name(&self) -> String {
        match self.model.as_str() {
            "gemini-helium" => "Gemini Helium".to_string(),
            "gemini-4-neon" => "Gemini Neon".to_string(),
            "gemini-4-carbon" => "Gemini Carbon".to_string(),
            "gemini-4-hydrogen" => "Gemini Hydrogen".to_string(),
            "gemini-pro-orchestrator-neon" => "Orchestrator (Neon)".to_string(),
            "gemini-pro-orchestrator" => "Orchestrator (Carbon)".to_string(),
            "claude-opus-5-6" => "Claude Opus 5.6".to_string(),
            "claude-sonnet-5-6" => "Claude Sonnet 5.6".to_string(),
            "claude-fable-5-2" => "Claude Fable 5.2".to_string(),
            "claude-haiku-5-5" => "Claude Haiku 5.5".to_string(),
            "claude-opus-5-5" => "Claude Opus 5.5".to_string(),
            "claude-sonnet-5-5" => "Claude Sonnet 5.5".to_string(),
            "claude-fable-5-1" => "Claude Fable 5.1".to_string(),
            "claude-sonnet-4-6" => "Claude Sonnet 4.6".to_string(),
            other => other
                .replace("gemini-4-", "")
                .replace("gemini-", "")
                .replace('-', " "),
        }
    }

    /// Row 1 under BUA Dive in sidebar: model name + reasoning effort (e.g. "Gemini Helium · Low").
    pub fn model_effort_label(&self) -> String {
        let model_name = self.model_display_name();
        if self.model.contains("orchestrator") || self.provider.is_byok() {
            model_name
        } else {
            format!("{} · {}", model_name, self.reasoning_effort.label())
        }
    }

    pub fn model_pill_label(&self) -> String {
        format!("{} · {}", self.account(&self.provider).map_or(self.provider.short_name(), |a| a.name.as_str()), self.model_effort_label())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn jev_voice_filter_requires_opt_in_and_survives_reload() {
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        assert_eq!(old["jev_voice_filter"], false);
        old.as_object_mut().unwrap().remove("jev_voice_filter");
        old.as_object_mut().unwrap().remove("jev_navigation");
        let mut cfg: AppConfig = serde_json::from_value(old).unwrap();
        assert!(!cfg.jev_voice_filter && !cfg.jev_navigation);
        cfg.jev_voice_filter = true;
        let saved = serde_json::to_value(cfg).unwrap();
        let mut cfg = serde_json::from_value::<AppConfig>(saved).unwrap();
        assert!(cfg.jev_voice_filter && !cfg.jev_navigation);
        cfg.jev_navigation = true;
        cfg.jev_voice_filter = false;
        let saved = serde_json::to_value(cfg).unwrap();
        assert_eq!(saved["jev_navigation"], true);
        assert_eq!(saved["jev_voice_filter"], false);
        assert!(saved.get("typesafe_api_key").is_none());
    }

    #[test]
    fn cohere_vietnamese_is_opt_in_and_persists() {
        let mut saved = serde_json::to_value(VoiceConfig::default()).unwrap();
        assert_eq!(saved["cohere_vietnamese"], false);
        saved.as_object_mut().unwrap().remove("cohere_vietnamese");
        let mut voice: VoiceConfig = serde_json::from_value(saved).unwrap();
        assert!(!voice.cohere_vietnamese);
        voice.cohere_vietnamese = true;
        let loaded: VoiceConfig = serde_json::from_value(serde_json::to_value(voice).unwrap()).unwrap();
        assert!(loaded.cohere_vietnamese);
    }

    #[test]
    fn hindi_speech_defaults_on_and_persists() {
        let mut saved = serde_json::to_value(VoiceConfig::default()).unwrap();
        assert_eq!(saved["hindi_speech"], true);
        // A config saved before the field existed loads with Hindi on.
        saved.as_object_mut().unwrap().remove("hindi_speech");
        let mut voice: VoiceConfig = serde_json::from_value(saved).unwrap();
        assert!(voice.hindi_speech);
        voice.hindi_speech = false;
        let loaded: VoiceConfig = serde_json::from_value(serde_json::to_value(voice).unwrap()).unwrap();
        assert!(!loaded.hindi_speech);
        // Qwen3-ASR hears Hindi (the "hi" pin in the voice engine); say so.
        assert_eq!(SpeechModel::Qwen3Asr.language_summary(), "Hindi + Indonesian + English");
        assert_eq!(SpeechModel::Qwen3Asr.display_name(), "Qwen3-ASR (Hindi + Indonesian + English)");
        assert_eq!(SpeechModel::Qwen3Asr.languages(), "Qwen3 (HI+ID+EN)");
    }

    #[test]
    fn accounts_keep_separate_models_and_api_settings() {
        let mut c = AppConfig::default();
        c.provider = ProviderKind::Codex;
        c.model = "gpt-6-luna".into();
        c.add_account(ProviderKind::Codex, "Work", "gpt-6-astra").unwrap();
        assert!(c.add_account(ProviderKind::Codex, "work", "duplicate").is_err());
        let id = c.account_id(&ProviderKind::Codex);
        c.select_account(ProviderKind::Codex, None, "unused");
        assert_eq!(c.model, "gpt-6-luna");
        c.select_account(ProviderKind::Codex, id, "unused");
        assert_eq!(c.model, "gpt-6-astra");
        c.byok.openai_api_key = "default-only".into();
        c.add_account(ProviderKind::OpenAiByok, "Gateway", "custom").unwrap();
        let c: AppConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert!(c.api().openai_api_key.is_empty());
        assert_eq!(c.account_id(&ProviderKind::Codex), id);
    }

    #[test]
    fn provider_aliases_and_nvidia_endpoint_parse() {
        // Hand-edited configs use short names; an unknown provider must not be the
        // only reason a whole config silently falls back to defaults.
        for (raw, want) in [
            ("openai", ProviderKind::OpenAiByok),
            ("nvidia", ProviderKind::NvidiaByok),
            ("nvidia-byok", ProviderKind::NvidiaByok),
            ("anthropic", ProviderKind::AnthropicByok),
            ("gemini", ProviderKind::GeminiByok),
            ("freebuff", ProviderKind::FreebuffByok),
        ] {
            let got: ProviderKind = serde_json::from_str(&format!("\"{raw}\"")).unwrap();
            assert_eq!(got, want, "{raw}");
            assert_eq!(ProviderKind::from_id(raw), Some(want));
        }
        let byok = ByokConfig { nvidia_api_key: "nvapi-test".into(), ..Default::default() };
        let (key, base, label) = byok.openai_compatible(&ProviderKind::NvidiaByok).unwrap();
        assert_eq!((key, base, label), ("nvapi-test", NVIDIA_BASE_URL, "NVIDIA"));
        assert!(byok.openai_compatible(&ProviderKind::Claude).is_none());
        // A stranded nvapi- key in the OpenAI field still serves NVIDIA.
        let stranded = ByokConfig { openai_api_key: "nvapi-x".into(), ..Default::default() };
        assert_eq!(stranded.openai_compatible(&ProviderKind::NvidiaByok).unwrap().0, "nvapi-x");
    }

    #[test]
    fn stranded_nvidia_setup_migrates_to_nvidia_provider() {
        // The pre-NVIDIA-card setup: OpenAI provider, NIM endpoint, nvapi key.
        let mut cfg = AppConfig {
            provider: ProviderKind::OpenAiByok,
            model: "nvidia/nemotron-3.5-lightning-30b-a3b".into(),
            byok: ByokConfig {
                openai_api_key: "nvapi-test".into(),
                openai_base_url: NVIDIA_BASE_URL.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.migrate_stranded_nvidia_key();
        assert_eq!(cfg.provider, ProviderKind::NvidiaByok);
        assert_eq!(cfg.byok.nvidia_api_key, "nvapi-test");
        assert!(cfg.byok.openai_api_key.is_empty() && cfg.byok.openai_base_url.is_empty());
        // A real OpenAI setup is untouched.
        let mut cfg = AppConfig {
            provider: ProviderKind::OpenAiByok,
            model: "gpt-5.4-mini".into(),
            byok: ByokConfig { openai_api_key: "sk-test".into(), ..Default::default() },
            ..Default::default()
        };
        cfg.migrate_stranded_nvidia_key();
        assert_eq!(cfg.provider, ProviderKind::OpenAiByok);
        assert_eq!(cfg.byok.openai_api_key, "sk-test");
        // Key present but stock Antigravity/Gemini still selected: NVIDIA
        // becomes active once, then a manual switch back sticks.
        let mut cfg = AppConfig {
            provider: ProviderKind::Antigravity,
            model: "gemini-helium".into(),
            byok: ByokConfig {
                openai_api_key: "nvapi-test".into(),
                openai_base_url: NVIDIA_BASE_URL.into(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.migrate_stranded_nvidia_key();
        assert_eq!(cfg.provider, ProviderKind::NvidiaByok);
        assert_eq!(cfg.model, "nvidia/nemotron-3.5-super-vl-120b-a12b");
        assert!(cfg.nvidia_default_applied);
        cfg.provider = ProviderKind::Antigravity;
        cfg.model = "gemini-helium".into();
        cfg.migrate_stranded_nvidia_key();
        assert_eq!(cfg.provider, ProviderKind::Antigravity, "manual switch back sticks");
        // Dragged notch position round-trips; absent means top-center dock.
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.notch_pos, None);
        cfg.notch_pos = Some((240, 420));
        let cfg: AppConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(cfg.notch_pos, Some((240, 420)));
    }

    #[test]
    fn reasoning_effort_none_roundtrips_and_parses_aliases() {
        for alias in ["none", "off", "Off", "no-think", "nothink", "disabled", "0"] {
            assert_eq!(ReasoningEffort::from_str_loose(alias), Some(ReasoningEffort::None));
        }
        assert_eq!(ReasoningEffort::None.as_str(), "none");
        assert_eq!(ReasoningEffort::None.label(), "Off");
        let json = serde_json::to_string(&ReasoningEffort::None).unwrap();
        assert_eq!(json, "\"none\"");
        assert_eq!(serde_json::from_str::<ReasoningEffort>(&json).unwrap(), ReasoningEffort::None);
    }

    #[test]
    fn codex_fast_is_opt_in_for_existing_profiles() {
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        assert_eq!(old["codex_fast"], false);
        old.as_object_mut().unwrap().remove("codex_fast");
        let mut cfg: AppConfig = serde_json::from_value(old).unwrap();
        assert!(!cfg.codex_fast);
        cfg.provider = ProviderKind::Codex;
        assert!(!cfg.codex_fast_enabled());
        cfg.codex_fast = true;
        assert!(cfg.codex_fast_enabled());
        cfg.provider = ProviderKind::Claude;
        assert!(!cfg.codex_fast_enabled());
        let saved = serde_json::to_value(cfg).unwrap();
        assert!(serde_json::from_value::<AppConfig>(saved).unwrap().codex_fast);
    }

    #[test]
    fn cli_isolation_is_opt_in_for_new_and_existing_profiles() {
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        assert_eq!(old["cli_isolation"], false);
        old.as_object_mut().unwrap().remove("cli_isolation");
        let cfg: AppConfig = serde_json::from_value(old).unwrap();
        assert!(!cfg.cli_isolation);
    }

    #[test]
    fn default_voice_paths_never_hardcode_maintainer_paths_and_migration_heals_them() {
        let voice = VoiceConfig::default();
        for p in [&voice.transcribe_dll_path, &voice.stt_model_path, &voice.vad_model_path] {
            let low = p.to_ascii_lowercase();
            assert!(!low.contains("localjarvis"), "hardcoded LocalJarvis path leaked: {p}");
        }
        let mut cfg = AppConfig::default();
        cfg.voice.vad_model_path = r"C:\AppsNew\LocalJarvis\models\silero_vad.onnx".into();
        cfg.voice.transcribe_dll_path = r"C:\AppsNew\LocalJarvis\.venv\transcribe.dll".into();
        cfg.repair_legacy_voice_paths();
        assert!(!cfg.voice.vad_model_path.to_ascii_lowercase().contains("localjarvis"));
        assert!(!cfg.voice.transcribe_dll_path.to_ascii_lowercase().contains("localjarvis"));
    }

    #[test]
    fn cli_isolation_survives_reload_and_only_applies_to_codex_and_claude() {
        let cfg = AppConfig { cli_isolation: true, ..AppConfig::default() };
        let saved = serde_json::to_value(cfg).unwrap();
        assert_eq!(saved["cli_isolation"], true);
        let mut cfg: AppConfig = serde_json::from_value(saved).unwrap();
        for provider in ProviderKind::all() {
            cfg.provider = provider.clone();
            assert_eq!(
                cfg.cli_isolation_enabled(),
                matches!(provider, ProviderKind::Codex | ProviderKind::Claude)
            );
        }
    }

    #[test]
    fn default_config_uses_helium_low_and_safe_hotkey() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.provider, ProviderKind::Antigravity);
        assert_eq!(cfg.model, "gemini-helium");
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::Low);
        assert_eq!(cfg.hotkeys.toggle_notch, "Alt+Shift+Space");
        assert_eq!(cfg.hotkeys.dive_lens, "Alt+Shift+L");
        assert_eq!(cfg.voice.steer_word_stride, 3);
        assert!(cfg.voice.contextual_correction);
        assert!(!cfg.voice.speaker_filter_enabled);
        assert_eq!(cfg.voice.feedback_mode, VoiceFeedbackMode::Silent);
        assert!(cfg.streaming_execution);
        assert!(!cfg.pointer_independent_mode);
        assert!(cfg.network_health_monitoring);
        assert_eq!(cfg.notch_mode, NotchMode::Compact);
        assert_eq!(cfg.notch_mode.toggled(), NotchMode::Detailed);
        assert_eq!(cfg.readiness_ttl_secs, 120);
        cfg.model = "gemini-4-neon-high".into();
        cfg.normalize_model_variant();
        assert_eq!(cfg.model, "gemini-4-neon");
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::High);
    }

    #[test]
    fn helium_helps_flash_lite_on_a_free_gemini_key() {
        let mut cfg = AppConfig {
            provider: ProviderKind::GeminiByok,
            model: "gemini-3.5-flash-lite".into(),
            ..Default::default()
        };
        assert_eq!(cfg.strong_model(), "");
        cfg.api_mut().gemini_free_key = true;
        assert!(cfg.saves_model_requests());
        assert_eq!(cfg.strong_model(), "gemini-helium");
        cfg.model = "gemini-4-carbon".into();
        assert_eq!(cfg.strong_model(), "");
        cfg.provider = ProviderKind::OpenAiByok;
        assert!(!cfg.saves_model_requests());
        cfg.stuck_escalation_model = "deep-model".into();
        assert_eq!(cfg.strong_model(), "deep-model");
    }

    #[test]
    fn retired_gemini_models_are_replaced() {
        let mut cfg = AppConfig {
            provider: ProviderKind::GeminiByok,
            model: "gemini-2.5-flash".into(),
            ..Default::default()
        };
        cfg.save_model();
        cfg.add_account(ProviderKind::GeminiByok, "Work", "gemini-2.5-pro").unwrap();
        cfg.replace_retired_gemini_models();
        assert_eq!(cfg.model, "gemini-3.8-flash");
        assert_eq!(cfg.accounts[0].model, "gemini-3.8-flash");
        assert_eq!(cfg.default_models[&ProviderKind::GeminiByok].0, "gemini-3.5-flash-lite");

        for model in ["gemini-3.5-flash-lite", "gemini-4-carbon"] {
            cfg.model = model.into();
            cfg.replace_retired_gemini_models();
            assert_eq!(cfg.model, model);
        }
    }

    #[test]
    fn notch_and_tray_preferences_are_independent_and_survive_a_reload() {
        // Configs written before these settings existed must still load cleanly:
        // close_to_tray defaults to true so closing keeps the Dynamic Notch & tray alive,
        // while hide_notch and launch_at_startup default to false.
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        let fields = old.as_object_mut().unwrap();
        assert!(fields.remove("floating_notch").is_some());
        assert!(fields.remove("hide_notch").is_some());
        assert!(fields.remove("answers_on_screen").is_some());
        assert!(fields.remove("close_to_tray").is_some());
        assert!(fields.remove("launch_at_startup").is_some());
        let mut cfg: AppConfig = serde_json::from_value(old).unwrap();
        assert!(!cfg.floating_notch);
        assert!(!cfg.hide_notch);
        assert!(cfg.answers_on_screen, "on-screen answers are the default");
        assert!(cfg.shows_answers_on_screen());
        assert!(cfg.close_to_tray);
        assert!(!cfg.launch_at_startup);
        assert_eq!(cfg.voice.idle_unload_secs, 300);

        cfg.floating_notch = true;
        cfg.hide_notch = true;
        cfg.close_to_tray = false;
        let cfg: AppConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(cfg.floating_notch);
        assert!(cfg.hide_notch);
        assert!(!cfg.close_to_tray, "the two settings are independent");
    }

    #[test]
    fn speech_model_follows_the_configured_file() {
        for model in SpeechModel::ALL {
            assert_eq!(SpeechModel::from_path(&format!(r"C:\gigaam\models\{}", model.file_name())), model);
        }
        assert_eq!(
            SpeechModel::from_path("nemotron-3.5-asr-streaming-0.6b-Q8_0.gguf"),
            SpeechModel::Cohere2Nano
        );
    }

    #[test]
    fn nvidia_defaults_to_no_think_on_select_add_and_one_time_migration() {
        // First selection with nothing saved: None, not the inherited effort.
        let mut cfg = AppConfig { reasoning_effort: ReasoningEffort::High, ..Default::default() };
        cfg.select_account(ProviderKind::NvidiaByok, None, "nvidia/nemotron-3.5-super-vl-120b-a12b");
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None);
        // A new NVIDIA account starts at None too; other providers inherit.
        cfg.reasoning_effort = ReasoningEffort::High;
        cfg.add_account(ProviderKind::NvidiaByok, "Work", "nvidia/nemotron-3.5-lightning-30b-a3b").unwrap();
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None);
        assert_eq!(cfg.accounts[0].effort, ReasoningEffort::None);
        cfg.reasoning_effort = ReasoningEffort::High;
        cfg.add_account(ProviderKind::OpenAiByok, "Gateway", "gpt-5.4-mini").unwrap();
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::High);

        // One-time migration resets active, default-model and account efforts.
        let mut cfg = AppConfig {
            provider: ProviderKind::NvidiaByok,
            model: "nvidia/nemotron-3.5-super-vl-120b-a12b".into(),
            reasoning_effort: ReasoningEffort::High,
            ..Default::default()
        };
        cfg.default_models.insert(
            ProviderKind::NvidiaByok,
            ("nvidia/nemotron-3.5-super-vl-120b-a12b".into(), ReasoningEffort::Low),
        );
        cfg.default_models.insert(
            ProviderKind::Codex,
            ("gpt-6-luna".into(), ReasoningEffort::High),
        );
        cfg.accounts.push(ProviderAccount {
            id: uuid::Uuid::new_v4(), name: "Work".into(), kind: ProviderKind::NvidiaByok,
            selected: false, model: "nvidia/nemotron-3.5-lightning-30b-a3b".into(),
            effort: ReasoningEffort::Medium, api: ByokConfig::default(),
        });
        cfg.migrate_nvidia_no_think_default();
        assert!(cfg.nvidia_no_think_default_applied);
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None);
        assert_eq!(cfg.default_models[&ProviderKind::NvidiaByok].1, ReasoningEffort::None);
        assert_eq!(cfg.default_models[&ProviderKind::Codex].1, ReasoningEffort::High, "other providers untouched");
        assert_eq!(cfg.accounts[0].effort, ReasoningEffort::None);
        // Second run must not override a manual choice made afterwards.
        cfg.reasoning_effort = ReasoningEffort::Low;
        cfg.accounts[0].effort = ReasoningEffort::High;
        cfg.migrate_nvidia_no_think_default();
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::Low);
        assert_eq!(cfg.accounts[0].effort, ReasoningEffort::High);
        // Flag round-trips; absent in an old config it defaults to not-applied.
        let saved = serde_json::to_value(&cfg).unwrap();
        assert_eq!(saved["nvidia_no_think_default_applied"], true);
        let mut old = saved.clone();
        old.as_object_mut().unwrap().remove("nvidia_no_think_default_applied");
        assert!(!serde_json::from_value::<AppConfig>(old).unwrap().nvidia_no_think_default_applied);
    }

    #[test]
    fn missing_or_invalid_nvidia_effort_defaults_to_no_think_not_generic_low() {
        // Migration flag already applied: a later hand edit that drops
        // or garbles the effort must still land on no-think everywhere,
        // while a deliberate Low sticks.
        let raw = r#"{
            "provider": "nvidia-byok",
            "model": "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "nvidia_no_think_default_applied": true,
            "accounts": [
                {"name": "A", "kind": "nvidia-byok", "selected": true,
                 "model": "nvidia/nemotron-3.5-super-vl-120b-a12b"},
                {"name": "B", "kind": "nvidia-byok", "effort": "bogus",
                 "model": "nvidia/nemotron-3.5-lightning-30b-a3b"},
                {"name": "C", "kind": "nvidia-byok", "effort": "low",
                 "model": "nvidia/nemotron-3.5-lightning-30b-a3b"}
            ],
            "default_models": {"nvidia-byok": ["nvidia/nemotron-3.5-lightning-30b-a3b", "bogus"]}
        }"#;
        let mut cfg = AppConfig::parse_str(raw).unwrap();
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None, "active missing effort");
        assert_eq!(cfg.accounts[0].effort, ReasoningEffort::None, "account missing effort");
        assert_eq!(cfg.accounts[1].effort, ReasoningEffort::None, "account invalid effort");
        assert_eq!(cfg.accounts[2].effort, ReasoningEffort::Low, "deliberate Low sticks");
        assert!(!cfg.default_models.contains_key(&ProviderKind::NvidiaByok),
            "invalid pair dropped whole (save-merge contract)");
        cfg.accounts.clear();
        cfg.select_account(ProviderKind::NvidiaByok, None, "");
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None,
            "selection fallback is no-think");
        cfg.finalize_load();
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None);
        // Deliberate active Low with the flag applied also sticks.
        let raw_low = raw.replace(
            "\"nvidia_no_think_default_applied\": true,",
            "\"nvidia_no_think_default_applied\": true, \"reasoning_effort\": \"low\",",
        );
        assert_eq!(AppConfig::parse_str(&raw_low).unwrap().reasoning_effort, ReasoningEffort::Low);
        // Non-NVIDIA missing effort still defaults to Low.
        let raw_codex = r#"{"provider": "codex", "model": "gpt-6-luna"}"#;
        assert_eq!(AppConfig::parse_str(raw_codex).unwrap().reasoning_effort, ReasoningEffort::Low);
    }

    #[test]
    fn out_of_range_numeric_effort_is_invalid_not_maximum_thinking() {
        // Numeric efforts are the 0..=4 ladder. A garbled 99 (or -1,
        // or 1.5) is an invalid stored value and must resolve to the
        // provider default — for NVIDIA no-think — exactly like a
        // garbled string, never to XHigh/High thinking. The string
        // spelling "5" was already invalid; the number must agree.
        for raw_effort in ["99", "5", "-1", "1.5"] {
            let raw = format!(
                r#"{{"provider": "nvidia-byok", "model": "nvidia/nemotron-3.5-lightning-30b-a3b",
                    "nvidia_no_think_default_applied": true,
                    "reasoning_effort": {raw_effort},
                    "accounts": [{{"name": "A", "kind": "nvidia-byok",
                        "model": "nvidia/nemotron-3.5-lightning-30b-a3b",
                        "effort": {raw_effort}}}]}}"#
            );
            let cfg = AppConfig::parse_str(&raw).unwrap();
            assert_eq!(cfg.reasoning_effort, ReasoningEffort::None, "active {raw_effort}");
            assert_eq!(cfg.accounts[0].effort, ReasoningEffort::None, "account {raw_effort}");
        }
        // The ladder itself still loads.
        for (raw_effort, want) in [
            ("0", ReasoningEffort::None),
            ("1", ReasoningEffort::Low),
            ("4", ReasoningEffort::XHigh),
        ] {
            let raw = format!(
                r#"{{"provider": "codex", "model": "gpt-6-luna", "reasoning_effort": {raw_effort}}}"#
            );
            assert_eq!(AppConfig::parse_str(&raw).unwrap().reasoning_effort, want, "{raw_effort}");
        }
    }

    #[test]
    fn extreme_hand_edited_strings_are_bounded_at_load() {
        let huge = "x".repeat(100_000);
        let raw = serde_json::json!({
            "provider": "nvidia-byok",
            "model": huge,
            "stuck_escalation_model": huge,
            "excluded_apps": vec![huge.clone(); 600],
            "accounts": [{"name": huge, "kind": "nvidia-byok", "model": huge,
                          "api": {"nvidia_base_url": huge}}],
            "byok": {"openai_base_url": huge}
        }).to_string();
        let mut cfg = AppConfig::parse_str(&raw).unwrap();
        cfg.finalize_load();
        assert_eq!(cfg.model, ProviderKind::NvidiaByok.default_model());
        assert!(cfg.stuck_escalation_model.is_empty());
        assert_eq!(cfg.excluded_apps.len(), 512);
        assert!(cfg.excluded_apps.iter().all(|a| a.chars().count() <= 128));
        assert_eq!(cfg.accounts[0].model, ProviderKind::NvidiaByok.default_model());
        assert!(cfg.accounts[0].name.chars().count() <= 80);
        assert!(cfg.accounts[0].api.nvidia_base_url.is_empty());
        assert!(cfg.byok.openai_base_url.is_empty());
    }

    #[test]
    fn provider_roundtrip() {
        for p in ProviderKind::all() {
            assert_eq!(ProviderKind::from_id(p.id()), Some(p.clone()));
        }
    }

    #[test]
    fn privacy_excluded_apps_block_password_managers_and_survive_old_configs() {
        let mut old = serde_json::to_value(AppConfig::default()).unwrap();
        assert!(old.as_object_mut().unwrap().remove("excluded_apps").is_some());
        let cfg: AppConfig = serde_json::from_value(old).unwrap();
        assert!(cfg.is_app_excluded("1Password.exe", "Personal Vault"));
        assert!(cfg.is_app_excluded("Bitwarden.exe", ""));
        assert!(cfg.is_app_excluded("KeePassXC.exe", "Passwords.kdbx"));
        assert!(cfg.is_app_excluded("chrome.exe", "1Password — Unlock Vault"));
        assert!(!cfg.is_app_excluded("chrome.exe", "YouTube"));
        assert!(!cfg.is_app_excluded("CalculatorApp.exe", "Calculator"));
    }

    fn temp_config_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "buadive-config-test-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn extreme_numeric_values_are_clamped_at_load() {
        let dir = temp_config_dir("extreme");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "max_steps": 999999999, "cursor_glide_ms": "inf",
            "dom_debounce_ms": 1e30, "readiness_ttl_secs": 999999999,
            "notch_pos": [4294967297, -999999999],
            "voice": {"n_threads": -50, "idle_unload_secs": 999999999,
                      "speaker_threshold": "NaN"}
        }"#).unwrap();
        let cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.max_steps, 1_000);
        assert_eq!(cfg.cursor_glide_ms, 0, "non-finite string falls back, never saturates");
        assert!(cfg.dom_debounce_ms <= 5_000);
        assert_eq!(cfg.readiness_ttl_secs, 3_600);
        assert_eq!(cfg.notch_pos, Some((1_000_000, -1_000_000)));
        assert_eq!(cfg.voice.n_threads, 1);
        assert_eq!(cfg.voice.idle_unload_secs, 86_400);
        assert!(cfg.voice.speaker_threshold.is_finite());
        // Grok has no off switch: None clamps to the Low floor.
        assert_eq!(ProviderKind::Grok.clamp_effort(ReasoningEffort::None), ReasoningEffort::Low);
    }

    #[test]
    fn hand_edit_after_load_survives_save_of_untouched_fields() {
        let dir = temp_config_dir("concurrent-edit");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{"model": "gemini-helium", "cursor_glide_ms": 180}"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        // Concurrent hand edit while the app holds the loaded config.
        std::fs::write(&path, r#"{"model": "gemini-helium", "cursor_glide_ms": 42}"#).unwrap();
        cfg.animate_cursor = false;
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["cursor_glide_ms"], 42, "hand edit not clobbered by stale memory");
        assert_eq!(saved["animate_cursor"], false, "in-memory change still saved");
        // A deliberate in-memory change to the same field wins next save.
        cfg.cursor_glide_ms = 99;
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["cursor_glide_ms"], 99);
    }

    #[test]
    fn minimal_and_hand_edited_configs_load_with_per_field_defaults() {
        // Empty object: every field defaults, nothing is required.
        let cfg: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(cfg.provider, ProviderKind::Antigravity);
        assert_eq!(cfg.model, "gemini-helium");
        assert_eq!(cfg.hotkeys.toggle_notch, "Alt+Shift+Space");
        assert!(cfg.animate_cursor && cfg.close_to_tray && cfg.voice.enabled);
        assert!(!cfg.excluded_apps.is_empty());

        // The hand edits people actually make: short/cased provider names,
        // "off" effort, stringly booleans/numbers, partial nested objects.
        let cfg: AppConfig = serde_json::from_str(
            r#"{
                "provider": "NVIDIA",
                "model": "",
                "reasoning_effort": "Off",
                "animate_cursor": "false",
                "max_steps": "12",
                "hotkeys": {"toggle_notch": "Ctrl+Space"},
                "voice": {"enabled": false},
                "byok": {"nvidia_api_key": "nvapi-hand"},
                "default_models": {"OpenCode": "some/model", "bogus-provider": ["x", "low"]},
                "accounts": [{"kind": "opencode", "name": "OC"}, {"kind": "nope"}, 42]
            }"#,
        )
        .unwrap();
        assert_eq!(cfg.provider, ProviderKind::NvidiaByok);
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None);
        assert!(!cfg.animate_cursor);
        assert_eq!(cfg.max_steps, 12);
        assert_eq!(cfg.hotkeys.toggle_notch, "Ctrl+Space");
        assert_eq!(cfg.hotkeys.emergency_stop, "Escape", "missing sibling defaults");
        assert!(!cfg.voice.enabled);
        assert_eq!(cfg.voice.steer_word_stride, 3);
        assert_eq!(cfg.byok.nvidia_api_key, "nvapi-hand");
        assert_eq!(cfg.default_models[&ProviderKind::OpenCode].0, "some/model");
        assert_eq!(cfg.default_models.len(), 1, "unknown provider entry dropped");
        // Bad account entries dropped, the good one kept with defaults.
        assert_eq!(cfg.accounts.len(), 1);
        assert_eq!(cfg.accounts[0].kind, ProviderKind::OpenCode);
        assert_eq!(cfg.accounts[0].name, "OC");

        // One mistyped field falls back alone; the rest (and keys) survive.
        let cfg: AppConfig = serde_json::from_str(
            r#"{"provider": "not-a-provider", "reasoning_effort": "turbo",
                "byok": {"openai_api_key": "sk-keep"}, "voice": "broken",
                "notch_mode": "DETAILED", "excluded_apps": []}"#,
        )
        .unwrap();
        assert_eq!(cfg.provider, ProviderKind::Antigravity);
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::Low);
        assert_eq!(cfg.byok.openai_api_key, "sk-keep");
        assert!(cfg.voice.enabled, "broken voice object defaults, config lives");
        assert_eq!(cfg.notch_mode, NotchMode::Detailed);
        assert!(cfg.excluded_apps.is_empty(), "explicit empty list is a choice");
    }

    #[test]
    fn provider_and_effort_aliases_round_trip_canonically() {
        for (raw, want) in [
            ("opencode", ProviderKind::OpenCode),
            ("open-code", ProviderKind::OpenCode),
            ("OpenCode", ProviderKind::OpenCode),
            ("NVIDIA", ProviderKind::NvidiaByok),
            ("nvidia_byok", ProviderKind::NvidiaByok),
            ("open-ai-byok", ProviderKind::OpenAiByok),
            ("claude-code", ProviderKind::Claude),
        ] {
            assert_eq!(ProviderKind::from_id(raw), Some(want.clone()), "{raw}");
            let got: ProviderKind = serde_json::from_str(&format!("\"{raw}\"")).unwrap();
            assert_eq!(got, want, "{raw}");
        }
        // Serialized form is the canonical id everywhere, including map keys.
        assert_eq!(serde_json::to_string(&ProviderKind::OpenCode).unwrap(), "\"opencode\"");
        let mut cfg = AppConfig::default();
        cfg.default_models
            .insert(ProviderKind::OpenCode, ("m".into(), ReasoningEffort::Low));
        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(saved.contains("\"opencode\""), "{saved}");
        assert!(!saved.contains("open-code"), "{saved}");
        // Legacy serialized keys still load.
        let cfg: AppConfig =
            serde_json::from_str(r#"{"default_models": {"open-code": ["m", "off"]}}"#).unwrap();
        assert_eq!(
            cfg.default_models[&ProviderKind::OpenCode],
            ("m".to_string(), ReasoningEffort::None)
        );
        for (raw, want) in [
            ("\"off\"", ReasoningEffort::None),
            ("\"Off\"", ReasoningEffort::None),
            ("\"x-high\"", ReasoningEffort::XHigh),
            ("\"extra_high\"", ReasoningEffort::XHigh),
            ("0", ReasoningEffort::None),
            ("false", ReasoningEffort::None),
        ] {
            assert_eq!(serde_json::from_str::<ReasoningEffort>(raw).unwrap(), want, "{raw}");
        }
    }

    #[test]
    fn bom_and_utf16_configs_load_from_disk() {
        let dir = temp_config_dir("bom");
        let path = dir.join("config.json");
        let body = r#"{"provider": "NVIDIA", "reasoning_effort": "off",
                       "byok": {"nvidia_api_key": "nvapi-bom"}}"#;
        // UTF-8 BOM.
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(body.as_bytes());
        std::fs::write(&path, &bytes).unwrap();
        let cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.provider, ProviderKind::NvidiaByok);
        assert_eq!(cfg.byok.nvidia_api_key, "nvapi-bom");
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None);
        // UTF-16LE BOM (Notepad "Unicode").
        let mut bytes = vec![0xFF, 0xFE];
        for unit in body.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&path, &bytes).unwrap();
        let cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.provider, ProviderKind::NvidiaByok);
        assert_eq!(cfg.byok.nvidia_api_key, "nvapi-bom");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_is_atomic_with_last_good_backup_and_no_temp_leftovers() {
        let dir = temp_config_dir("atomic");
        let path = dir.join("config.json");
        let mut cfg = AppConfig::default();
        cfg.model = "gemini-4-neon".into();
        cfg.save_to(&path).unwrap();
        let first = std::fs::read_to_string(&path).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("config.json.bak")).unwrap(), first);
        cfg.model = "gemini-4-carbon".into();
        cfg.save_to(&path).unwrap();
        let second = std::fs::read_to_string(&path).unwrap();
        assert!(second.contains("gemini-4-carbon"));
        assert_eq!(
            std::fs::read_to_string(dir.join("config.json.bak")).unwrap(),
            second,
            "backup tracks the last good save"
        );
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "temp files renamed away: {leftovers:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "config holds API keys");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_config_is_quarantined_and_backup_restored_not_overwritten() {
        let dir = temp_config_dir("corrupt");
        let path = dir.join("config.json");
        // A good save establishes the last-good backup.
        let mut cfg = AppConfig::default();
        cfg.byok.nvidia_api_key = "nvapi-good".into();
        cfg.provider = ProviderKind::NvidiaByok;
        cfg.save_to(&path).unwrap();
        // Hand edit breaks the JSON (trailing comma) but keeps the key.
        let broken = r#"{"provider": "NVIDIA", "byok": {"nvidia_api_key": "nvapi-hand",},}"#;
        std::fs::write(&path, broken).unwrap();
        let cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.byok.nvidia_api_key, "nvapi-good", "backup restored");
        assert!(!path.exists(), "broken original moved aside, not overwritten");
        let quarantined: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(quarantined.len(), 1);
        assert_eq!(
            std::fs::read_to_string(quarantined[0].path()).unwrap(),
            broken,
            "original bytes preserved exactly"
        );
        // Saving the recovered config writes a fresh main file and still
        // leaves the quarantine untouched.
        cfg.save_to(&path).unwrap();
        assert!(path.exists());
        assert_eq!(std::fs::read_to_string(quarantined[0].path()).unwrap(), broken);
        std::fs::remove_dir_all(&dir).unwrap();

        // No backup: defaults load, original still preserved, and a direct
        // save over a corrupt file quarantines instead of destroying it.
        let dir = temp_config_dir("corrupt-nobak");
        let path = dir.join("config.json");
        std::fs::write(&path, "{not json").unwrap();
        AppConfig::default().save_to(&path).unwrap();
        let quarantined: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(quarantined.len(), 1);
        assert_eq!(std::fs::read_to_string(quarantined[0].path()).unwrap(), "{not json");
        assert!(AppConfig::load_from(&path).model == "gemini-helium");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn coerced_load_save_preserves_unknown_accounts_and_fields_in_main_and_backup() {
        let dir = temp_config_dir("preserve-unknown");
        let path = dir.join("config.json");
        // A newer/hand-edited config: unknown provider + account + fields
        // this build drops or coerces on load, beside known data.
        let original = r#"{
            "provider": "future-llm",
            "model": "future-model-1",
            "future_top_level": {"nested": [1, 2, 3]},
            "accounts": [
                {"id": "11111111-1111-4111-8111-111111111111", "name": "Known",
                 "kind": "nvidia-byok", "selected": true, "model": "m1",
                 "effort": "none", "api": {}, "future_account_field": "keep-me"},
                {"id": "22222222-2222-4222-8222-222222222222", "name": "Future",
                 "kind": "future-llm", "selected": true, "model": "future-model-1",
                 "api": {"future_api_key": "sk-future"}}
            ],
            "default_models": {"future-llm": ["future-model-1", "low"]},
            "voice": {"future_voice_field": true},
            "confirm_dialog_enabled": "yes"
        }"#;
        std::fs::write(&path, original).unwrap();
        std::fs::write(dir.join("config.json.bak"), original).unwrap();

        let mut cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.accounts.len(), 1, "unknown account dropped on load");
        cfg.model = "changed-by-user".into();
        cfg.save_to(&path).unwrap();

        for file in [&path, &dir.join("config.json.bak")] {
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
            assert_eq!(saved["model"], "changed-by-user", "{file:?}");
            assert_eq!(saved["provider"], "future-llm", "coerced provider preserved {file:?}");
            assert_eq!(saved["future_top_level"]["nested"], serde_json::json!([1, 2, 3]));
            assert_eq!(saved["confirm_dialog_enabled"], "yes", "raw coerced form kept");
            assert_eq!(saved["voice"]["future_voice_field"], true);
            assert_eq!(saved["default_models"]["future-llm"][0], "future-model-1");
            let accounts = saved["accounts"].as_array().unwrap();
            assert_eq!(accounts.len(), 2, "unknown account preserved {file:?}: {accounts:?}");
            assert!(accounts.iter().any(|a| a["kind"] == "future-llm"
                && a["api"]["future_api_key"] == "sk-future"));
            assert!(accounts.iter().any(|a| a["future_account_field"] == "keep-me"));
        }

        // A deliberate change to the coerced field wins over preservation.
        cfg.provider = ProviderKind::Codex;
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["provider"], "codex");
        assert_eq!(saved["accounts"].as_array().unwrap().len(), 2, "unknown account still kept");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_backup_is_quarantined_before_refresh_not_destroyed() {
        let dir = temp_config_dir("corrupt-bak");
        let path = dir.join("config.json");
        let backup = dir.join("config.json.bak");
        std::fs::write(&backup, "{\"byok\": {\"nvidia_api_key\": \"nvapi-only-copy\",},}").unwrap();
        AppConfig::default().save_to(&path).unwrap();
        let quarantined: Vec<_> = std::fs::read_dir(&dir).unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().contains(".corrupt-"))
            .collect();
        assert_eq!(quarantined.len(), 1, "corrupt backup preserved");
        assert!(std::fs::read_to_string(quarantined[0].path()).unwrap().contains("nvapi-only-copy"));
        assert!(AppConfig::parse_bytes(&std::fs::read(&backup).unwrap()).is_ok(),
            "backup refreshed with a loadable config");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_writes_through_symlink_instead_of_replacing_it() {
        let dir = temp_config_dir("symlink");
        let target = dir.join("real-config.json");
        let link = dir.join("config.json");
        let mut cfg = AppConfig::default();
        cfg.byok.nvidia_api_key = "nvapi-before".into();
        cfg.save_to(&target).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        cfg.byok.nvidia_api_key = "nvapi-after".into();
        cfg.save_to(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "link survives the save");
        assert_eq!(AppConfig::load_from(&target).byok.nvidia_api_key, "nvapi-after",
            "the real file received the write");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn save_refuses_to_overwrite_an_unreadable_existing_config() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_config_dir("unreadable");
        let path = dir.join("config.json");
        std::fs::write(&path, "{\"byok\": {\"nvidia_api_key\": \"nvapi-locked\"}}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read(&path).is_ok() {
            // Running as root: permission bits do not deny reads, so
            // there is nothing to refuse. Restore and pass.
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        assert!(AppConfig::default().save_to(&path).is_err(),
            "unreadable existing config must not be replaced sight-unseen");
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        assert!(std::fs::read_to_string(&path).unwrap().contains("nvapi-locked"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn visible_pointer_migration_flips_old_true_once() {
        // Old config: pointer-independent persisted true, flag absent.
        let mut cfg: AppConfig =
            serde_json::from_str(r#"{"pointer_independent_mode": true}"#).unwrap();
        cfg.migrate_visible_pointer_default();
        assert!(!cfg.pointer_independent_mode, "visible pointer restored");
        assert!(cfg.visible_pointer_default_applied);
        // Deliberate re-enable after migration sticks.
        cfg.pointer_independent_mode = true;
        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(saved.contains("\"visible_pointer_default_applied\":true"), "{saved}");
        let mut cfg: AppConfig = serde_json::from_str(&saved).unwrap();
        cfg.migrate_visible_pointer_default();
        assert!(cfg.pointer_independent_mode, "manual choice after migration sticks");
        // Already-visible old config just gains the flag.
        let mut cfg: AppConfig =
            serde_json::from_str(r#"{"pointer_independent_mode": false}"#).unwrap();
        cfg.migrate_visible_pointer_default();
        assert!(!cfg.pointer_independent_mode && cfg.visible_pointer_default_applied);
    }

    #[test]
    fn answers_on_screen_default_migration_flips_old_false_once() {
        // Fresh configs default on, with no platform gate.
        assert!(AppConfig::default().answers_on_screen);
        assert!(AppConfig::default().shows_answers_on_screen());
        // Old config: persisted false from when the feature was
        // unreachable/off by default, migration flag absent.
        let mut cfg: AppConfig =
            serde_json::from_str(r#"{"answers_on_screen": false}"#).unwrap();
        assert!(!cfg.shows_answers_on_screen());
        cfg.migrate_answers_on_screen_default();
        assert!(cfg.answers_on_screen, "on-screen answers turned on");
        assert!(cfg.answers_on_screen_default_applied);
        // Deliberate opt-out after migration sticks across restarts.
        cfg.answers_on_screen = false;
        let saved = serde_json::to_string(&cfg).unwrap();
        assert!(
            saved.contains("\"answers_on_screen_default_applied\":true"),
            "{saved}"
        );
        let mut cfg: AppConfig = serde_json::from_str(&saved).unwrap();
        cfg.migrate_answers_on_screen_default();
        assert!(!cfg.answers_on_screen, "manual opt-out after migration sticks");
        assert!(!cfg.shows_answers_on_screen());
    }

    #[test]
    fn nvidia_stranded_account_is_selected_and_endpoint_moves_with_key() {
        // Key+custom endpoint stranded in the OpenAI fields of an unselected
        // account, another empty NVIDIA account selected, mixed case.
        let mut cfg = AppConfig {
            provider: ProviderKind::NvidiaByok,
            model: String::new(),
            nvidia_default_applied: true,
            nvidia_no_think_default_applied: true,
            ..Default::default()
        };
        cfg.accounts.push(ProviderAccount {
            id: uuid::Uuid::new_v4(),
            name: "Empty".into(),
            kind: ProviderKind::NvidiaByok,
            selected: true,
            model: "nvidia/nemotron-3.5-lightning-30b-a3b".into(),
            effort: ReasoningEffort::Low,
            api: ByokConfig::default(),
        });
        cfg.accounts.push(ProviderAccount {
            id: uuid::Uuid::new_v4(),
            name: "Real".into(),
            kind: ProviderKind::OpenAiByok,
            selected: false,
            model: "gpt-5.4-mini".into(),
            effort: ReasoningEffort::High,
            api: ByokConfig {
                openai_api_key: "NVAPI-REAL".into(),
                openai_base_url: "HTTPS://INTEGRATE.API.NVIDIA.COM/v1/".into(),
                ..Default::default()
            },
        });
        cfg.migrate_stranded_nvidia_key();
        let real = cfg.accounts.iter().find(|a| a.name == "Real").unwrap();
        assert_eq!(real.kind, ProviderKind::NvidiaByok, "stranded account converted");
        assert!(real.selected, "account holding the key is selected");
        assert!(!cfg.accounts[0].selected);
        assert_eq!(real.api.nvidia_api_key, "NVAPI-REAL");
        assert_eq!(
            real.api.nvidia_base_url, "HTTPS://INTEGRATE.API.NVIDIA.COM/v1/",
            "endpoint moved with the key"
        );
        assert!(real.api.openai_api_key.is_empty() && real.api.openai_base_url.is_empty());
        assert_eq!(cfg.api().nvidia_api_key, "NVAPI-REAL", "effective key reachable");
        assert_eq!(cfg.model, real.model);
        assert!(cfg.model.starts_with("nvidia/"), "incompatible model replaced: {}", cfg.model);
        let (key, base, _) = cfg.api().openai_compatible(&ProviderKind::NvidiaByok).unwrap();
        assert_eq!(key, "NVAPI-REAL");
        assert_eq!(base, "HTTPS://INTEGRATE.API.NVIDIA.COM/v1");

        // Top-level stranded setup with a custom NIM endpoint: endpoint is
        // preserved, not dropped for the hosted default.
        let mut cfg = AppConfig {
            provider: ProviderKind::OpenAiByok,
            model: "nvidia/nemotron-3.5-lightning-30b-a3b".into(),
            byok: ByokConfig {
                openai_api_key: "NvApi-Custom".into(),
                openai_base_url: "https://nim.example.internal:8000/v1".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.migrate_stranded_nvidia_key();
        assert_eq!(cfg.provider, ProviderKind::NvidiaByok);
        assert_eq!(cfg.byok.nvidia_api_key, "NvApi-Custom");
        assert_eq!(cfg.byok.nvidia_base_url, "https://nim.example.internal:8000/v1");
        assert!(cfg.byok.openai_base_url.is_empty());

        // Antigravity default + key only in an unselected NVIDIA account:
        // provider switches and that account is selected, model adopted.
        let mut cfg = AppConfig::default();
        cfg.accounts.push(ProviderAccount {
            id: uuid::Uuid::new_v4(),
            name: "Work".into(),
            kind: ProviderKind::NvidiaByok,
            selected: false,
            model: "nvidia/nemotron-3.5-lightning-30b-a3b".into(),
            effort: ReasoningEffort::Low,
            api: ByokConfig { nvidia_api_key: "nvapi-work".into(), ..Default::default() },
        });
        cfg.migrate_stranded_nvidia_key();
        assert_eq!(cfg.provider, ProviderKind::NvidiaByok);
        assert!(cfg.accounts[0].selected);
        assert_eq!(cfg.model, "nvidia/nemotron-3.5-lightning-30b-a3b");
        assert_eq!(cfg.api().nvidia_api_key, "nvapi-work");

        // Key at top level shadowed by a selected empty account moves in.
        let mut cfg = AppConfig {
            provider: ProviderKind::NvidiaByok,
            nvidia_default_applied: true,
            byok: ByokConfig {
                nvidia_api_key: "nvapi-top".into(),
                nvidia_base_url: "https://nim.example.internal/v1".into(),
                ..Default::default()
            },
            ..Default::default()
        };
        cfg.accounts.push(ProviderAccount {
            id: uuid::Uuid::new_v4(),
            name: "Main".into(),
            kind: ProviderKind::NvidiaByok,
            selected: true,
            model: "nvidia/nemotron-3.5-super-vl-120b-a12b".into(),
            effort: ReasoningEffort::None,
            api: ByokConfig::default(),
        });
        cfg.migrate_stranded_nvidia_key();
        assert_eq!(cfg.accounts[0].api.nvidia_api_key, "nvapi-top");
        assert_eq!(cfg.accounts[0].api.nvidia_base_url, "https://nim.example.internal/v1");
        assert!(cfg.byok.nvidia_api_key.is_empty(), "moved, not copied");
    }

    #[test]
    fn empty_models_fall_back_and_efforts_clamp_to_nearest() {
        // Nearest, ties to the lower level; empty support list = keep.
        assert_eq!(
            ReasoningEffort::Medium.clamp_to(&[ReasoningEffort::None, ReasoningEffort::Low, ReasoningEffort::High]),
            ReasoningEffort::Low
        );
        assert_eq!(ProviderKind::NvidiaByok.clamp_effort(ReasoningEffort::XHigh), ReasoningEffort::High);
        assert_eq!(ProviderKind::OpenCode.clamp_effort(ReasoningEffort::XHigh), ReasoningEffort::High);
        assert_eq!(ProviderKind::Codex.clamp_effort(ReasoningEffort::XHigh), ReasoningEffort::XHigh);
        assert_eq!(ProviderKind::Cursor.clamp_effort(ReasoningEffort::High), ReasoningEffort::High);

        // Every provider gets a non-empty default model.
        for kind in ProviderKind::all() {
            assert!(!kind.default_model().trim().is_empty(), "{kind:?}");
        }

        let mut cfg = AppConfig {
            provider: ProviderKind::NvidiaByok,
            model: "  ".into(),
            reasoning_effort: ReasoningEffort::Medium,
            ..Default::default()
        };
        cfg.default_models.insert(
            ProviderKind::NvidiaByok,
            ("nvidia/nemotron-3.5-lightning-30b-a3b".into(), ReasoningEffort::XHigh),
        );
        cfg.accounts.push(ProviderAccount {
            id: uuid::Uuid::new_v4(),
            name: "Work".into(),
            kind: ProviderKind::OpenCode,
            selected: false,
            model: String::new(),
            effort: ReasoningEffort::XHigh,
            api: ByokConfig::default(),
        });
        cfg.repair_models_and_efforts();
        assert_eq!(cfg.model, "nvidia/nemotron-3.5-lightning-30b-a3b", "saved default wins");
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::Low, "Medium clamps nearest (tie low)");
        assert_eq!(cfg.default_models[&ProviderKind::NvidiaByok].1, ReasoningEffort::High);
        assert_eq!(cfg.accounts[0].model, "default");
        assert_eq!(cfg.accounts[0].effort, ReasoningEffort::High);

        // No saved model anywhere: provider default, via select and add too.
        let mut cfg = AppConfig { reasoning_effort: ReasoningEffort::XHigh, ..Default::default() };
        cfg.select_account(ProviderKind::NvidiaByok, None, "");
        assert_eq!(cfg.model, ProviderKind::NvidiaByok.default_model());
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::None, "NVIDIA first select is no-think");
        let mut cfg = AppConfig { reasoning_effort: ReasoningEffort::XHigh, ..Default::default() };
        cfg.select_account(ProviderKind::OpenCode, None, "");
        assert_eq!(cfg.model, "default");
        assert_eq!(cfg.reasoning_effort, ReasoningEffort::High, "XHigh clamps to nearest on select");
        cfg.add_account(ProviderKind::Grok, "G", "").unwrap();
        assert_eq!(cfg.model, "grok-4.7");
        // Provider-only minimal config: the inherited stock Antigravity
        // model must not be sent to the named provider.
        for (raw, want) in [
            (r#"{"provider": "NVIDIA"}"#, "nvidia/nemotron-3.5-super-vl-120b-a12b"),
            (r#"{"provider": "openai"}"#, "gpt-5.4-mini"),
            (r#"{"provider": "opencode"}"#, "default"),
            (r#"{"provider": "gemini"}"#, "gemini-helium"),
            (r#"{"provider": "NVIDIA", "model": "meta/llama-3.3-70b"}"#, "meta/llama-3.3-70b"),
        ] {
            let mut cfg: AppConfig = serde_json::from_str(raw).unwrap();
            cfg.finalize_load();
            assert_eq!(cfg.model, want, "{raw}");
        }
        // save_model never persists an empty model over a good entry.
        cfg.model = String::new();
        cfg.save_model();
        assert_eq!(cfg.model, "grok-4.7");
        assert_eq!(cfg.accounts[0].model, "grok-4.7");
    }

    #[test]
    fn alias_default_model_key_does_not_revert_a_later_change() {
        // "claude-code" and the canonical "claude" are one logical entry.
        // Preserving the alias key beside the canonical one lets the stale
        // alias win on the next load, silently reverting the user's change.
        let dir = temp_config_dir("alias-default-model");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "default_models": {"claude-code": ["stale-model", "low"]},
            "byok": {"nvidia_api_key": "nvapi-keep"}
        }"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.default_models[&ProviderKind::Claude].0, "stale-model");
        cfg.default_models.insert(
            ProviderKind::Claude,
            ("changed-model".into(), ReasoningEffort::Low),
        );
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved["default_models"].get("claude-code").is_none(),
            "alias key must not survive beside the canonical key: {saved}");
        assert_eq!(saved["default_models"]["claude"][0], "changed-model");
        let reloaded = AppConfig::load_from(&path);
        assert_eq!(reloaded.default_models[&ProviderKind::Claude].0, "changed-model");
        assert_eq!(reloaded.byok.nvidia_api_key, "nvapi-keep");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vad_silence_and_steer_stride_are_clamped_at_load_and_repaired_on_save() {
        // 0/huge hand edits must not silently kill endpointing or
        // mid-flight steering; deliberate in-range values survive load
        // and save exactly, and the clamped repair reaches the file.
        for (tag, vad, stride, want_vad, want_stride) in [
            ("vad-zero", 0, 0, 380, 3),
            ("vad-huge", 10_000, 999, 1100, 12),
            ("vad-deliberate", 600, 5, 600, 5),
            ("vad-low-boundary", 380, 1, 380, 1),
            ("vad-high-boundary", 1100, 12, 1100, 12),
            ("vad-just-outside", 379, 13, 380, 12),
        ] {
            let dir = temp_config_dir(tag);
            let path = dir.join("config.json");
            std::fs::write(&path, format!(
                r#"{{"voice": {{"vad_silence_ms": {vad}, "steer_word_stride": {stride}}}}}"#
            )).unwrap();
            let cfg = AppConfig::load_from(&path);
            assert_eq!(cfg.voice.vad_silence_ms, want_vad, "{tag}");
            assert_eq!(cfg.voice.steer_word_stride, want_stride, "{tag}");
            cfg.save_to(&path).unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(saved["voice"]["vad_silence_ms"], want_vad,
                "{tag}: repair must reach the file, not preserve the raw value");
            assert_eq!(saved["voice"]["steer_word_stride"], want_stride, "{tag}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn object_form_default_model_extras_survive_an_entry_change() {
        // A future field beside model/effort has nowhere to go in the
        // [model, effort] pair this build writes; changing the entry
        // must restore the object form with the new values, not drop it.
        let dir = temp_config_dir("default-model-extras");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "default_models": {
                "claude-code": {"model": "alias-model", "effort": "low",
                                "future_alias": 1},
                "claude": {"model": "canon-model", "effort": "low",
                           "future": {"nested": true}, "future_alias": 2}
            }
        }"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        // Map iteration order makes the alias spelling the loaded one.
        assert_eq!(cfg.default_models[&ProviderKind::Claude].0, "alias-model");
        cfg.default_models.insert(
            ProviderKind::Claude,
            ("changed-model".into(), ReasoningEffort::High),
        );
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &saved["default_models"]["claude"];
        assert_eq!(entry["model"], "changed-model", "{saved}");
        assert_eq!(entry["effort"], "high", "{saved}");
        assert_eq!(entry["future"]["nested"], true, "extra field kept: {saved}");
        // Duplicate spellings union their extras; the loaded spelling
        // (the alias, per map order) wins the conflict.
        assert_eq!(entry["future_alias"], 1, "{saved}");
        assert!(saved["default_models"].get("claude-code").is_none(), "{saved}");
        let reloaded = AppConfig::load_from(&path);
        assert_eq!(reloaded.default_models[&ProviderKind::Claude].0, "changed-model");
        // Deleting the entry stays deleted: extras never resurrect it.
        let mut cfg = reloaded;
        cfg.default_models.remove(&ProviderKind::Claude);
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved["default_models"].get("claude").is_none(),
            "deleted entry resurrected by its extras: {saved}");
        let _ = std::fs::remove_dir_all(&dir);

        // Extras of an entry this build cannot load at all survive the
        // user replacing it with a loadable one.
        let dir = temp_config_dir("default-model-extras-unloadable");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "default_models": {"claude": {"model": 42, "future": "keep"}}
        }"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        assert!(!cfg.default_models.contains_key(&ProviderKind::Claude));
        cfg.default_models.insert(
            ProviderKind::Claude,
            ("new-model".into(), ReasoningEffort::Low),
        );
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["default_models"]["claude"]["model"], "new-model", "{saved}");
        assert_eq!(saved["default_models"]["claude"]["future"], "keep", "{saved}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_default_model_entry_does_not_corrupt_a_later_change() {
        // A [model, effort] pair is a tuple, not a list: merging a new pair
        // over an unloadable old one must not append the old items and
        // produce a 4-element array the next load drops entirely.
        let dir = temp_config_dir("invalid-default-model");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "default_models": {"claude": ["old-model", "turbo"]}
        }"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        assert!(!cfg.default_models.contains_key(&ProviderKind::Claude));
        cfg.default_models.insert(
            ProviderKind::Claude,
            ("new-model".into(), ReasoningEffort::Low),
        );
        cfg.save_to(&path).unwrap();
        let reloaded = AppConfig::load_from(&path);
        assert_eq!(reloaded.default_models[&ProviderKind::Claude].0, "new-model");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_account_sharing_a_known_id_is_preserved_without_corrupting_it() {
        // Copy-pasting an account block duplicates its id. Identity is not
        // the id alone: the unknown-provider entry must survive the save
        // (it may hold the only copy of a key) and must not relabel the
        // known account that happens to share the id.
        let dir = temp_config_dir("duplicate-account-id");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "provider": "nvidia-byok",
            "model": "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "nvidia_default_applied": true,
            "nvidia_no_think_default_applied": true,
            "accounts": [
                {"id": "33333333-3333-4333-8333-333333333333", "name": "Future",
                 "kind": "future-llm", "selected": true, "model": "future-model-1",
                 "api": {"future_api_key": "sk-future"}},
                {"id": "33333333-3333-4333-8333-333333333333", "name": "Real",
                 "kind": "nvidia-byok", "selected": true,
                 "model": "nvidia/nemotron-3.5-super-vl-120b-a12b", "effort": "none",
                 "api": {"nvidia_api_key": "nvapi-real"}}
            ]
        }"#).unwrap();
        let cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.accounts.len(), 1);
        assert_eq!(cfg.api().nvidia_api_key, "nvapi-real");
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let accounts = saved["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2, "unknown account preserved: {accounts:?}");
        assert!(accounts.iter().any(|a| a["kind"] == "future-llm"
            && a["api"]["future_api_key"] == "sk-future"));
        assert!(accounts.iter().any(|a| a["kind"] == "nvidia-byok"
            && a["api"]["nvidia_api_key"] == "nvapi-real"),
            "known account not relabelled: {accounts:?}");
        let reloaded = AppConfig::load_from(&path);
        assert_eq!(reloaded.api().nvidia_api_key, "nvapi-real");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn alias_and_missing_account_kinds_do_not_duplicate_on_save() {
        // Kind identity is canonical: an account stored as "NVIDIA" (or
        // with no kind, loading as the default) is the same account the
        // save writes canonically, not a dropped entry to preserve beside
        // it — that would duplicate the account (and its key) every save.
        for (tag, account) in [
            ("alias-kind", r#"{"id": "44444444-4444-4444-8444-444444444444",
                "name": "Real", "kind": "NVIDIA", "selected": true,
                "model": "nvidia/nemotron-3.5-super-vl-120b-a12b", "effort": "none",
                "api": {"nvidia_api_key": "nvapi-alias"}}"#),
            ("missing-kind", r#"{"id": "44444444-4444-4444-8444-444444444444",
                "name": "Real", "selected": true, "model": "gemini-helium",
                "api": {}}"#),
        ] {
            let dir = temp_config_dir(tag);
            let path = dir.join("config.json");
            std::fs::write(&path, format!(
                r#"{{"nvidia_default_applied": true,
                    "nvidia_no_think_default_applied": true,
                    "accounts": [{account}]}}"#
            )).unwrap();
            let cfg = AppConfig::load_from(&path);
            assert_eq!(cfg.accounts.len(), 1, "{tag}");
            cfg.save_to(&path).unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(saved["accounts"].as_array().unwrap().len(), 1,
                "{tag}: account duplicated on save");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn foreign_os_voice_paths_are_repaired_not_kept_dead() {
        // A config copied between Windows and Linux carries absolute voice
        // paths for the other OS; keeping them leaves speech silently dead.
        assert!(is_foreign_voice_path(r"C:\Users\someone\voice\transcribe.dll", false, false));
        assert!(is_foreign_voice_path(r"\\server\share\transcribe.dll", false, false));
        assert!(is_foreign_voice_path("voice/transcribe.dll", false, false));
        assert!(!is_foreign_voice_path("/home/someone/voice/libtranscribe.so", false, false));
        assert!(is_foreign_voice_path("/home/someone/voice/libtranscribe.so", true, false));
        assert!(is_foreign_voice_path("voice/libtranscribe.so", true, false));
        assert!(!is_foreign_voice_path(r"C:\Users\someone\voice\transcribe.dll", true, false));
        // A model file is portable; only its foreign absolute prefix is not.
        assert!(is_foreign_voice_path(r"D:\models\moonshine.gguf", false, false));
        assert!(!is_foreign_voice_path("models/moonshine.gguf", false, false));
        assert!(!is_foreign_voice_path("models/moonshine.gguf", true, false));

        #[cfg(not(windows))]
        {
            let mut cfg = AppConfig::default();
            cfg.voice.transcribe_dll_path = r"C:\Users\someone\voice\transcribe.dll".into();
            cfg.voice.stt_model_path = r"C:\Users\someone\voice\moonshine.gguf".into();
            cfg.voice.vad_model_path = r"C:\Users\someone\voice\silero_vad.onnx".into();
            cfg.repair_legacy_voice_paths();
            assert!(!cfg.voice.transcribe_dll_path.contains('\\'),
                "{}", cfg.voice.transcribe_dll_path);
            assert!(!cfg.voice.stt_model_path.contains('\\'), "{}", cfg.voice.stt_model_path);
            assert!(!cfg.voice.vad_model_path.contains('\\'), "{}", cfg.voice.vad_model_path);
        }
    }

    #[test]
    fn duplicate_known_account_id_second_account_unknown_fields_survive() {
        // Copy-pasting a known account block duplicates its id; load
        // repairs the second occurrence to a fresh id. That repaired
        // identity must still match the second on-disk entry at save
        // time, or its unknown fields are silently dropped (and a
        // cleared key must not resurrect from the raw entry either).
        let original = r#"{
            "provider": "nvidia-byok",
            "model": "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "nvidia_default_applied": true,
            "nvidia_no_think_default_applied": true,
            "visible_pointer_default_applied": true,
            "accounts": [
                {"id": "55555555-5555-4555-8555-555555555555", "name": "First",
                 "kind": "nvidia-byok", "selected": true,
                 "model": "nvidia/nemotron-3.5-super-vl-120b-a12b", "effort": "none",
                 "api": {"nvidia_api_key": "nvapi-first"}, "future_first": 1},
                {"id": "55555555-5555-4555-8555-555555555555", "name": "Second",
                 "kind": "nvidia-byok", "selected": false,
                 "model": "nvidia/nemotron-3.5-super-vl-120b-a12b", "effort": "none",
                 "api": {"nvidia_api_key": "nvapi-second"}, "future_second": 2}
            ]
        }"#;
        let by_name = |saved: &serde_json::Value, name: &str| {
            saved["accounts"].as_array().unwrap().iter()
                .find(|a| a["name"] == name).cloned()
        };

        // Edit + clear the second account, then save twice (main + backup).
        let dir = temp_config_dir("duplicate-known-id");
        let path = dir.join("config.json");
        std::fs::write(&path, original).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.accounts.len(), 2);
        assert_ne!(cfg.accounts[0].id, cfg.accounts[1].id, "duplicate id repaired");
        let second_id = cfg.accounts[1].id;
        cfg.accounts[1].model = "nvidia/changed-model".into();
        cfg.accounts[1].api.nvidia_api_key.clear();
        cfg.save_to(&path).unwrap();
        for file in [&path, &dir.join("config.json.bak")] {
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
            assert_eq!(saved["accounts"].as_array().unwrap().len(), 2, "{file:?}");
            let first = by_name(&saved, "First").expect("first kept");
            assert_eq!(first["future_first"], 1, "{file:?}");
            assert_eq!(first["api"]["nvidia_api_key"], "nvapi-first", "{file:?}");
            let second = by_name(&saved, "Second").expect("second kept");
            assert_eq!(second["future_second"], 2,
                "second account's unknown field lost: {file:?} {saved}");
            assert_eq!(second["model"], "nvidia/changed-model", "{file:?}");
            assert_eq!(second["api"]["nvidia_api_key"], "",
                "cleared key resurrected: {file:?}");
            assert_eq!(second["id"], second_id.to_string(), "repaired id stable");
        }
        let reloaded = AppConfig::load_from(&path);
        assert_eq!(reloaded.accounts[1].id, second_id);
        reloaded.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["accounts"].as_array().unwrap().len(), 2, "no duplication");
        assert_eq!(by_name(&saved, "Second").unwrap()["future_second"], 2);
        let _ = std::fs::remove_dir_all(&dir);

        // Deleting either occurrence stays deleted; the survivor keeps
        // its own unknown fields (identity is the occurrence, not order).
        for (tag, keep, future) in [
            ("duplicate-known-keep-first", "First", "future_first"),
            ("duplicate-known-keep-second", "Second", "future_second"),
        ] {
            let dir = temp_config_dir(tag);
            let path = dir.join("config.json");
            std::fs::write(&path, original).unwrap();
            let mut cfg = AppConfig::load_from(&path);
            cfg.accounts.retain(|a| a.name == keep);
            cfg.save_to(&path).unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let accounts = saved["accounts"].as_array().unwrap();
            assert_eq!(accounts.len(), 1, "{tag}: deleted occurrence resurrected");
            assert_eq!(accounts[0]["name"], keep, "{tag}");
            assert!(accounts[0].get(future).is_some(),
                "{tag}: survivor's unknown field lost: {saved}");
            let _ = std::fs::remove_dir_all(&dir);
        }

        // Reordering and adding a brand-new account must not hand the
        // second occurrence's unknown fields to the new account.
        let dir = temp_config_dir("duplicate-known-reorder");
        let path = dir.join("config.json");
        std::fs::write(&path, original).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        cfg.accounts.reverse();
        cfg.accounts.insert(0, ProviderAccount {
            name: "BrandNew".into(),
            kind: ProviderKind::Codex,
            model: "gpt-6.3-astra".into(),
            ..ProviderAccount::default()
        });
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["accounts"].as_array().unwrap().len(), 3, "{saved}");
        assert_eq!(by_name(&saved, "Second").unwrap()["future_second"], 2, "{saved}");
        assert_eq!(by_name(&saved, "First").unwrap()["future_first"], 1, "{saved}");
        assert!(by_name(&saved, "BrandNew").unwrap().get("future_second").is_none(),
            "new account stole the duplicate's unknown fields: {saved}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn triple_duplicate_id_repairs_deterministically_and_keeps_each_unknown_field() {
        // Three copy-pasted blocks, one id: each occurrence gets its
        // own deterministic identity (same ids on every load of the
        // same file), and deleting the middle occurrence must not
        // hand its unknown fields to the third or lose the third's.
        let acct = |name: &str, future: &str, n: u32| format!(
            r#"{{"id": "55555555-5555-4555-8555-555555555555", "name": "{name}",
                "kind": "nvidia-byok", "selected": false,
                "model": "nvidia/nemotron-3.5-super-vl-120b-a12b", "effort": "none",
                "api": {{"nvidia_api_key": "nvapi-{name}"}}, "{future}": {n}}}"#
        );
        let original = format!(
            r#"{{"provider": "nvidia-byok", "nvidia_default_applied": true,
                "nvidia_no_think_default_applied": true,
                "visible_pointer_default_applied": true,
                "accounts": [{}, {}, {}]}}"#,
            acct("One", "future_one", 1),
            acct("Two", "future_two", 2),
            acct("Three", "future_three", 3),
        );
        let dir = temp_config_dir("triple-duplicate-id");
        let path = dir.join("config.json");
        std::fs::write(&path, &original).unwrap();
        let ids = |cfg: &AppConfig| cfg.accounts.iter().map(|a| a.id).collect::<Vec<_>>();
        let first = AppConfig::load_from(&path);
        assert_eq!(first.accounts.len(), 3);
        assert_eq!(ids(&first), ids(&AppConfig::load_from(&path)), "repair not deterministic");
        let unique: std::collections::HashSet<_> = ids(&first).into_iter().collect();
        assert_eq!(unique.len(), 3, "occurrences must get distinct ids");

        let mut cfg = AppConfig::load_from(&path);
        cfg.accounts.retain(|a| a.name != "Two");
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let accounts = saved["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2, "deleted middle resurrected: {saved}");
        let by_name = |name: &str| accounts.iter().find(|a| a["name"] == name).unwrap();
        assert_eq!(by_name("One")["future_one"], 1, "{saved}");
        assert_eq!(by_name("Three")["future_three"], 3, "third lost its fields: {saved}");
        assert!(by_name("Three").get("future_two").is_none(), "third stole middle's fields: {saved}");
        assert_eq!(by_name("Three")["id"], first.accounts[2].id.to_string());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn acp_providers_floor_effort_at_low_never_claim_none() {
        // Antigravity/OpenCode run None at Low on the wire, so the
        // UI-facing list must start at Low and a stored None clamps
        // to Low. Pi's --thinking off is real and keeps None.
        for kind in [ProviderKind::Antigravity, ProviderKind::OpenCode] {
            assert_eq!(kind.supported_efforts().first(), Some(&ReasoningEffort::Low), "{kind:?}");
            assert_eq!(kind.clamp_effort(ReasoningEffort::None), ReasoningEffort::Low, "{kind:?}");
        }
        assert_eq!(ProviderKind::Pi.supported_efforts().first(), Some(&ReasoningEffort::None));
        assert_eq!(ProviderKind::Pi.clamp_effort(ReasoningEffort::None), ReasoningEffort::None);
    }

    #[test]
    fn missing_or_invalid_account_id_is_stable_and_preserves_unknown_fields() {
        // An id this build cannot use (missing, a hand-typed slug, a
        // number) or a non-canonical spelling of a valid UUID must get
        // one stable identity across load and save: regenerating it per
        // parse makes the save merge treat the on-disk entry as a
        // dropped extra account and duplicate it beside the loaded one.
        for (tag, id_field) in [
            ("missing-id", ""),
            ("slug-id", r#""id": "my-account","#),
            ("numeric-id", r#""id": 42,"#),
            ("uppercase-id", r#""id": "66666666-6666-4666-8666-666666666666","#),
        ] {
            let dir = temp_config_dir(tag);
            let path = dir.join("config.json");
            std::fs::write(&path, format!(r#"{{
                "nvidia_default_applied": true,
                "nvidia_no_think_default_applied": true,
                "visible_pointer_default_applied": true,
                "accounts": [{{ {id_field} "name": "Solo", "kind": "nvidia-byok",
                    "selected": true, "model": "nvidia/nemotron-3.5-super-vl-120b-a12b",
                    "effort": "none", "api": {{"nvidia_api_key": "nvapi-solo"}},
                    "future_solo": true }}]
            }}"#)).unwrap();
            let mut cfg = AppConfig::load_from(&path);
            assert_eq!(cfg.accounts.len(), 1, "{tag}");
            let loaded_id = cfg.accounts[0].id;
            cfg.accounts[0].model = "nvidia/changed-model".into();
            cfg.save_to(&path).unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            let accounts = saved["accounts"].as_array().unwrap();
            assert_eq!(accounts.len(), 1, "{tag}: account duplicated on save: {saved}");
            assert_eq!(accounts[0]["future_solo"], true, "{tag}: unknown field lost");
            assert_eq!(accounts[0]["id"], loaded_id.to_string(), "{tag}: id not stable");
            assert_eq!(AppConfig::load_from(&path).accounts[0].id, loaded_id, "{tag}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn shape_coerced_deletion_does_not_resurrect_on_save() {
        // A string-form default_models entry loads as a [model, effort]
        // pair and a "yes" migration flag loads as true; deleting the
        // entry / clearing the flag must stick, not silently revert
        // from the raw on-disk shape. Genuinely unknown fields beside
        // them are still preserved.
        let dir = temp_config_dir("shape-coerced-delete");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "default_models": {"claude": "stale-model"},
            "nvidia_default_applied": "yes",
            "visible_pointer_default_applied": true,
            "future_top_level": 1
        }"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        assert!(cfg.default_models.contains_key(&ProviderKind::Claude));
        assert!(cfg.nvidia_default_applied);
        cfg.default_models.remove(&ProviderKind::Claude);
        cfg.nvidia_default_applied = false;
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved["default_models"].get("claude").is_none(),
            "deleted string-form entry resurrected: {saved}");
        assert_ne!(saved["nvidia_default_applied"], "yes",
            "cleared flag resurrected in raw form: {saved}");
        assert_eq!(saved["future_top_level"], 1, "unknown field still preserved");
        let reloaded = AppConfig::load_from(&path);
        assert!(!reloaded.default_models.contains_key(&ProviderKind::Claude));
        assert!(!reloaded.nvidia_default_applied);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn duplicate_default_model_spellings_union_extras_on_unchanged_save() {
        // Extras union across duplicate spellings must also hold when
        // the entry is unchanged: the merge keeps the loaded spelling's
        // raw object, and the stale spelling's unknown fields must be
        // folded into it, not discarded with the stale key.
        let dir = temp_config_dir("default-model-extras-unchanged");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "default_models": {
                "claude": {"model": "canon-model", "effort": "low",
                           "future_canon": 1},
                "claude-code": {"model": "alias-model", "effort": "low",
                                "future_alias": 2}
            }
        }"#).unwrap();
        let cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.default_models[&ProviderKind::Claude].0, "alias-model");
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let entry = &saved["default_models"]["claude"];
        assert_eq!(entry["model"], "alias-model", "{saved}");
        assert_eq!(entry["future_alias"], 2, "{saved}");
        assert_eq!(entry["future_canon"], 1,
            "stale spelling's extra lost on unchanged save: {saved}");
        assert!(saved["default_models"].get("claude-code").is_none(), "{saved}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn object_form_accounts_unknown_fields_survive_edit_and_deletion() {
        // `accounts` as a single object is a tolerated shape; editing
        // that account must not drop its unknown fields just because
        // the save writes the array shape, and deleting it must stick.
        let dir = temp_config_dir("object-form-accounts");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "nvidia_default_applied": true,
            "nvidia_no_think_default_applied": true,
            "visible_pointer_default_applied": true,
            "accounts": {"id": "77777777-7777-4777-8777-777777777777",
                "name": "Solo", "kind": "nvidia-byok", "selected": true,
                "model": "nvidia/nemotron-3.5-super-vl-120b-a12b", "effort": "none",
                "api": {"nvidia_api_key": "nvapi-solo"}, "future_solo": true}
        }"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.accounts.len(), 1);
        cfg.accounts[0].model = "nvidia/changed-model".into();
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let accounts = saved["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 1, "{saved}");
        assert_eq!(accounts[0]["future_solo"], true,
            "object-form account's unknown field lost on edit: {saved}");
        assert_eq!(accounts[0]["model"], "nvidia/changed-model");
        cfg.accounts.clear();
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["accounts"].as_array().unwrap().len(), 0,
            "deleted object-form account resurrected: {saved}");
        let _ = std::fs::remove_dir_all(&dir);

        // An unknown-provider object-form account is preserved whole.
        let dir = temp_config_dir("object-form-accounts-unknown");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "accounts": {"id": "88888888-8888-4888-8888-888888888888",
                "name": "Future", "kind": "future-llm", "selected": true,
                "model": "future-model-1", "api": {"future_api_key": "sk-future"}}
        }"#).unwrap();
        let cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.accounts.len(), 0);
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let accounts = saved["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 1, "unknown object-form account lost: {saved}");
        assert_eq!(accounts[0]["api"]["future_api_key"], "sk-future");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn excluded_apps_mistyped_items_survive_a_list_edit() {
        // excluded_apps is a list, not a tuple: editing it must not
        // drop the mistyped items loading skipped (they may be a newer
        // build's entries), while a known item the user removed stays
        // removed.
        let dir = temp_config_dir("excluded-apps-mistyped");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "excluded_apps": ["keepass", 42]
        }"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.excluded_apps, vec!["keepass".to_string()]);
        cfg.excluded_apps = vec!["bitwarden".into()];
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let items = saved["excluded_apps"].as_array().unwrap();
        assert!(items.iter().any(|i| i == "bitwarden"), "{saved}");
        assert!(!items.iter().any(|i| i == "keepass"),
            "removed item resurrected: {saved}");
        assert!(items.iter().any(|i| i == &serde_json::json!(42)),
            "mistyped item dropped by a list edit: {saved}");
        assert_eq!(AppConfig::load_from(&path).excluded_apps,
            vec!["bitwarden".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn excluded_apps_disk_deletion_wins_and_disk_addition_survives() {
        // Three-way list merge: an item deleted from the file since
        // load (revoking an exclusion by hand) must not resurrect
        // from the stale in-memory list on the next save — the same
        // deletion-wins rule object keys and accounts already obey.
        // A disk addition and an in-memory addition both survive,
        // and duplicate occurrences count individually.
        let dir = temp_config_dir("excluded-apps-disk-deletion");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "excluded_apps": ["keepass", "bitwarden", "keepass"]
        }"#).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.excluded_apps.len(), 3);
        // Hand edit on disk: one keepass and bitwarden deleted,
        // vault added. In memory: only newapp added.
        std::fs::write(&path, r#"{
            "excluded_apps": ["keepass", "vault"]
        }"#).unwrap();
        cfg.excluded_apps.push("newapp".into());
        cfg.save_to(&path).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let items: Vec<&str> = saved["excluded_apps"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|i| i.as_str())
            .collect();
        assert_eq!(items.iter().filter(|i| **i == "keepass").count(), 1, "{saved}");
        assert!(!items.contains(&"bitwarden"), "disk-deleted item resurrected: {saved}");
        assert!(items.contains(&"vault"), "disk addition lost: {saved}");
        assert!(items.contains(&"newapp"), "in-memory addition lost: {saved}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn foreign_voice_path_relative_backslash_and_windows_rooted() {
        // A relative Windows path copied to Linux keeps its backslash
        // separators: on Linux that is one dead filename, not a path.
        assert!(is_foreign_voice_path(r"models\moonshine.gguf", false, false));
        assert!(is_foreign_voice_path(r"voice\silero_vad.onnx", false, false));
        // A rooted path is valid on Windows, and so is a forward-slash
        // UNC share: neither may be silently replaced with a default.
        assert!(!is_foreign_voice_path("/voice/transcribe.dll", true, false));
        assert!(!is_foreign_voice_path("//server/share/transcribe.dll", true, false));
        // But the other OS's home layout is still foreign on Windows.
        assert!(is_foreign_voice_path("/home/someone/voice/model.gguf", true, false));
        assert!(is_foreign_voice_path("/Users/someone/voice/model.gguf", true, false));
        // Linux and macOS are foreign to each other too: home layout
        // and native library extension differ.
        assert!(is_foreign_voice_path("/Users/someone/voice/libtranscribe.dylib", false, false));
        assert!(!is_foreign_voice_path("/Users/someone/voice/libtranscribe.dylib", false, true));
        assert!(is_foreign_voice_path("/home/someone/voice/libtranscribe.so", false, true));
        assert!(is_foreign_voice_path("voice/libtranscribe.so", false, true));
        assert!(!is_foreign_voice_path("models/moonshine.gguf", false, true));
    }

    #[cfg(unix)]
    #[test]
    fn existing_foreign_shaped_voice_path_is_not_replaced() {
        // Shape alone must not condemn a path that exists here: a
        // backslash-named model file on Linux is unusual, not dead.
        let dir = temp_config_dir("voice-path-exists");
        let model = dir.join(r"models\moonshine.gguf");
        std::fs::write(&model, b"model").unwrap();
        let mut cfg = AppConfig::default();
        cfg.voice.stt_model_path = model.to_string_lossy().into_owned();
        let kept = cfg.voice.stt_model_path.clone();
        cfg.repair_legacy_voice_paths();
        assert_eq!(cfg.voice.stt_model_path, kept);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn corrupt_symlinked_config_quarantine_keeps_the_link() {
        // Quarantining a corrupt config must preserve its bytes without
        // detaching a dotfiles-style symlink: renaming the link aside
        // silently breaks the user's setup and leaves the real file
        // stale. The recovered config then saves through the link.
        let dir = temp_config_dir("symlink-corrupt");
        let target = dir.join("real-config.json");
        let link = dir.join("config.json");
        let broken = r#"{"byok": {"nvidia_api_key": "nvapi-hand",},}"#;
        std::fs::write(&target, broken).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        std::fs::write(dir.join("config.json.bak"), r#"{
            "provider": "nvidia-byok",
            "model": "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "nvidia_default_applied": true,
            "nvidia_no_think_default_applied": true,
            "visible_pointer_default_applied": true,
            "byok": {"nvidia_api_key": "nvapi-good"}
        }"#).unwrap();
        let quarantined = |dir: &Path| -> Vec<PathBuf> {
            std::fs::read_dir(dir).unwrap().flatten()
                .map(|e| e.path())
                .filter(|p| p.file_name().unwrap().to_string_lossy().contains(".corrupt-"))
                .collect()
        };
        let cfg = AppConfig::load_from(&link);
        assert_eq!(cfg.byok.nvidia_api_key, "nvapi-good", "backup restored");
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "quarantine detached the symlink");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), broken);
        let files = quarantined(&dir);
        assert_eq!(files.len(), 1, "corrupt bytes preserved exactly once: {files:?}");
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), broken);
        // A second load of the still-corrupt target must not pile up
        // another quarantine copy of the same bytes.
        let cfg = AppConfig::load_from(&link);
        assert_eq!(quarantined(&dir).len(), 1, "quarantine copies piled up");
        cfg.save_to(&link).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "save detached the symlink");
        assert_eq!(AppConfig::load_from(&target).byok.nvidia_api_key, "nvapi-good",
            "recovered config written through the link");
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), broken,
            "quarantine untouched by the save");
        let _ = std::fs::remove_dir_all(&dir);
    }


    #[test]
    fn debug_output_never_prints_api_keys() {
        // Derived Debug on ByokConfig/AppConfig printed every key
        // (and the load-base copy of the whole config) into any log
        // line or panic that formatted the config.
        let dir = temp_config_dir("debug-redact");
        let path = dir.join("config.json");
        std::fs::write(&path, r#"{
            "provider": "nvidia-byok",
            "model": "nvidia/nemotron-3.5-super-vl-120b-a12b",
            "nvidia_default_applied": true,
            "nvidia_no_think_default_applied": true,
            "visible_pointer_default_applied": true,
            "byok": {"nvidia_api_key": "nvapi-debug-secret",
                     "openai_api_key": "sk-debug-secret"}
        }"#).unwrap();
        let cfg = AppConfig::load_from(&path);
        for text in [
            format!("{:?}", cfg.byok),
            format!("{:?}", cfg),
            format!("{:?}", ProviderAccount { api: cfg.byok.clone(), ..Default::default() }),
        ] {
            assert!(!text.contains("debug-secret"), "{text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_deleted_key_does_not_resurrect_on_save() {
        // Deleting a key from the file while the app runs (revoking
        // it) is a hand edit like any other: the next save must not
        // resurrect it from the stale in-memory copy. A field that
        // was simply absent at load still materializes as before,
        // and a deliberate in-memory change still wins.
        let dir = temp_config_dir("disk-delete");
        let path = dir.join("config.json");
        let body = |key: Option<&str>| {
            let byok = key.map_or_else(|| "{}".to_string(),
                |k| format!(r#"{{"nvidia_api_key": "{k}"}}"#));
            format!(r#"{{
                "provider": "nvidia-byok",
                "model": "nvidia/nemotron-3.5-super-vl-120b-a12b",
                "reasoning_effort": "none",
                "nvidia_default_applied": true,
                "nvidia_no_think_default_applied": true,
                "visible_pointer_default_applied": true,
                "byok": {byok}
            }}"#)
        };
        std::fs::write(&path, body(Some("nvapi-revoked"))).unwrap();
        let cfg = AppConfig::load_from(&path);
        assert_eq!(cfg.byok.nvidia_api_key, "nvapi-revoked");
        std::fs::write(&path, body(None)).unwrap();
        cfg.save_to(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("nvapi-revoked"), "deleted key resurrected: {saved}");
        assert!(saved.contains("cursor_glide_ms"),
            "absent-at-load field must still materialize: {saved}");
        assert!(AppConfig::load_from(&path).byok.nvidia_api_key.is_empty());

        // In-memory change beats the disk deletion.
        std::fs::write(&path, body(Some("nvapi-old"))).unwrap();
        let mut cfg = AppConfig::load_from(&path);
        std::fs::write(&path, body(None)).unwrap();
        cfg.byok.nvidia_api_key = "nvapi-new".into();
        cfg.save_to(&path).unwrap();
        assert_eq!(AppConfig::load_from(&path).byok.nvidia_api_key, "nvapi-new");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nvidia_default_model_without_effort_is_no_think() {
        // A bare-string or effort-less object default_models entry
        // names no effort: NVIDIA's default is no-think, not the
        // generic Low (thinking on) other providers inherit.
        let cfg: AppConfig = serde_json::from_str(r#"{
            "default_models": {
                "nvidia-byok": "nvidia/nemotron-3.5-lightning-30b-a3b",
                "openai-byok": "gpt-5.4-mini"
            }
        }"#).unwrap();
        assert_eq!(
            cfg.default_models[&ProviderKind::NvidiaByok].1,
            ReasoningEffort::None
        );
        assert_eq!(
            cfg.default_models[&ProviderKind::OpenAiByok].1,
            ReasoningEffort::Low
        );
        let cfg: AppConfig = serde_json::from_str(r#"{
            "default_models": {
                "nvidia-byok": {"model": "nvidia/nemotron-3.5-lightning-30b-a3b"}
            }
        }"#).unwrap();
        assert_eq!(
            cfg.default_models[&ProviderKind::NvidiaByok].1,
            ReasoningEffort::None
        );
    }
}

/// A voice path written by another OS: a config copied between Windows,
/// Linux and macOS carries absolute paths (and a native speech library)
/// that cannot exist here, leaving speech silently dead if kept. Model
/// files are portable, so only a foreign prefix or separator marks them.
/// A rooted (`/voice/…`) or forward-slash UNC (`//server/share/…`) path
/// is valid on Windows and must not be replaced; only the other OS's
/// home/system layout marks a Windows-side path as foreign. On Unix a
/// backslash is a filename character, not a separator, so a relative
/// Windows path (`models\moonshine.gguf`) is one dead filename there.
fn is_foreign_voice_path(path: &str, windows: bool, macos: bool) -> bool {
    let path = path.trim();
    if path.is_empty() {
        return false;
    }
    let lower = path.to_ascii_lowercase();
    if windows {
        const UNIX_ROOTS: [&str; 10] = [
            "/home/", "/Users/", "/usr/", "/opt/", "/etc/", "/var/", "/tmp/",
            "/mnt/", "/private/", "/Volumes/",
        ];
        UNIX_ROOTS.iter().any(|root| path.starts_with(root))
            || lower.ends_with(".so")
            || lower.ends_with(".dylib")
    } else {
        let bytes = path.as_bytes();
        (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
            || path.contains('\\')
            || lower.ends_with(".dll")
            || if macos {
                // Linux layout/library on macOS (its home is /Users).
                path.starts_with("/home/") || lower.ends_with(".so")
            } else {
                // macOS layout/library on Linux (its home is /home).
                path.starts_with("/Users/") || lower.ends_with(".dylib")
            }
    }
}

pub fn default_excluded_apps() -> Vec<String> {
    vec![
        "1password".into(),
        "bitwarden".into(),
        "keepass".into(),
        "keepassxc".into(),
        "lastpass".into(),
        "dashlane".into(),
        "protonpass".into(),
    ]
}

/// Checks whether a window's process name or title matches any configured privacy exclusion entry.
pub fn is_excluded_app(excluded: &[String], process_name: &str, window_title: &str) -> bool {
    let proc_low = process_name
        .trim()
        .strip_suffix(".exe")
        .or_else(|| process_name.trim().strip_suffix(".EXE"))
        .unwrap_or(process_name.trim())
        .to_ascii_lowercase();
    let title_low = window_title.trim().to_ascii_lowercase();
    for raw in excluded {
        let entry = raw
            .trim()
            .strip_suffix(".exe")
            .or_else(|| raw.trim().strip_suffix(".EXE"))
            .unwrap_or(raw.trim())
            .to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if (!proc_low.is_empty() && (proc_low == entry || proc_low.contains(&entry)))
            || (!title_low.is_empty() && title_low.contains(&entry))
        {
            return true;
        }
    }
    false
}

/// Unknown fields of object-form `default_models` entries
/// (`{"model": …, "effort": …, "<future>": …}`), keyed by canonical
/// provider id. This build serializes entries as `[model, effort]` pairs,
/// which have nowhere to put a future field: when the user changes such
/// an entry, the generic merge writes the new pair and the extras would
/// be lost, so they are collected here and restored onto the changed
/// entry after the merge. Duplicate spellings of one provider union
/// their extras (canonicalization discards the stale spelling, not its
/// unknown fields); the spelling loading actually used wins conflicts.
fn default_model_extras(
    existing: &serde_json::Value,
    roundtrip: &serde_json::Value,
) -> std::collections::HashMap<String, serde_json::Map<String, serde_json::Value>> {
    use serde_json::Value;
    let mut out: std::collections::HashMap<String, serde_json::Map<String, Value>> =
        std::collections::HashMap::new();
    let Some(map) = existing.get("default_models").and_then(Value::as_object) else {
        return out;
    };
    let rt_map = roundtrip.get("default_models").and_then(Value::as_object);
    for (key, value) in map {
        let (Some(kind), Value::Object(obj)) = (ProviderKind::from_id(key), value) else {
            continue;
        };
        let canon = kind.id().to_string();
        let loaded_spelling = rt_map
            .and_then(|m| m.get(&canon))
            .is_some_and(|rt| {
                parse_default_model_entry(&kind, value.clone()).is_some_and(|(model, effort)| {
                    *rt == Value::Array(vec![model.into(), effort.as_str().into()])
                })
            });
        let slot = out.entry(canon).or_default();
        for (field, field_value) in obj {
            if field == "model" || field == "effort" {
                continue;
            }
            if loaded_spelling {
                slot.insert(field.clone(), field_value.clone());
            } else {
                slot.entry(field.clone()).or_insert_with(|| field_value.clone());
            }
        }
    }
    out.retain(|_, extras| !extras.is_empty());
    out
}

/// Put collected object-form extras back onto the merged entry: onto a
/// `[model, effort]` pair the merge wrote for a changed entry (restoring
/// the object form with the new model/effort), and into the raw object
/// form an unchanged entry kept — that object is only the loaded
/// spelling, so a duplicate spelling's extras still have to be folded
/// in. An entry the user deleted stays deleted (extras never
/// resurrect it).
fn restore_default_model_extras(
    merged: &mut serde_json::Value,
    extras: &std::collections::HashMap<String, serde_json::Map<String, serde_json::Value>>,
) {
    use serde_json::Value;
    if extras.is_empty() {
        return;
    }
    let Some(map) = merged
        .get_mut("default_models")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    for (canon, fields) in extras {
        let Some(entry) = map.get_mut(canon) else { continue };
        match entry {
            Value::Array(pair) if pair.len() == 2 => {
                let mut obj = serde_json::Map::new();
                obj.insert("model".into(), pair[0].clone());
                obj.insert("effort".into(), pair[1].clone());
                for (field, field_value) in fields {
                    obj.insert(field.clone(), field_value.clone());
                }
                *entry = Value::Object(obj);
            }
            // Extras never contain model/effort, and collection already
            // resolved duplicate-spelling conflicts, so inserting the
            // collected winner cannot clobber the loaded values.
            Value::Object(obj) => {
                for (field, field_value) in fields {
                    obj.insert(field.clone(), field_value.clone());
                }
            }
            _ => {}
        }
    }
}

/// `default_models` keys are provider aliases ("claude-code" is the
/// canonical "claude"): one logical entry under two spellings. Rewrite
/// the on-disk map to canonical keys before merging, keeping the raw
/// entry loading actually used, so the generic merge cannot preserve a
/// stale alias beside the canonical key and let it win on the next load,
/// silently reverting the user's model change. Unknown-provider entries
/// are kept verbatim.
fn canonicalize_default_model_keys(
    existing: &mut serde_json::Value,
    roundtrip: &serde_json::Value,
) {
    use serde_json::Value;
    let Some(map) = existing
        .get_mut("default_models")
        .and_then(Value::as_object_mut)
    else {
        return;
    };
    let rt_map = roundtrip.get("default_models").and_then(Value::as_object);
    let mut canonical = serde_json::Map::new();
    for (key, value) in map.iter() {
        let Some(kind) = ProviderKind::from_id(key) else {
            canonical.insert(key.clone(), value.clone());
            continue;
        };
        let canon = kind.id().to_string();
        let matches_roundtrip = |raw: &Value| {
            rt_map
                .and_then(|m| m.get(&canon))
                .is_some_and(|rt| {
                    parse_default_model_entry(&kind, raw.clone()).is_some_and(|(model, effort)| {
                        *rt == Value::Array(vec![model.into(), effort.as_str().into()])
                    })
                })
        };
        let chosen = if matches_roundtrip(value) {
            value.clone()
        } else if let Some(prev) = canonical.get(&canon).filter(|prev| matches_roundtrip(prev)) {
            prev.clone()
        } else if let Some(rt) = rt_map.and_then(|m| m.get(&canon)) {
            // A stale duplicate spelling: the loaded value is the truth.
            rt.clone()
        } else {
            // Unloadable entry: preserved raw under the canonical key.
            value.clone()
        };
        canonical.insert(canon, chosen);
    }
    *map = canonical;
}

/// Rewrite account identity on both merge inputs to the ids loading
/// actually assigned. Load repairs a duplicate id to a fresh identity
/// for the second occurrence, derives one for a missing/unusable id,
/// and canonicalises spellings (uppercase UUIDs); the raw on-disk entry
/// and the parse-only roundtrip still carry the old spelling, so
/// without this the repaired account matches nothing at save time: its
/// unknown fields are dropped as "already loaded", or the raw entry is
/// preserved beside it as a duplicate account. Repairs are
/// deterministic, so `repaired_ids` (parse + `repair_accounts`, in
/// loaded order) is exactly the identity the loaded config carries.
/// The single-object `accounts` shape is wrapped into the array shape
/// for the same reason. Entries loading dropped (unknown provider,
/// non-object) are left verbatim and consume no repaired id.
fn canonicalize_account_identity(
    existing: &mut serde_json::Value,
    roundtrip: &mut serde_json::Value,
    repaired_ids: &[uuid::Uuid],
) {
    use serde_json::Value;
    if let Some(accounts) = existing.get_mut("accounts") {
        if accounts.is_object() {
            *accounts = Value::Array(vec![accounts.take()]);
        }
        if let Value::Array(items) = accounts {
            let mut repaired = repaired_ids.iter();
            for item in items {
                let loaded = item.is_object()
                    && item
                        .get("kind")
                        .and_then(Value::as_str)
                        .is_none_or(|kind| ProviderKind::from_id(kind).is_some());
                if loaded {
                    if let (Value::Object(obj), Some(id)) = (item, repaired.next()) {
                        obj.insert("id".into(), id.to_string().into());
                    }
                }
            }
        }
    }
    if let Some(Value::Array(items)) = roundtrip.get_mut("accounts") {
        for (item, id) in items.iter_mut().zip(repaired_ids) {
            if let Value::Object(obj) = item {
                obj.insert("id".into(), id.to_string().into());
            }
        }
    }
}

/// Merge a new config over the on-disk one, preserving what tolerant
/// loading dropped/coerced. `roundtrip` is the on-disk config parsed and
/// re-serialized by this build: anything in `existing` that is missing
/// from, or different in, `roundtrip` is data this build does not
/// understand, and it survives unless the new config deliberately
/// changed that exact value (new != roundtrip).
fn merge_preserved(
    existing: &serde_json::Value,
    roundtrip: Option<&serde_json::Value>,
    new: &serde_json::Value,
    key: Option<&str>,
    loaded_disk: Option<&serde_json::Value>,
) -> serde_json::Value {
    use serde_json::Value;
    match (existing, new) {
        (Value::Object(existing), Value::Object(new)) => {
            let mut out = new.clone();
            for (key, old) in existing {
                let rt = roundtrip.and_then(|r| r.get(key));
                match new.get(key) {
                    Some(value) => {
                        out.insert(
                            key.clone(),
                            merge_preserved(
                                old,
                                rt,
                                value,
                                Some(key.as_str()),
                                loaded_disk.and_then(|d| d.get(key)),
                            ),
                        );
                    }
                    // Absent from the new config. Preserve the raw form
                    // only when loading never produced this field at all
                    // (rt absent: an unknown field, or a value that
                    // coerced to a skipped default). When rt does carry
                    // it, the field was loaded — in whatever shape, e.g.
                    // a string/object default_models entry read as a
                    // [model, effort] pair, or "yes" read as a true
                    // migration flag — so its absence now is the user
                    // deleting/clearing it, and the raw form must not
                    // resurrect it and silently revert that change.
                    None if rt.is_none() => {
                        out.insert(key.clone(), old.clone());
                    }
                    None => {}
                }
            }
            // A key that was on disk at load, is gone from the file
            // now, and is untouched in memory was deleted on disk
            // (e.g. revoking an API key by hand): the deletion wins
            // over the stale in-memory copy instead of resurrecting
            // it. A deliberate in-memory change (new != base) and a
            // field merely absent at load both keep the new value.
            if let Some(Value::Object(loaded)) = loaded_disk {
                for (key, value) in new {
                    if !existing.contains_key(key)
                        && loaded.contains_key(key)
                        && roundtrip.and_then(|r| r.get(key)) == Some(value)
                    {
                        out.remove(key);
                    }
                }
            }
            Value::Object(out)
        }
        (Value::Array(existing), Value::Array(new)) => {
            // excluded_apps is a genuine list, not a tuple: a list edit
            // keeps the items loading dropped (mistyped entries a newer
            // build may understand) while items loading kept and the
            // user removed stay removed. Occurrences are consumed
            // against the roundtrip so duplicates count correctly.
            if key == Some("excluded_apps") {
                // Three-way occurrence merge (base = roundtrip at
                // load, existing = file now, new = in memory):
                // result count = memory + disk - base per item.
                // An item deleted from the file since load stays
                // deleted instead of resurrecting from stale memory
                // (the deletion-wins rule object keys/accounts obey),
                // a disk addition (including mistyped items loading
                // dropped, which are in the file but never in the
                // base) is preserved, and an in-memory edit wins for
                // the occurrences it actually changed.
                let counts = |items: &[Value]| {
                    let mut map: std::collections::HashMap<String, usize> =
                        std::collections::HashMap::new();
                    for item in items {
                        *map.entry(item.to_string()).or_insert(0) += 1;
                    }
                    map
                };
                let base: &[Value] = match roundtrip {
                    Some(Value::Array(rt)) => rt,
                    _ => &[],
                };
                let base_counts = counts(base);
                let disk_counts = counts(existing);
                // Occurrences the file deleted since load.
                let mut deleted_on_disk: std::collections::HashMap<String, usize> =
                    base_counts
                        .iter()
                        .filter_map(|(item, base_n)| {
                            let disk_n = disk_counts.get(item).copied().unwrap_or(0);
                            (base_n > &disk_n).then(|| (item.clone(), base_n - disk_n))
                        })
                        .collect();
                let mut out: Vec<Value> = Vec::with_capacity(new.len());
                for item in new {
                    match deleted_on_disk.get_mut(&item.to_string()) {
                        Some(count) if *count > 0 => *count -= 1,
                        _ => out.push(item.clone()),
                    }
                }
                // Disk occurrences beyond the base: additions since
                // load and items loading dropped.
                let mut base_remaining = base_counts;
                for item in existing {
                    match base_remaining.get_mut(&item.to_string()) {
                        Some(count) if *count > 0 => *count -= 1,
                        _ => out.push(item.clone()),
                    }
                }
                return Value::Array(out);
            }
            // Any other scalar array is a tuple ([model, effort],
            // notch_pos), not a list of entries: merging it item-wise
            // appends the old items to a changed value and corrupts it
            // (a 4-element [model, effort] pair the next load drops).
            // It merges atomically, like a scalar: raw form kept when
            // unchanged, new value wins when deliberately changed.
            if existing.iter().chain(new.iter()).all(|v| !v.is_object()) {
                let rt_eq_existing =
                    matches!(roundtrip, Some(Value::Array(rt)) if rt == existing);
                let rt_eq_new = matches!(roundtrip, Some(Value::Array(rt)) if rt == new);
                return if !rt_eq_existing && rt_eq_new {
                    Value::Array(existing.clone())
                } else {
                    Value::Array(new.clone())
                };
            }
            let rt_items: &[Value] = match roundtrip {
                Some(Value::Array(items)) => items,
                _ => &[],
            };
            // Object entries (accounts) match by id AND kind, consuming
            // occurrences: copy-pasting an account block duplicates its
            // id, and id alone would merge an unknown-provider entry into
            // the known account sharing the id (relabelling it) and then
            // drop the unknown entry as "already loaded". A kind change
            // from a migration still matches when the on-disk entry is
            // the one loading produced (it is in the roundtrip).
            // Kind identity is canonical ("NVIDIA" is "nvidia-byok");
            // unknown kinds compare raw, and a missing/non-string kind
            // loaded as the default provider, so it matches that entry.
            fn kind_key(item: &Value) -> Option<String> {
                item.get("kind").and_then(Value::as_str).map(|kind| {
                    ProviderKind::from_id(kind)
                        .map(|k| k.id().to_string())
                        .unwrap_or_else(|| kind.to_string())
                })
            }
            fn same_kind(a: &Value, b: &Value) -> bool {
                match (kind_key(a), kind_key(b)) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
            }
            let mut consumed_existing = vec![false; existing.len()];
            let mut consumed_rt = vec![false; rt_items.len()];
            let mut out: Vec<Value> = Vec::with_capacity(new.len());
            for value in new {
                let candidate = value.get("id").and_then(|id| {
                    let exact = existing.iter().enumerate().find(|(i, old)| {
                        !consumed_existing[*i]
                            && old.get("id") == Some(id)
                            && kind_key(old).is_some()
                            && kind_key(old) == kind_key(value)
                    });
                    exact.or_else(|| {
                        existing.iter().enumerate().find(|(i, old)| {
                            !consumed_existing[*i]
                                && old.get("id") == Some(id)
                                && (kind_key(old).is_none()
                                    || rt_items.iter().any(|rt| {
                                        rt.get("id") == old.get("id") && same_kind(rt, old)
                                    }))
                        })
                    })
                });
                match candidate {
                    Some((i, old)) => {
                        consumed_existing[i] = true;
                        let rt = rt_items
                            .iter()
                            .enumerate()
                            .find(|(j, rt)| {
                                !consumed_rt[*j]
                                    && rt.get("id") == old.get("id")
                                    && same_kind(rt, old)
                            })
                            .map(|(j, rt)| {
                                consumed_rt[j] = true;
                                rt
                            });
                        let loaded_entry = loaded_disk
                            .and_then(Value::as_array)
                            .and_then(|items| {
                                items.iter().find(|item| {
                                    item.get("id") == old.get("id")
                                        && same_kind(item, old)
                                })
                            });
                        out.push(merge_preserved(old, rt, value, None, loaded_entry));
                    }
                    None => {
                        // Whole-entry disk deletion, same rule as
                        // object keys: present at load, gone from
                        // the file, unchanged in memory.
                        let deleted_on_disk = value.get("id").is_some_and(|id| {
                            loaded_disk
                                .and_then(Value::as_array)
                                .is_some_and(|items| {
                                    items.iter().any(|item| item.get("id") == Some(id))
                                })
                                && rt_items.iter().any(|rt| rt == value)
                        });
                        if !deleted_on_disk {
                            out.push(value.clone());
                        }
                    }
                }
            }
            // Entries loading dropped (unknown-provider accounts, mistyped
            // list items) are preserved; entries the user deleted were in
            // the roundtrip and stay deleted. Occurrences are consumed so
            // a duplicate id does not make a dropped entry look loaded.
            for (i, old) in existing.iter().enumerate() {
                if consumed_existing[i] {
                    continue;
                }
                let loaded = match old.get("id") {
                    Some(id) => match rt_items.iter().enumerate().find(|(j, rt)| {
                        !consumed_rt[*j]
                            && rt.get("id") == Some(id)
                            && same_kind(rt, old)
                    }) {
                        Some((j, _)) => {
                            consumed_rt[j] = true;
                            true
                        }
                        None => false,
                    },
                    None => rt_items.contains(old),
                };
                if !loaded {
                    out.push(old.clone());
                }
            }
            Value::Array(out)
        }
        _ => {
            if roundtrip != Some(existing) && roundtrip == Some(new) {
                // Unchanged since the coerced load: keep the raw on-disk
                // form (unknown provider, "yes" for a bool, …).
                existing.clone()
            } else {
                new.clone()
            }
        }
    }
}

/// `config.json` -> `config.json.bak`, the last-good copy refreshed by
/// every successful save and read back when the main file is unreadable.
fn backup_path_for(path: &Path) -> PathBuf {
    let name = path.file_name().map_or_else(
        || "config.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    path.with_file_name(format!("{name}.bak"))
}

/// Move an unreadable config aside byte-for-byte instead of overwriting it.
/// Returns the quarantine path.
fn quarantine_file(path: &Path) -> Result<PathBuf> {
    let name = path.file_name().map_or_else(
        || "config.json".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // A symlinked config (dotfiles-style) must not be renamed aside:
    // that detaches the link and leaves the real file stale, the same
    // silent breakage write_atomic refuses. Copy the target's bytes
    // into quarantine instead and leave link and target untouched; the
    // recovered config then saves through the link. An identical
    // quarantine copy already present is reused, so repeated loads of
    // the still-corrupt target do not pile up copies.
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        let bytes = std::fs::read(path).with_context(|| {
            format!("failed to preserve unreadable config {}", path.display())
        })?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
        let prefix = format!("{name}.corrupt-");
        if let Ok(entries) = std::fs::read_dir(&parent) {
            for entry in entries.flatten() {
                if entry.file_name().to_string_lossy().starts_with(&prefix)
                    && std::fs::read(entry.path()).is_ok_and(|old| old == bytes)
                {
                    return Ok(entry.path());
                }
            }
        }
        for _ in 0..16 {
            let candidate = path.with_file_name(format!(
                "{name}.corrupt-{secs}-{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            if candidate.exists() {
                continue;
            }
            crate::paths::write_atomic(&candidate, &bytes).with_context(|| {
                format!("failed to preserve unreadable config {}", path.display())
            })?;
            return Ok(candidate);
        }
        anyhow::bail!("could not find a free quarantine name for {}", path.display());
    }
    for _ in 0..16 {
        let candidate = path.with_file_name(format!(
            "{name}.corrupt-{secs}-{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        if candidate.exists() {
            continue;
        }
        match std::fs::rename(path, &candidate) {
            Ok(()) => return Ok(candidate),
            Err(_) => {
                // Locked or cross-device: a verified copy still preserves
                // the original bytes before anything overwrites them.
                std::fs::copy(path, &candidate).with_context(|| {
                    format!("failed to preserve unreadable config {}", path.display())
                })?;
                let _ = std::fs::remove_file(path);
                return Ok(candidate);
            }
        }
    }
    anyhow::bail!("could not find a free quarantine name for {}", path.display())
}

/// Decode config bytes in the encodings a hand edit produces: UTF-8 with
/// or without BOM, UTF-16 LE/BE with BOM (Notepad "Unicode").
fn decode_config_bytes(bytes: &[u8]) -> Result<String> {
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return Ok(String::from_utf8(rest.to_vec())?);
    }
    for (bom, little_endian) in [([0xFF, 0xFE], true), ([0xFE, 0xFF], false)] {
        if let Some(rest) = bytes.strip_prefix(&bom) {
            let units: Vec<u16> = rest
                .chunks_exact(2)
                .map(|pair| {
                    if little_endian {
                        u16::from_le_bytes([pair[0], pair[1]])
                    } else {
                        u16::from_be_bytes([pair[0], pair[1]])
                    }
                })
                .collect();
            return Ok(String::from_utf16(&units)?);
        }
    }
    Ok(String::from_utf8(bytes.to_vec())?)
}
