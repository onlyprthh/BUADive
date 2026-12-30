mod accounts;
mod layout;
mod providers;
mod settings;
mod shell;
mod timeline;
mod welcome;
use buadive_agent::{
    run_sandbox_deterministic_tests, run_test_case, AgentHarness, LiveStatus, TestCaseResult,
    TestMode,
};
use buadive_core::{
    AppConfig, NotchMode, ProviderKind, ReasoningEffort, RunTrace, SpeechModel,
    SteerEvent, SteeringHub, TraceEventKind, VoiceFeedbackMode,
};
use buadive_providers::{
    discovery::fallback_models, probe_all_providers, test_byok_connection, ModelInfo, ProviderStatus,
};
use buadive_voice::{
    list_input_devices, IncrementalWordSteerer, SteerDecision, VoiceEngine, VoiceUiState,
};
#[cfg(target_os = "linux")]
mod jev;
use parking_lot::RwLock;
use rune::{
    col, el, icon, row, text, App, AppHandle, AppSpec, CloseResponse, Color, ColorScheme, Cx, El, Icon, Key,
    KeyEvent, ScrollSpec, TextEdit, TextStyle, Titlebar, Tx,
};
use rune_kit::{
    Button, ButtonSkin, ButtonVariant, ControlSize, IconButton, Kit, SegmentedControl, Switch,
    Select, SelectAppearance, SelectOption, SelectState, TextInput,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

// Crisp 16x16 minimal Lucide-style vector icons
static ICON_NEW: Icon = Icon {
    name: "dive-add",
    view: 16.,
    body: r#"<path d="M8 3v10M3 8h10" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"/>"#,
};
static ICON_TIMELINE: Icon = Icon {
    name: "dive-history",
    view: 16.,
    body: r#"<path d="M2 6a6 6 0 1 1 .55 5M2 2.5V6h3.5M8 4.8V8l2.25 1.5" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};
static ICON_MODELS: Icon = Icon {
    name: "dive-settings",
    view: 16.,
    body: r#"<path d="M2 5h2m4 0h6M2 11h6m4 0h2" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/><g stroke="currentColor" stroke-width="1.3" fill="none"><circle cx="6" cy="5" r="2"/><circle cx="10" cy="11" r="2"/></g>"#,
};
static ICON_NEXT: Icon = Icon {
    name: "dive-next",
    view: 16.,
    body: r#"<path d="m6.5 4 4 4-4 4" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};
static ICON_TERMINAL: Icon = Icon {
    name: "dive-terminal",
    view: 16.,
    body: r#"<path d="M2 3.5 6.5 8 2 12.5M8.5 12.5H14" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};
static ICON_BOLT: Icon = Icon {
    name: "dive-bolt",
    view: 16.,
    body: r#"<path d="M9.3 1.7 3.6 9.1h4.1L6.7 14.3l5.7-7.4H8.3l1.0-5.2Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round" stroke-linecap="round" fill="none"/>"#,
};
#[allow(dead_code)]
static ICON_TESTS: Icon = Icon {
    name: "buadive-tests",
    view: 16.0,
    body: r#"<path d="M5.5 3H10.5M6.5 3V6.5L3.4 11.6C2.9 12.4 3.5 13.4 4.4 13.4H11.6C12.5 13.4 13.1 12.4 12.6 11.6L9.5 6.5V3" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};
static ICON_MIC: Icon = Icon {
    name: "buadive-mic",
    view: 16.0,
    body: r#"<rect x="6" y="2.2" width="4" height="6.8" rx="2" stroke="currentColor" stroke-width="1.3" fill="none"/><path d="M3.8 7.6A4.2 4.2 0 0 0 12.2 7.6M8 11.8V14M5.8 14H10.2" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" fill="none"/>"#,
};
static ICON_COPY: Icon = Icon {
    name: "buadive-copy",
    view: 16.0,
    body: r#"<rect x="5.5" y="5.5" width="7.5" height="7.5" rx="1.5" stroke="currentColor" stroke-width="1.25" fill="none"/><path d="M3.5 10.5H3A1.2 1.2 0 0 1 1.8 9.3V3A1.2 1.2 0 0 1 3 1.8H9.3A1.2 1.2 0 0 1 10.5 3V3.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" fill="none"/>"#,
};
static ICON_RUN: Icon = Icon {
    name: "dive-run",
    view: 16.,
    body: r#"<path d="M8 13.5V2.5M2.75 7.75 8 2.5l5.25 5.25" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};
static ICON_STOP: Icon = Icon {
    name: "buadive-stop",
    view: 16.0,
    body: r#"<rect x="4" y="4" width="8" height="8" rx="1.6" fill="currentColor"/>"#,
};
#[cfg(not(target_os = "macos"))]
static ICON_WIN_MIN: Icon = Icon {
    name: "buadive-win-min",
    view: 16.0,
    body: r#"<path d="M3.5 8.5H12.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round"/>"#,
};
#[cfg(not(target_os = "macos"))]
static ICON_WIN_MAX: Icon = Icon {
    name: "buadive-win-max",
    view: 16.0,
    body: r#"<rect x="4" y="4" width="8" height="8" rx="1.2" stroke="currentColor" stroke-width="1.2" fill="none"/>"#,
};
#[cfg(not(target_os = "macos"))]
static ICON_WIN_CLOSE: Icon = Icon {
    name: "buadive-win-close",
    view: 16.0,
    body: r#"<path d="M4.2 4.2L11.8 11.8M11.8 4.2L4.2 11.8" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"/>"#,
};

const FEEDBACK_FORM_URL: &str = "https://forms.gle/5bHhbgA2NSRwJCUM9";
const APP_SHORT_VERSION: &str = concat!(
    "v",
    env!("CARGO_PKG_VERSION_MAJOR"),
    ".",
    env!("CARGO_PKG_VERSION_MINOR")
);

static ICON_FEEDBACK: Icon = Icon {
    name: "buadive-feedback",
    view: 16.0,
    body: r#"<path d="M2.5 3.2h11a1 1 0 0 1 1 1v7.1a1 1 0 0 1-1 1H6.2l-3.2 2.2v-2.2h-.5a1 1 0 0 1-1-1V4.2a1 1 0 0 1 1-1Z" stroke="currentColor" stroke-width="1.25" stroke-linejoin="round" fill="none"/><path d="M5.2 6.8h5.6M5.2 9.4h3.6" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"/>"#,
};
static ICON_EXTERNAL: Icon = Icon {
    name: "buadive-external",
    view: 16.0,
    body: r#"<path d="M9.5 3h3.5v3.5M13 3l-5.5 5.5M6.5 4.2H4a1.2 1.2 0 0 0-1.2 1.2V12A1.2 1.2 0 0 0 4 13.2h6.6a1.2 1.2 0 0 0 1.2-1.2V9.5" stroke="currentColor" stroke-width="1.25" stroke-linecap="round" stroke-linejoin="round" fill="none"/>"#,
};

// Companion palette. The overlay owns its own colours and text metrics.
// Black-grey mixture: lifted off pure black so cards, borders and text stay readable.
fn bg_void() -> Color { Color::srgb(0x17181A) }
fn bg_sidebar() -> Color { Color::srgb(0x1B1C1F) }
fn bg_surface() -> Color { Color::srgb(0x212226) }
fn bg_elevated() -> Color { Color::srgb(0x2A2B30) }
fn bg_hover() -> Color { Color::srgb(0x35363C) }
fn bg_code() -> Color { Color::srgb(0x1E1F22) }
fn border_subtle() -> Color { Color::srgb(0x3A3B41) }
fn border_strong() -> Color { Color::srgb(0x4E4F57) }
fn text_primary() -> Color { Color::srgb(0xF4F4F5) }
fn text_muted() -> Color { Color::srgb(0xB8B8C0) }
fn text_dim() -> Color { Color::srgb(0x94949D) }
fn accent() -> Color { Color::srgb(0xE4E4E7) }
fn success_color() -> Color { Color::srgb(0x81D7BC) }
fn warning_color() -> Color { Color::srgb(0xF3AB9E) }
/// Destructive-action fill (window close hover): the one deliberate
/// non-grey besides the semantic success/warning pair.
fn danger_color() -> Color { Color::srgb(0xB91C1C) }
fn track_on_color() -> Color { Color::srgb(0x96969E) }
fn bg_layer04() -> Color { Color::srgb(0x3F4047) }
fn text_contrast() -> Color { Color::srgb(0x0A0A0A) }
/// Voice-meter dots: a grey ramp (was a rainbow leftover that broke
/// the black-grey theme).
fn meter_dot(i: usize) -> Color {
    Color::srgb([0x8E8E96, 0xA6A6AE, 0xBEBEC6, 0xD6D6DC, 0xEDEDF0][i.min(4)])
}

fn run_color(success: Option<bool>) -> Color {
    match success {
        Some(true) => success_color(),
        Some(false) => warning_color(),
        None => accent(),
    }
}

fn logo(size: f32) -> El {
    static IMAGE: std::sync::OnceLock<rune::Pixels> = std::sync::OnceLock::new();
    let pixels = IMAGE.get_or_init(|| rune::Pixels::from_rgba(256, 256,
        include_bytes!(concat!(env!("OUT_DIR"), "/logo.rgba")).to_vec()));
    el().size(size,size).pixels(pixels)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveTab {
    Timeline,
    Models,
    Tests,
}

pub struct AppDeps {
    pub harness: AgentHarness,
    pub voice: VoiceEngine,
    pub hub: SteeringHub,
    pub config: Arc<RwLock<AppConfig>>,
    pub runtime: tokio::runtime::Handle,
    pub open_companion_signal: Arc<AtomicBool>,
    pub quit_signal: Arc<AtomicBool>,
    pub instance: Arc<crate::instance::Instance>,
    pub new_session_signal: Arc<AtomicBool>,
    /// Announced to dispatch while a companion-started run owns the
    /// harness, so speech during it is held (and drained) instead of
    /// blocking the steering receiver.
    pub external_runs: crate::ExternalRunGate,
    pub start_in_background: bool,
}

// The capture thread may still be draining audio after a mute request.
fn capture_state(mut state: VoiceUiState, enabled: bool) -> VoiceUiState {
    state.listening &= enabled;
    if !state.listening {
        state.partial_transcript.clear();
        state.rms_level = 0.;
        state.waveform.fill(0.);
    }
    state
}

impl AppDeps {
    fn companion_voice(&self) -> VoiceUiState {
        capture_state(self.voice.ui_state(), self.voice.is_listening())
    }

    /// Same snapshot into a recycled buffer: the 120 ms pulse reuses
    /// one buffer instead of cloning five heap strings per tick even
    /// while completely idle.
    fn companion_voice_into(&self, out: &mut VoiceUiState) {
        self.voice.ui_state_into(out);
        let enabled = self.voice.is_listening();
        out.listening &= enabled;
        if !out.listening {
            out.partial_transcript.clear();
            out.rms_level = 0.;
            out.waveform.fill(0.);
        }
    }
}

pub struct CompanionState {
    deps: Option<Arc<AppDeps>>,
    app_handle: Option<AppHandle<CompanionState>>,
    /// A hide is pending on the tray settling (background
    /// launch, or a close deferred until the tray attempt
    /// lands). Any manual interaction with the visible window
    /// clears it: the user is using the window now, so the
    /// tray-ready hide must not yank it away. Shared with the
    /// tray callback and the pulse loop.
    background_hide: Arc<AtomicBool>,
    /// Last observed window focus (0 unknown, 1 focused,
    /// 2 unfocused) for spotting a user focus gain in `view`.
    window_focus: Arc<std::sync::atomic::AtomicU8>,

    tab: ActiveTab,
    menu_open: bool,
    goal_edit: TextEdit,
    custom_test_edit: TextEdit,
    model_edit: TextEdit,
    hotkey_edit: TextEdit,
    openai_key_edit: TextEdit,
    openai_url_edit: TextEdit,
    nvidia_key_edit: TextEdit,
    nvidia_url_edit: TextEdit,
    anthropic_key_edit: TextEdit,
    anthropic_url_edit: TextEdit,
    gemini_key_edit: TextEdit,
    freebuff_key_edit: TextEdit,
    gemini_url_edit: TextEdit,
    #[cfg(target_os = "linux")]
    jev_key: jev::KeyForm,

    recording_hotkey: bool,
    hotkey_error: Option<String>,
    byok_testing: bool,
    byok_test_status: Option<(bool, String)>,
    network_checking: bool,
    network_summary: Option<String>,
    preview_startup: Option<ProviderKind>,
    active_lens_label: Option<String>,
    /// Speech model picked in Settings. It becomes active once its file is installed.
    speech_model: SpeechModel,
    speech_installed: bool,

    live_word_steer: bool,
    text_steerer: IncrementalWordSteerer,
    text_session: u64,
    selected_run_id: Option<String>,
    fresh_session: bool,
    details: bool,
    settings_page: usize,
    provider_picker: SelectState,
    model_picker: SelectState,
    microphone_picker: SelectState,
    legacy_speech_picker: SelectState,
    update_status: String,
    checking: bool,
    connecting: Option<ProviderKind>,
    signout_confirm: Option<ProviderKind>,
    logging_out: bool,
    account_name: TextEdit,
    adding_account: Option<ProviderKind>,
    remove_confirm: bool,
    discovery_version: u64,
    connection_note: Option<String>,
    installing: Option<u8>,
    setup_error: Option<String>,
    onejev_installing: Option<u8>,
    onejev_error: Option<String>,
    reflex_installing: Option<u8>,
    reflex_error: Option<String>,
    ultra_fast_installing: Option<u8>,
    ultra_fast_error: Option<String>,
    setup_page: Option<usize>,
    intro_seconds: f32,
    toast: Option<String>,

    // Cached snapshots updated from background events / sync tick
    cfg_snapshot: AppConfig,
    /// Externally-mutable fields as last synced with live config, so a
    /// commit can tell a settings toggle from a stale snapshot:
    /// confirmations (Bypass-all), notch mode (notch click) and
    /// hide_notch (voice command) all change outside this window.
    cfg_confirm_baseline: bool,
    cfg_notch_mode_baseline: NotchMode,
    cfg_hide_notch_baseline: bool,
    live_status: LiveStatus,
    voice_ui: VoiceUiState,
    input_devices: Vec<String>,
    runs: Vec<RunTrace>,
    /// Version stamps from the last trace sync; unchanged runs keep their
    /// existing clone instead of being deep-cloned on every trace event.
    runs_versions: Vec<u64>,
    providers: Vec<ProviderStatus>,
    discovering_providers: bool,
    test_results: Vec<TestCaseResult>,
    test_running: bool,
}

/// One externally-owned field, resolved across snapshot,
/// baseline, in-process live and disk. Exactly one source can
/// be ahead of the baseline in a way that matters, and it
/// wins: an uncommitted edit here, an external disk change,
/// or an in-process live change (Bypass-all, notch toggle,
/// voice hide) whose save was contended or landed after the
/// disk load. Returns whether live memory must move to the
/// disk value — only when disk actually changed externally;
/// disk == baseline carries no new information and writing it
/// over live silently reverted the in-process change.
fn adopt_disk_field<T: Copy + PartialEq>(
    snapshot: &mut T,
    baseline: &mut T,
    live: T,
    disk: T,
) -> bool {
    if *snapshot != *baseline {
        // Uncommitted edit here wins. If disk independently
        // reached the same value, the edit is already persisted
        // and live must follow disk or the commit merge would
        // revert the snapshot to stale live.
        if *snapshot == disk && disk != *baseline {
            *baseline = *snapshot;
            return true;
        }
        return false;
    }
    if disk != *baseline {
        *snapshot = disk;
        *baseline = disk;
        return true;
    }
    if live != *baseline {
        *snapshot = live;
        *baseline = live;
    }
    false
}

/// One live-owned setting, reconciled between the companion
/// snapshot and the live config. Unchanged since the last sync
/// (`snapshot == baseline`): live wins. Changed here: the edit
/// wins. `commit` (publishing the snapshot) resets the baseline
/// to the published value; a passive adopt must not, or an
/// uncommitted edit would become the baseline and the next adopt
/// would overwrite it. A passive adopt does sync the baseline
/// once snapshot and live already agree, so a later external
/// change is adoptable again.
fn reconcile_live<T: Copy + PartialEq>(
    snapshot: &mut T,
    baseline: &mut T,
    live: T,
    commit: bool,
) {
    if *snapshot == *baseline {
        *snapshot = live;
    }
    if commit || *snapshot == live {
        *baseline = *snapshot;
    }
}

/// Consume a pending background-launch hide when the tray add
/// settles: always clears the flag (a failed add must not leave
/// the pulse loop sampling engagement forever), and reports
/// whether to hide — only a ready tray with the hide still
/// pending (not cancelled by manual use) hides.
fn consume_background_hide(pending: &AtomicBool, tray_ready: bool) -> bool {
    pending.swap(false, Ordering::SeqCst) && tray_ready
}

impl CompanionState {
    fn from_deps(deps: Arc<AppDeps>, handle: Option<AppHandle<CompanionState>>) -> Self {
        let mut cfg = deps.config.read().clone();
        // The OS registration is the truth, not the config file: the
        // entry can be removed outside the app (Windows Settings
        // startup apps, registry cleanup, deleted .desktop), and a
        // stale snapshot would show the toggle on and make the first
        // click do the opposite of what the user intends.
        cfg.launch_at_startup = crate::startup::is_launch_at_startup_enabled();
        let cfg_confirm_baseline = cfg.confirm_dialog_enabled;
        let cfg_notch_mode_baseline = cfg.notch_mode;
        let cfg_hide_notch_baseline = cfg.hide_notch;
        let stride = cfg.voice.steer_word_stride;
        let (mut runs, mut runs_versions) = (Vec::new(), Vec::new());
        deps.harness.traces.sync_runs_into(&mut runs, &mut runs_versions);
        Self {
            tab: ActiveTab::Timeline,
            menu_open: false,
            fresh_session: false,
            goal_edit: TextEdit::new(""),
            custom_test_edit: TextEdit::new("Open Calculator and compute 57 * 8"),
            model_edit: TextEdit::new(&cfg.model),
            hotkey_edit: TextEdit::new(&cfg.hotkeys.toggle_notch),
            openai_key_edit: TextEdit::new(&cfg.api().openai_api_key),
            openai_url_edit: TextEdit::new(&cfg.api().openai_base_url),
            nvidia_key_edit: TextEdit::new(&cfg.api().nvidia_api_key),
            nvidia_url_edit: TextEdit::new(&cfg.api().nvidia_base_url),
            anthropic_key_edit: TextEdit::new(&cfg.api().anthropic_api_key),
            anthropic_url_edit: TextEdit::new(&cfg.api().anthropic_base_url),
            gemini_key_edit: TextEdit::new(&cfg.api().gemini_api_key),
            freebuff_key_edit: TextEdit::new(&cfg.api().freebuff_api_key),
            gemini_url_edit: TextEdit::new(&cfg.api().gemini_base_url),
            #[cfg(target_os = "linux")]
            jev_key: jev::KeyForm::new(),
            recording_hotkey: false,
            hotkey_error: None,
            byok_testing: false,
            byok_test_status: None,
            network_checking: false,
            network_summary: None,
            preview_startup: None,
            active_lens_label: None,
            speech_model: SpeechModel::from_path(&cfg.voice.stt_model_path),
            speech_installed: SpeechModel::from_path(&cfg.voice.stt_model_path).installed_path().is_some(),
            live_word_steer: true,
            text_session: buadive_voice::next_session(),
            text_steerer: IncrementalWordSteerer::new(stride),
            details: false,
            settings_page: 0,
            provider_picker: SelectState::new(),
            model_picker: SelectState::new(),
            microphone_picker: SelectState::new(),
            legacy_speech_picker: SelectState::new(),
            update_status: crate::updates::status_label().into(),
            checking: false,
            connecting: None,
            signout_confirm: None,
            logging_out: false,
            account_name: TextEdit::new(""),
            adding_account: None,
            remove_confirm: false,
            discovery_version: 0,
            connection_note: None,
            installing: None,
            setup_error: None,
            onejev_installing: None,
            onejev_error: None,
            reflex_installing: None,
            reflex_error: None,
            ultra_fast_installing: None,
            ultra_fast_error: None,
            setup_page: (!welcome_marker().is_file()).then_some(0),
            intro_seconds: 0.,
            selected_run_id: None,
            toast: None,
            live_status: deps.harness.status(),
            voice_ui: deps.companion_voice(),
            input_devices: list_input_devices(),
            runs,
            runs_versions,
            providers: Vec::new(),
            discovering_providers: true,
            test_results: Vec::new(),
            test_running: false,
            cfg_snapshot: cfg,
            cfg_confirm_baseline,
            cfg_notch_mode_baseline,
            cfg_hide_notch_baseline,
            deps: Some(deps),
            app_handle: handle,
            background_hide: Arc::new(AtomicBool::new(false)),
            window_focus: Arc::new(std::sync::atomic::AtomicU8::new(0)),
        }
    }

    /// Demo / preview state used for headless `--snap` visual verification.
    pub fn preview_demo() -> Self {
        let cfg = AppConfig::default();
        let cfg_confirm_baseline = cfg.confirm_dialog_enabled;
        let cfg_notch_mode_baseline = cfg.notch_mode;
        let cfg_hide_notch_baseline = cfg.hide_notch;
        let mut demo_run = RunTrace::new(
            "open youtube and go to mrbeast",
            "antigravity",
            "gemini-helium",
            "low",
        );
        demo_run.events.push(
            buadive_core::TraceEvent::new(
                0,
                TraceEventKind::DomSnapshot,
                "Initial UIA DOM (42 nodes)",
                "WIN: \"Calculator\" (ApplicationFrameHost.exe)\ne8 text \"Display is 456\" @(1706,533)\ne19 btn \"Clear\" @(1784,727) [inv]",
            )
            .with_duration(64),
        );
        demo_run.events.push(buadive_core::TraceEvent::new(
            1,
            TraceEventKind::WordSteer,
            "Live 3-Word Steer (6 words)",
            "Full: \"open youtube and go to mrbeast\" | New: \"go to mrbeast\"",
        ));
        demo_run.events.push(
            buadive_core::TraceEvent::new(
                1,
                TraceEventKind::ModelThought,
                "Plan Thought",
                "Open MrBeast channel videos directly via fast-path URL.",
            )
            .with_duration(1820),
        );
        demo_run.events.push(
            buadive_core::TraceEvent::new(1, TraceEventKind::ToolCall, "Tool: open_url", "")
                .with_tool(
                    "open_url",
                    serde_json::json!({ "url": "https://www.youtube.com/@MrBeast/videos" }),
                ),
        );
        demo_run.events.push(
            buadive_core::TraceEvent::new(
                1,
                TraceEventKind::ToolResult,
                "Opening youtube.com/@MrBeast (485ms)",
                "Opened URL https://www.youtube.com/@MrBeast/videos",
            )
            .with_duration(485),
        );
        demo_run.events.push(
            buadive_core::TraceEvent::new(
                2,
                TraceEventKind::DomChangeSteer,
                "Live UIA DOM Change",
                "~ window changed: \"Main: MrBeast - YouTube\" (Dia.exe)\n+ e25 text \"MrBeast, verified\"\n+ e26 text \"@MrBeast\"",
            )
            .with_duration(88),
        );
        demo_run.events.push(
            buadive_core::TraceEvent::new(
                2,
                TraceEventKind::RunCompleted,
                "Done",
                "Opened YouTube and navigated to MrBeast's channel videos.",
            )
            .with_duration(6420),
        );
        demo_run.total_ms = Some(6420);
        demo_run.success = Some(true);
        let rid = demo_run.run_id.clone();

        Self {
            deps: None,
            app_handle: None,
            background_hide: Arc::new(AtomicBool::new(false)),
            window_focus: Arc::new(std::sync::atomic::AtomicU8::new(0)),
            tab: ActiveTab::Timeline,
            menu_open: false,
            fresh_session: false,
            goal_edit: TextEdit::new(""),
            custom_test_edit: TextEdit::new("Open Calculator and compute 57 * 8"),
            model_edit: TextEdit::new(&cfg.model),
            hotkey_edit: TextEdit::new(&cfg.hotkeys.toggle_notch),
            openai_key_edit: TextEdit::new(""),
            openai_url_edit: TextEdit::new(""),
            nvidia_key_edit: TextEdit::new(""),
            nvidia_url_edit: TextEdit::new(""),
            anthropic_key_edit: TextEdit::new(""),
            anthropic_url_edit: TextEdit::new(""),
            gemini_key_edit: TextEdit::new(""),
            freebuff_key_edit: TextEdit::new(""),
            gemini_url_edit: TextEdit::new(""),
            #[cfg(target_os = "linux")]
            jev_key: jev::KeyForm::new(),
            recording_hotkey: false,
            hotkey_error: None,
            byok_testing: false,
            byok_test_status: None,
            network_checking: false,
            network_summary: Some("Online · 24 ms".into()),
            preview_startup: None,
            active_lens_label: None,
            speech_model: SpeechModel::Cohere2Nano,
            speech_installed: true,
            live_word_steer: true,
            text_session: buadive_voice::next_session(),
            text_steerer: IncrementalWordSteerer::new(3),
            details: false,
            settings_page: 0,
            provider_picker: SelectState::new(),
            model_picker: SelectState::new(),
            microphone_picker: SelectState::new(),
            legacy_speech_picker: SelectState::new(),
            update_status: crate::updates::status_label().into(),
            checking: false,
            connecting: None,
            signout_confirm: None,
            logging_out: false,
            account_name: TextEdit::new(""),
            adding_account: None,
            remove_confirm: false,
            discovery_version: 0,
            connection_note: None,
            installing: None,
            setup_error: None,
            onejev_installing: None,
            onejev_error: None,
            reflex_installing: None,
            reflex_error: None,
            ultra_fast_installing: None,
            ultra_fast_error: None,
            setup_page: None,
            intro_seconds: 3.,
            selected_run_id: Some(rid.clone()),
            toast: None,
            live_status: LiveStatus {
                running: false,
                step: 2,
                goal: "open youtube and go to mrbeast".into(),
                status_text: "Ready · Cohere Transcribe 2 Nano · Alt+Shift+Space".into(),
                last_run_id: None,
                thinking_text: "Open MrBeast channel videos directly via fast-path URL.".into(),
                tool_text: "Opening youtube.com/@MrBeast (485ms)".into(),
                tool_history: vec!["Opening youtube.com/@MrBeast (485ms)".into()],
                output_text: "Opened YouTube and navigated to MrBeast's channel videos.".into(),
                output_updated_at: None,
                ..LiveStatus::default()
            },
            voice_ui: VoiceUiState {
                ready: true,
                listening: false,
                mic_name: "Microphone (Brio 105)".into(),
                backend_label: "Cohere Transcribe 2 Nano (0.6.0)".into(),
                last_heard: "open youtube and go to mrbeast".into(),
                rms_level: 0.012,
                ..Default::default()
            },
            input_devices: vec![
                "Microphone (Brio 105)".into(),
                "Microphone Array (Intel Smart Sound Technology)".into(),
            ],
            runs: vec![demo_run],
            runs_versions: Vec::new(),
            providers: vec![
                ProviderStatus {
                    kind: ProviderKind::Antigravity,
                    id: "antigravity".into(),
                    label: "Antigravity (agy acp)".into(),
                    short_label: "Antigravity".into(),
                    command: "agy".into(),
                    installed: true,
                    outdated: None,
                    signed_in: Some(true),
                    account_email: None,
                    executable_path: Some(r"C:\Users\alish\AppData\Local\agy\bin\agy.EXE".into()),
                    protocol: "acp-stdio (warm)".into(),
                    login_command: "agy acp --login".into(),
                    supports_effort: true,
                    effort_levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
                    supports_vision: true,
                    models: vec![
                        ModelInfo {
                            id: "gemini-helium".into(),
                            name: "Gemini Helium".into(),
                            description: "Ultra-fast default".into(),
                            supported_efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
                        },
                        ModelInfo {
                            id: "gemini-4-neon".into(),
                            name: "Gemini Neon".into(),
                            description: "Balanced reasoning".into(),
                            supported_efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
                        },
                        ModelInfo {
                            id: "gemini-4-carbon".into(),
                            name: "Gemini Carbon".into(),
                            description: "Deep reasoning".into(),
                            supported_efforts: vec!["low".into(), "medium".into(), "high".into()],
                        },
                    ],
                    source: "live-acp".into(),
                },
                ProviderStatus {
                    kind: ProviderKind::Codex,
                    id: "codex".into(),
                    label: "OpenAI Codex".into(),
                    short_label: "Codex".into(),
                    command: "codex".into(),
                    installed: true,
                    outdated: None,
                    signed_in: Some(true),
                    account_email: None,
                    executable_path: Some(r"C:\Users\alish\AppData\Roaming\npm\codex.cmd".into()),
                    protocol: "codex exec".into(),
                    login_command: "codex login".into(),
                    supports_effort: true,
                    effort_levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
                    supports_vision: true,
                    models: vec![ModelInfo {
                        id: "gpt-6.3-astra".into(),
                        name: "GPT-6.3-Astra".into(),
                        description: "OpenAI Codex flagship".into(),
                        supported_efforts: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
                    }],
                    source: "live-rpc".into(),
                },
                ProviderStatus {
                    kind: ProviderKind::Claude,
                    id: "claude".into(),
                    label: "Claude Code".into(),
                    short_label: "Claude".into(),
                    command: "claude".into(),
                    installed: true,
                    outdated: None,
                    signed_in: Some(true),
                    account_email: None,
                    executable_path: Some(r"C:\Users\alish\AppData\Roaming\npm\claude.cmd".into()),
                    protocol: "stream-json".into(),
                    login_command: "claude auth login".into(),
                    supports_effort: true,
                    effort_levels: vec!["low".into(), "medium".into(), "high".into()],
                    supports_vision: true,
                    models: vec![ModelInfo {
                        id: "sonnet".into(),
                        name: "Claude Sonnet".into(),
                        description: "Fast Claude model".into(),
                        supported_efforts: vec!["low".into(), "medium".into(), "high".into()],
                    }],
                    source: "catalog".into(),
                },
            ],
            discovering_providers: false,
            test_results: vec![
                TestCaseResult {
                    name: "Live Calculator (57 * 8 = 456)".into(),
                    mode: TestMode::Live,
                    passed: true,
                    steps: 2,
                    duration_ms: 11720,
                    details: "Batched Clear + 57*8 + Enter, verified Display is 456 via UIA DOM.".into(),
                    run_id: Some(rid.clone()),
                },
                TestCaseResult {
                    name: "3-Word Mid-Flight Voice Steer (YouTube -> MrBeast)".into(),
                    mode: TestMode::Live,
                    passed: true,
                    steps: 3,
                    duration_ms: 16610,
                    details: "Steered mid-flight after 1.2s; Chromium UIA woke Dia.exe and navigated to @MrBeast/videos.".into(),
                    run_id: Some(rid.clone()),
                },
            ],
            test_running: false,
            cfg_snapshot: cfg,
            cfg_confirm_baseline,
            cfg_notch_mode_baseline,
            cfg_hide_notch_baseline,
        }
    }

    // Startup guards can enter and leave without a trace event. Never reuse a
    // previous provider's label while the user switches models.
    fn cli_starting(&self) -> bool {
        let provider = &self.cfg_snapshot.provider;
        if let Some(deps) = &self.deps {
            deps.harness.providers.startup_status_for(provider).is_some()
        } else {
            self.preview_startup.as_ref() == Some(provider)
        }
    }

    /// Re-read the OS startup registration into the snapshot (called
    /// when the Controls page opens, so external changes show up
    /// without restarting the app).
    fn refresh_launch_at_startup(&mut self) {
        if self.deps.is_some() {
            self.cfg_snapshot.launch_at_startup =
                crate::startup::is_launch_at_startup_enabled();
            self.adopt_disk_owned();
        }
    }

    /// Values changed by another process (MCP/CLI Bypass-all
    /// card, voice hide-notch, a second copy's notch toggle)
    /// persist to disk only; this window's live config never
    /// hears about it, so the toggles kept showing the stale
    /// value and the next settings commit silently reverted
    /// disk. Adopt the disk values passively (an uncommitted
    /// edit here still wins), on page open and before every
    /// commit — never by polling the file. All three externally
    /// owned fields go through the one guard; adopting only
    /// confirm left notch mode/hide to be clobbered.
    fn adopt_disk_owned(&mut self) {
        let disk = AppConfig::load();
        self.adopt_disk_values(
            disk.confirm_dialog_enabled,
            disk.notch_mode,
            disk.hide_notch,
        );
    }

    fn adopt_disk_values(&mut self, confirm: bool, mode: NotchMode, hide: bool) {
        // Without live deps (preview) live is the baseline, so
        // only the disk/external branches can fire.
        let (live_confirm, live_mode, live_hide) = match &self.deps {
            Some(deps) => {
                let live = deps.config.read();
                (live.confirm_dialog_enabled, live.notch_mode, live.hide_notch)
            }
            None => (
                self.cfg_confirm_baseline,
                self.cfg_notch_mode_baseline,
                self.cfg_hide_notch_baseline,
            ),
        };
        let move_confirm = adopt_disk_field(
            &mut self.cfg_snapshot.confirm_dialog_enabled,
            &mut self.cfg_confirm_baseline,
            live_confirm,
            confirm,
        );
        let move_mode = adopt_disk_field(
            &mut self.cfg_snapshot.notch_mode,
            &mut self.cfg_notch_mode_baseline,
            live_mode,
            mode,
        );
        let move_hide = adopt_disk_field(
            &mut self.cfg_snapshot.hide_notch,
            &mut self.cfg_hide_notch_baseline,
            live_hide,
            hide,
        );
        // Keep live memory in step with an externally adopted
        // change, or the pulse adopt would flip the snapshot
        // back to the stale in-memory value.
        if let Some(deps) = &self.deps {
            let mut live = deps.config.write();
            if move_confirm {
                live.confirm_dialog_enabled = confirm;
            }
            if move_mode {
                live.notch_mode = mode;
            }
            if move_hide {
                live.hide_notch = hide;
            }
        }
    }

    fn sync_from_live(&mut self) {
        let Some(ref deps) = self.deps else { return };
        let prior = self.runs.last().map(|r| r.run_id.clone());
        self.live_status = deps.harness.status();
        self.voice_ui = deps.companion_voice();
        deps.harness.traces.sync_runs_into(&mut self.runs, &mut self.runs_versions);
        self.active_lens_label = deps.harness.lens.current().map(|sel| {
            let win = if sel.window_title.is_empty() {
                "selected region".to_string()
            } else {
                truncate(&sel.window_title, 28)
            };
            format!("Dive Lens ({:?}) · {}", sel.mode, win)
        });
        if self.runs.last().map(|r| &r.run_id) != prior.as_ref() {
            self.fresh_session = false;
        }
        if self.selected_run_id.is_none() || self.live_status.running || self.runs.last().map(|r| &r.run_id) != prior.as_ref() {
            if let Some(last) = self.runs.last() {
                self.selected_run_id = Some(last.run_id.clone());
            }
        }
    }

    fn copy_text(&mut self, payload: &str, label: &str) {
        match arboard::Clipboard::new().and_then(|mut cb| cb.set_text(payload.to_string())) {
            Ok(_) => self.toast = Some(format!("Copied {} to clipboard", label)),
            Err(e) => self.toast = Some(format!("Clipboard error: {}", e)),
        }
    }

    fn handle_goal_changed(&mut self) {
        if self.goal_edit.text.trim().is_empty() {
            self.text_steerer.reset();
            self.text_session = buadive_voice::next_session();
            return;
        }
        if !self.live_word_steer { return; }
        if let SteerDecision::EmitPartial { full, delta, word_count, .. } =
            self.text_steerer.on_partial(&self.goal_edit.text, true)
        {
            if let Some(deps) = &self.deps {
                deps.hub.send(SteerEvent::text_partial(full, delta, word_count).in_session(self.text_session));
            }
        }
    }

    fn submit_goal(&mut self) {
        self.note_manual_interaction();
        let raw = self.goal_edit.text.trim();
        if raw.is_empty() { return; }
        if let Some(commands) = buadive_core::app_command::parse(raw).filter(|_| !self.text_steerer.has_started()) {
            if let Some(deps) = &self.deps {
                deps.hub.send_app_commands(&commands);
            }
            self.goal_edit = TextEdit::new("");
            return;
        }
        if let SteerDecision::Finalize { full, word_count, .. } = self.text_steerer.on_final(raw) {
            if let Some(deps) = &self.deps {
                deps.hub.send(SteerEvent::text_final(full, word_count).in_session(self.text_session));
            }
        }
        self.tab = ActiveTab::Timeline;
        self.text_session = buadive_voice::next_session();
        self.goal_edit = TextEdit::new("");
    }

    fn finish_setup(&mut self, settings: bool) {
        self.note_manual_interaction();
        let path = welcome_marker();
        if let Err(err) = std::fs::create_dir_all(path.parent().unwrap()).and_then(|_| std::fs::write(path, "1")) {
            self.toast = Some(format!("Could not remember setup: {err}"));
        }
        self.setup_page = None;
        self.tab = if settings { ActiveTab::Models } else { ActiveTab::Timeline };
        self.settings_page = 0;
    }

    fn connect_provider(&mut self, kind: ProviderKind, installed: bool, logout: bool) {
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else { return };
        if self.connecting.is_some() || deps.harness.status().running { return; }
        if logout && self.signout_confirm.as_ref() != Some(&kind) {
            self.signout_confirm = Some(kind.clone());
            self.connection_note = Some(if self.cfg_snapshot.account(&kind).is_none() {
                format!("Sign out of the shared {} account? This affects other apps using it.", kind.short_name())
            } else {
                format!("Sign out of this {} account?", kind.short_name())
            });
            return;
        }
        self.signout_confirm = None;
        self.logging_out = logout;
        self.discovery_version += 1;
        self.discovering_providers = false;
        self.connection_note = if kind == ProviderKind::Pi {
            Some("Use /login or /logout in Pi, then close the terminal.".into())
        } else { None };
        let id = self.cfg_snapshot.account_id(&kind);
        let engine = deps.harness.providers.for_account(id);
        self.connecting = Some(kind.clone());
        let onboarding = self.setup_page.is_some();
        let last = self.providers.clone();
        deps.runtime.spawn(async move {
            engine.disconnect(&kind).await;
            let result = crate::dependencies::setup(&kind, installed, id, logout).await;
            engine.disconnect(&kind).await;
            let list = probe_all_providers(false, &last).await;
            handle.update(move |s, _| {
                s.connecting = None;
                s.logging_out = false;
                s.set_providers(list);
                if result.is_ok() && installed { s.reset_session(); }
                if onboarding && result.is_ok() && s.setup_page.is_some() {
                    if s.providers.iter().any(|p| p.kind == kind && p.installed) {
                        s.choose_account(kind, id);
                    }
                }
                s.connection_note = match result {
                    Ok(_) if installed && !logout => {
                        s.prewarm_selected_provider();
                        s.trigger_provider_discovery(true);
                        None
                    }
                    other => Some(other.unwrap_or_else(|e| format!("{e:#}"))),
                };
            });
        });
    }

    fn check_updates(&mut self) {
        if !crate::updates::enabled() {
            // No signed channel in this build: answer honestly
            // in place instead of spawning a network check that
            // could only ever point at upstream.
            self.update_status = crate::updates::DISABLED_STATUS.into();
            return;
        }
        if !crate::updates::installable() {
            self.update_status = crate::updates::UNINSTALLABLE_STATUS.into();
            return;
        }
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else { return };
        if self.checking { return; }
        self.checking = true;
        deps.runtime.spawn(async move {
            let result = crate::updates::check().await;
            handle.update(move |s, _| {
                s.checking = false;
                s.update_status = result.unwrap_or_else(|e| format!("Check failed · {e:#}"));
            });
        });
    }

    fn restart_for_update(&mut self) {
        if !crate::updates::ready() { return; }
        if let (Some(deps), Some(app)) = (&self.deps, &self.app_handle) {
            if deps.harness.status().running || deps.voice.is_listening() || self.test_running || self.connecting.is_some() || self.installing.is_some() || self.onejev_installing.is_some() || self.reflex_installing.is_some() || self.ultra_fast_installing.is_some() {
                // Same busy set the settings card disables on,
                // and say so in place instead of silently
                // swallowing the click.
                tracing::info!("restart_for_update skipped: busy");
                self.update_status =
                    "Update ready — finish your task and turn off the microphone to restart."
                        .into();
                return;
            }
            tracing::info!("restart_for_update: requesting orderly quit to apply staged update");
            self.update_status = "Installing update and restarting…".into();
            crate::instance::mark_quitting(
                &AppConfig::config_path(),
                crate::instance::QuitKind::Update,
            );
            crate::updates::restart();
            app.quit();
        }
    }

    /// Switch the recognition language. A model that is not on disk yet only offers its download.
    fn choose_speech_model(&mut self, model: SpeechModel) {
        self.note_manual_interaction();
        if self.installing.is_some() || model == self.speech_model { return; }
        self.speech_model = model;
        self.setup_error = None;
        let path = model.installed_path();
        self.speech_installed = path.is_some();
        if let Some(path) = path {
            self.cfg_snapshot.voice.stt_model_path = path;
            self.activate_speech_model("active");
        }
    }

    fn activate_speech_model(&mut self, status: &str) {
        let label = self.speech_model.label();
        self.cfg_snapshot.voice.enabled = true;
        self.speech_installed = true;
        self.commit_config(true);
        if let Some(d) = &self.deps {
            d.voice.reload(self.cfg_snapshot.voice.clone());
            self.voice_ui.last_error = None;
            self.voice_ui.backend_label = format!("Loading {label}…");
        }
        self.toast = Some(format!("{label} {status}"));
    }

    fn install_voice(&mut self) {
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else { return };
        if self.installing.is_some() { return; }
        let model = self.speech_model;
        let dll_path = std::path::Path::new(&self.cfg_snapshot.voice.transcribe_dll_path);
        let vad_path = std::path::Path::new(&self.cfg_snapshot.voice.vad_model_path);
        let dll_supports_cohere2 = self.cfg_snapshot.voice.transcribe_dll_path.contains("voice-0.6")
            || self.voice_ui.backend_label.contains("0.6.");
        let runtime_ready = dll_path.is_file()
            && vad_path.is_file()
            && (model != SpeechModel::Cohere2Nano || dll_supports_cohere2);
        self.installing = Some(0);
        self.setup_error = None;
        deps.runtime.spawn(async move {
            let result = if runtime_ready {
                let p = crate::install::download_model(model, |percent| {
                    handle.update(move |s, _| { s.installing = Some(percent); });
                }).await;
                p.map(|model_path| (None, Some(model_path)))
            } else {
                async {
                    crate::dependencies::speech_runtime().await?;
                    let dir = crate::install::folder()?;
                    crate::install::download(&dir, model, |percent| {
                        handle.update(move |s, _| { s.installing = Some(percent); });
                    }).await?;
                    Ok::<_, anyhow::Error>((Some(dir), None))
                }.await
            };
            handle.update(move |s, _| {
                s.installing = None;
                match result {
                    Ok((Some(dir), _)) => {
                        crate::install::configure(&mut s.cfg_snapshot.voice, &dir, model);
                        s.activate_speech_model("installed and active");
                    }
                    Ok((None, Some(model_path))) => {
                        s.cfg_snapshot.voice.stt_model_path = model_path.to_string_lossy().into_owned();
                        s.activate_speech_model("installed and active");
                    }
                    Ok((None, None)) => {}
                    Err(e) => s.setup_error = Some(format!("{e:#}")),
                }
            });
        });
    }

    fn toggle_ultra_fast(&mut self) {
        self.note_manual_interaction();
        let next = !self.cfg_snapshot.ultra_fast_mode;
        self.cfg_snapshot.set_ultra_fast_mode(next);
        self.commit_config(true);
        self.reset_session();
        if next {
            let missing_mb = crate::install::ultra_fast_missing_mb();
            let runtime_missing = buadive_providers::discover_dive_vision().server_exe.is_none();
            if missing_mb > 0 || runtime_missing {
                self.tab = ActiveTab::Models;
                self.settings_page = 0;
                self.menu_open = false;
            } else if let Some(ref deps) = self.deps {
                let reflex = deps.harness.local_reflex.clone();
                deps.runtime.spawn(async move {
                    let _ = reflex.warm_up().await;
                });
            }
            self.prewarm_selected_provider();
        }
    }

    fn install_reflex(&mut self) {
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else { return };
        if self.reflex_installing.is_some() || self.ultra_fast_installing.is_some() { return; }
        self.reflex_installing = Some(0);
        self.reflex_error = None;
        let warm_reflex = deps.harness.local_reflex.clone();
        deps.runtime.spawn(async move {
            let result = crate::install::download_reflex(|percent| {
                handle.update(move |s, _| {
                    s.reflex_installing = Some(percent);
                });
            })
            .await;
            if result.is_ok() {
                let _ = warm_reflex.warm_up().await;
            }
            handle.update(move |s, _| {
                s.reflex_installing = None;
                match result {
                    Ok(_) => {
                        s.cfg_snapshot.local_reflex_enabled = true;
                        s.commit_config(true);
                        s.toast = Some("Dive Reflex 0.6B installed and warm".into());
                    }
                    Err(e) => {
                        s.reflex_error = Some(format!("{e:#}"));
                    }
                }
            });
        });
    }

    fn install_ultra_fast_packs(&mut self, enable_local_models: bool) {
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else { return };
        if self.ultra_fast_installing.is_some() || self.reflex_installing.is_some() || self.onejev_installing.is_some() {
            return;
        }
        self.ultra_fast_installing = Some(0);
        self.ultra_fast_error = None;
        let warm_reflex = deps.harness.local_reflex.clone();
        deps.runtime.spawn(async move {
            let result = async {
                crate::dependencies::ensure_llama_server().await?;
                crate::install::download_ultra_fast_packs(|percent| {
                    handle.update(move |s, _| {
                        s.ultra_fast_installing = Some(percent);
                    });
                })
                .await
            }
            .await;
            if result.is_ok() {
                let _ = warm_reflex.warm_up().await;
            }
            handle.update(move |s, _| {
                s.ultra_fast_installing = None;
                match result {
                    Ok(_) => {
                        if enable_local_models {
                            s.cfg_snapshot.local_reflex_enabled = true;
                            s.cfg_snapshot.onejev_enabled = true;
                            s.commit_config(true);
                        }
                        s.toast = Some("Dive Vision 0.8B installed and ready".into());
                    }
                    Err(e) => {
                        s.ultra_fast_error = Some(format!("{e:#}"));
                    }
                }
            });
        });
    }

    fn install_onejev(&mut self) {
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else { return };
        if self.onejev_installing.is_some() || self.ultra_fast_installing.is_some() { return; }
        self.onejev_installing = Some(0);
        self.onejev_error = None;
        deps.runtime.spawn(async move {
            let result = crate::install::download_onejev(|percent| {
                handle.update(move |s, _| {
                    s.onejev_installing = Some(percent);
                });
            })
            .await;
            handle.update(move |s, _| {
                s.onejev_installing = None;
                match result {
                    Ok(_) => {
                        s.cfg_snapshot.onejev_enabled = true;
                        s.commit_config(true);
                        s.toast = Some("OneJev-0.8B installed and active (Vision + Text)".into());
                    }
                    Err(e) => {
                        s.onejev_error = Some(format!("{e:#}"));
                    }
                }
            });
        });
    }

    fn test_current_byok(&mut self) {
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else { return };
        if self.byok_testing { return; }
        self.commit_config(true);
        let kind = self.cfg_snapshot.provider.clone();
        let byok = self.cfg_snapshot.api().clone();
        let model = self.cfg_snapshot.model.clone();
        self.byok_testing = true;
        self.byok_test_status = None;
        deps.runtime.spawn(async move {
            let res = test_byok_connection(&kind, &byok, &model).await;
            handle.update(move |s, _| {
                s.byok_testing = false;
                match res {
                    Ok(msg) => {
                        s.byok_test_status = Some((true, msg.clone()));
                        s.toast = Some(msg);
                    }
                    Err(e) => {
                        let emsg = format!("{e:#}");
                        s.byok_test_status = Some((false, emsg.clone()));
                        s.toast = Some(emsg);
                    }
                }
            });
        });
    }

    fn start_recording_hotkey(&mut self) {
        self.recording_hotkey = !self.recording_hotkey;
        self.hotkey_error = None;
        if self.recording_hotkey {
            self.toast = Some("Press your new shortcut combination (Esc to cancel)".into());
        }
    }

    fn apply_recorded_hotkey(&mut self, chord: String) {
        self.recording_hotkey = false;
        self.hotkey_error = None;
        if self.deps.is_some() {
            if let Err(e) = crate::notch::rebind(&self.cfg_snapshot.hotkeys.toggle_notch, &chord) {
                let msg = e.to_string();
                self.hotkey_error = Some(msg.clone());
                self.toast = Some(msg);
                return;
            }
        }
        self.cfg_snapshot.hotkeys.toggle_notch = chord.clone();
        self.hotkey_edit = TextEdit::new(&chord);
        self.commit_config(true);
        self.toast = Some(format!("Shortcut updated · {}", chord));
    }

    fn select_effort(&mut self, effort: ReasoningEffort) {
        self.cfg_snapshot.reasoning_effort = effort;
        self.commit_config(true);
        self.prewarm_selected_provider();
    }

    fn selected_outdated(&self) -> bool {
        self.providers.iter().any(|p| p.kind == self.cfg_snapshot.provider && p.outdated.is_some())
    }

    /// Does nothing while the selected CLI is known to be too old to start.
    fn prewarm_selected_provider(&self) {
        let Some(ref deps) = self.deps else { return };
        if self.selected_outdated() { return; }
        let providers = deps
            .harness
            .providers
            .for_account(self.cfg_snapshot.account_id(&self.cfg_snapshot.provider))
            .with_cli_isolation(self.cfg_snapshot.cli_isolation_enabled());
        let kind = self.cfg_snapshot.provider.clone();
        let model = self.cfg_snapshot.model.clone();
        let effort = self.cfg_snapshot.reasoning_effort;
        let prompt = buadive_agent::harness::standby_system_prompt(&self.cfg_snapshot);
        deps.runtime.spawn(async move {
            let _ = providers
                .warm_up_session(kind, &model, effort, &prompt)
                .await;
        });
    }

    fn toggle_voice(&mut self) {
        self.note_manual_interaction();
        if !self.voice_ui.ready {
            self.tab = ActiveTab::Models;
            self.settings_page = 1;
            return;
        }
        if let Some(ref deps) = self.deps {
            let listening = deps.voice.toggle_listening();
            if cfg!(target_os = "linux") && listening && !deps.harness.status().running {
                deps.hub.send(SteerEvent::prepare_session(""));
            }
            crate::notch::wake();
            self.voice_ui = deps.companion_voice();
        }
    }

    fn select_microphone(&mut self, device: Option<String>) {
        self.note_manual_interaction();
        self.cfg_snapshot.voice.input_device = device.clone();
        if let Some(ref deps) = self.deps {
            deps.voice.set_input_device(device.clone());
            crate::notch::wake();
            self.voice_ui = deps.companion_voice();
        }
        self.commit_config(true);
        self.toast = Some(format!(
            "Microphone · {}",
            device.as_deref().unwrap_or("System default")
        ));
    }

    fn refresh_microphones(&mut self) {
        self.input_devices = list_input_devices();
        self.toast = Some(format!("Found {} microphone(s)", self.input_devices.len()));
    }

    fn stop_active(&mut self) {
        self.note_manual_interaction();
        if let Some(ref deps) = self.deps {
            // Cancel before releasing (see notch Stop / tray Quit).
            deps.hub.request_cancel();
            let _ = buadive_cursor::emergency_release_all_inputs();
            deps.harness.lens.clear();
            deps.voice.stop_listening();
            self.voice_ui = deps.companion_voice();
            crate::notch::wake();
            self.toast = Some("Stopped execution and muted microphone".into());
        }
    }

    fn clear_memory(&mut self) {
        let store = buadive_core::MemoryStore::new_default();
        match store.clear_all() {
            Ok(_) => {
                if let Some(ref deps) = self.deps {
                    deps.new_session_signal.store(true, Ordering::SeqCst);
                }
                self.toast = Some("Cleared saved memory, scratchpad, session log, and recent tabs".into());
            }
            Err(e) => {
                self.toast = Some(format!("Could not clear memory: {e:#}"));
            }
        }
    }

    fn clear_lens(&mut self) {
        if let Some(ref deps) = self.deps {
            deps.harness.lens.clear();
        }
        self.active_lens_label = None;
        self.toast = Some("Cleared Dive Lens selection".into());
    }

    fn check_network_now(&mut self) {
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else {
            return;
        };
        if self.network_checking {
            return;
        }
        self.network_checking = true;
        let cfg = self.cfg_snapshot.clone();
        let rt = deps.runtime.clone();
        rt.spawn(async move {
            let snap = deps.harness.refresh_network_status(&cfg, true).await;
            crate::notch::wake();
            let summary = match &snap.status {
                buadive_core::NetworkStatus::Healthy { rtt_ms } => format!("Online · {} ms", rtt_ms),
                buadive_core::NetworkStatus::Degraded { rtt_ms, loss_pct, .. } => {
                    format!("Slow network · {} ms ({}% loss)", rtt_ms, loss_pct)
                }
                buadive_core::NetworkStatus::Offline { .. } => {
                    "Offline · no internet reachability".into()
                }
                buadive_core::NetworkStatus::Unknown => "Not checked".into(),
            };
            let toast = snap.user_prompt().unwrap_or_else(|| format!("Internet healthy ({})", summary));
            handle.update(move |s, _| {
                s.network_checking = false;
                s.network_summary = Some(summary);
                s.toast = Some(toast);
                s.sync_from_live();
            });
        });
    }

    /// Hides the window to the tray when that setting is on. Returns `false` when the window
    /// should close as usual, including when there is no tray icon to bring it back.
    fn hide_to_tray(&self, tray_ready: bool) -> bool {
        let Some(app) = &self.app_handle else { return false };
        if !self.cfg_snapshot.close_to_tray || !tray_ready {
            return false;
        }
        app.hide();
        true
    }

    /// The user is using the visible window: cancel any hide
    /// still pending on the tray settling, so a tray-ready
    /// landing seconds later cannot yank the window away
    /// mid-use. Explicit opens already cancelled it; direct
    /// interaction (typing, clicking, focusing) did not.
    fn note_manual_interaction(&self) {
        self.background_hide.store(false, Ordering::SeqCst);
    }

    /// Observable engagement with the companion window, sampled
    /// by the pulse loop while a tray hide is pending. Covers
    /// the interactions with no single handler choke point
    /// (typing in the composer, switching tabs/pages, opening
    /// the menu); discrete actions note the
    /// interaction at their own entry points.
    fn user_engaged(&self) -> bool {
        self.tab != ActiveTab::Timeline
            || self.menu_open
            || self.recording_hotkey
            || self.setup_page.is_some_and(|page| page != 0)
            || !self.goal_edit.text.is_empty()
        // Field focus is deliberately not engagement: a
        // composer that autofocuses on load would cancel
        // every background hide. Typing notes the interaction
        // at key capture and leaves text here.
    }

    /// What a close click means right now. While the first
    /// tray add is still outstanding, Close-to-tray defers:
    /// sampling "not ready yet" as "no tray" quit the app
    /// outright when the user closed the window in the first
    /// moments after launch.
    fn close_decision(&self) -> CloseDecision {
        close_decision(
            self.cfg_snapshot.close_to_tray && self.app_handle.is_some(),
            crate::notch::tray_state(),
        )
    }

    /// Handles a close click / system close request. Returns
    /// whether the window should close (quit) now; hiding and
    /// deferring both keep the app running.
    fn request_close(&mut self) -> bool {
        match self.close_decision() {
            CloseDecision::Hide => {
                self.hide_to_tray(true);
                false
            }
            CloseDecision::Defer => {
                // Queue the hide on the tray settling, under
                // the same cancellation flag as a background
                // launch: an explicit open or manual use
                // before then cancels it, and a failed tray
                // add finishes the quit the user asked for
                // instead of leaving a window they closed.
                self.background_hide.store(true, Ordering::SeqCst);
                if let Some(app) = self.app_handle.clone() {
                    let pending = Arc::clone(&self.background_hide);
                    crate::notch::on_tray_settled(move |ready| {
                        if pending.swap(false, Ordering::SeqCst) {
                            if ready {
                                app.hide();
                            } else {
                                crate::instance::mark_quitting(
                                    &AppConfig::config_path(),
                                    crate::instance::QuitKind::Ordinary,
                                );
                                app.quit();
                            }
                        }
                    });
                }
                false
            }
            CloseDecision::Close => {
                if self.deps.is_some() {
                    crate::instance::mark_quitting(
                        &AppConfig::config_path(),
                        crate::instance::QuitKind::Ordinary,
                    );
                }
                true
            }
        }
    }

    /// Fields owned outside the companion must survive a commit: the
    /// snapshot is taken when the window opens, so writing it back
    /// wholesale used to revert a notch dragged (or a confirmation
    /// bypass granted) while the window was open. `notch_pos` is
    /// never edited here, so live always wins; confirmations, notch
    /// mode and hide_notch are edited here AND outside (Bypass-all,
    /// notch click, voice command), so the snapshot wins only when
    /// the user actually changed it since the last sync.
    fn merge_live_owned(&mut self, live: &AppConfig) {
        self.cfg_snapshot.notch_pos = live.notch_pos;
        reconcile_live(
            &mut self.cfg_snapshot.confirm_dialog_enabled,
            &mut self.cfg_confirm_baseline,
            live.confirm_dialog_enabled,
            true,
        );
        reconcile_live(
            &mut self.cfg_snapshot.notch_mode,
            &mut self.cfg_notch_mode_baseline,
            live.notch_mode,
            true,
        );
        reconcile_live(
            &mut self.cfg_snapshot.hide_notch,
            &mut self.cfg_hide_notch_baseline,
            live.hide_notch,
            true,
        );
    }

    /// Adopts live values changed outside this window (Bypass-all
    /// on a card, notch click, voice hide) so the toggles shown
    /// match what is actually in force — merge-on-commit alone
    /// protected the values but left the UI lying until the next
    /// unrelated commit. A field the user edited here and has not
    /// committed yet is never adopted over.
    fn adopt_live_owned(&mut self, confirm: bool, mode: NotchMode, hide: bool) {
        reconcile_live(
            &mut self.cfg_snapshot.confirm_dialog_enabled,
            &mut self.cfg_confirm_baseline,
            confirm,
            false,
        );
        reconcile_live(
            &mut self.cfg_snapshot.notch_mode,
            &mut self.cfg_notch_mode_baseline,
            mode,
            false,
        );
        reconcile_live(
            &mut self.cfg_snapshot.hide_notch,
            &mut self.cfg_hide_notch_baseline,
            hide,
            false,
        );
    }

    fn commit_config(&mut self, save_to_disk: bool) {
        self.cfg_snapshot.model = self.model_edit.text.trim().to_string();
        self.cfg_snapshot.normalize_model_variant();
        self.model_edit = TextEdit::new(&self.cfg_snapshot.model);
        self.cfg_snapshot.save_model();
        let api = self.cfg_snapshot.accounts.iter_mut()
            .find(|a| a.kind.is_byok() && a.kind == self.cfg_snapshot.provider && a.selected)
            .map_or(&mut self.cfg_snapshot.byok, |a| &mut a.api);
        api.openai_api_key = self.openai_key_edit.text.trim().to_string();
        api.openai_base_url = self.openai_url_edit.text.trim().to_string();
api.nvidia_api_key = self.nvidia_key_edit.text.trim().to_string();
api.nvidia_base_url = self.nvidia_url_edit.text.trim().to_string();
        api.anthropic_api_key = self.anthropic_key_edit.text.trim().to_string();
        api.anthropic_base_url = self.anthropic_url_edit.text.trim().to_string();
        api.gemini_api_key = self.gemini_key_edit.text.trim().to_string();
        api.freebuff_api_key = self.freebuff_key_edit.text.trim().to_string();
        api.gemini_base_url = self.gemini_url_edit.text.trim().to_string();

        if self.deps.is_some() && save_to_disk {
            self.adopt_disk_owned();
        }
        if let Some(deps) = self.deps.clone() {
            let account = self.cfg_snapshot.account_id(&self.cfg_snapshot.provider);
            deps.harness
                .providers
                .for_account(account)
                .invalidate_readiness(&self.cfg_snapshot.provider);
            // Merge, publish and save under the one write lock. Reading
            // live, dropping the lock, then writing the snapshot back
            // (and saving it after) let a notch drag, mode toggle or
            // Bypass-all landing in between be overwritten in memory
            // and on disk by the stale snapshot.
            let save_result = {
                let mut live = deps.config.write();
                self.merge_live_owned(&live);
                *live = self.cfg_snapshot.clone();
                // Headless previews exercise real switches without a live profile.
                // The disk write is serialized against other
                // processes' whole-config saves; contention is a
                // save error the toast shows, not a silent clobber.
                save_to_disk.then(|| {
                    crate::instance::with_config_save_lock(
                        &AppConfig::config_path(),
                        std::time::Duration::from_secs(5),
                        || live.save(),
                    )
                    .ok_or_else(|| {
                        anyhow::anyhow!("config save lock contended by another copy")
                    })?
                })
            };
            if let Some(result) = save_result {
                match result {
                    Ok(_) => self.toast = None,
                    Err(e) => self.toast = Some(format!("Save error: {}", e)),
                }
            }
            crate::notch::wake();
        }
    }

    fn trigger_provider_discovery(&mut self, live: bool) {
        let Some(deps) = self.deps.clone() else { return };
        let Some(handle) = self.app_handle.clone() else { return };
        self.discovery_version += 1;
        let version = self.discovery_version;
        self.discovering_providers = true;
        if live {
            self.toast = Some("Looking for installed providers…".into());
        }
        let last = self.providers.clone();
        deps.runtime.spawn(async move {
            let list = probe_all_providers(live, &last).await;
            handle.update(move |s, _| {
                if version != s.discovery_version { return; }
                s.set_providers(list);
                s.connection_note = None;
                s.discovering_providers = false;
                if live {
                    s.toast = Some("Discovered live subscription models".into());
                }
            });
        });
    }

    /// Every full refresh ends here, so prewarming resumes once the selected CLI is confirmed
    /// supported. Returns whether it did.
    fn set_providers(&mut self, list: Vec<ProviderStatus>) -> bool {
        let held = self.selected_outdated();
        self.providers = list;
        let resumed = held && !self.selected_outdated();
        if resumed { self.prewarm_selected_provider(); }
        resumed
    }

    fn apply_recheck(&mut self, fresh: ProviderStatus) -> bool {
        let mut list = self.providers.clone();
        let Some(old) = list.iter_mut().find(|p| p.kind == fresh.kind) else { return false };
        if old.installed == fresh.installed && old.outdated == fresh.outdated { return false; }
        *old = fresh;
        self.connection_note = None;
        self.set_providers(list)
    }

    /// Picks up a CLI the user updated in their own terminal. Also covers one that went missing
    /// while outdated, since an updater can remove the old copy before adding the new one.
    fn recheck_outdated(&mut self) {
        let (Some(deps), Some(handle)) = (self.deps.clone(), self.app_handle.clone()) else { return };
        if self.connecting.is_some() || self.discovering_providers || self.live_status.running { return; }
        let version = self.discovery_version;
        for (kind, known) in self.providers.iter().filter_map(|p| Some((p.kind.clone(), p.outdated.clone()?))) {
            let handle = handle.clone();
            deps.runtime.spawn(async move {
                let fresh = buadive_providers::discover_provider(kind, false, Some(known)).await;
                handle.update(move |s, _| {
                    if version != s.discovery_version || s.connecting.is_some() { return; }
                    s.apply_recheck(fresh);
                });
            });
        }
    }

    fn run_deterministic_sandbox(&mut self) {
        let Some(deps) = self.deps.clone() else { return };
        let Some(handle) = self.app_handle.clone() else { return };
        if self.test_running {
            return;
        }
        self.test_running = true;
        let cfg = deps.config.read().clone();
        let rt = deps.runtime.clone();
        // Acquired before spawning so dispatch holds speech from the
        // click, not from whenever the task first polls.
        let external_run = deps.external_runs.acquire();
        rt.spawn(async move {
            let _external_run = external_run;
            let res = run_sandbox_deterministic_tests(&deps.harness, &cfg).await;
            handle.update(move |s, _| {
                push_test_results(&mut s.test_results, res);
                s.test_running = false;
            });
        });
    }

    fn run_single_test(&mut self, name: &'static str, goal: String, mode: TestMode) {
        let Some(deps) = self.deps.clone() else { return };
        let Some(handle) = self.app_handle.clone() else { return };
        if self.test_running {
            return;
        }
        self.test_running = true;
        let cfg = deps.config.read().clone();
        let rt = deps.runtime.clone();
        let external_run = deps.external_runs.acquire();
        rt.spawn(async move {
            let _external_run = external_run;
            let res = run_test_case(&deps.harness, &cfg, name, goal, mode).await;
            handle.update(move |s, _| {
                push_test_results(&mut s.test_results, [res]);
                s.test_running = false;
                s.sync_from_live();
            });
        });
    }
}

// Use the bundled variable face for both slots, including kit labels and trace values.
const FONTS: &[&[u8]] = &[rune_theme_opencode::FONTS[0]];
const FAMILIES: (&str, &str) = ("Inter", "Inter");

fn inter_style(size: f32, weight: f32) -> TextStyle {
    TextStyle::new(size, weight).tracking(-0.06 * size)
}

/// Long-session bound: test results accumulated without limit
/// (every sandbox/live run appended), growing memory and the
/// Tests pane render for the life of the process. Keep the
/// newest results; the pane shows newest first.
const MAX_TEST_RESULTS: usize = 200;

fn push_test_results(
    results: &mut Vec<TestCaseResult>,
    new: impl IntoIterator<Item = TestCaseResult>,
) {
    results.extend(new);
    if results.len() > MAX_TEST_RESULTS {
        let excess = results.len() - MAX_TEST_RESULTS;
        results.drain(..excess);
    }
}

fn companion_kit() -> Kit {
    let mut k = rune_theme_opencode::kit(true).clone();
    let ty = &mut k.ty;
    for style in [&mut ty.ui, &mut ty.ui_medium, &mut ty.ui_compact, &mut ty.small,
        &mut ty.small_medium, &mut ty.body, &mut ty.body_medium, &mut ty.text_small,
        &mut ty.text_small_medium, &mut ty.text_xsmall, &mut ty.text_xsmall_medium, &mut ty.mono] {
        *style = inter_style(style.size, style.weight).lh(style.line_height);
    }
    k.c.page = bg_void();
    k.c.bg_base = bg_surface();
    k.c.bg_deep = bg_code();
    k.c.layer_01 = bg_surface();
    k.c.layer_02 = bg_elevated();
    k.c.layer_03 = bg_hover();
    k.c.layer_04 = bg_layer04();
    k.c.bg_button_neutral = bg_elevated();
    k.c.bg_contrast = accent();
    k.c.text_contrast = text_contrast();
    k.c.icon_contrast = text_contrast();
    k.c.border_muted = border_subtle();
    k.c.border_base = border_subtle();
    k.c.border_strong = border_strong();
    k.c.border_focus = accent();
    k.c.text_base = text_primary();
    k.c.text_muted = text_muted();
    k.c.text_faint = text_dim();
    k.c.bg_accent = accent();
    k.c.text_accent = accent();
    k.c.icon_base = text_primary();
    k.c.icon_muted = text_muted();
    k.c.icon_accent = accent();
    k
}

fn welcome_marker() -> std::path::PathBuf {
    AppConfig::config_path().with_file_name("welcome-v1")
}

pub fn view(s: &CompanionState, cx: &mut Cx<CompanionState>) -> El {
    // A focus gain after the window sat unfocused is the user
    // clicking or alt-tabbing into it: cancel a tray hide
    // still pending from the background launch. The first
    // observation only records the baseline — a background
    // window that starts focused was not manually opened.
    let focused = cx.window_focused();
    let previous = s.window_focus.swap(if focused { 1 } else { 2 }, Ordering::SeqCst);
    if focused && previous == 2 {
        s.note_manual_interaction();
    }
    let k = companion_kit();

    let layout = layout::Layout::new(cx.window_size());
    let root = col().w_full().h_full();
    let insets = cx.chrome_insets();
    let leading = if layout.compact || s.setup_page.is_some() { insets.leading } else { 0. };
    let titlebar = shell::build_custom_titlebar(s, leading, insets.trailing);
    if let Some(page) = s.setup_page {
        return root.fill(bg_void())
            .child(titlebar)
            .child(welcome::welcome(s, page, &k, cx.window_size()).grow(1.).shrink().min_h(0.));
    }

    let mut content = col().key("workspace").grow(1.).shrink().min_w(0.).h_full()
        .fill(bg_void()).child(titlebar);
    if layout.compact {
        content = content.child(layout::navigation(s));
        if s.menu_open {
            return content.child(shell::build_sidebar(s, &k, false, false).w_full().grow(1.).shrink().min_h(0.));
        }
    }
    if let Some(banner) = welcome::speech_model_banner(s, &k) {
        content = content.child(banner);
    }
    // Keep the notification out of layout and above a docked command bar.
    let mut notice = s.cli_starting().then(|| welcome::startup_notice(&s.cfg_snapshot.provider, cx.window_size()));
    content = content.child(match s.tab {
        ActiveTab::Timeline => {
            let input = timeline::composer(s, &k, layout.stack);
            if s.runs.is_empty() || (s.fresh_session && !s.live_status.running) {
                layout.home(s, &k, !cx.is_reduced_motion() && cx.window_focused(), input)
            } else {
                col().w_full().grow(1.).shrink().min_h(0.)
                    .child(timeline::build_timeline_pane(s, &k, layout.stack).children(notice.take()))
                    .child(input)
            }
        }
        ActiveTab::Models => settings::model::build_models_pane(s, &k, layout.stack),
        ActiveTab::Tests => settings::tests::build_tests_pane(s, &k),
    }).children(notice);
    if layout.compact {
        root.child(content)
    } else {
        let glass = (cx.window_backdrop().is_active() || cfg!(target_os = "macos"))
            && !cx.system_reduced_transparency();
        let sidebar = shell::build_sidebar(s, &k, glass, cfg!(target_os = "macos"));
        row().w_full().h_full().child(sidebar).child(content)
    }
}

fn section_card(title: &str, content: El) -> El {
    col().w_full().gap(13.).px(19.).py(18.).radius(14.)
        .fill(bg_surface()).border(1., border_subtle())
        .child(text(title.to_owned()).font(inter_style(16., 570.).lh(22.)).color(text_primary()))
        .child(content)
}

fn field_label(label: &str) -> El {
    text(label.to_owned()).font(inter_style(13., 460.).lh(18.)).color(text_muted()).wrap()
}

fn pill_badge(label: &str, color: Color) -> El {
    row().px(8.).py(4.).radius(6.).fill(color.alpha(0.08))
        .child(text(label.to_owned()).font(inter_style(12., 510.).lh(15.)).color(color))
}

fn code_block(content: &str, color: Color) -> El {
    el().w_full().px(14.).py(11.).radius(8.).fill(bg_code())
        .child(text(content.to_owned()).font(inter_style(13., 420.).lh(19.)).color(color).wrap())
}

fn toggle_row(
    title: &str,
    subtitle: &str,
    checked: bool,
    key: &'static str,
    on_toggle: impl Fn(&mut CompanionState) + 'static,
    k: &Kit,
) -> El {
    row().w_full().py(6.).items_center().justify_between().gap(18.)
        .child(col().grow(1.).shrink().min_w(0.).gap(4.)
            .child(text(title.to_owned()).w_full().wrap()
                .font(inter_style(14., 510.).lh(19.)).color(text_primary()))
            .child(text(subtitle.to_owned()).w_full().wrap()
                .font(inter_style(12.5, 420.).lh(18.)).color(text_dim())))
        .child(Switch::new(checked).key(key).label(title).hide_label()
            .track_on_color(track_on_color())
            .on_toggle(move |s: &mut CompanionState| {
                s.note_manual_interaction();
                on_toggle(s);
            })
            .build(k))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(max.saturating_sub(1)).collect::<String>())
    }
}

fn short_model(m: &str) -> String {
    m.replace("gemini-4-", "").replace("gemini-", "")
}

/// Captures a live key chord when interactive shortcut recording is active.
fn handle_key_capture(s: &mut CompanionState, ev: &KeyEvent, _tx: &mut Tx) -> bool {
    s.note_manual_interaction();
    if !s.recording_hotkey {
        return false;
    }
    #[cfg(target_os = "linux")]
    if s.tab == ActiveTab::Models && s.settings_page == 3 && s.jev_key.edit.focused {
        // A shortcut recording left open in Controls must not capture key entry or paste.
        s.recording_hotkey = false;
        return false;
    }
    if ev.key == Key::Escape {
        s.recording_hotkey = false;
        s.hotkey_error = None;
        s.toast = Some("Shortcut recording cancelled".into());
        return true;
    }
    if matches!(ev.key, Key::Modifier { .. }) {
        return true;
    }

    let key_part = match &ev.key {
        Key::Text(t) if t == " " => Some("Space".to_string()),
        Key::Text(t) if t.len() == 1 && t.as_bytes()[0].is_ascii_alphanumeric() => {
            Some(t.to_ascii_uppercase())
        }
        Key::Command(' ') => Some("Space".to_string()),
        Key::Command(c) if c.is_ascii_alphanumeric() => Some(c.to_ascii_uppercase().to_string()),
        Key::Function(n) if (1..=24).contains(n) && *n != 12 => Some(format!("F{}", n)),
        _ => None,
    };

    let Some(key_name) = key_part else {
        s.hotkey_error = Some("Use Ctrl, Alt, or Shift + Space, letter, digit, or F1–F11".into());
        return true;
    };

    let mut parts = Vec::new();
    #[cfg(target_os = "macos")]
    if ev.mods.cmd {
        parts.push("Cmd".to_string());
    }
    if ev.mods.ctrl || (ev.mods.cmd && cfg!(not(target_os = "macos"))) {
        parts.push("Ctrl".to_string());
    }
    if ev.mods.alt {
        parts.push("Alt".to_string());
    }
    if ev.mods.shift {
        parts.push("Shift".to_string());
    }
    if parts.is_empty() {
        s.hotkey_error = Some("Hold at least one modifier (Ctrl, Alt, or Shift) with the key".into());
        return true;
    }
    parts.push(key_name);
    let chord = parts.join("+");
    s.apply_recorded_hotkey(chord);
    true
}

/// Where the app lives while its window is closed.
const TRAY: &str = if cfg!(target_os = "macos") { "menu bar" } else { "tray" };

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum CloseDecision {
    Hide,
    Defer,
    Close,
}

fn close_decision(close_to_tray: bool, tray: crate::notch::TrayState) -> CloseDecision {
    use crate::notch::TrayState;
    match (close_to_tray, tray) {
        (true, TrayState::Ready) => CloseDecision::Hide,
        (true, TrayState::Pending) => CloseDecision::Defer,
        // No tray to return from, or the setting is off:
        // closing quits, as the settings copy promises.
        _ => CloseDecision::Close,
    }
}

/// Handles closes that come from the system, such as Alt+F4, Cmd+W or the taskbar's Close window.
fn handle_close_request(s: &mut CompanionState, _tx: &mut Tx) -> CloseResponse {
    if s.request_close() {
        CloseResponse::Close
    } else {
        CloseResponse::Defer
    }
}

/// Applies the executable's embedded BUA PNG icon (`buadive.ico` resource #1) to our Win32 window
/// so the Windows taskbar and Alt-Tab switcher show the crisp BUA Dive logo instead of a generic exe icon.
#[cfg(windows)]
fn apply_window_icon_from_exe() {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::{LPARAM, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        FindWindowW, LoadImageW, SendMessageW, ICON_BIG, ICON_SMALL, IMAGE_ICON, LR_DEFAULTCOLOR,
        WM_SETICON,
    };
    unsafe {
        let hwnd = FindWindowW(PCWSTR::null(), w!("BUA Dive")).unwrap_or_default();
        if hwnd.0.is_null() {
            return;
        }
        let Ok(hmod) = GetModuleHandleW(None) else { return };
        let res_id = PCWSTR(1usize as *const u16);
        if let Ok(sm) = LoadImageW(hmod, res_id, IMAGE_ICON, 16, 16, LR_DEFAULTCOLOR) {
            if !sm.is_invalid() {
                let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_SMALL as usize), LPARAM(sm.0 as isize));
            }
        }
        if let Ok(lg) = LoadImageW(hmod, res_id, IMAGE_ICON, 64, 64, LR_DEFAULTCOLOR) {
            if !lg.is_invalid() {
                let _ = SendMessageW(hwnd, WM_SETICON, WPARAM(ICON_BIG as usize), LPARAM(lg.0 as isize));
            }
        }
    }
}

/// Launches the pure-Rust GPU-rendered Rune Companion App window.
pub fn run_rune_companion(deps: Arc<AppDeps>) {
    // Rune's default fast exit ends the process via TerminateProcess/_exit without returning
    // from `App::run()`, which would skip `updates::finish()`, hotkey cleanup, and instance release.
    rune::orderly_exit();
    let spec = AppSpec::<CompanionState> {
        fonts: FONTS,
        families: FAMILIES,
        ..AppSpec::new(
            "BUA Dive",
            (1140.0, 720.0),
            CompanionState::preview_demo,
            view,
        )
    };

    let titlebar = Titlebar::new(34.0).controls(cfg!(target_os = "macos"));
    #[cfg(target_os = "macos")]
    let titlebar = titlebar.traffic_lights(10.0, 10.0);

    let app = App::new(spec)
        .color_scheme(ColorScheme::Dark)
        .titlebar(titlebar)
        .on_key_capture(handle_key_capture)
        .on_close_request(handle_close_request);
    // Keep the workspace opaque. Only the sidebar reveals the system surface.
    #[cfg(windows)]
    let app = app.transparent(true).window_backdrop(rune::WindowBackdrop::Acrylic);
    #[cfg(target_os = "linux")]
    let app = app.transparent(true).window_backdrop(rune::WindowBackdrop::Blur);
    #[cfg(target_os = "macos")]
    let app = app.transparent(true);
    let handle = app.handle();
    {
        // Refresh the companion as startup guards enter and leave, even while idle.
        let startup_handle = handle.clone();
        deps.harness.providers.set_startup_notify(move || {
            crate::notch::wake();
            startup_handle.update(|_, _| {});
        });
    }
    let ready_handle = handle.clone();
    let init_handle = handle.clone();
    let init_deps = Arc::clone(&deps);
    let ready_deps = Arc::clone(&deps);
    // One pending-hide flag shared by the state (manual
    // interaction cancels it), the tray callback (consumes it)
    // and the pulse loop (explicit open cancels it).
    let background_hide_pending =
        Arc::new(AtomicBool::new(deps.start_in_background));
    let init_hide_pending = Arc::clone(&background_hide_pending);
    let ready_hide_pending = Arc::clone(&background_hide_pending);

    app.init(move || {
        let mut state =
            CompanionState::from_deps(Arc::clone(&init_deps), Some(init_handle.clone()));
        state.background_hide = Arc::clone(&init_hide_pending);
        state
    })
        .on_ready(move |_| {
            #[cfg(windows)]
            apply_window_icon_from_exe();
            // A background launch hides once the tray is up, but
            // an explicit open — or any manual use of the
            // visible window — before then cancels the pending
            // hide: the user asked for the window, a late
            // tray-ready must not yank it.
            let background_hide_pending = Arc::clone(&ready_hide_pending);
            if ready_deps.start_in_background {
                // The notch thread adds the tray icon
                // asynchronously; sampling the tray state once here
                // raced it and left a background launch visible
                // whenever the icon landed second. Hide on the
                // tray-ready event instead (immediately if the
                // icon is already up, never if it failed — a
                // window with no tray to return from stays put).
                let hide_handle = ready_handle.clone();
                let hide_pending = Arc::clone(&background_hide_pending);
                // Settled, not ready-only: on_tray_ready drops
                // its callback when the add fails, which left
                // the pending flag set forever and the pulse
                // loop sampling engagement (a UI update) every
                // 120 ms for the life of the process. Settling
                // consumes the flag either way; only a ready
                // tray hides (no tray to return from, stay put).
                crate::notch::on_tray_settled(move |ready| {
                    if consume_background_hide(&hide_pending, ready) {
                        hide_handle.hide();
                    }
                });
            }
            #[cfg(unix)]
            crate::notch::attach(ready_handle.clone());
            if !welcome_marker().is_file() {
                let intro = ready_handle.clone();
                ready_deps.runtime.spawn(async move {
                    let start = std::time::Instant::now();
                    loop {
                        let seconds = start.elapsed().as_secs_f32();
                        intro.update(move |s, _| s.intro_seconds = seconds);
                        if seconds >= 1.45 { break; }
                        tokio::time::sleep(Duration::from_millis(16)).await;
                    }
                });
            }
            // No signed channel, no periodic check task at all:
            // a six-hour timer waking to report "off" is pure
            // waste, and the check it ran used to stage upstream.
            if crate::updates::enabled() && crate::updates::installable() {
                let updates = ready_handle.clone();
                ready_deps.runtime.spawn(async move {
                    loop {
                        updates.update(|s, _| s.check_updates());
                        tokio::time::sleep(Duration::from_secs(6 * 60 * 60)).await;
                    }
                });
            }
            // Reconcile external CLI sign-ins as well as browser callbacks after the login terminal exits.
            let auth_handle = ready_handle.clone();
            let auth_deps = Arc::clone(&ready_deps);
            ready_deps.runtime.spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(15)).await;
                    let (tx, outdated) = tokio::sync::oneshot::channel();
                    auth_handle.update(move |s, _| {
                        s.recheck_outdated();
                        let _ = tx.send(s.selected_outdated());
                    });
                    // Only the recheck above may probe a CLI that is known to be outdated.
                    if outdated.await.unwrap_or(true) { continue; }
                    let kind = ProviderKind::Antigravity;
                    let cfg = auth_deps.config.read().clone();
                    if cfg.provider != kind || auth_deps.harness.status().running { continue; }
                    let id = cfg.account_id(&kind);
                    let fresh = buadive_providers::discovery::discover_provider(kind.clone(), false, None).await;
                    if fresh.signed_in.is_none() { continue; }
                    auth_handle.update(move |s, _| {
                        if s.connecting.is_some() || s.live_status.running || s.cfg_snapshot.provider != kind
                            || s.cfg_snapshot.account_id(&kind) != id || s.selected_outdated() { return; }
                        let Some(old) = s.providers.iter_mut().find(|p| p.kind == kind) else { return };
                        if old.signed_in == fresh.signed_in && old.account_email == fresh.account_email {return;}
                        *old = fresh;
                        s.connection_note = None;
                        s.reset_session();
                        if let Some(deps) = &s.deps {
                            let engine = deps.harness.providers.for_account(id);
                            deps.runtime.spawn(async move { engine.disconnect(&kind).await; });
                        }
                        s.trigger_provider_discovery(true);
                    });
                }
            });
            // 1. Initial fast CLI probe + automatic background live model discovery
            let probe_handle = ready_handle.clone();
            let probe_deps = Arc::clone(&ready_deps);
            probe_deps.runtime.spawn(async move {
                let quick = probe_all_providers(false, &[]).await;
                let last = quick.clone();
                probe_handle.update(move |s, _| {
                    if s.discovery_version != 0 { return; }
                    s.set_providers(quick);
                    s.discovering_providers = false;
                });
                let live = probe_all_providers(true, &last).await;
                probe_handle.update(move |s, _| {
                    if s.discovery_version != 0 { return; }
                    s.set_providers(live);
                });
            });

            // 2. Reactive TraceStore event stream -> pushes UI updates immediately (0% idle spin!)
            let trace_handle = ready_handle.clone();
            let trace_deps = Arc::clone(&ready_deps);
            let trace_rt = trace_deps.runtime.clone();
            trace_rt.spawn(async move {
                let mut rx = trace_deps.harness.traces.subscribe();
                while !matches!(rx.recv().await, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                    while rx.try_recv().is_ok() {}
                    trace_handle.update(|s, _| s.sync_from_live());
                }
            });

            // 3. Lightweight heartbeat ONLY while voice/agent is active or Notch requested Companion focus
            let pulse_handle = ready_handle.clone();
            let pulse_hide_pending = Arc::clone(&background_hide_pending);
            let pulse_deps = Arc::clone(&ready_deps);
            let pulse_rt = pulse_deps.runtime.clone();
            pulse_rt.spawn(async move {
                let mut was_active = false;
                let mut was_running = false;
                let mut voice_state: Option<(bool, bool, Option<String>)> = None;
                let mut pulse_voice = VoiceUiState::default();
                #[cfg(target_os = "linux")]
                let mut last_meter = (0u8, String::new(), false, false);
                let mut live_owned = {
                    let c = pulse_deps.config.read();
                    (c.hide_notch, c.confirm_dialog_enabled, c.notch_mode)
                };
                loop {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    if pulse_deps.quit_signal.load(Ordering::SeqCst) {
                        crate::instance::mark_quitting(
                            &AppConfig::config_path(),
                            crate::instance::QuitKind::Ordinary,
                        );
                        pulse_handle.quit();
                        break;
                    }
                    // While a tray hide is pending, sample
                    // engagement: typing or clicking in the
                    // visible window cancels the hide even
                    // where no handler noted the interaction.
                    if pulse_hide_pending.load(Ordering::SeqCst) {
                        pulse_handle.update(|s, _| {
                            if s.user_engaged() {
                                s.note_manual_interaction();
                            }
                        });
                    }
                    let running = pulse_deps.harness.status().running;
                    let listening = pulse_deps.voice.is_listening();
                    let open_req = pulse_deps
                        .open_companion_signal
                        .swap(false, Ordering::SeqCst)
                        | pulse_deps.instance.open_requested();

                    if open_req {
                        pulse_hide_pending.store(false, Ordering::SeqCst);
                        pulse_handle.open();
                    }
                    if (running || listening) && !was_active { crate::notch::wake(); }
                    pulse_deps.companion_voice_into(&mut pulse_voice);
                    let voice_changed = voice_state.as_ref().is_none_or(|(ready, listening, err)| {
                        *ready != pulse_voice.ready
                            || *listening != pulse_voice.listening
                            || err.as_deref() != pulse_voice.last_error.as_deref()
                    });
                    if voice_changed {
                        voice_state = Some((
                            pulse_voice.ready,
                            pulse_voice.listening,
                            pulse_voice.last_error.clone(),
                        ));
                    }
                    // Voice, a Bypass-all card and notch clicks can
                    // change these outside this window. Adopt them
                    // so the toggles shown match what is in force
                    // (and the next save here cannot undo them);
                    // an uncommitted edit here is never adopted over.
                    let now_owned = {
                        let c = pulse_deps.config.read();
                        (c.hide_notch, c.confirm_dialog_enabled, c.notch_mode)
                    };
                    if std::mem::replace(&mut live_owned, now_owned) != now_owned {
                        let (hide, confirm, mode) = now_owned;
                        pulse_handle.update(move |s, _| {
                            s.adopt_live_owned(confirm, mode, hide);
                        });
                    }
                    #[cfg(target_os = "linux")]
                    let needs_pulse = {
                        // Don't rebuild the companion for silent microphone frames.
                        let meter = ((layout::level(&pulse_voice) * 10.) as u8,
                            pulse_voice.partial_transcript.clone(), listening, running);
                        let changed = meter != last_meter;
                        last_meter = meter;
                        running || was_running || (changed && (listening || was_active))
                    };
                    #[cfg(not(target_os = "linux"))]
                    let needs_pulse = running || listening || was_active;
                    if needs_pulse || open_req || voice_changed {
                        let pulse_deps_status = pulse_deps.harness.status();
                        let pulse_voice = pulse_voice.clone();
                        pulse_handle.update(move |s, _| {
                            s.live_status = pulse_deps_status;
                            // A queued frame must not relight the mic after Stop.
                            if let Some(deps) = &s.deps {
                                s.voice_ui = capture_state(pulse_voice, deps.voice.is_listening());
                            }
                            if !running && was_running { s.sync_from_live(); }
                        });
                    }
                    was_active = running || listening;
                    was_running = running;
                }
            });
        })
        .run();
}

