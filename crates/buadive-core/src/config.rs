use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    Antigravity,
    Codex,
    Claude,
    Cursor,
    OpenCode,
    Grok,
    Kiro,
    Pi,
    #[serde(alias = "openai", alias = "openai-byok")]
    OpenAiByok,
    #[serde(alias = "nvidia")]
    NvidiaByok,
    #[serde(alias = "anthropic", alias = "anthropic-byok")]
    AnthropicByok,
    #[serde(alias = "gemini", alias = "gemini-byok")]
    GeminiByok,
    #[serde(alias = "freebuff", alias = "freebuff-byok")]
    FreebuffByok,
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

    pub fn from_id(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "antigravity" | "agy" => Some(ProviderKind::Antigravity),
            "codex" => Some(ProviderKind::Codex),
            "claude" => Some(ProviderKind::Claude),
            "cursor" => Some(ProviderKind::Cursor),
            "opencode" => Some(ProviderKind::OpenCode),
            "grok" => Some(ProviderKind::Grok),
            "kiro" => Some(ProviderKind::Kiro),
            "pi" => Some(ProviderKind::Pi),
            "openai" | "openai-byok" => Some(ProviderKind::OpenAiByok),
            "nvidia" | "nvidia-byok" => Some(ProviderKind::NvidiaByok),
            "anthropic" | "anthropic-byok" => Some(ProviderKind::AnthropicByok),
            "freebuff" | "freebuff-byok" => Some(ProviderKind::FreebuffByok),
            "gemini" | "gemini-byok" => Some(ProviderKind::GeminiByok),
            _ => None,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    None,
    Low,
    Medium,
    High,
    XHigh,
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

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "off" | "no" | "disabled" | "no-think" | "nothink" | "0" => {
                Some(ReasoningEffort::None)
            }
            "low" | "minimal" => Some(ReasoningEffort::Low),
            "medium" | "med" => Some(ReasoningEffort::Medium),
            "high" => Some(ReasoningEffort::High),
            "xhigh" | "max" | "extra" => Some(ReasoningEffort::XHigh),
            _ => None,
        }
    }
}

fn default_lens_hotkey() -> String {
    "Alt+Shift+L".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeyConfig {
    /// Default: "Alt+Shift+Space" (non-conflicting with Handy's Alt+Space & Ctrl+Shift+Space)
    pub toggle_notch: String,
    /// Emergency stop key (always Escape during active execution)
    pub emergency_stop: String,
    /// Hold-to-select Dive Lens visual selection hotkey (default: "Alt+Shift+L")
    #[serde(default = "default_lens_hotkey")]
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

fn default_false() -> bool {
    false
}

fn default_true() -> bool {
    true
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VoiceFeedbackMode {
    #[default]
    Silent,
    Brief,
    Conversational,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceConfig {
    pub enabled: bool,
    /// Auto-start always-on mic on app launch (pressing Alt+Shift+Space always toggles always-on mic ON/OFF)
    #[serde(default = "default_false")]
    pub always_listening: bool,
    /// Preferred microphone device name (`None` = system default input device)
    #[serde(default)]
    pub input_device: Option<String>,
    /// Windows: take the microphone's sound before the driver's noise removal, when the driver allows it
    #[serde(default)]
    pub raw_microphone: bool,
    pub transcribe_dll_path: String,
    pub stt_model_path: String,
    /// Pin the source language for Cohere Transcribe 2. Other backends ignore this.
    #[serde(default)]
    pub cohere_vietnamese: bool,
    /// Write what Parakeet Ultra hears with Romanian letters. It picks an alphabet by itself, even Cyrillic.
    #[serde(default)]
    pub romanian_speech: bool,
    pub vad_model_path: String,
    /// Number of new words before firing an incremental mid-flight steer
    pub steer_word_stride: usize,
    pub vad_silence_ms: u64,
    pub n_threads: i32,
    pub use_vulkan: bool,
    /// Context-aware phonetic normalization for app names & visible controls (never rewrites quoted/dictated text)
    #[serde(default = "default_true")]
    pub contextual_correction: bool,
    /// Opt-in on-device speaker filtering (off by default; Stop always bypasses speaker checks)
    #[serde(default = "default_false")]
    pub speaker_filter_enabled: bool,
    /// Cosine similarity threshold for enrolled speaker verification (0.50..0.95)
    #[serde(default = "default_speaker_threshold")]
    pub speaker_threshold: f32,
    /// Optional spoken feedback mode (defaults to Silent)
    #[serde(default)]
    pub feedback_mode: VoiceFeedbackMode,
    /// Automatically unload the local STT model from RAM after this many idle seconds (0 = never unload)
    #[serde(default = "default_voice_idle_unload_secs")]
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
            Self::Qwen3Asr => "Indonesian + English",
            Self::WhisperUrdu => "Urdu",
            Self::ParakeetUltra => "Romanian + 24 languages",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Cohere2Nano => "Cohere Transcribe 2 Nano (14 languages)",
            Self::Moonshine => "Moonshine Medium (English)",
            Self::GigaAm => "GigaAM v4 (Russian + English)",
            Self::Qwen3Asr => "Qwen3-ASR (Indonesian + English)",
            Self::WhisperUrdu => "Whisper Small (Urdu)",
            Self::ParakeetUltra => "Parakeet Ultra (Romanian + 24 languages)",
        }
    }

    pub fn languages(self) -> &'static str {
        match self {
            Self::Cohere2Nano => "Cohere 2 (14 lang)",
            Self::Moonshine => "Moonshine (EN)",
            Self::GigaAm => "GigaAM (RU+EN)",
            Self::Qwen3Asr => "Qwen3 (ID+EN)",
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ByokConfig {
    #[serde(default)]
    pub openai_api_key: String,
    #[serde(default)]
    pub openai_base_url: String,
    #[serde(default)]
    pub nvidia_api_key: String,
    /// Empty means NVIDIA's hosted endpoint (see `openai_compatible`).
    #[serde(default)]
    pub nvidia_base_url: String,
    #[serde(default)]
    pub anthropic_api_key: String,
    #[serde(default)]
    pub anthropic_base_url: String,
    #[serde(default)]
    pub gemini_api_key: String,
    #[serde(default)]
    pub freebuff_api_key: String,
    #[serde(default)]
    pub gemini_base_url: String,
    /// The key has the small limits of Google's free tier, so requests are saved
    #[serde(default)]
    pub gemini_free_key: bool,
}

pub const NVIDIA_BASE_URL: &str = "https://integrate.api.nvidia.com/v1";

impl ByokConfig {
    /// `(key, base_url, label)` for providers speaking the OpenAI chat-completions
    /// protocol. NVIDIA NIM is one: same transport, its own key and endpoint.
    pub fn openai_compatible(&self, kind: &ProviderKind) -> Option<(&str, &str, &'static str)> {
        match kind {
            ProviderKind::OpenAiByok => Some((
                self.openai_api_key.trim(),
                if self.openai_base_url.trim().is_empty() {
                    "https://api.openai.com/v1"
                } else {
                    self.openai_base_url.trim_end_matches('/')
                },
                "OpenAI",
            )),
            ProviderKind::NvidiaByok => Some((
                // A key pasted into the OpenAI card before NVIDIA had its own
                // card (recognisable by the `nvapi-` prefix) still counts.
                if self.nvidia_api_key.trim().is_empty()
                    && self.openai_api_key.trim().starts_with("nvapi-")
                {
                    self.openai_api_key.trim()
                } else {
                    self.nvidia_api_key.trim()
                },
                if self.nvidia_base_url.trim().is_empty() {
                    NVIDIA_BASE_URL
                } else {
                    self.nvidia_base_url.trim_end_matches('/')
                },
                "NVIDIA",
            )),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderAccount {
    pub id: uuid::Uuid,
    pub name: String,
    pub kind: ProviderKind,
    pub selected: bool,
    pub model: String,
    pub effort: ReasoningEffort,
    #[serde(default)]
    pub api: ByokConfig,
}

/// Opt-in Dive 4 Phase D4.6 experimental optimizations — ALL default OFF until paired
/// measurements beat D4.5 without regressions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dive4ExperimentsConfig {
    /// Opt-in compact RIL action dialect (`«click!e12>scroll!down,4»`); JSON remains default.
    #[serde(default)]
    pub compact_ril_dialect: bool,
    /// Opt-in guarded streaming draft text into verified local scratch editors only.
    #[serde(default)]
    pub streaming_draft_text: bool,
    /// Opt-in watermarked visual history downscaling / omission on replacement sessions.
    #[serde(default)]
    pub visual_history_compaction: bool,
    /// Shadow-mode rollout logging without duplicate provider calls or inputs.
    #[serde(default)]
    pub shadow_routing_mode: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub accounts: Vec<ProviderAccount>,
    #[serde(default)]
    pub default_models: std::collections::HashMap<ProviderKind, (String, ReasoningEffort)>,
    pub provider: ProviderKind,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
    /// Request priority processing for Codex tasks. Otherwise inherit the CLI setting.
    #[serde(default)]
    pub codex_fast: bool,
    /// Disable skills and MCP only for Codex CLI and Claude Code sessions launched by BUA Dive.
    #[serde(default)]
    pub cli_isolation: bool,
    /// Master one-click Ultra-Fast preset enabling zero-think Off effort, 0 ms glide, CLI isolation,
    /// Codex Fast, early navigation, and guarded local Dive-Reflex-0.6B + OneJev-0.8B models.
    #[serde(default)]
    pub ultra_fast_mode: bool,
    /// Enable local sub-1B CPU reflex model (`Dive-Reflex-0.6B`) before cloud LLM calls when installed.
    #[serde(default)]
    pub local_reflex_enabled: bool,
    /// Enable local offline `OneJev-0.8B` multimodal judge (voice aside/nav + visual verification).
    #[serde(default)]
    pub onejev_enabled: bool,
    /// Real-time low-latency profile (0ms cursor glide, steps-first streaming, zero precautionary waits).
    #[serde(default)]
    pub realtime_mode: bool,
    /// Allow guarded reversible navigation (`open_url`/`switch_tab`/`open_app`) from non-hedged cloud thought streams.
    #[serde(default)]
    pub speculative_thought_nav: bool,
    /// Zero uses the no-progress guard. Positive custom values remain hard turn limits.
    pub max_steps: usize,
    pub animate_cursor: bool,
    pub cursor_glide_ms: u64,
    pub dom_event_steering: bool,
    pub dom_debounce_ms: u64,
    pub human_override_enabled: bool,
    /// Execute validated streamed actions incrementally as tokens arrive (can be toggled off per-user)
    #[serde(default = "default_true")]
    pub streaming_execution: bool,
    /// Strict pointer-independent mode: never move the physical OS cursor; explain when foreground pointer is required
    #[serde(default = "default_pointer_protection")]
    pub pointer_independent_mode: bool,
    /// Log local decision controller choices alongside the planner without double-dispatching
    #[serde(default = "default_false")]
    pub controller_observation_mode: bool,
    /// Short TTL for scoped provider readiness cache (seconds)
    #[serde(default = "default_readiness_ttl_secs")]
    pub readiness_ttl_secs: u64,
    /// Monitor network reachability & latency to distinguish weak internet from slow providers
    #[serde(default = "default_true")]
    pub network_health_monitoring: bool,
    /// Dynamic Notch presentation style (`compact` animated pill or `detailed` 4-row HUD)
    #[serde(default)]
    pub notch_mode: NotchMode,
    /// Show a rounded panel with a gap below the top of the usable display.
    #[serde(default)]
    pub floating_notch: bool,
    /// Keep the notch off screen. Shortcuts, the tray icon and Esc keep working.
    #[serde(default)]
    pub hide_notch: bool,
    /// Where the user dragged the notch: `(center_x, top_y)` in physical screen
    /// pixels. `None` keeps the default top-center dock. The panel grows
    /// symmetrically around `center_x`, so expanding never jumps sideways.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notch_pos: Option<(i32, i32)>,
    /// One-time: an existing NVIDIA key was made the selected provider (the
    /// stock Antigravity default was unavailable). Set once so switching back
    /// to Antigravity afterwards sticks across restarts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nvidia_default_applied: bool,
    /// One-time: NVIDIA effort was reset to no-think (None) everywhere it was
    /// stored, because thinking-on was the slow/empty-content default. Set
    /// once so a later manual Low/High choice sticks across restarts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub nvidia_no_think_default_applied: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub visible_pointer_default_applied: bool,
    /// Write replies on a blank part of the screen instead of in the notch (macOS)
    #[serde(default)]
    pub answers_on_screen: bool,
    /// Closing the companion window hides it to the system tray and keeps the Dynamic Notch & hotkeys active
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
    /// Launch BUA Dive quietly in the background (notch + tray) when Windows starts
    #[serde(default)]
    pub launch_at_startup: bool,
    /// Apps excluded from UIA reads and screenshot capture for privacy (password managers, etc.)
    #[serde(default = "default_excluded_apps")]
    pub excluded_apps: Vec<String>,
    /// Stamp crisp `#1..#48` Set-of-Mark badges onto model-bound screenshots for accurate picking
    #[serde(default = "default_true")]
    pub set_of_mark_enabled: bool,
    /// Optional deep-model ID to escalate to for ONE recovery turn after repeated stuck/stale errors
    #[serde(default)]
    pub stuck_escalation_model: String,
    /// Show a native un-bypassable Windows Confirm dialog before consequential actions
    #[serde(default = "default_true")]
    pub confirm_dialog_enabled: bool,
    /// Opt-in Dive 4 Phase D4.6 experiments (all default OFF)
    #[serde(default)]
    pub dive4_experiments: Dive4ExperimentsConfig,
    pub hotkeys: HotkeyConfig,
    pub voice: VoiceConfig,
    /// Ask TypeSafe Jev about ambiguous final transcripts. Credentials stay outside the profile.
    #[cfg(target_os = "linux")]
    #[serde(default)]
    pub jev_voice_filter: bool,
    /// Independently opt into text-only navigation classification after local rules miss.
    #[cfg(target_os = "linux")]
    #[serde(default)]
    pub jev_navigation: bool,
    pub byok: ByokConfig,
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
            human_override_enabled: false,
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
            answers_on_screen: false,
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
            self.reasoning_effort = ReasoningEffort::None;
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

    pub fn shows_answers_on_screen(&self) -> bool {
        cfg!(unix) && self.answers_on_screen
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
        self.provider = kind;
        self.model = model;
        self.reasoning_effort = effort;
    }

    pub fn add_account(&mut self, kind: ProviderKind, name: &str, model: &str) -> Result<()> {
        let name = name.trim();
        anyhow::ensure!(!name.is_empty() && name.chars().count() <= 40, "Enter a name of up to 40 characters.");
        anyhow::ensure!(!name.eq_ignore_ascii_case("Default") && !self.accounts.iter()
            .any(|a| a.kind == kind && a.name.eq_ignore_ascii_case(name)), "Choose another account name.");
        let id = uuid::Uuid::new_v4();
        self.accounts.push(ProviderAccount {
            id, name: name.into(), kind: kind.clone(), selected: false, model: model.into(),
            effort: if kind == ProviderKind::NvidiaByok {
                ReasoningEffort::None
            } else {
                self.reasoning_effort
            },
            api: ByokConfig::default(),
        });
        self.select_account(kind, Some(id), model);
        Ok(())
    }

    pub fn config_path() -> PathBuf {
        crate::paths::config_root().join("BUADive-Computer").join("config.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(raw) = std::fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<Self>(&raw) {
                cfg.normalize_model_variant();
                // Retire the original 24-round default for existing installations.
                if cfg.max_steps == 24 { cfg.max_steps = 0; }
                // Upgrade legacy 512ms VAD silence (which chopped natural sentences mid-clause)
                if cfg.voice.vad_silence_ms == 780 {
                    cfg.voice.vad_silence_ms = 450;
                }
                // Auto-upgrade legacy Nemotron GGUF paths to Cohere 2 Nano (or Moonshine)
                let model_lower = cfg.voice.stt_model_path.to_ascii_lowercase();
                if model_lower.contains("nemotron-3.5-asr-streaming") {
                    if let Some(cohere) = find_cohere_2_nano() {
                        cfg.voice.stt_model_path = cohere;
                    } else if let Some(ms) = find_moonshine_medium() {
                        cfg.voice.stt_model_path = ms;
                    } else if model_lower.ends_with("q5_k_m.gguf") {
                        if let Some(q8) = find_handy_q8_nemotron() {
                            cfg.voice.stt_model_path = q8;
                        }
                    }
                }
                // Retire deleted OpenCode free model from saved Dive 2 configs so upgrading users
                // don't immediately hit "model not found" or free-tier limits.
                if let Some((m, _)) = cfg.default_models.get_mut(&ProviderKind::OpenCode) {
                    if m.eq_ignore_ascii_case("opencode/glm-5.3-flash-free") {
                        *m = "default".to_string();
                    }
                }
                if cfg.provider == ProviderKind::OpenCode
                    && cfg.model.eq_ignore_ascii_case("opencode/glm-5.3-flash-free")
                {
                    cfg.model = "default".to_string();
                }
                cfg.replace_retired_gemini_models();
                cfg.migrate_stranded_nvidia_key();
                cfg.migrate_nvidia_no_think_default();
                cfg.repair_legacy_voice_paths();
                return cfg;
            }
        }
        Self::default()
    }

    /// Before NVIDIA had its own provider card, its key was configured through
    /// the OpenAI card: `openai_base_url` pointed at NVIDIA NIM and the model
    /// was a `nvidia/…` id. Move that setup onto the NVIDIA fields so selecting
    /// NVIDIA (or the old hand-edited config) connects instead of reporting an
    /// empty key. Only fires when the NVIDIA fields are still empty.
    pub fn migrate_stranded_nvidia_key(&mut self) {
        fn migrate(api: &mut ByokConfig) -> bool {
            let stranded = api.nvidia_api_key.trim().is_empty()
                && !api.openai_api_key.trim().is_empty()
                && (api.openai_api_key.trim().starts_with("nvapi-")
                    || api.openai_base_url.contains("integrate.api.nvidia.com"));
            if stranded {
                api.nvidia_api_key = std::mem::take(&mut api.openai_api_key);
                if api.openai_base_url.contains("integrate.api.nvidia.com") {
                    api.openai_base_url.clear();
                }
            }
            stranded
        }
        let moved = migrate(&mut self.byok);
        for account in &mut self.accounts {
            migrate(&mut account.api);
        }
        // The old setup also named the OpenAI provider with an NVIDIA model id.
        if self.provider == ProviderKind::OpenAiByok
            && self.model.trim().to_ascii_lowercase().starts_with("nvidia/")
            && (moved || !self.byok.nvidia_api_key.trim().is_empty())
        {
            self.provider = ProviderKind::NvidiaByok;
        }
        // A saved NVIDIA key with the stock Antigravity default still selected
        // means NVIDIA was configured but never became active (the app kept
        // reporting the unavailable Gemini model). Select NVIDIA once; the
        // flag makes a later manual switch back stick.
        let has_nvidia_key = !self.byok.nvidia_api_key.trim().is_empty()
            || self.accounts.iter().any(|a| !a.api.nvidia_api_key.trim().is_empty());
        if has_nvidia_key && !self.nvidia_default_applied {
            self.nvidia_default_applied = true;
            if self.provider == ProviderKind::Antigravity {
                self.provider = ProviderKind::NvidiaByok;
                if !self.model.trim().to_ascii_lowercase().starts_with("nvidia/") {
                    self.model = self
                        .default_models
                        .get(&ProviderKind::NvidiaByok)
                        .map(|(m, _)| m.clone())
                        .unwrap_or_else(|| "nvidia/nemotron-3.5-super-vl-120b-a12b".into());
                }
                self.default_models.insert(
                    ProviderKind::NvidiaByok,
                    (self.model.clone(), self.reasoning_effort),
                );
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

    /// Repairs stale nonexistent legacy maintainer paths persisted by earlier Windows builds (#64).
    pub fn repair_legacy_voice_paths(&mut self) {
        let [def_dll, def_model, def_vad] = default_voice_paths();
        let is_legacy_maintainer = |p: &str| {
            let low = p.to_ascii_lowercase();
            (low.contains(r"\localjarvis\") || low.contains("/localjarvis/") || low.contains(r"\users\alish\"))
                && !std::path::Path::new(p).is_file()
        };
        if is_legacy_maintainer(&self.voice.transcribe_dll_path) {
            self.voice.transcribe_dll_path = def_dll;
        }
        if is_legacy_maintainer(&self.voice.stt_model_path) {
            self.voice.stt_model_path = def_model;
        }
        if is_legacy_maintainer(&self.voice.vad_model_path) {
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

    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config dir {}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(self)?;
        #[cfg(target_os = "linux")]
        {
            use std::{io::Write, os::unix::fs::OpenOptionsExt};
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .mode(0o600)
                .open(&path)?;
            file.write_all(body.as_bytes())?;
        }
        #[cfg(not(target_os = "linux"))]
        std::fs::write(&path, body)
            .with_context(|| format!("failed to write config {}", path.display()))?;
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
        assert!(!cfg.answers_on_screen);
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