fn preview_runtime(state: CompanionState, size: (f32, f32), scale: f32) -> rune::Runtime<CompanionState> {
    let mut rt = rune::Runtime::new(state, view, size, rune::Env::new(true, scale));
    for font in FONTS {
        rt.add_font(font.to_vec());
    }
    rt.set_font_families(FAMILIES.0, FAMILIES.1);
    rt
}

/// Paint a sample companion window without starting the agent, voice or tray.
pub fn render_headless_snap(out_path: &str, tab: ActiveTab, screen: &str) -> anyhow::Result<()> {
    use rune::render::cpu_boot::{CpuPainter, Scene, Target};

    let mut state = CompanionState::preview_demo();
    state.tab = tab;
    match screen {
        "welcome" => state.setup_page = Some(0),
        "setup" => {state.setup_page = Some(1); state.voice_ui.ready = false; state.voice_ui.listening = false;}
        "ready" => state.setup_page = Some(2),
        "fresh" => {
            state.setup_page = Some(2);
            for p in &mut state.providers {p.installed = false; p.signed_in = None;}
        }
        "outdated" | "outdated-model" | "outdated-providers" => {
            for p in state.providers.iter_mut().filter(|p| p.kind != ProviderKind::Claude) {
                let (installed, required, update_command) = if p.kind == ProviderKind::Codex {
                    ("0.1.2504161551", "0.100.0", "npm install -g --prefix /Users/you/.npm-global @openai/codex@latest")
                } else {
                    ("1.5.10", "1.5.28", "/Users/you/.gemini/bin/agy update")
                };
                p.signed_in = None;
                p.outdated = Some(buadive_providers::OutdatedCli {
                    installed: installed.into(), required: required.into(), update_command: update_command.into(),
                });
            }
            if screen == "outdated" {
                state.setup_page = Some(2);
            } else {
                state.tab = ActiveTab::Models;
                state.settings_page = if screen == "outdated-model" { 0 } else { 3 };
                state.cfg_snapshot.provider = ProviderKind::Codex;
            }
        }
        "home" => {
            state.runs.clear();
            state.live_status.running = false;
            state.voice_ui.listening = false;
            state.voice_ui.partial_transcript.clear();
        }
        "startup" | "startup-timeline" | "startup-settings" => {
            state.preview_startup = Some(state.cfg_snapshot.provider.clone());
            if screen == "startup" {
                state.runs.clear();
            } else if screen == "startup-settings" {
                state.tab = ActiveTab::Models;
            }
        }
        "home-ultra" => {
            state.runs.clear();
            state.live_status.running = false;
            state.voice_ui.listening = false;
            state.voice_ui.partial_transcript.clear();
            state.cfg_snapshot.provider = ProviderKind::Codex;
            state.cfg_snapshot.model = "gpt-6-luna".into();
            state.cfg_snapshot.set_ultra_fast_mode(true);
        }
        "models-ultra" => {
            state.tab = ActiveTab::Models;
            state.settings_page = 0;
            state.cfg_snapshot.provider = ProviderKind::Codex;
            state.cfg_snapshot.model = "gpt-6-luna".into();
            state.model_edit = TextEdit::new("gpt-6-luna");
            state.cfg_snapshot.set_ultra_fast_mode(true);
        }
        "listening" => {
            state.runs.clear();
            state.live_status.running = false;
            state.voice_ui.listening = true;
        }
        "details" => state.details = true,
        "provider-menu" => { state.tab = ActiveTab::Models; state.provider_picker.open(); }
        "model-menu" => { state.tab = ActiveTab::Models; state.model_picker.open(); }
        "microphone-menu" => {
            state.tab = ActiveTab::Models;
            state.settings_page = 1;
            state.microphone_picker.open();
        }
        "providers" => { state.tab = ActiveTab::Models; state.settings_page = 3; }
        #[cfg(target_os = "linux")]
        "jev" => {
            state.tab = ActiveTab::Models;
            state.settings_page = 3;
            state.jev_key.edit.paste("demo-only-masked-input");
        }
        "add-provider" => {
            state.tab = ActiveTab::Models;
            state.settings_page = 3;
            state.adding_account = Some(ProviderKind::Codex);
            state.account_name = TextEdit::new("Work");
        }
        "accounts" => {
            state.tab = ActiveTab::Models;
            state.settings_page = 3;
            state.cfg_snapshot.add_account(ProviderKind::Codex, "Work", "gpt-6-luna")?;
            if let Some(p) = state.providers.iter_mut().find(|p| p.kind == ProviderKind::Codex) {
                p.signed_in = Some(false);
            }
        }
        "updates" => { state.tab = ActiveTab::Models; state.settings_page = 4; }
        "controls" => { state.tab = ActiveTab::Models; state.settings_page = 2; }
        "byok" => {
            state.tab = ActiveTab::Models;
            state.settings_page = 0;
            state.cfg_snapshot.provider = ProviderKind::OpenAiByok;
            state.cfg_snapshot.model = "gpt-5.4-mini".into();
            state.model_edit = TextEdit::new("gpt-5.4-mini");
        }
        "voice" => { state.tab = ActiveTab::Models; state.settings_page = 1; }
        _ => {}
    }
    let w_pt = 1180.0f32;
    let h_pt = 740.0f32;
    let scale = 1.5f32;
    let (w_pt, h_pt, scale) = match std::env::var("BUADIVE_SNAP_SIZE") {
        Ok(value) => {
            let (w, h) = value.split_once('x').ok_or_else(|| anyhow::anyhow!("Expected WIDTHxHEIGHT"))?;
            (w.parse::<u16>()?.clamp(240, 3840) as f32, h.parse::<u16>()?.clamp(200, 2160) as f32, 1.0f32)
        }
        Err(_) => (w_pt, h_pt, scale),
    };
    let mut rt = preview_runtime(state, (w_pt, h_pt), scale);
    rt.frame(0.0);
    rt.frame(0.1);
    let px_w = (w_pt * scale).round() as u32;
    let px_h = (h_pt * scale).round() as u32;
    let stride = px_w as usize * 4;
    let mut bgra = vec![0u8; stride * px_h as usize];
    let mut painter = CpuPainter::new(2);
    {
        let core = rt.core_mut();
        painter.fill_masks(&mut core.text.atlas);
        let scene = Scene::new(
            &core.instances,
            &core.text.atlas,
            &core.images,
            (px_w, px_h),
            core.clear_color(),
        )
        .srgb_blend(core.srgb_blend())
        .fade_stops(core.fade_stops())
        .font_smoothing(core.font_smoothing())
        .spatial_nodes(core.spatial_nodes());
        painter
            .paint(&scene, &mut Target::with_stride(&mut bgra, px_w, px_h, stride))
            .map_err(|e| anyhow::anyhow!("Rune CpuPainter failed: {:?}", e))?;
    }

    // Convert BGRA (premultiplied) -> straight RGBA for FramePixels::to_png()
    let mut rgba = vec![0u8; bgra.len()];
    for (src, dst) in bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
        let a = src[3];
        if a == 255 {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        } else if a > 0 {
            let af = a as f32 / 255.0;
            dst[0] = ((src[2] as f32 / af).round().clamp(0.0, 255.0)) as u8;
            dst[1] = ((src[1] as f32 / af).round().clamp(0.0, 255.0)) as u8;
            dst[2] = ((src[0] as f32 / af).round().clamp(0.0, 255.0)) as u8;
            dst[3] = a;
        }
    }

    let fp = rune::FramePixels {
        width: px_w,
        height: px_h,
        scale,
        rgba: rgba.into(),
    };
    let png = fp
        .to_png()
        .ok_or_else(|| anyhow::anyhow!("FramePixels::to_png returned None"))?;
    std::fs::write(out_path, png)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime(close_to_tray: bool) -> rune::Runtime<CompanionState> {
        let app = App::new(AppSpec::new(
            "BUA Dive test",
            (1140.0, 720.0),
            CompanionState::preview_demo,
            view,
        ));
        let handle = app.handle();
        app.init(move || {
            let mut state = CompanionState::preview_demo();
            state.app_handle = Some(handle);
            state.cfg_snapshot.close_to_tray = close_to_tray;
            state
        })
        .headless_runtime((1140.0, 720.0), rune::Env::new(true, 1.0))
    }

    #[cfg(unix)]
    #[test]
    fn update_warning_and_prewarming_wait_for_a_supported_version() {
        use std::os::unix::fs::PermissionsExt;
        const ROOT: &str = "BUADIVE_RECHECK_TEST";
        let Some(root) = std::env::var_os(ROOT).map(std::path::PathBuf::from) else {
            // Use a new process so no other tests inherit the fixture PATH.
            let root = std::env::temp_dir().join(format!("buadive-recheck-{}", buadive_core::Uuid::new_v4()));
            std::fs::create_dir(&root).unwrap();
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "companion::tests::update_warning_and_prewarming_wait_for_a_supported_version"])
                .env("PATH", format!("{}:/usr/bin:/bin", root.display())).env("HOME", &root).env(ROOT, &root)
                .status().unwrap();
            std::fs::remove_dir_all(root).unwrap();
            assert!(status.success());
            return;
        };
        let (cli, version, calls) = (root.join("codex"), root.join("version"), root.join("calls"));
        std::fs::write(&cli, format!("#!/bin/sh\necho \"$*\" >> '{}'\ncat '{}'\n", calls.display(), version.display())).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mut state = CompanionState::preview_demo();
        state.cfg_snapshot.provider = ProviderKind::Codex;
        // Returns whether prewarming resumed, whether it is blocked, and what the CLI was asked.
        let mut step = |output: &str| {
            std::fs::write(&version, output).unwrap();
            let _ = std::fs::remove_file(&calls);
            let codex = state.providers.iter().find(|p| p.kind == ProviderKind::Codex).unwrap();
            let fresh = rt.block_on(buadive_providers::discover_provider(ProviderKind::Codex, false, codex.outdated.clone()));
            let resumed = state.apply_recheck(fresh);
            (resumed, state.selected_outdated(), std::fs::read_to_string(&calls).unwrap())
        };
        assert_eq!(step("codex-cli 0.99.0"), (false, true, "--version\n".into()));
        assert_eq!(step("updating"), (false, true, "--version\n".into()));
        assert_eq!(step("codex-cli 0.180.0"), (true, false, "--version\nlogin status\n".into()));
        assert_eq!(step("codex-cli 0.180.0"), (false, false, "--version\nlogin status\n".into()));
    }

    #[test]
    fn commit_merge_preserves_live_notch_pos_and_confirmation_bypass() {
        let mut state = CompanionState::preview_demo();
        state.cfg_snapshot.notch_pos = Some((100, 0));
        state.cfg_snapshot.confirm_dialog_enabled = true;
        state.cfg_confirm_baseline = true;
        // While the window was open: notch dragged elsewhere and the
        // user granted Bypass-all on a confirmation card.
        let mut live = AppConfig::default();
        live.notch_pos = Some((900, 40));
        live.confirm_dialog_enabled = false;
        state.merge_live_owned(&live);
        assert_eq!(state.cfg_snapshot.notch_pos, Some((900, 40)),
            "dragged position is not reverted by a settings commit");
        assert!(!state.cfg_snapshot.confirm_dialog_enabled,
            "stale snapshot does not silently re-enable confirmations");
        // But a deliberate settings toggle since the last sync wins.
        state.cfg_snapshot.confirm_dialog_enabled = true;
        state.merge_live_owned(&live);
        assert!(state.cfg_snapshot.confirm_dialog_enabled,
            "user re-enabling confirmations in settings sticks");
    }

    #[test]
    fn passive_adopt_shows_live_value_without_eating_an_uncommitted_edit() {
        // Bypass-all granted on a card while settings are open:
        // the toggle must show bypass in force, not stale "ask".
        let (mut snap, mut base) = (true, true);
        reconcile_live(&mut snap, &mut base, false, false);
        assert_eq!((snap, base), (false, false));
        // An edit made here but not yet committed is not adopted
        // over, and does not become the baseline either.
        snap = true;
        reconcile_live(&mut snap, &mut base, false, false);
        assert_eq!((snap, base), (true, false), "uncommitted edit survives adopt");
        // Committing publishes it and resets the baseline…
        reconcile_live(&mut snap, &mut base, false, true);
        assert_eq!((snap, base), (true, true));
        // …so the next external change is adoptable again.
        reconcile_live(&mut snap, &mut base, false, false);
        assert_eq!((snap, base), (false, false));
    }

    #[test]
    fn commit_merge_preserves_live_notch_mode_and_hide_notch() {
        // notch_mode is toggled by clicking/right-clicking the notch and
        // hide_notch by voice command, both while this window is open.
        // A settings commit that never touched them must not revert them.
        let mut state = CompanionState::preview_demo();
        assert_eq!(state.cfg_snapshot.notch_mode, NotchMode::Compact);
        assert!(!state.cfg_snapshot.hide_notch);
        let mut live = AppConfig::default();
        live.notch_mode = NotchMode::Detailed;
        live.hide_notch = true;
        state.merge_live_owned(&live);
        assert_eq!(state.cfg_snapshot.notch_mode, NotchMode::Detailed,
            "notch click toggle is not reverted by a settings commit");
        assert!(state.cfg_snapshot.hide_notch,
            "voice hide-notch is not reverted by a settings commit");
        // Deliberate settings changes since the last sync still win.
        state.cfg_snapshot.notch_mode = NotchMode::Compact;
        state.cfg_snapshot.hide_notch = false;
        state.merge_live_owned(&live);
        assert_eq!(state.cfg_snapshot.notch_mode, NotchMode::Compact);
        assert!(!state.cfg_snapshot.hide_notch);
    }

    #[test]
    fn disk_adopt_covers_notch_mode_and_hide_notch() {
        // Another process (MCP/CLI voice hide, notch toggle in a
        // second copy) persists these to disk only, exactly like
        // Bypass-all confirm. Adopting only confirm left the
        // toggles lying and the next commit reverting disk.
        let mut state = CompanionState::preview_demo();
        assert_eq!(state.cfg_snapshot.notch_mode, NotchMode::Compact);
        assert!(!state.cfg_snapshot.hide_notch);
        state.adopt_disk_values(true, NotchMode::Detailed, true);
        assert_eq!(state.cfg_snapshot.notch_mode, NotchMode::Detailed);
        assert!(state.cfg_snapshot.hide_notch);
        // An uncommitted edit here still wins over disk.
        state.cfg_snapshot.notch_mode = NotchMode::Compact;
        state.cfg_snapshot.hide_notch = false;
        state.adopt_disk_values(true, NotchMode::Detailed, true);
        assert_eq!(state.cfg_snapshot.notch_mode, NotchMode::Compact,
            "uncommitted mode edit survives disk adopt");
        assert!(!state.cfg_snapshot.hide_notch,
            "uncommitted hide edit survives disk adopt");
    }

    #[test]
    fn disk_adopt_never_moves_live_without_an_external_change() {
        // (snapshot, baseline, live, disk) -> (snapshot, baseline, move_live)
        let resolve = |snap: bool, base: bool, live: bool, disk: bool| {
            let (mut snap, mut base) = (snap, base);
            let mv = adopt_disk_field(&mut snap, &mut base, live, disk);
            (snap, base, mv)
        };
        // In-process live ahead (Bypass-all whose save was
        // contended), disk unchanged: live wins, never reverted
        // to disk. The wave9 adopt wrote disk over live here.
        assert_eq!(resolve(true, true, false, true), (false, false, false));
        // External disk change: snapshot adopts, live follows.
        assert_eq!(resolve(true, true, true, false), (false, false, true));
        // Both reached the same value independently.
        assert_eq!(resolve(true, true, false, false), (false, false, true));
        // Uncommitted edit here, disk unchanged: edit wins,
        // live untouched until commit.
        assert_eq!(resolve(false, true, true, true), (false, true, false));
        // Uncommitted edit that disk independently reached:
        // already persisted, live follows disk so the commit
        // merge cannot revert it to stale live.
        assert_eq!(resolve(false, true, true, false), (false, false, true));
        // Nothing changed anywhere.
        assert_eq!(resolve(true, true, true, true), (true, true, false));
    }

    #[test]
    fn deepinfra_and_opencode_go_are_openai_compatible_presets() {
        for (label, host, path) in [
            ("DeepInfra", "api.deepinfra.com", "/v1/openai"),
            ("OpenCode Go", "opencode.ai", "/inference/go/openai/v1"),
        ] {
            let url = providers::openai::PRESETS.iter().find(|(l, _)| *l == label).unwrap().1;
            let parsed = reqwest::Url::parse(url).unwrap();
            assert_eq!(parsed.scheme(), "https");
            assert_eq!(parsed.host_str(), Some(host));
            assert_eq!(parsed.path(), path);
        }
        // The already-shipped presets stay untouched.
        assert!(providers::openai::PRESETS.iter().any(|(l, u)| *l == "Groq (Fast)" && u.contains("api.groq.com")));
        assert!(providers::openai::PRESETS.iter().any(|(l, u)| *l == "OpenRouter" && u.contains("openrouter.ai")));
    }

    #[test]
    fn aimlapi_preset_sets_only_the_openai_byok_endpoint() {
        let url = providers::openai::PRESETS.iter().find(|(label, _)| *label == "AI/ML API").unwrap().1;
        let parsed = reqwest::Url::parse(url).unwrap();
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("api.aimlapi.com"));
        assert_eq!(parsed.path(), "/v1");

        let mut state = CompanionState::preview_demo();
        state.tab = ActiveTab::Models;
        state.settings_page = 0;
        state.cfg_snapshot.provider = ProviderKind::OpenAiByok;
        state.model_edit = TextEdit::new("openai/gpt-4.1-mini");
        state.openai_key_edit = TextEdit::new("test-key");
        let mut rt = preview_runtime(state, (1140., 720.), 1.);
        rt.frame(0.);
        assert_eq!(rt.state.cfg_snapshot.byok.openai_base_url, "");

        rt.click("byok-preset-AI/ML API");
        rt.frame(0.1);
        let cfg = &rt.state.cfg_snapshot;
        assert_eq!(cfg.byok.openai_base_url, "https://api.aimlapi.com/v1");
        assert_eq!(cfg.byok.openai_api_key, "test-key");
        assert_eq!(cfg.model, "openai/gpt-4.1-mini");
        assert_eq!(cfg.provider, ProviderKind::OpenAiByok);
    }

    #[test]
    fn martllm_preset_sets_only_the_openai_byok_endpoint() {
        let url = providers::openai::PRESETS
            .iter()
            .find(|(label, _)| *label == "MartLLM")
            .unwrap()
            .1;
        let parsed = reqwest::Url::parse(url).unwrap();
        assert_eq!(parsed.scheme(), "https");
        assert_eq!(parsed.host_str(), Some("api.martllm.com"));
        assert_eq!(parsed.path(), "/v1");

        let mut state = CompanionState::preview_demo();
        state.tab = ActiveTab::Models;
        state.settings_page = 0;
        state.cfg_snapshot.provider = ProviderKind::OpenAiByok;
        state.model_edit = TextEdit::new("google/gemini-3.1-flash-lite");
        state.openai_key_edit = TextEdit::new("test-key");
        let mut rt = preview_runtime(state, (1140., 720.), 1.);
        rt.frame(0.);
        assert_eq!(rt.state.cfg_snapshot.byok.openai_base_url, "");

        rt.click("byok-preset-MartLLM");
        rt.frame(0.1);
        let cfg = &rt.state.cfg_snapshot;
        assert_eq!(cfg.byok.openai_base_url, "https://api.martllm.com/v1");
        assert_eq!(cfg.byok.openai_api_key, "test-key");
        assert_eq!(cfg.model, "google/gemini-3.1-flash-lite");
        assert_eq!(cfg.provider, ProviderKind::OpenAiByok);
    }

    #[test]
    fn test_results_are_capped_to_the_newest() {
        let result = |i: usize| TestCaseResult {
            name: format!("case-{i}"),
            mode: TestMode::Sandbox,
            passed: true,
            steps: 0,
            duration_ms: 0,
            details: String::new(),
            run_id: None,
        };
        let mut results = Vec::new();
        for i in 0..(MAX_TEST_RESULTS + 50) {
            push_test_results(&mut results, [result(i)]);
        }
        assert_eq!(results.len(), MAX_TEST_RESULTS);
        assert_eq!(results.first().unwrap().name, "case-50");
        assert_eq!(
            results.last().unwrap().name,
            format!("case-{}", MAX_TEST_RESULTS + 49)
        );
    }

    #[test]
    fn startup_notice_tracks_selection_without_moving_the_prompt() {
        let mut state = CompanionState::preview_demo();
        state.runs.clear();
        state.cfg_snapshot.provider = ProviderKind::Codex;
        state.preview_startup = Some(ProviderKind::Codex);
        let mut rt = preview_runtime(state, (1140., 720.), 1.);
        rt.frame(0.);
        let [x, y, w, h] = rt.find_by_role("status", "Starting Codex CLI").unwrap().rect;
        assert_eq!(x + w, 1140. - 18.);
        assert_eq!(y + h, 720. - 18.);
        let composer = |rt: &rune::Runtime<CompanionState>| {
            rt.elements().iter().find(|e| e.key.as_deref() == Some("composer-frame")).unwrap().rect
        };
        let prompt = composer(&rt);
        assert!(y > prompt[1] + prompt[3]);

        rt.update(|s, _| s.cfg_snapshot.provider = ProviderKind::Antigravity);
        rt.frame(0.1);
        assert!(rt.find("cli-startup").is_none());
        assert_eq!(composer(&rt), prompt);

        rt.click("nav-models");
        rt.update(|s, _| s.preview_startup = Some(ProviderKind::Antigravity));
        rt.frame(0.2);
        assert!(rt.find_by_role("status", "Starting Antigravity CLI").is_ok());
        rt.update(|s, _| s.preview_startup = None);
        rt.frame(0.3);
        assert!(rt.find("cli-startup").is_none());
    }

    #[test]
    fn provider_startup_leaves_the_input_and_speed_controls_clear() {
        for size in [(390., 300.), (600., 390.), (390., 400.), (390., 510.), (800., 500.)] {
            let mut state = CompanionState::preview_demo();
            state.runs.clear();
            state.preview_startup = Some(state.cfg_snapshot.provider.clone());
            let mut rt = preview_runtime(state, size, 1.);
            rt.frame(0.);
            let elements = rt.elements();
            let notice = elements.iter().find(|el| el.key.as_deref() == Some("cli-startup")).unwrap();
            for el in &elements {
                if matches!(el.key.as_deref(), Some("composer-frame" | "home-ultra-fast")) {
                    assert!(el.rect[1] + el.rect[3] <= notice.rect[1], "{size:?} {:?}", el.key);
                }
            }
        }
    }

    #[test]
    fn mute_wins_over_a_late_capture_frame() {
        let mut state = CompanionState::preview_demo();
        state.runs.clear();
        let frame = VoiceUiState {
            ready: true,
            listening: true,
            partial_transcript: "previous phrase".into(),
            rms_level: 0.8,
            waveform: [0.8; 16],
            ..Default::default()
        };
        state.voice_ui = capture_state(frame.clone(), true);
        let mut rt = preview_runtime(state, (1140., 720.), 1.);
        rt.frame(0.);
        assert!(rt.find("voice-level").is_some());
        assert!(rt.find("titlebar-kill-switch").is_some());

        rt.update(move |s, _| s.voice_ui = capture_state(frame, false));
        rt.frame(0.15);
        assert!(!rt.state.voice_ui.listening);
        assert!(rt.state.voice_ui.partial_transcript.is_empty());
        assert_eq!(rt.state.voice_ui.rms_level, 0.);
        assert!(rt.find("voice-level").is_none());
        assert!(rt.find("titlebar-kill-switch").is_none());
        assert!(!capture_state(VoiceUiState::default(), true).listening);
    }

    #[test]
    fn sidebar_spans_the_window_and_leaves_the_caption_buttons_clear() {
        let mut rt = preview_runtime(CompanionState::preview_demo(), (1140., 720.), 1.);
        rt.frame(0.);
        let elements = rt.elements();
        let bounds = |key| elements.iter().find(|e| e.key.as_deref() == Some(key)).unwrap().rect;
        assert_eq!(bounds("sidebar"), [0., 0., layout::SIDEBAR, 720.]);
        assert_eq!(bounds("custom-titlebar")[0], layout::SIDEBAR);
        #[cfg(target_os = "macos")]
        {
            let height = bounds("custom-titlebar")[3];
            assert_eq!(bounds("sidebar-titlebar")[3], height);
            assert_eq!(bounds("sidebar-brand")[1], height);
            let draggable = |x, y| rt.core().primary_target(x, y)
                .is_some_and(|target| rt.core().bare_drag_region(target));
            for x in [120., layout::SIDEBAR - 1., layout::SIDEBAR + 12.] {
                for y in [1., 17., height - 1.] {
                    assert!(draggable(x, y), "expected draggable strip at ({x}, {y})");
                }
                assert!(!draggable(x, height + 1.));
            }
            assert!(!draggable(120., 62.));
            for key in ["win-close", "win-min", "win-max"] {
                assert!(rt.find(key).is_none());
            }
        }
        #[cfg(not(target_os = "macos"))]
        assert!(bounds("win-close")[0] > 1080.);
        rt.click("new-session-btn");
        assert!(rt.find("home").is_some());
        assert_eq!(rt.state.runs.len(), 1);
        rt.click("nav-timeline");
        assert!(rt.find("details").is_some());
        rt.click("details");
        assert!(rt.state.details);
    }

    #[test]
    fn home_arrow_stays_centered_and_submits_by_accessible_name() {
        for size in [(1140., 720.), (390., 700.)] {
            let mut state = CompanionState::preview_demo();
            state.runs.clear();
            state.voice_ui.listening = false;
            state.goal_edit = TextEdit::new("Open calculator");
            let mut rt = preview_runtime(state, size, 1.);
            rt.frame(0.);
            let elements = rt.elements();
            let bounds = |key| elements.iter().find(|e| e.key.as_deref() == Some(key)).unwrap().rect;
            let [x, y, w, h] = bounds("composer-frame");
            let [bx, by, bw, bh] = bounds("btn-run");
            assert_eq!(bw, bh);
            assert_eq!(by - y, x + w - bx - bw);
            assert_eq!(by - y, y + h - by - bh);
            rt.click_by_role("button", "Run");
            assert!(rt.state.goal_edit.text.is_empty());
        }
    }

    #[test]
    fn compact_navigation_can_open_recent_tasks_and_return_to_settings() {
        let mut rt = preview_runtime(CompanionState::preview_demo(), (390., 700.), 1.);
        rt.frame(0.);
        assert!(rt.find("sidebar").is_none());
        rt.click("mobile-recent");
        assert!(rt.state.menu_open);
        rt.click("sidebar-model");
        assert!(!rt.state.menu_open);
        assert_eq!(rt.state.tab, ActiveTab::Models);
        rt.click("settings-page-1");
        assert_eq!(rt.state.settings_page, 1);
        rt.click("mobile-timeline");
        assert!(rt.find("composer-frame").is_some());
    }

    #[test]
    fn provider_model_and_microphone_menus_open_above_settings() {
        for (label, page) in [
            ("Provider", 0),
            ("Model", 0),
            ("Input device", 1),
            ("Legacy models", 1),
        ] {
            let mut state = CompanionState::preview_demo();
            state.tab = ActiveTab::Models;
            state.settings_page = page;
            let mut rt = preview_runtime(state, (1140., 720.), 1.);
            rt.frame(0.);
            rt.click_by_role("combobox", label);
            rt.frame(0.25);
            assert!(rt.elements().iter().any(|e| e.role == "listbox"), "{label}");
            assert!(rt.elements().iter().any(|e| e.role == "option"), "{label}");
        }
    }

    #[test]
    fn voice_tab_shows_model_names_with_languages_and_retires_moonshine_to_legacy_dropdown() {
        let mut state = CompanionState::preview_demo();
        state.tab = ActiveTab::Models;
        state.settings_page = 1;
        let mut rt = preview_runtime(state, (1140., 720.), 1.);
        rt.frame(0.);
        assert_eq!(rt.state.speech_model, SpeechModel::Cohere2Nano);
        // Primary buttons show exact model names + bracketed languages; Moonshine is retired from primary chips.
        for model in SpeechModel::PRIMARY {
            assert!(
                rt.find(&format!("speech-{}", model.languages())).is_some(),
                "missing primary chip for {}",
                model.display_name()
            );
        }
        assert!(
            rt.find(&format!("speech-{}", SpeechModel::Moonshine.languages())).is_none(),
            "Moonshine must be retired out of primary chips into Legacy models dropdown"
        );
        // Selecting Moonshine via the Legacy models dropdown still works cleanly.
        rt.click_by_role("combobox", "Legacy models");
        rt.frame(0.25);
        rt.click_by_role("option", "Moonshine Medium (English) · Retired");
        rt.frame(0.1);
        assert_eq!(rt.state.speech_model, SpeechModel::Moonshine);
        // Clicking Cohere switches right back to main.
        rt.click(&format!("speech-{}", SpeechModel::Cohere2Nano.languages()));
        assert_eq!(rt.state.speech_model, SpeechModel::Cohere2Nano);
    }

    #[test]
    fn closing_only_hides_to_tray_when_enabled_and_recoverable() {
        assert!(runtime(true).state.hide_to_tray(true));
        assert!(!runtime(false).state.hide_to_tray(true), "off by default: close still quits");
        assert!(!runtime(true).state.hide_to_tray(false), "never hide without a tray icon to return from");

        let mut detached = CompanionState::preview_demo();
        detached.cfg_snapshot.close_to_tray = true;
        assert!(!detached.hide_to_tray(true), "nothing to hide without a window");
    }

    #[test]
    fn ultra_fast_mode_toggles_from_compact_home_sidebar_and_settings() {
        let mut state = CompanionState::preview_demo();
        state.runs.clear();
        let mut rt = preview_runtime(state, (1140., 720.), 1.);
        rt.frame(0.);
        assert!(!rt.state.cfg_snapshot.ultra_fast_mode);
        assert!(rt.find("home-ultra-fast").is_none());
        rt.click("sidebar-ultra-fast");
        assert!(rt.state.cfg_snapshot.ultra_fast_mode);
        assert!(rt.state.cfg_snapshot.realtime_mode);
        assert!(rt.state.cfg_snapshot.local_reflex_enabled);
        assert!(rt.state.cfg_snapshot.onejev_enabled);

        rt.click("sidebar-ultra-fast");
        assert!(!rt.state.cfg_snapshot.ultra_fast_mode);

        rt.click("nav-models");
        rt.frame(0.);
        let mut compact = CompanionState::preview_demo();
        compact.runs.clear();
        let mut small = preview_runtime(compact, (390., 700.), 1.);
        small.frame(0.);
        assert!(small.find("sidebar-ultra-fast").is_none());
        small.click("home-ultra-fast");
        assert!(small.state.cfg_snapshot.ultra_fast_mode);

        assert!(rt.find("ultra-fast-settings").is_some());
        rt.click("sw-ultra-fast");
        assert!(rt.state.cfg_snapshot.ultra_fast_mode);
    }

    #[test]
    fn close_before_the_tray_settles_defers_instead_of_quitting() {
        use crate::notch::TrayState;
        // The decision table: only a settled tray (ready or
        // failed) decides hide-vs-quit; pending defers.
        assert_eq!(close_decision(true, TrayState::Ready), CloseDecision::Hide);
        assert_eq!(close_decision(true, TrayState::Pending), CloseDecision::Defer);
        assert_eq!(close_decision(true, TrayState::Failed), CloseDecision::Close,
            "no tray to return from: closing quits");
        assert_eq!(close_decision(false, TrayState::Ready), CloseDecision::Close);
        assert_eq!(close_decision(false, TrayState::Pending), CloseDecision::Close);
        // No notch thread runs in tests, so the tray attempt is
        // still outstanding: a system close defers (and queues
        // the hide) rather than quitting despite Close-to-tray.
        let mut rt = runtime(true);
        let mut response = CloseResponse::Close;
        rt.update(|s, tx| response = handle_close_request(s, tx));
        assert_eq!(response, CloseResponse::Defer);
        assert!(rt.state.background_hide.load(Ordering::SeqCst),
            "the deferred hide is queued on the tray settling");
    }

    #[test]
    fn failed_tray_add_clears_the_pending_background_hide() {
        // on_tray_ready drops its callback when the add fails, so
        // the pending flag stayed set forever and the pulse loop
        // sampled engagement (a UI update) every 120 ms for the
        // life of the process. Settling must consume the flag
        // either way; only a ready tray hides.
        let pending = AtomicBool::new(true);
        assert!(!consume_background_hide(&pending, false), "failed tray never hides");
        assert!(!pending.load(Ordering::SeqCst), "pending flag cleared on failure");
        let pending = AtomicBool::new(true);
        assert!(consume_background_hide(&pending, true));
        assert!(!pending.load(Ordering::SeqCst));
        let pending = AtomicBool::new(false);
        assert!(!consume_background_hide(&pending, true), "cancelled hide stays cancelled");
    }

    #[test]
    fn manual_interaction_cancels_a_pending_tray_hide() {
        let mut state = CompanionState::preview_demo();
        state.background_hide.store(true, Ordering::SeqCst);
        assert!(!state.user_engaged(), "idle background window is not engaged");
        state.goal_edit = TextEdit::new("open calculator");
        assert!(state.user_engaged(), "typing in the composer is engagement");
        state.note_manual_interaction();
        assert!(!state.background_hide.load(Ordering::SeqCst),
            "manual use cancels the pending hide");
        // Tab/page/menu engagement counts too.
        let mut state = CompanionState::preview_demo();
        state.tab = ActiveTab::Models;
        assert!(state.user_engaged());
        let mut state = CompanionState::preview_demo();
        state.setup_page = Some(1);
        assert!(state.user_engaged(), "advancing setup is engagement");
    }

    #[test]
    fn sidebar_shows_v5_brand_and_feedback_button_below_model_selection() {
        assert_eq!(APP_SHORT_VERSION, "v5.0");
        assert_eq!(FEEDBACK_FORM_URL, "https://forms.gle/5bHhbgA2NSRwJCUM9");
        let mut rt = preview_runtime(CompanionState::preview_demo(), (1140., 720.), 1.);
        rt.frame(0.);
        let elements = rt.elements();
        let rect = |key| elements.iter().find(|e| e.key.as_deref() == Some(key)).unwrap().rect;
        let model_r = rect("sidebar-model");
        let fb_r = rect("sidebar-feedback");
        assert!(
            fb_r[1] >= model_r[1] + model_r[3],
            "feedback button ({fb_r:?}) must sit below model selector ({model_r:?})"
        );
        rt.click("sidebar-feedback");
        assert!(rt.state.toast.as_deref().is_some_and(|t| t.contains("Feedback / Complaints")));
    }
}
