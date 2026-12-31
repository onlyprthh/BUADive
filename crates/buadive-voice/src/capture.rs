use crate::corrector::ContextSpeechCorrector;
use crate::ffi::TranscribeEngine;
use crate::resampler::Resampler16k;
use crate::ring::AudioRingBuffer;
use crate::silero::VadEngine;
use crate::speaker::{SpeakerProfile, SpeakerVerdict, SpeakerVerifier};
use crate::speech_out::SpeechFeedbackGuard;
use crate::steerer::{classify_speech_signal, IncrementalWordSteerer, SteerDecision};
use anyhow::{anyhow, Result};
use buadive_core::{SteerEvent, SteerSignal, SteeringHub, VoiceConfig};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use parking_lot::RwLock;
use std::path::Path;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Default)]
pub struct VoiceUiState {
    pub ready: bool,
    pub listening: bool,
    /// True when the local STT model was automatically unloaded after inactivity to free RAM.
    /// Pressing the mic shortcut reloads it seamlessly on demand.
    pub unloaded_idle: bool,
    /// True during the brief ~500ms window while an unloaded STT model is reloading into RAM.
    pub reloading: bool,
    pub mic_name: String,
    pub backend_label: String,
    pub partial_transcript: String,
    pub last_heard: String,
    #[cfg(target_os = "linux")]
    /// Only actual VAD frames refresh the indicator, never background RMS.
    pub last_voice_frame: Option<Instant>,
    pub rms_level: f32,
    pub waveform: [f32; 16],
    pub last_error: Option<String>,
}

impl VoiceUiState {
    /// Copies `other` into `self` reusing existing string capacity, so
    /// per-frame snapshots allocate nothing once warm.
    pub fn assign_from(&mut self, other: &VoiceUiState) {
        self.ready = other.ready;
        self.listening = other.listening;
        self.unloaded_idle = other.unloaded_idle;
        self.reloading = other.reloading;
        self.mic_name.clone_from(&other.mic_name);
        self.backend_label.clone_from(&other.backend_label);
        self.partial_transcript.clone_from(&other.partial_transcript);
        self.last_heard.clone_from(&other.last_heard);
        #[cfg(target_os = "linux")]
        {
            self.last_voice_frame = other.last_voice_frame;
        }
        self.rms_level = other.rms_level;
        self.waveform = other.waveform;
        match (&mut self.last_error, &other.last_error) {
            (Some(dst), Some(src)) => dst.clone_from(src),
            (dst, src) => *dst = src.clone(),
        }
    }
}

enum VoiceCmd {
    Reload(VoiceConfig),
    StartListening,
    StopListening,
    SetDevice(Option<String>),
    Shutdown,
}

/// Consecutive 35 ms recv timeouts with no PCM at all before the mic is
/// declared dead. Sound (even silence) arrives continuously on macOS and
/// Windows WASAPI, so a long total gap means the device vanished / was
/// revoked — previously only macOS detected this and Windows hung in
/// "listening" forever. Windows gets a longer bound (~10 s vs ~3.5 s)
/// because WASAPI shared-mode period jitter is larger. Linux backends may
/// legitimately deliver nothing while muted at the OS level, so no bound.
#[cfg(target_os = "macos")]
const MIC_GAP_LIMIT: Option<u32> = Some(100);
#[cfg(windows)]
const MIC_GAP_LIMIT: Option<u32> = Some(286);
#[cfg(not(any(target_os = "macos", windows)))]
const MIC_GAP_LIMIT: Option<u32> = None;

fn mic_gap_dead(missed: u32, limit: Option<u32>) -> bool {
    limit.is_some_and(|limit| missed >= limit)
}

/// Permission-style failures will not fix themselves by retrying: they are
/// terminal until the user grants access and presses the mic again.
fn mic_error_is_denied(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "access is denied",
        "access denied",
        "permission denied",
        "not authorized",
        "not authorised",
        "0x80070005", // E_ACCESSDENIED
        // AUDCLNT_E_DEVICE_INVALIDATED is deliberately absent: sleep /
        // USB replug invalidates endpoints transiently, and the bounded
        // backoff retry is exactly the recovery for it.
    ]
    .iter()
    .any(|needle| m.contains(needle))
}

/// Exponential backoff for transient mic failures; `None` = terminal state
/// (stop retrying, surface the error, wait for the user to re-enable).
fn mic_retry_delay(consecutive_failures: u32) -> Option<Duration> {
    match consecutive_failures {
        0 => Some(Duration::ZERO),
        1 => Some(Duration::from_secs(2)),
        2 => Some(Duration::from_secs(4)),
        3 => Some(Duration::from_secs(8)),
        4 => Some(Duration::from_secs(16)),
        _ => None,
    }
}

/// Generation-fenced voice-confirm intercept.
///
/// The old bare `AtomicBool` + transcript pair routed by *when a
/// partial was processed*, not by *when the speech began*: an
/// utterance already in flight when the consent card appeared kept
/// writing its cumulative transcript (words spoken before the
/// question existed) into the card, a re-armed card could inherit
/// the previous answer from the same utterance, and speech begun
/// for the card could steer as a fresh command after it closed.
/// Every `set` (arm or disarm) therefore bumps a generation, each
/// utterance is stamped with the generation at its audio onset,
/// and only speech stamped with the still-current active
/// generation may write the transcript. Speech stamped with any
/// other generation is quarantined for the rest of that utterance:
/// it neither answers a card it predates nor steers after one it
/// was spoken for. The next utterance (after a pause) routes
/// normally, so the user simply repeats the answer/command.
///
/// Writes and `set` serialize on the transcript lock, so a write
/// racing an arm/disarm either lands before it (and is cleared by
/// it) or sees the new generation and is refused — there is no
/// window where a stale partial lands after the clear.
pub(crate) struct ConfirmIntercept {
    /// `(generation << 1) | active`.
    state: AtomicU64,
    transcript: RwLock<String>,
    armed_at: RwLock<Option<Instant>>,
}

/// The confirm generation an utterance began under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ConfirmStamp {
    generation: u64,
    active: bool,
    /// Audio onset predates the arm instant (VAD caught the speech
    /// late and replayed pre-roll from before the card).
    began_before_arm: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfirmRoute {
    /// Speech begun for the currently-armed card; may write it.
    Confirm(u64),
    /// No card intervened in this utterance; normal steering.
    Steer,
    /// A card armed/disarmed/re-armed during this utterance (or
    /// its audio predates the arm): neither answer nor steer.
    Quarantine,
}

impl ConfirmIntercept {
    pub(crate) fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            transcript: RwLock::new(String::new()),
            armed_at: RwLock::new(None),
        }
    }

    pub(crate) fn set(&self, active: bool) {
        // Disarming an already-disarmed intercept is a no-op, not a
        // new generation: a redundant disarm (double guard drop,
        // cleanup paths) otherwise quarantined speech already in
        // flight for its whole utterance over a card that never
        // existed. Arming always fences, even re-arming.
        if !active && self.state.load(Ordering::Relaxed) & 1 == 0 {
            return;
        }
        // Lock order is always transcript -> armed_at; `offer`
        // takes only the transcript lock and `snapshot` only
        // armed_at, so no ordering cycle exists.
        let mut transcript = self.transcript.write();
        // Authoritative re-check under the lock: two concurrent
        // disarms must not both bump the generation.
        if !active && self.state.load(Ordering::Relaxed) & 1 == 0 {
            return;
        }
        transcript.clear();
        *self.armed_at.write() = if active { Some(Instant::now()) } else { None };
        let generation = (self.state.load(Ordering::Relaxed) >> 1) + 1;
        self.state
            .store((generation << 1) | u64::from(active), Ordering::SeqCst);
    }

    pub(crate) fn transcript(&self) -> String {
        self.transcript.read().clone()
    }

    /// Stamp speech beginning at `audio_onset` (estimated from the
    /// sample timeline, so decode backlog cannot move speech that
    /// predates the card to after it). Called once per onset, so
    /// the armed_at read lock is never on the per-frame path.
    pub(crate) fn snapshot(&self, audio_onset: Option<Instant>) -> ConfirmStamp {
        loop {
            let state = self.state.load(Ordering::SeqCst);
            let armed_at = *self.armed_at.read();
            if self.state.load(Ordering::SeqCst) != state {
                continue; // armed/disarmed mid-snapshot; re-read a consistent pair
            }
            let active = state & 1 == 1;
            return ConfirmStamp {
                generation: state >> 1,
                active,
                began_before_arm: active
                    && matches!((armed_at, audio_onset), (Some(armed), Some(onset)) if onset < armed),
            };
        }
    }

    /// One atomic load; called on partial/final text changes, the
    /// same points that previously loaded the intercept bool.
    pub(crate) fn route(&self, stamp: ConfirmStamp) -> ConfirmRoute {
        let state = self.state.load(Ordering::Relaxed);
        if stamp.generation != state >> 1 || stamp.began_before_arm {
            ConfirmRoute::Quarantine
        } else if stamp.active {
            ConfirmRoute::Confirm(stamp.generation)
        } else {
            ConfirmRoute::Steer
        }
    }

    /// Write the card transcript iff `generation` is still the
    /// armed generation. The check runs under the same lock `set`
    /// clears under, closing the write-after-clear race.
    pub(crate) fn offer(&self, generation: u64, text: &str) -> bool {
        let mut transcript = self.transcript.write();
        if self.state.load(Ordering::Relaxed) != (generation << 1) | 1 {
            return false;
        }
        transcript.clear();
        transcript.push_str(text);
        true
    }
}

/// Bounded tail of the most recent active-utterance frames, kept so
/// a hard-cap split can seed the continuation segment with ~1 s of
/// overlap audio (see `CapContinuation`). Pushed every active frame
/// (512 f32 = 2 KB memcpy per 32 ms while speaking, recycled
/// buffers, no allocation once warm); never pushed in silence, so
/// the always-listening idle path is unchanged.
struct FrameTail {
    frames: VecDeque<(bool, Vec<f32>)>,
    capacity: usize,
}

impl FrameTail {
    fn new(capacity: usize) -> Self {
        Self { frames: VecDeque::with_capacity(capacity + 1), capacity: capacity.max(1) }
    }

    fn push(&mut self, voiced: bool, samples: &[f32]) {
        let mut buf = if self.frames.len() >= self.capacity {
            self.frames.pop_front().map(|(_, buf)| buf).unwrap_or_default()
        } else {
            Vec::new()
        };
        buf.clear();
        buf.extend_from_slice(samples);
        self.frames.push_back((voiced, buf));
    }

    fn take(&mut self) -> Vec<(bool, Vec<f32>)> {
        self.frames.drain(..).collect()
    }

    fn clear(&mut self) {
        self.frames.clear();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.frames.len()
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }
}

/// State carried across a hard-cap (~28.8 s) utterance split.
///
/// The cap used to finalize and reset with the continuation lead
/// holding only the current frame: a word the cap cut was sealed
/// as a fragment in the first final and re-heard without its onset
/// in the second, losing or duplicating speech. Now the split is
/// a segment boundary of the *same* speech act, mirroring the
/// windowed decoder's hard-cap commit one level up: the trailing
/// possibly-cut word is held out of the sealed final, the last
/// ~1 s of audio seeds the continuation so that word is re-decoded
/// whole, overlap repeats are deduped against the sealed suffix,
/// and the confirm stamp / cancel epoch / audience context are
/// inherited instead of re-derived at a fake new onset. If speech
/// does not resume within the silence limit, the held word is
/// flushed as the continuation final so it is never lost.
struct CapContinuation {
    stamp: ConfirmStamp,
    speech_epoch: u64,
    active_at_onset: bool,
    utterance_onset_ms: Option<u64>,
    stop_dispatched: bool,
    /// Last words of the sealed segment, for overlap dedupe.
    sealed_suffix: String,
    /// Cumulative sealed confirm text (confirm route only).
    confirm_prefix: String,
    /// Trailing word held out of the sealed final (may be empty
    /// when the cap landed in a pause).
    held: String,
    /// The sealed segment was accepted (steered / answered), so
    /// the continuation fragment inherits that verdict instead of
    /// being re-gated as an unaddressed aside.
    accepted: bool,
    /// Quiet frames since the cap while awaiting resumption.
    quiet_frames: usize,
}

/// Split cap-final text into the part safe to seal and the held
/// trailing word. A cap landing in a real pause (>= 4 quiet
/// frames, 128 ms) sits on a word boundary and seals everything;
/// overlap dedupe still stops the continuation repeating it.
fn split_cap_text(text: &str, quiet_frames: usize) -> (String, String) {
    if quiet_frames >= 4 {
        return (text.trim().to_string(), String::new());
    }
    let (sealed, held) = crate::ffi::split_held_tail(text);
    (sealed.to_string(), held.to_string())
}

/// Continuation segment text with the words the overlap audio
/// repeats from the sealed suffix removed (at most six: one second
/// of fast Hindi is more than four short words).
fn continuation_segment_text(sealed_suffix: &str, segment: &str) -> String {
    let suffix: Vec<&str> = sealed_suffix.split_whitespace().collect();
    let prefix: Vec<&str> = segment.split_whitespace().take(6).collect();
    let max = suffix.len().min(prefix.len());
    let overlap = (1..=max)
        .rev()
        .find(|&k| {
            suffix[suffix.len() - k..]
                .iter()
                .zip(&prefix[..k])
                .all(|(a, b)| crate::ffi::overlap_token_eq(a, b))
        })
        .unwrap_or(0);
    segment.split_whitespace().skip(overlap).collect::<Vec<_>>().join(" ")
}

/// Cumulative confirm text across a cap split.
fn continuation_confirm_text(prefix: &str, segment: &str) -> String {
    crate::ffi::join_overlap(prefix, segment)
}

/// Last `n` words of `text`, for the sealed-suffix dedupe context.
fn last_words(text: &str, n: usize) -> String {
    let words: Vec<&str> = text.split_whitespace().collect();
    words[words.len().saturating_sub(n)..].join(" ")
}

/// Bounded PCM queue between the audio callback and the decode loop.
///
/// The old `sync_channel(1024)` + `try_send` dropped the *newest* chunk
/// once a decode backlog filled ~10 s: the latest speech — the user's
/// current intent — was exactly what vanished, while stale audio kept
/// decoding. This queue bounds total samples (~10 s at 16 kHz) and, on
/// overflow, evicts the oldest non-speech chunk first, then the oldest
/// chunk overall; the newest chunk is never evicted (an oversized
/// single chunk keeps its tail). Small chunks coalesce toward one
/// 512-sample frame so the queue holds frames, not 10 ms fragments.
/// `send` never blocks the audio callback beyond a short mutex, and
/// `recv_timeout` mirrors the old channel's Timeout/Disconnected
/// semantics, so no latency is added on either side.
pub(crate) const PCM_CAPACITY_SAMPLES: usize = 160_000; // ~10 s at 16 kHz
const PCM_COALESCE_SAMPLES: usize = 512;
/// RMS floor for "speech" when choosing an eviction victim; the same
/// audible-energy threshold the windowed decoder uses for soft tails.
const PCM_SPEECH_RMS: f32 = 0.002;

struct PcmChunk {
    samples: Vec<f32>,
    speech: bool,
}

struct PcmState {
    chunks: std::collections::VecDeque<PcmChunk>,
    samples: usize,
    senders: usize,
    receiver_alive: bool,
    /// Set by the stream error callback when the device vanishes:
    /// queued audio still drains, then the receiver disconnects at
    /// once instead of after the mic-gap detector (~10 s on Windows).
    closed: bool,
    /// Chunk buffers handed back by the receiver (and evicted chunks),
    /// reused by the next send so the audio callback allocates nothing
    /// per callback in steady state. Bounded: a backlog drain must not
    /// pin unbounded spare capacity.
    free: Vec<Vec<f32>>,
}

const PCM_FREE_BUFFERS: usize = 8;

struct PcmInner {
    state: parking_lot::Mutex<PcmState>,
    ready: parking_lot::Condvar,
    capacity: usize,
}

pub(crate) struct PcmSender(Arc<PcmInner>);
pub(crate) struct PcmReceiver(Arc<PcmInner>);

pub(crate) fn pcm_channel(capacity_samples: usize) -> (PcmSender, PcmReceiver) {
    let inner = Arc::new(PcmInner {
        state: parking_lot::Mutex::new(PcmState {
            chunks: std::collections::VecDeque::new(),
            samples: 0,
            senders: 1,
            receiver_alive: true,
            closed: false,
            free: Vec::new(),
        }),
        ready: parking_lot::Condvar::new(),
        capacity: capacity_samples.max(1),
    });
    (PcmSender(Arc::clone(&inner)), PcmReceiver(inner))
}

fn pcm_is_speech(samples: &[f32]) -> bool {
    // Mean-square against the squared floor, exiting as soon as the
    // chunk is provably speech: this runs in the audio callback.
    let limit = PCM_SPEECH_RMS * PCM_SPEECH_RMS * samples.len() as f32;
    let mut sum = 0.0f32;
    for s in samples {
        if s.is_finite() {
            sum += s * s;
            if sum >= limit {
                return true;
            }
        }
    }
    false
}

impl PcmSender {
    pub(crate) fn send_slice(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let speech = pcm_is_speech(samples);
        let mut state = self.0.state.lock();
        if !state.receiver_alive || state.closed {
            return;
        }
        // (lock released before notify below so the decode loop wakes
        // uncontended instead of queueing on this mutex)
        state.samples += samples.len();
        let coalesce = matches!(state.chunks.back(), Some(back)
            if back.samples.len() + samples.len() <= PCM_COALESCE_SAMPLES);
        if coalesce {
            let back = state.chunks.back_mut().expect("coalesce target");
            back.speech |= speech;
            back.samples.extend_from_slice(samples);
        } else {
            let mut buf = state.free.pop().unwrap_or_default();
            buf.clear();
            buf.extend_from_slice(samples);
            state.chunks.push_back(PcmChunk { samples: buf, speech });
        }
        // Evict until bounded, oldest non-speech first. The newest
        // chunk (back) is never a victim: losing the latest speech to
        // preserve stale audio was the bug.
        while state.samples > self.0.capacity {
            let victim = state
                .chunks
                .iter()
                .take(state.chunks.len().saturating_sub(1))
                .position(|chunk| !chunk.speech)
                .or(if state.chunks.len() > 1 { Some(0) } else { None });
            match victim {
                Some(index) => {
                    let evicted = state.chunks.remove(index).expect("victim index");
                    state.samples -= evicted.samples.len();
                    if state.free.len() < PCM_FREE_BUFFERS {
                        state.free.push(evicted.samples);
                    }
                }
                None => {
                    // Only the newest chunk remains and it alone exceeds
                    // capacity: keep its tail, the latest speech.
                    let excess = state.samples - self.0.capacity;
                    let back = state.chunks.back_mut().expect("newest chunk");
                    back.samples.drain(..excess.min(back.samples.len()));
                    state.samples = self.0.capacity;
                }
            }
        }
        drop(state);
        self.0.ready.notify_one();
    }
}

impl PcmSender {
    /// Device gone: stop accepting audio and wake the receiver so it
    /// drains what is queued and then reports Disconnected.
    pub(crate) fn close(&self) {
        self.0.state.lock().closed = true;
        self.0.ready.notify_all();
    }
}

impl Clone for PcmSender {
    fn clone(&self) -> Self {
        self.0.state.lock().senders += 1;
        Self(Arc::clone(&self.0))
    }
}

impl Drop for PcmSender {
    fn drop(&mut self) {
        let last = {
            let mut state = self.0.state.lock();
            state.senders = state.senders.saturating_sub(1);
            state.senders == 0
        };
        if last {
            self.0.ready.notify_all();
        }
    }
}

impl PcmReceiver {
    pub(crate) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> std::result::Result<Vec<f32>, mpsc::RecvTimeoutError> {
        let mut state = self.0.state.lock();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(chunk) = state.chunks.pop_front() {
                state.samples -= chunk.samples.len();
                return Ok(chunk.samples);
            }
            if state.senders == 0 || state.closed {
                return Err(mpsc::RecvTimeoutError::Disconnected);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(mpsc::RecvTimeoutError::Timeout);
            }
            self.0.ready.wait_for(&mut state, remaining);
        }
    }

    // Used by the macOS quiet-mic drain and tests.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn try_recv(&self) -> std::result::Result<Vec<f32>, mpsc::TryRecvError> {
        let mut state = self.0.state.lock();
        match state.chunks.pop_front() {
            Some(chunk) => {
                state.samples -= chunk.samples.len();
                Ok(chunk.samples)
            }
            None if state.senders == 0 || state.closed => {
                Err(mpsc::TryRecvError::Disconnected)
            }
            None => Err(mpsc::TryRecvError::Empty),
        }
    }

    /// Hands a consumed chunk's buffer back for reuse by the sender.
    pub(crate) fn recycle(&self, mut buf: Vec<f32>) {
        buf.clear();
        let mut state = self.0.state.lock();
        if state.free.len() < PCM_FREE_BUFFERS {
            state.free.push(buf);
        }
    }

    /// Samples still queued behind the decode loop; the confirm
    /// onset anchor uses it once per utterance onset.
    pub(crate) fn queued_samples(&self) -> usize {
        self.0.state.lock().samples
    }
}

impl Drop for PcmReceiver {
    fn drop(&mut self) {
        self.0.state.lock().receiver_alive = false;
    }
}

/// Enumerates all Windows WASAPI input microphones (deduplicated, with the system default listed first).
pub fn list_input_devices() -> Vec<String> {
    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|d| d.name().ok());
    let mut names = Vec::new();
    if let Some(ref def) = default_name {
        names.push(def.clone());
    }
    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Ok(name) = d.name() {
                if !name.trim().is_empty() && !names.iter().any(|existing| existing == &name) {
                    names.push(name);
                }
            }
        }
    }
    names
}

fn select_input_device(preferred: Option<&str>) -> Result<cpal::Device> {
    let host = cpal::default_host();
    if let Some(target) = preferred.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(devs) = host.input_devices() {
            for d in devs {
                if d.name().ok().as_deref() == Some(target) {
                    return Ok(d);
                }
            }
        }
        tracing::warn!(
            "Preferred microphone {:?} not found; falling back to system default",
            target
        );
    }
    host.default_input_device()
        .ok_or_else(|| anyhow!("no default microphone found"))
}

/// Manages true always-listening local WASAPI microphone capture, anti-aliased 16 kHz resampling,
/// Moonshine Medium / local streaming STT (`transcribe.dll`), pre-speech buffered VAD,
/// and live ~3-word mid-flight steering into `SteeringHub`.
#[derive(Clone)]
pub struct VoiceEngine {
    tx: mpsc::Sender<VoiceCmd>,
    ui_state: Arc<RwLock<VoiceUiState>>,
    listening_flag: Arc<AtomicBool>,
    confirm: Arc<ConfirmIntercept>,
    corrector: ContextSpeechCorrector,
    speech_guard: SpeechFeedbackGuard,
}

impl VoiceEngine {
    pub fn start(cfg: VoiceConfig, hub: SteeringHub) -> Self {
        let (tx, rx) = mpsc::channel::<VoiceCmd>();
        let ui_state = Arc::new(RwLock::new(VoiceUiState {
            backend_label: "Initializing local STT...".into(),
            ..Default::default()
        }));
        let listening_flag = Arc::new(AtomicBool::new(false));
        let confirm = Arc::new(ConfirmIntercept::new());
        let corrector = ContextSpeechCorrector::new();
        let speech_guard = SpeechFeedbackGuard::new(cfg.feedback_mode);

        let ui_bg = Arc::clone(&ui_state);
        let flag_bg = Arc::clone(&listening_flag);
        let confirm_bg = Arc::clone(&confirm);
        let corr_bg = corrector.clone();
        let guard_bg = speech_guard.clone();
        std::thread::Builder::new()
            .name("buadive-voice-worker".into())
            .spawn(move || {
                run_voice_worker(
                    cfg,
                    hub,
                    rx,
                    ui_bg,
                    flag_bg,
                    confirm_bg,
                    corr_bg,
                    guard_bg,
                );
            })
            .ok();

        Self {
            tx,
            ui_state,
            listening_flag,
            confirm,
            corrector,
            speech_guard,
        }
    }

    /// Routes live STT transcripts into the human confirmation popup without sending
    /// `"yes"` / `"no"` as a new agent task into `SteeringHub`.
    pub fn set_confirm_intercept(&self, active: bool) {
        self.confirm.set(active);
    }

    pub fn confirm_transcript(&self) -> String {
        self.confirm.transcript()
    }

    pub fn corrector(&self) -> &ContextSpeechCorrector {
        &self.corrector
    }

    pub fn speech_guard(&self) -> &SpeechFeedbackGuard {
        &self.speech_guard
    }

    pub fn reload(&self, config: VoiceConfig) {
        let _ = self.tx.send(VoiceCmd::Reload(config));
    }

    pub fn start_listening(&self) {
        self.listening_flag.store(true, Ordering::SeqCst);
        let _ = self.tx.send(VoiceCmd::StartListening);
    }

    pub fn stop_listening(&self) {
        self.listening_flag.store(false, Ordering::SeqCst);
        let _ = self.tx.send(VoiceCmd::StopListening);
    }

    /// Preserve the current listening state when selecting an input device.
    pub fn set_input_device(&self, device_name: Option<String>) {
        let _ = self.tx.send(VoiceCmd::SetDevice(device_name));
    }

    pub fn toggle_listening(&self) -> bool {
        if self.is_listening() {
            self.stop_listening();
            false
        } else {
            self.start_listening();
            true
        }
    }

    pub fn is_listening(&self) -> bool {
        self.listening_flag.load(Ordering::SeqCst)
    }

    pub fn ui_state(&self) -> VoiceUiState {
        self.ui_state.read().clone()
    }

    /// Snapshot into a caller-owned buffer (see `assign_from`): the
    /// notch/companion frame paths reuse one buffer instead of
    /// cloning five heap strings per frame.
    pub fn ui_state_into(&self, out: &mut VoiceUiState) {
        out.assign_from(&self.ui_state.read());
    }

    /// Single-field reads without cloning the whole snapshot.
    pub fn is_ready(&self) -> bool {
        self.ui_state.read().ready
    }

    pub fn partial_transcript_is_empty(&self) -> bool {
        self.ui_state.read().partial_transcript.trim().is_empty()
    }

    pub fn shutdown(&self) {
        self.listening_flag.store(false, Ordering::SeqCst);
        let _ = self.tx.send(VoiceCmd::Shutdown);
    }
}

/// On a config reload, a runtime device pick stands unless the settings
/// value itself changed.
fn reload_device_choice(
    old_cfg_device: &Option<String>,
    new_cfg_device: &Option<String>,
    selected_device: &mut Option<String>,
    device_overridden: &mut bool,
) {
    if old_cfg_device != new_cfg_device {
        *selected_device = new_cfg_device.clone();
        *device_overridden = false;
    }
}

#[allow(clippy::too_many_arguments)]
fn run_voice_worker(
    cfg: VoiceConfig,
    hub: SteeringHub,
    cmd_rx: mpsc::Receiver<VoiceCmd>,
    ui: Arc<RwLock<VoiceUiState>>,
    listening_flag: Arc<AtomicBool>,
    confirm: Arc<ConfirmIntercept>,
    corrector: ContextSpeechCorrector,
    speech_guard: SpeechFeedbackGuard,
) {
    let mut cfg = cfg;
    // Automatic listening on startup is distinct from turning on the mic.
    // Preserve an explicit activation across model reloads and device changes.
    let mut user_activated = false;
    // A runtime device pick (SetDevice) survives config reloads; only a
    // settings change to input_device itself replaces it. Previously
    // every reload silently reset the mic to the config default.
    let mut selected_device: Option<String> = cfg.input_device.clone();
    let mut device_overridden = false;
    loop {
        let Some(next) = run_with_config(
            &cfg,
            &hub,
            &cmd_rx,
            &ui,
            &listening_flag,
            &confirm,
            &corrector,
            &speech_guard,
            &mut selected_device,
            &mut device_overridden,
            &mut user_activated,
        ) else {
            break;
        };
        reload_device_choice(
            &cfg.input_device,
            &next.input_device,
            &mut selected_device,
            &mut device_overridden,
        );
        cfg = next;
    }
}

#[allow(clippy::too_many_arguments)]
fn run_with_config(
    cfg: &VoiceConfig,
    hub: &SteeringHub,
    cmd_rx: &mpsc::Receiver<VoiceCmd>,
    ui: &Arc<RwLock<VoiceUiState>>,
    listening_flag: &Arc<AtomicBool>,
    confirm: &Arc<ConfirmIntercept>,
    corrector: &ContextSpeechCorrector,
    speech_guard: &SpeechFeedbackGuard,
    selected_device: &mut Option<String>,
    device_overridden: &mut bool,
    user_activated: &mut bool,
) -> Option<VoiceConfig> {
    speech_guard.set_mode(cfg.feedback_mode);
    let profile = SpeakerProfile::load(&SpeakerProfile::default_path());
    let speaker_verifier = SpeakerVerifier::new(
        cfg.speaker_filter_enabled,
        cfg.speaker_threshold,
        profile,
    );
    let mut engine: Option<TranscribeEngine> = None;
    let mut active_backend_label = String::new();
    let mut unloaded_for_idle = false;
    if cfg.enabled {
        match TranscribeEngine::load_for_voice(cfg) {
            Ok(eng) => {
                let label = format!("{} (transcribe.cpp {})", eng.model_label(), eng.version());
                tracing::info!("Local STT ready: {}", label);
                active_backend_label = label.clone();
                let mut st = ui.write();
                st.ready = true;
                st.unloaded_idle = false;
                st.reloading = false;
                st.backend_label = label;
                st.last_error = None;
                engine = Some(eng);
            }
            Err(e) => {
                tracing::warn!("Local STT unavailable (text steering still active): {e:#}");
                let mut st = ui.write();
                st.ready = false;
                st.unloaded_idle = false;
                st.reloading = false;
                st.backend_label = "Text mode (local speech model unavailable)".into();
                st.last_error = Some(format!("{e:#}"));
            }
        }
    } else {
        let mut st = ui.write();
        st.unloaded_idle = false;
        st.reloading = false;
        st.backend_label = "Voice disabled in settings".into();
    }

    let mut steerer = IncrementalWordSteerer::new(cfg.steer_word_stride);
    let mut vad: Option<VadEngine> = Some(VadEngine::load_or_fallback(
        Path::new(&cfg.vad_model_path),
        cfg.vad_silence_ms.clamp(380, 1100),
        32,
    ));

    let mut idle_since = Instant::now();
    let mut mic_failures: u32 = 0;

    #[cfg(target_os = "macos")]
    let mut quiet_mic = None;
    #[cfg(target_os = "macos")]
    if engine.is_some() && crate::echo::microphone_allowed() {
        if let Ok(name) = select_input_device(selected_device.as_deref()).and_then(|d| Ok(d.name()?)) {
            prepare_quiet_mic(&mut quiet_mic, &name);
        }
    }

    // Auto-start true always-listening mode as soon as local STT is ready!
    if engine.is_some() && cfg.always_listening {
        listening_flag.store(true, Ordering::SeqCst);
    }

    loop {
        if listening_flag.load(Ordering::SeqCst) {
            // If the STT model was unloaded during idle standby, reload it seamlessly on demand!
            if engine.is_none() && unloaded_for_idle && cfg.enabled {
                {
                    let mut st = ui.write();
                    st.reloading = true;
                    st.backend_label = "Loading speech model…".into();
                    st.last_error = None;
                }
                match TranscribeEngine::load_for_voice(cfg) {
                    Ok(eng) => {
                        let label = format!("{} (transcribe.cpp {})", eng.model_label(), eng.version());
                        tracing::info!("Reloaded local STT on shortcut wake: {}", label);
                        active_backend_label = label.clone();
                        engine = Some(eng);
                        vad = Some(VadEngine::load_or_fallback(
                            Path::new(&cfg.vad_model_path),
                            cfg.vad_silence_ms.clamp(380, 1100),
                            32,
                        ));
                        unloaded_for_idle = false;
                        let mut st = ui.write();
                        st.ready = true;
                        st.unloaded_idle = false;
                        st.reloading = false;
                        st.backend_label = label;
                    }
                    Err(e) => {
                        tracing::error!("Failed to reload STT model on wake: {e:#}");
                        listening_flag.store(false, Ordering::SeqCst);
                        let mut st = ui.write();
                        st.ready = false;
                        st.reloading = false;
                        st.unloaded_idle = false;
                        st.last_error = Some(format!("Speech reload failed: {e:#}"));
                        continue;
                    }
                }
            }

            let Some(ref mut stt) = engine else {
                listening_flag.store(false, Ordering::SeqCst);
                continue;
            };
            let vad_ref = vad.get_or_insert_with(|| {
                VadEngine::load_or_fallback(
                    Path::new(&cfg.vad_model_path),
                    cfg.vad_silence_ms.clamp(380, 1100),
                    32,
                )
            });

            steerer.reset();
            // Preserve the learned ambient floor / degrade verdict
            // across unmute and device switches.
            vad_ref.reset_session();
            {
                let mut st = ui.write();
                st.listening = true;
                st.partial_transcript.clear();
                st.last_error = None;
            }

            let session_started = Instant::now();
            let res = run_continuous_listening(
                stt,
                &mut steerer,
                vad_ref,
                &hub,
                &ui,
                &listening_flag,
                &confirm,
                &cmd_rx,
                selected_device,
                device_overridden,
                cfg.raw_microphone,
                cfg.contextual_correction,
                corrector,
                &speaker_verifier,
                speech_guard,
                user_activated,
                #[cfg(target_os = "macos")]
                &mut quiet_mic,
            );

            stt.reset();
            idle_since = Instant::now();
            match res {
                Ok(ListenExit::Reload(cfg)) => return Some(cfg),
                Ok(_) => {
                    mic_failures = 0;
                    match res {
                        Ok(ListenExit::Shutdown) => {
                            let mut st = ui.write();
                            st.listening = false;
                            st.rms_level = 0.0;
                            st.waveform = [0.0; 16];
                            break;
                        }
                        Ok(ListenExit::SwitchDevice) => continue,
                        Ok(ListenExit::Muted) => {
                            *user_activated = false;
                            let mut st = ui.write();
                            st.listening = false;
                            st.rms_level = 0.0;
                            st.waveform = [0.0; 16];
                        }
                        _ => unreachable!(),
                    }
                }
                Err(e) => {
                    #[cfg(target_os = "macos")]
                    {
                        quiet_mic = None;
                    }
                    // A session that ran healthily for a while earns a fresh
                    // failure budget; rapid-fire failures escalate to terminal.
                    if session_started.elapsed() >= Duration::from_secs(30) {
                        mic_failures = 0;
                    }
                    mic_failures = mic_failures.saturating_add(1);
                    let denied = mic_error_is_denied(&format!("{e:#}"));
                    let delay = if denied { None } else { mic_retry_delay(mic_failures) };
                    tracing::error!(
                        "Always-listening mic stream error (failure {mic_failures}, denied={denied}): {e:#}"
                    );
                    match delay {
                        // Terminal: permission denied or retries exhausted. Stop
                        // the retry loop, say so, and wait for the user to press
                        // the mic again (StartListening resets the budget).
                        None => {
                            listening_flag.store(false, Ordering::SeqCst);
                            let mut st = ui.write();
                            st.listening = false;
                            st.rms_level = 0.0;
                            st.waveform = [0.0; 16];
                            st.last_error = Some(if denied {
                                format!("Microphone access denied — allow it in system settings, then press the mic again ({e:#})")
                            } else {
                                format!("Microphone unavailable after repeated failures — press the mic to retry ({e:#})")
                            });
                        }
                        Some(delay) => {
                            {
                                let mut st = ui.write();
                                st.listening = false;
                                st.rms_level = 0.0;
                                st.waveform = [0.0; 16];
                                st.last_error = Some(format!("Mic error: {e:#}"));
                            }
                            // Backoff waits on the command channel, not a
                            // blind sleep: reload/shutdown/mute act at
                            // once, and pressing the mic again (or picking
                            // another device) retries immediately instead
                            // of after up to 16 s of dead air.
                            let until = Instant::now() + delay;
                            while listening_flag.load(Ordering::SeqCst) {
                                let remaining = until.saturating_duration_since(Instant::now());
                                if remaining.is_zero() {
                                    break;
                                }
                                match cmd_rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                                    Ok(VoiceCmd::Reload(cfg)) => return Some(cfg),
                                    Ok(VoiceCmd::Shutdown) => {
                                        listening_flag.store(false, Ordering::SeqCst);
                                        return None;
                                    }
                                    Ok(VoiceCmd::StartListening) => {
                                        mic_failures = 0;
                                        *user_activated = true;
                                        break;
                                    }
                                    Ok(VoiceCmd::SetDevice(dev)) => {
                                        *selected_device = dev;
                                        *device_overridden = true;
                                        // A different device earns a
                                        // fresh failure budget: the
                                        // old device's failures must
                                        // not make the new one's first
                                        // failure terminal.
                                        mic_failures = 0;
                                        break;
                                    }
                                    Ok(VoiceCmd::StopListening) => {
                                        *user_activated = false;
                                        listening_flag.store(false, Ordering::SeqCst);
                                        break;
                                    }
                                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                                    Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }

        // Idle / muted: block on commands with 0% CPU usage; if `idle_unload_secs > 0` and
        // the STT model is still loaded in RAM, wake once when the timeout expires to free it!
        let cmd_res = if cfg.idle_unload_secs > 0 && engine.is_some() {
            let limit = Duration::from_secs(cfg.idle_unload_secs);
            let remaining = limit.saturating_sub(idle_since.elapsed());
            if remaining.is_zero() {
                Err(mpsc::RecvTimeoutError::Timeout)
            } else {
                cmd_rx.recv_timeout(remaining)
            }
        } else {
            cmd_rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        };

        match cmd_res {
            Ok(VoiceCmd::Reload(cfg)) => return Some(cfg),
            Ok(VoiceCmd::Shutdown) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if engine.take().is_some() {
                    vad = None;
                    unloaded_for_idle = true;
                    tracing::info!(
                        "Unloaded local STT model after {}s of inactivity to save RAM (will reload on shortcut)",
                        cfg.idle_unload_secs
                    );
                    let mut st = ui.write();
                    st.ready = true;
                    st.unloaded_idle = true;
                    st.reloading = false;
                    st.backend_label = if active_backend_label.is_empty() {
                        "Standby (model unloaded to save RAM)".into()
                    } else {
                        format!("{} · Standby (unloaded)", active_backend_label)
                    };
                }
            }
            Ok(VoiceCmd::StartListening) => {
                mic_failures = 0;
                if engine.is_some() || (unloaded_for_idle && cfg.enabled) {
                    *user_activated = true;
                    listening_flag.store(true, Ordering::SeqCst);
                } else {
                    listening_flag.store(false, Ordering::SeqCst);
                }
            }
            Ok(VoiceCmd::SetDevice(dev)) => {
                *selected_device = dev;
                *device_overridden = true;
            }
            Ok(VoiceCmd::StopListening) => {
                *user_activated = false;
                idle_since = Instant::now();
                listening_flag.store(false, Ordering::SeqCst);
                let mut st = ui.write();
                st.listening = false;
                st.rms_level = 0.0;
                st.waveform = [0.0; 16];
            }
        }
    }
    None
}

/// Sets up the microphone that leaves out the Mac's own sound. Without it the plain one is used.
#[cfg(target_os = "macos")]
fn prepare_quiet_mic(mic: &mut Option<crate::echo::QuietMic>, name: &str) {
    if mic.as_ref().is_none_or(|m| !m.fits(name)) {
        *mic = None;
        *mic = crate::echo::QuietMic::new(name)
            .inspect_err(|e| tracing::warn!("The Mac's own sound can't be left out of the microphone: {e:#}"))
            .ok();
    }
}

enum ListenExit {
    Reload(VoiceConfig),
    Muted,
    SwitchDevice,
    Shutdown,
}

/// Always use Windows WASAPI's native `default_input_config()` (e.g. 44.1 kHz or 48 kHz)
/// and resample cleanly with `Resampler16k`. Never override rate/channels on WASAPI shared mode!
/// A device reporting zero rate/channels would otherwise be
/// silently resampled as if it were 8 kHz mono (the resampler's
/// clamps), producing garbage transcription forever instead of a
/// mic error the retry/terminal path can surface.
fn validate_stream_config(sample_rate: u32, channels: u16) -> Result<()> {
    // Below 8 kHz the resampler's rate clamp silently re-times the
    // audio (a 4 kHz device decoded at double speed); absurd rates
    // or channel counts are a broken driver report. All surface as
    // mic errors the retry/terminal path can show, never as garbage
    // transcription. 384 kHz / 64 channels covers real interfaces.
    if !(8_000..=384_000).contains(&sample_rate) || channels == 0 || channels > 64 {
        return Err(anyhow!(
            "microphone reports {sample_rate} Hz / {channels} channels"
        ));
    }
    Ok(())
}

fn open_default_input_config(
    device: &cpal::Device,
) -> Result<(cpal::StreamConfig, cpal::SampleFormat)> {
    let def = device.default_input_config()?;
    validate_stream_config(def.sample_rate().0, def.channels())?;
    let fmt = def.sample_format();
    Ok((def.into(), fmt))
}

/// Stream error callback: a vanished device closes the PCM queue so
/// the listening loop fails over to retry/terminal immediately.
/// Backend-specific errors (xruns) only log; cpal keeps streaming.
fn stream_error_handler(pcm_tx: PcmSender) -> impl FnMut(cpal::StreamError) + Send + 'static {
    move |err| {
        if matches!(err, cpal::StreamError::DeviceNotAvailable) {
            tracing::warn!("cpal audio input device unavailable; closing mic queue");
            pcm_tx.close();
        } else {
            tracing::warn!("cpal audio input error: {err}");
        }
    }
}

/// Convert one callback of any cpal sample format into full-scale
/// f32, reusing the caller's buffer. Generic over `cpal::Sample` so
/// every format a device can report as its default (i8..i64,
/// u8..u64, f64) opens instead of failing the stream and burning
/// the mic retry budget to terminal.
fn convert_samples<T>(data: &[T], out: &mut Vec<f32>)
where
    T: cpal::Sample,
    f32: cpal::FromSample<T>,
{
    out.clear();
    out.extend(data.iter().map(|&s| <f32 as cpal::Sample>::from_sample(s)));
}

fn build_converted_input_stream<T>(
    device: &cpal::Device,
    stream_cfg: &cpal::StreamConfig,
    pcm_tx: PcmSender,
) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let mut resampler = Resampler16k::new(stream_cfg.sample_rate.0, stream_cfg.channels as usize);
    let mut f32s: Vec<f32> = Vec::new();
    let mut mono16: Vec<f32> = Vec::new();
    let err_fn = stream_error_handler(pcm_tx.clone());
    let stream = device.build_input_stream(
        stream_cfg,
        move |data: &[T], _| {
            convert_samples(data, &mut f32s);
            resampler.push_interleaved_into(&f32s, &mut mono16);
            pcm_tx.send_slice(&mono16);
        },
        err_fn,
        None,
    )?;
    Ok(stream)
}

fn build_resampled_input_stream(
    device: &cpal::Device,
    stream_cfg: &cpal::StreamConfig,
    sample_fmt: cpal::SampleFormat,
    pcm_tx: PcmSender,
) -> Result<cpal::Stream> {
    let src_rate = stream_cfg.sample_rate.0;
    let channels = stream_cfg.channels as usize;

    let stream = match sample_fmt {
        // Zero-copy fast path: WASAPI/CoreAudio shared mode is f32.
        cpal::SampleFormat::F32 => {
            let mut resampler = Resampler16k::new(src_rate, channels);
            let mut mono16: Vec<f32> = Vec::new();
            let err_fn = stream_error_handler(pcm_tx.clone());
            device.build_input_stream(
                stream_cfg,
                move |data: &[f32], _| {
                    resampler.push_interleaved_into(data, &mut mono16);
                    pcm_tx.send_slice(&mono16);
                },
                err_fn,
                None,
            )?
        }
        cpal::SampleFormat::I8 => {
            build_converted_input_stream::<i8>(device, stream_cfg, pcm_tx)?
        }
        cpal::SampleFormat::I16 => {
            build_converted_input_stream::<i16>(device, stream_cfg, pcm_tx)?
        }
        cpal::SampleFormat::I32 => {
            build_converted_input_stream::<i32>(device, stream_cfg, pcm_tx)?
        }
        cpal::SampleFormat::I64 => {
            build_converted_input_stream::<i64>(device, stream_cfg, pcm_tx)?
        }
        cpal::SampleFormat::U8 => {
            build_converted_input_stream::<u8>(device, stream_cfg, pcm_tx)?
        }
        cpal::SampleFormat::U16 => {
            build_converted_input_stream::<u16>(device, stream_cfg, pcm_tx)?
        }
        cpal::SampleFormat::U32 => {
            build_converted_input_stream::<u32>(device, stream_cfg, pcm_tx)?
        }
        cpal::SampleFormat::U64 => {
            build_converted_input_stream::<u64>(device, stream_cfg, pcm_tx)?
        }
        cpal::SampleFormat::F64 => {
            build_converted_input_stream::<f64>(device, stream_cfg, pcm_tx)?
        }
        other => return Err(anyhow!("unsupported mic sample format {:?}", other)),
    };
    Ok(stream)
}

/// Keeps the microphone on until it is dropped.
enum OpenMic {
    Shared { _stream: cpal::Stream },
    #[cfg(windows)]
    Raw { _mic: crate::raw_mic::RawMic },
}

/// Starts the microphone without the driver's effects.
#[cfg(windows)]
fn start_raw_mic(dev_name: &str) -> Result<(OpenMic, PcmReceiver)> {
    let (pcm_tx, pcm_rx) = pcm_channel(PCM_CAPACITY_SAMPLES);
    let mic = crate::raw_mic::RawMic::open(dev_name, move |rate, channels| {
        let mut resampler = Resampler16k::new(rate, channels);
        let mut mono16: Vec<f32> = Vec::new();
        move |data: &[f32]| {
            resampler.push_interleaved_into(data, &mut mono16);
            pcm_tx.send_slice(&mono16);
        }
    })?;
    tracing::info!(
        "Always-listening mic started without driver effects: {} ({}Hz, {}ch)",
        dev_name, mic.sample_rate, mic.channels
    );
    Ok((OpenMic::Raw { _mic: mic }, pcm_rx))
}

/// Starts the microphone as it is, with whatever it hears.
#[cfg_attr(not(windows), allow(unused_variables))]
fn start_plain_mic(device: &cpal::Device, dev_name: &str, raw: bool) -> Result<(OpenMic, PcmReceiver)> {
    #[cfg(windows)]
    if raw {
        match start_raw_mic(dev_name) {
            Ok(mic) => return Ok(mic),
            Err(e) => tracing::warn!("Using the microphone with the driver's effects: {e:#}"),
        }
    }
    let (stream_cfg, sample_fmt) = open_default_input_config(device)?;
    let src_rate = stream_cfg.sample_rate.0;
    let channels = stream_cfg.channels as usize;

    tracing::info!(
        "Always-listening mic started: {} ({}Hz, {}ch, {:?})",
        dev_name,
        src_rate,
        channels,
        sample_fmt
    );
    // Qwen3 can take seconds to decode a long window on a slow CPU, so
    // keep about 10 s; on overflow the queue evicts oldest non-speech
    // first and never the newest chunk (see PcmSender::send).
    let (pcm_tx, pcm_rx) = pcm_channel(PCM_CAPACITY_SAMPLES);
    let stream = build_resampled_input_stream(device, &stream_cfg, sample_fmt, pcm_tx)?;
    stream.play()?;
    Ok((OpenMic::Shared { _stream: stream }, pcm_rx))
}

/// Drains pending voice commands. Returns the exit to take, if any;
/// commands after an exit command stay queued for the next state, so a
/// rapid mute/unmute toggle is replayed in order instead of collapsing.
fn poll_voice_cmds(
    cmd_rx: &mpsc::Receiver<VoiceCmd>,
    listening_flag: &Arc<AtomicBool>,
    selected_device: &mut Option<String>,
    device_overridden: &mut bool,
    user_activated: &mut bool,
) -> Option<ListenExit> {
    while let Ok(c) = cmd_rx.try_recv() {
        match c {
            VoiceCmd::Reload(cfg) => return Some(ListenExit::Reload(cfg)),
            VoiceCmd::Shutdown => {
                listening_flag.store(false, Ordering::SeqCst);
                return Some(ListenExit::Shutdown);
            }
            VoiceCmd::StopListening => {
                listening_flag.store(false, Ordering::SeqCst);
                return Some(ListenExit::Muted);
            }
            VoiceCmd::SetDevice(dev) => {
                *selected_device = dev;
                *device_overridden = true;
                return Some(ListenExit::SwitchDevice);
            }
            VoiceCmd::StartListening => {
                *user_activated = true;
            }
        }
    }
    None
}

/// Runs ONE continuous always-listening mic session across unlimited utterances until muted, device-switched, or shutdown.
#[allow(clippy::too_many_arguments)]
fn run_continuous_listening(
    stt: &mut TranscribeEngine,
    steerer: &mut IncrementalWordSteerer,
    vad: &mut VadEngine,
    hub: &SteeringHub,
    ui: &Arc<RwLock<VoiceUiState>>,
    listening_flag: &Arc<AtomicBool>,
    confirm: &Arc<ConfirmIntercept>,
    cmd_rx: &mpsc::Receiver<VoiceCmd>,
    selected_device: &mut Option<String>,
    device_overridden: &mut bool,
    raw_microphone: bool,
    contextual_correction: bool,
    corrector: &ContextSpeechCorrector,
    speaker_verifier: &SpeakerVerifier,
    speech_guard: &SpeechFeedbackGuard,
    user_activated: &mut bool,
    #[cfg(target_os = "macos")] quiet_mic: &mut Option<crate::echo::QuietMic>,
) -> Result<ListenExit> {
    let device = select_input_device(selected_device.as_deref())?;
    let dev_name = device.name().unwrap_or_else(|_| "Default Mic".into());
    #[cfg(target_os = "macos")]
    let quiet = {
        prepare_quiet_mic(quiet_mic, &dev_name);
        quiet_mic.as_mut().map(|mic| mic.listen()).transpose()?
    };
    #[cfg(target_os = "macos")]
    let plain = if quiet.is_none() { Some(start_plain_mic(&device, &dev_name, raw_microphone)?) } else { None };
    #[cfg(not(target_os = "macos"))]
    let plain = Some(start_plain_mic(&device, &dev_name, raw_microphone)?);
    let pcm_rx = plain.as_ref().map(|(_, rx)| rx);
    #[cfg(target_os = "macos")]
    let pcm_rx = quiet.as_ref().map(|mic| mic.audio()).or(pcm_rx);
    let pcm_rx = pcm_rx.ok_or_else(|| anyhow!("no microphone started"))?;
    ui.write().mic_name = dev_name;

    let mut acc: Vec<f32> = Vec::with_capacity(4096);
    // Read offset into `acc`: frames are borrowed slices of the
    // backlog, never copied. The old drain(..512).collect()
    // allocated a Vec and memmoved the backlog on every 32 ms
    // frame; only pre-onset frames are copied, into the ring that
    // owns them for replay.
    let mut acc_pos = 0usize;
    // Ephemeral timestamped ring buffer (~1.5s) replays only unconsumed frames across barge-in boundaries
    let mut ring = AudioRingBuffer::new(48);
    let mut utterance_pcm = SpeakerPcm::new();
    let session_clock = Instant::now();
    let session = crate::steerer::next_session();
    let mut utterance = session;
    let mut utterance_onset_ms: Option<u64> = None;
    let mut last_voiced_ms: Option<u64> = None;
    let mut session_samples_16k: u64 = 0;
    let mut speech_epoch = hub.cancel_epoch();
    let mut active_at_onset = false;
    let mut partials = PartialCapture { hub, event: None, event_epoch: None, prepared: false };
    let mut stream_active = false;
    // STT failures degrade and log (throttled), never kill the session.
    let mut last_stt_error_log: Option<Instant> = None;
    let mut begin_retry_after: Option<Instant> = None;
    let mut last_partial = String::new();
    // Agreement repeats (same text, newer decode) are consumed only
    // on delivery. See AgreementGate / TranscribeEngine::decode_revision.
    let mut agreement = AgreementGate::new(stt.decode_revision());
    // One cancellation per utterance, however many partial/final forms
    // of "stop" the decoder emits for it.
    let mut stop_dispatched = false;
    // Resume keyword already unpaused this utterance; its final
    // must not steer as a new task ("continue" is not a request).
    let mut resume_dispatched = false;
    // Early speaker verification for partial steering: with the
    // speaker filter on, every partial used to wait for the final
    // (silence endpoint + full verify) because the verdict only
    // existed at utterance end. An OwnerMatch on the first ~0.5 s
    // of voiced PCM unblocks partials; anything else keeps them
    // blocked and the final still verifies the whole utterance, so
    // early verification can only remove latency, never add a
    // rejection. Retries are spaced by 0.5 s of new voiced PCM;
    // spacing counts voiced samples seen, not reservoir length, so
    // a long utterance keeps retrying as its reservoir re-strides.
    let mut speaker_partial_ok = false;
    let mut speaker_try_at_len = 0usize;
    let mut speech_frames = 0usize;
    let mut quiet_frames = 0usize;
    // Confirm generation this utterance began under (see
    // ConfirmIntercept), the last partial that was steerable, and
    // hard-cap continuation state.
    let mut confirm_stamp = confirm.snapshot(None);
    let mut steerable_partial = String::new();
    let mut cap_tail = FrameTail::new(32);
    let mut pending_continuation: Option<CapContinuation> = None;
    let mut segment: Option<CapContinuation> = None;
    let mut exit_reason = ListenExit::Muted;
    let mut exit_error: Option<anyhow::Error> = None;
    let silence_limit = vad.silence_limit_frames();
    let fuzzy_names = stt.allows_fuzzy_names();
    let mut missed = 0;
    #[cfg(target_os = "macos")]
    let mut output_checked = Instant::now();

    'listen: while listening_flag.load(Ordering::SeqCst) {
        if let Some(exit) = poll_voice_cmds(
            cmd_rx,
            listening_flag,
            selected_device,
            device_overridden,
            user_activated,
        ) {
            exit_reason = exit;
            break;
        }
        if !listening_flag.load(Ordering::SeqCst) {
            break;
        }

        #[cfg(target_os = "macos")]
        if let Some(mic) = &quiet {
            if !stream_active && output_checked.elapsed() >= Duration::from_secs(1) {
                output_checked = Instant::now();
                if !mic.output_unchanged() {
                    exit_reason = ListenExit::SwitchDevice;
                    break;
                }
            }
        }

        let chunk = match pcm_rx.recv_timeout(Duration::from_millis(35)) {
            Ok(c) => {
                missed = 0;
                c
            }
            // Sound arrives even in a silent room, so a long gap means the microphone is gone.
            Err(mpsc::RecvTimeoutError::Timeout) if mic_gap_dead(missed, MIC_GAP_LIMIT) => {
                exit_error = Some(anyhow!("the microphone stopped sending sound"));
                break;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                missed += 1;
                continue;
            }
            // Sender gone while still meant to be listening is a device
            // failure (backoff/terminal applies), not a clean mute.
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if listening_flag.load(Ordering::SeqCst) {
                    exit_error = Some(anyhow!("the microphone stream disconnected"));
                }
                break;
            }
        };

        if acc_pos == acc.len() {
            acc.clear();
            acc_pos = 0;
        }
        acc.extend_from_slice(&chunk);
        pcm_rx.recycle(chunk);
        while acc.len() - acc_pos >= 512 {
            // Commands are polled between frames, not only between mic
            // chunks: a decode backlog (seconds of queued audio on a slow
            // CPU) must not delay mute/shutdown/device-switch until the
            // whole backlog has been transcribed.
            if let Some(exit) = poll_voice_cmds(
                cmd_rx,
                listening_flag,
                selected_device,
                device_overridden,
                user_activated,
            ) {
                exit_reason = exit;
                break 'listen;
            }
            if !listening_flag.load(Ordering::SeqCst) {
                break 'listen;
            }
            if acc_pos >= 8192 {
                acc.drain(..acc_pos);
                acc_pos = 0;
            }
            let frame = &acc[acc_pos..acc_pos + 512];
            acc_pos += 512;
            session_samples_16k = session_samples_16k.saturating_add(512);
            let (voiced, rms, _prob, ended) = vad.process(frame);
            let now_ms = session_clock.elapsed().as_millis() as u64;
            if voiced {
                last_voiced_ms = Some(now_ms);
            }

            {
                let mut st = ui.write();
                #[cfg(target_os = "linux")]
                if voiced { st.last_voice_frame = Some(Instant::now()); }
                st.rms_level = rms;
                st.waveform.rotate_left(1);
                st.waveform[15] = (rms * 32.0).clamp(0.06, 1.0);
            }

            if !stream_active {
                // Only pre-onset frames can be replayed, so only they
                // are copied into the ring. Every path below
                // continues: the onset lead replays it from the ring.
                ring.push_slice(now_ms, rms, voiced, frame);
                if voiced {
                    // No frame-level barge-in cancel: voiced energy
                    // cannot tell the user from our own speakers, and
                    // cancelling here cut spoken feedback off at its
                    // first syllable wherever no AEC removed it from
                    // the mic. The partial/final transcript decides
                    // (should_cancel_for_transcript).
                    if begin_retry_after.is_some_and(|t| Instant::now() < t) {
                        continue;
                    }
                    if let Err(e) = stt.begin_stream() {
                        // A failed stream begin must not tear down the mic
                        // session (the old `?` restarted the whole listener):
                        // log, surface it, and retry onset at most 1x/second.
                        tracing::warn!("STT stream begin failed; will retry onset: {e:#}");
                        ui.write().last_error = Some(format!("Speech engine: {e:#}"));
                        begin_retry_after = Some(Instant::now() + Duration::from_secs(1));
                        continue;
                    }
                    begin_retry_after = None;
                    stream_active = true;
                    utterance = crate::steerer::next_session();
                    last_voiced_ms = Some(now_ms);
                    utterance_pcm.clear();
                    steerer.reset();
                    last_partial.clear();
                    steerable_partial.clear();
                    agreement.reset(stt.decode_revision());
                    // A cap continuation inherits the original speech
                    // act's stamps; a fresh onset is stamped now,
                    // with its audio onset estimated from the sample
                    // timeline below once the lead is known.
                    segment = pending_continuation.take();
                    match &segment {
                        Some(cont) => {
                            confirm_stamp = cont.stamp;
                            speech_epoch = cont.speech_epoch;
                            active_at_onset = cont.active_at_onset;
                            utterance_onset_ms = cont.utterance_onset_ms;
                            stop_dispatched = cont.stop_dispatched;
                            // An accepted sealed segment already
                            // passed speaker verification; its
                            // continuation inherits that verdict.
                            speaker_partial_ok = cont.accepted;
                            speaker_try_at_len = 0;
                        }
                        None => {
                            // Fresh speech act: ack re-arms. A cap
                            // continuation keeps `prepared` -- the ack
                            // is once per utterance, not per segment.
                            partials.prepared = false;
                            utterance_onset_ms = Some(now_ms);
                            speech_epoch = hub.cancel_epoch();
                            active_at_onset = hub_task_active(hub);
                            stop_dispatched = false;
                            resume_dispatched = false;
                            speaker_partial_ok = false;
                            speaker_try_at_len = 0;
                        }
                    }

                    // Replay ONLY unconsumed ring frames so opening
                    // interruption syllables ("no, Ahmed") are never clipped
                    // or double-fed. The whole ring (48 frames / ~1.5 s) is
                    // available when a stream-begin retry delayed onset --
                    // the old 14-frame cap dropped the opening words then --
                    // trimmed to ~448 ms of pre-roll before the first
                    // voiced frame: a soft opening the VAD catches late
                    // (quiet Hindi onset) survives, without feeding the
                    // full 1.5 s of silence on ordinary onsets. Each frame
                    // keeps its own voiced flag: feeding the lead as one
                    // voiced blob counted pre-onset silence as speech and
                    // fired the first decode on a breath.
                    let mut lead: Vec<(bool, Vec<f32>)> = ring
                        .take_unconsumed_for_replay(48)
                        .into_iter()
                        .map(|f| (f.voiced, f.samples))
                        .collect();
                    if segment.is_none() {
                        // Stamp before trimming: the first voiced
                        // frame's position on the sample timeline is
                        // when this speech actually began, however
                        // long decode backlog delayed processing it.
                        let first_voiced = lead.iter().position(|(v, _)| *v);
                        let onset_samples = session_samples_16k.saturating_sub(
                            lead.len().saturating_sub(first_voiced.unwrap_or(0)) as u64 * 512,
                        );
                        // Anchor to the newest received audio
                        // (processed + still queued), not session
                        // start: start delay / gaps / evictions
                        // otherwise shift the onset earlier than
                        // the speech and quarantine fresh answers.
                        let latest_samples = session_samples_16k
                            + (acc.len() - acc_pos) as u64
                            + pcm_rx.queued_samples() as u64;
                        confirm_stamp = confirm.snapshot(Some(audio_onset_instant(
                            Instant::now(),
                            onset_samples,
                            latest_samples,
                        )));
                        let lead_start = onset_lead_start(first_voiced);
                        lead.drain(..lead_start);
                    } else {
                        // Continuation: overlap tail first (the cut
                        // word re-heard whole), then the ring frames
                        // since the cap. No pre-roll trim — the
                        // overlap *is* the context.
                        let mut overlap = cap_tail.take();
                        overlap.append(&mut lead);
                        lead = overlap;
                    }
                    // Seed the cap tail with the lead so a cap in
                    // this segment overlaps from real audio.
                    cap_tail.clear();
                    for (lead_voiced, lead_frame) in &lead {
                        cap_tail.push(*lead_voiced, lead_frame);
                    }
                    for (lead_voiced, frame) in &lead {
                        utterance_pcm.push_frame(frame, *lead_voiced);
                    }
                    if let Err(e) = stt.feed_onset_replay(&lead) {
                        tracing::warn!("STT onset replay failed; continuing: {e:#}");
                    }
                    // Current frame was included in `lead`, skip feeding it twice!
                    speech_frames = lead.len();
                    quiet_frames = 0;
                    continue;
                } else {
                    // Speech did not resume after a cap split: once
                    // the silence limit passes, flush the held word
                    // as the continuation final instead of losing
                    // it, and drop the overlap context so the next
                    // onset is a fresh speech act.
                    if let Some(cont) = &mut pending_continuation {
                        cont.quiet_frames += 1;
                        if cont.quiet_frames >= silence_limit {
                            let cont = pending_continuation.take().expect("pending");
                            cap_tail.clear();
                            flush_held_continuation(
                                hub, steerer, confirm, &cont, session, session_samples_16k, true,
                            );
                        }
                    }
                    continue;
                }
            }

            speech_frames += 1;
            cap_tail.push(voiced, frame);
            if voiced {
                quiet_frames = 0;
            } else {
                quiet_frames += 1;
            }
            if voiced {
                utterance_pcm.push_frame(frame, true);
            }

            // Feed clean un-distorted 16kHz PCM directly to local STT (Moonshine's CMVN frontend
            // and Nemotron's log-mel frontend handle low-RMS mics cleanly without pumping AGC).
            let fed = stt.feed_voiced(frame, voiced);
            if let Err(e) = &fed {
                // Decode errors already degrade inside the engine; anything
                // reaching here (native stream) logs throttled and the
                // session keeps listening — it never ends the utterance loop.
                if last_stt_error_log.is_none_or(|t| t.elapsed() >= Duration::from_secs(5)) {
                    tracing::warn!("STT feed failed; session continues: {e:#}");
                    ui.write().last_error = Some(format!("Speech engine: {e:#}"));
                    last_stt_error_log = Some(Instant::now());
                }
            }
            if let Ok(text) = fed {
                // D4.1 §2: Preserve trailing decoder boundary information BEFORE trimming!
                let had_trailing_ws = text.ends_with(char::is_whitespace);
                // Continuation segment: dedupe the overlap repeat
                // (steer) or rebuild the cumulative answer
                // (confirm) before anything downstream sees text.
                let effective: std::borrow::Cow<'_, str> = match &segment {
                    Some(cont) if confirm_stamp.active => std::borrow::Cow::Owned(
                        continuation_confirm_text(&cont.confirm_prefix, text.trim()),
                    ),
                    Some(cont) => std::borrow::Cow::Owned(continuation_segment_text(
                        &cont.sealed_suffix,
                        text.trim(),
                    )),
                    None => std::borrow::Cow::Borrowed(text.trim()),
                };
                let trimmed = &*effective;
                // Same text from a NEW decode is a second hypothesis
                // agreeing with the first: deliver it once so the steerer
                // can release the trailing token, correction hold, or
                // local head without waiting for another word or final
                // silence. Same text from the decode cache (no revision
                // change) is not evidence and stays deduplicated.
                let text_changed = trimmed != last_partial;
                let decode_revision = stt.decode_revision();
                if !trimmed.is_empty() && agreement.attempt(text_changed, decode_revision) {
                    // Not recorded yet: an agreement repeat is consumed
                    // only once delivery below is known, so a blocked
                    // attempt (speaker/echo/confirm/audience) redelivers
                    // on the next decode instead of being lost.
                    let previous = std::mem::take(&mut last_partial);
                    last_partial = trimmed.to_string();

                    let route = confirm.route(confirm_stamp);
                    if route == ConfirmRoute::Steer {
                        steerable_partial.clone_from(&last_partial);
                    }
                    // A command spoken after this utterance's own stop
                    // ("ruko chrome kholo") is new intent, not a late
                    // confirmation of the cancelled work: re-arm on the
                    // post-cancel epoch so the payload steers.
                    if stop_dispatched
                        && speech_epoch != hub.cancel_epoch()
                        && stop_payload_follows(&last_partial)
                    {
                        speech_epoch = hub.cancel_epoch();
                        stop_dispatched = false;
                    }
                    let stop = !matches!(route, ConfirmRoute::Confirm(_))
                        && is_immediate_stop(&last_partial);
                    // Keyword control lane, resume half: tier-0 on
                    // the partial, but only while actually paused
                    // (the state where "continue" is unambiguous)
                    // and never on our own echo — feedback saying
                    // "continuing" must not unpause its own task.
                    // Unlike stop it also respects speaker
                    // verification at dispatch below.
                    let resume = !stop
                        && route == ConfirmRoute::Steer
                        && (hub.is_paused() || resume_dispatched)
                        && crate::steerer::resume_command(&last_partial)
                        && !speech_guard.is_likely_self_echo(&last_partial, false);
                    if speaker_partial_due(
                        speaker_verifier.requires_verification(),
                        speaker_partial_ok,
                        utterance_pcm.voiced_samples,
                        speaker_try_at_len,
                    ) {
                        speaker_try_at_len = utterance_pcm.voiced_samples + 8_000;
                        if speaker_partial_unblocks(
                            &speaker_verifier.verify(utterance_pcm.as_slice(), false),
                        ) {
                            speaker_partial_ok = true;
                        }
                    }
                    // Barge-in: a partial that is not our own echo
                    // (or a stop, always) cancels spoken feedback.
                    // Echo partials leave it playing -- they are the
                    // feedback itself reaching the mic.
                    if speech_guard.should_cancel_for_transcript(&last_partial, stop) {
                        speech_guard.cancel_on_barge_in();
                    }
                    let blocked = route != ConfirmRoute::Steer || stop || resume || speech_guard.is_likely_self_echo(&last_partial, false)
                        || speech_epoch != hub.cancel_epoch();
                    // Audience gating is shared logic on every platform:
                    // a bystander's speech must never steer on Windows
                    // or macOS either (it was Linux-only before).
                    let outcome = partials.on_partial(ui, steerer, &previous, trimmed, PartialFrame {
                        blocked: blocked
                            || (speaker_verifier.requires_verification()
                                && !speaker_partial_ok),
                        user_activated: *user_activated,
                        active_at_onset,
                        speech_epoch,
                        session,
                        utterance,
                        session_samples_16k,
                        utterance_onset_ms,
                        last_voiced_ms,
                        continuation_accepted: segment.as_ref().is_some_and(|c| c.accepted),
                    });
                    let steering = outcome == PartialOutcome::Steering;
                    // Confirm/stop delivery happens below despite the
                    // blocked frame; everything else counts only when
                    // the partial actually reached steering/ack/nav.
                    let delivered = outcome != PartialOutcome::Blocked
                        || matches!(route, ConfirmRoute::Confirm(_))
                        || stop
                        || resume;
                    agreement.record(text_changed, decode_revision, delivered);

                    // While the confirmation card is waiting for a spoken Yes/No, route speech
                    // exclusively to the confirm prompt without launching a separate agent task.
                    if let ConfirmRoute::Confirm(generation) = route {
                        confirm.offer(generation, &last_partial);
                    } else if stop {
                        if !stop_dispatched && speech_epoch == hub.cancel_epoch() {
                            tracing::info!("Voice cancel keyword detected");
                            hub.request_cancel();
                            stop_dispatched = true;
                        }
                    } else if resume {
                        if !resume_dispatched
                            && speech_epoch == hub.cancel_epoch()
                            && (!speaker_verifier.requires_verification()
                                || speaker_partial_ok)
                        {
                            tracing::info!("Voice resume keyword detected");
                            hub.set_paused(false);
                            resume_dispatched = true;
                        }
                    } else if steering {
                        let corrected_out = if contextual_correction {
                            corrector.correct_with(&last_partial, fuzzy_names)
                        } else {
                            crate::corrector::CorrectionOutcome {
                                raw_transcript: last_partial.clone(),
                                corrected: last_partial.clone(),
                                applied_replacements: Vec::new(),
                            }
                        };
                        let steerer_input = if had_trailing_ws
                            && !corrected_out.corrected.ends_with(char::is_whitespace)
                        {
                            format!("{} ", corrected_out.corrected)
                        } else {
                            corrected_out.corrected.clone()
                        };
                        loop {
                            // Keep the whole completed phrase when deciding whether
                            // an active task should be interrupted. A three-word
                            // prefix can lose the action in "and then please open…".
                            let (decision, signal) = steerer.on_partial_adaptive(
                                &steerer_input, true,
                            );
                            match decision {
                                SteerDecision::Stop { .. } => {
                                    if !stop_dispatched {
                                        hub.request_cancel();
                                        stop_dispatched = true;
                                    }
                                    break;
                                }
                                SteerDecision::Hold { raw } => {
                                    hub.set_paused(true);
                                    let mut ev = SteerEvent::voice_partial(raw.clone(), raw, 1)
                                        .in_session(session)
                                        .in_utterance(utterance)
                                        .with_revision(steerer.revision())
                                        .with_intent_generation(hub.intent_generation())
                                        .with_audio_sample_offset(session_samples_16k)
                                        .with_signal(SteerSignal::Hold)
                                        .with_raw_transcript(corrected_out.raw_transcript.clone());
                                    if let Some(onset) = utterance_onset_ms {
                                        ev = ev.with_speech_onset_ms(onset);
                                    }
                                    if let Some(lv) = last_voiced_ms {
                                        ev = ev.with_last_voiced_ms(lv);
                                    }
                                    set_queued_epoch(&mut ev, speech_epoch);
                                    hub.send(ev);
                                    break;
                                }
                                SteerDecision::PrepareSession { raw } => {
                                    // Warm readiness without disclosing
                                    // speculative text to a planner. The
                                    // partial ack usually already sent
                                    // this once per utterance; never twice.
                                    let _ = raw;
                                    if !partials.prepared {
                                        partials.prepared = true;
                                        let mut ev = SteerEvent::prepare_session("")
                                            .in_session(session)
                                            .in_utterance(utterance)
                                            .with_audio_sample_offset(session_samples_16k);
                                        if let Some(onset) = utterance_onset_ms {
                                            ev = ev.with_speech_onset_ms(onset);
                                        }
                                        set_queued_epoch(&mut ev, speech_epoch);
                                        hub.send(ev);
                                    }
                                    break;
                                }
                                SteerDecision::EmitPartial {
                                    full,
                                    delta,
                                    word_count,
                                    ..
                                } => {
                                    // A stride can cut a valid longer hypothesis down to
                                    // just the name and an unstable word. Re-evaluate the
                                    // actual dispatched text before the planner sees it.
                                    // Speculative DirectLocal heads are exempt: the full
                                    // hypothesis was already audience-gated, and the
                                    // bare head ("open youtube") has no clause break
                                    // for can_steer_early to recognise.
                                    if signal != SteerSignal::DirectLocal
                                        && !crate::audience::can_steer_early(&full, hub_task_active(hub))
                                    {
                                        // Suppress this slice only: resetting
                                        // also cleared stop/correction/prepared
                                        // and stable-prefix state, so agreement
                                        // repeats re-cut the same slice from a
                                        // blank utterance. Rollback keeps the
                                        // utterance; the repeat or next longer
                                        // hypothesis re-emits from it.
                                        steerer.rollback_emitted();
                                        break;
                                    }
                                    tracing::info!(
                                        "Voice steer ({} words, {:?}, rev={}): full={:?} delta={:?}",
                                        word_count,
                                        signal,
                                        steerer.revision(),
                                        full,
                                        delta
                                    );
                                    let mut ev = SteerEvent::voice_partial(full, delta, word_count)
                                        .in_session(session)
                                        .in_utterance(utterance)
                                        .with_revision(steerer.revision())
                                        .with_intent_generation(hub.intent_generation())
                                        .with_prefix_tail(
                                            steerer.stable_prefix(),
                                            steerer.provisional_tail(),
                                        )
                                        .with_audio_sample_offset(session_samples_16k)
                                        .with_signal(signal)
                                        .with_raw_transcript(corrected_out.raw_transcript.clone());
                                    if let Some(onset) = utterance_onset_ms {
                                        ev = ev.with_speech_onset_ms(onset);
                                    }
                                    if let Some(lv) = last_voiced_ms {
                                        ev = ev.with_last_voiced_ms(lv);
                                    }
                                    set_queued_epoch(&mut ev, speech_epoch);
                                    hub.send(ev);
                                }
                                SteerDecision::None | SteerDecision::Finalize { .. } => break,
                            }
                        }
                    }
                }
            }

            // Wall-clock gaps between recognizer updates are not pauses. On a
            // loaded CPU, several voiced frames can share the same transcript.
            // Thirteen consecutive silent 32 ms frames. Keep the configured
            // pause for dictation, incomplete commands and in-flight changes.
            // Still run the normal speaker, audience, echo and epoch checks.
            let navigation_done = !active_at_onset && navigation_pause_due(quiet_frames, silence_limit)
                && confirm.route(confirm_stamp) == ConfirmRoute::Steer && !hub_task_active(hub)
                && !steerer.has_started() && stt.decoded_through_pause()
                && !crate::audience::side_conversation(&last_partial)
                && hub_accepts_short_pause(hub, &last_partial);
            // Smart-Turn-pattern endpointing (turn.rs): a clearly
            // complete turn seals after a short quiet window, a
            // clearly incomplete one holds the VAD endpoint for a
            // bounded thinking pause, anything else keeps the
            // configured silence exactly. Shortening additionally
            // waits for a decode that includes the speech tail, the
            // same gate the navigation short pause uses; extension
            // needs no gate (waiting only helps the decode). A
            // confirmation answer is never moved either way.
            // Assessment only runs once the pause is long enough
            // for the decision to matter (never per frame while
            // speaking); before that the configured silence stands
            // and no endpoint can fire anyway.
            let turn_required = if quiet_frames
                >= crate::turn::COMPLETE_QUIET_FRAMES.min(silence_limit)
                && confirm.route(confirm_stamp) == ConfirmRoute::Steer
            {
                let required =
                    crate::turn::required_quiet_frames(&last_partial, silence_limit);
                if required < silence_limit && !stt.decoded_through_pause() {
                    silence_limit
                } else {
                    required
                }
            } else {
                silence_limit
            };
            // `ended` is the VAD's own silence-limit signal: it is
            // suppressed only while an incomplete turn holds past
            // that limit (quiet_frames then endpoints at the
            // extended requirement), never otherwise.
            let vad_done = navigation_done
                || quiet_frames >= turn_required
                || (ended && turn_required <= silence_limit);
            let max_len = speech_frames >= 900;
            // A cap split is a segment boundary, not an utterance
            // end, unless speech also ended naturally this frame.
            let cap_split = max_len && !vad_done;
            if vad_done || max_len {
                let final_text = stt.finalize().unwrap_or_else(|e| {
                    tracing::warn!("STT finalize failed; keeping last partial: {e:#}");
                    last_partial.clone()
                });
                // Effective text: last_partial is already deduped /
                // cumulative; a fresh final decode is transformed
                // the same way. An empty continuation decode falls
                // back to the held word so it is never lost.
                let mut held_flush = false;
                let chosen_raw = if final_text.trim().is_empty() {
                    last_partial.trim().to_string()
                } else if let Some(cont) = &segment {
                    if confirm_stamp.active {
                        continuation_confirm_text(&cont.confirm_prefix, final_text.trim())
                    } else {
                        continuation_segment_text(&cont.sealed_suffix, final_text.trim())
                    }
                } else {
                    final_text.trim().to_string()
                };
                let chosen_raw = if chosen_raw.is_empty() {
                    match &segment {
                        Some(cont) if !cont.held.is_empty() => {
                            held_flush = true;
                            if confirm_stamp.active {
                                continuation_confirm_text(&cont.confirm_prefix, &cont.held)
                            } else {
                                cont.held.clone()
                            }
                        }
                        _ => chosen_raw,
                    }
                } else {
                    chosen_raw
                };
                // A barge-in whose first decode is the final (short
                // word, endpoint before any partial) cancels spoken
                // feedback here; an echo final leaves it playing.
                if !chosen_raw.is_empty()
                    && speech_guard.should_cancel_for_transcript(
                        &chosen_raw,
                        is_cancel_command(&chosen_raw) || hold_command(&chosen_raw),
                    )
                {
                    speech_guard.cancel_on_barge_in();
                }
                let route = confirm.route(confirm_stamp);
                let segment_accepted = segment.as_ref().is_some_and(|c| c.accepted);
                let steerer_started = steerer.has_started();
                let mut accepted_next = false;
                let mut drop_continuation = false;
                // Seal everything except the possibly-cut trailing
                // word at a cap split; it travels in the
                // continuation and is re-heard whole from overlap.
                let (sealed_raw, held_word) = if cap_split {
                    split_cap_text(&chosen_raw, quiet_frames)
                } else {
                    (chosen_raw.clone(), String::new())
                };
                // Same stop-payload re-arm as the partial path, for a
                // payload that only appears in the final decode.
                if stop_dispatched
                    && speech_epoch != hub.cancel_epoch()
                    && stop_payload_follows(&chosen_raw)
                {
                    speech_epoch = hub.cancel_epoch();
                    stop_dispatched = false;
                }

                // A task can end while the final decode is still running.
                // An aside heard during that task must not become a new goal.
                let in_audience = |text: &str| {
                    final_audience_ok(text, active_at_onset, hub_task_active(hub))
                };

                if let ConfirmRoute::Confirm(generation) = route {
                    accepted_next = true;
                    if !chosen_raw.is_empty() {
                        confirm.offer(generation, &chosen_raw);
                        let mut st = ui.write();
                        st.last_heard = chosen_raw.clone();
                        st.partial_transcript.clear();
                    } else {
                        ui.write().partial_transcript.clear();
                    }
                } else if held_word.is_empty() && is_cancel_command(&chosen_raw) {
                    drop_continuation = true;
                    if !stop_dispatched && speech_epoch == hub.cancel_epoch() {
                        hub.request_cancel();
                    }
                } else if held_word.is_empty()
                    && route == ConfirmRoute::Steer
                    && (hub.is_paused() || resume_dispatched)
                    && crate::steerer::resume_command(&chosen_raw)
                    && !speech_guard.is_likely_self_echo(&chosen_raw, false)
                {
                    // Final-only resume (endpoint before any partial
                    // decoded): unpause here, verified like a final
                    // steer, instead of sending "continue" to the
                    // planner as a new task while paused. When the
                    // partial already resumed, this only seals it.
                    drop_continuation = true;
                    if speech_epoch == hub.cancel_epoch()
                        && speaker_verifier
                            .verify(utterance_pcm.as_slice(), false)
                            .should_accept_for_capture()
                    {
                        hub.set_paused(false);
                        accepted_next = true;
                        ui.write().last_heard = chosen_raw.clone();
                    }
                } else if held_word.is_empty()
                    && route == ConfirmRoute::Steer
                    && (active_at_onset || hub_task_active(hub))
                    && hold_command(&chosen_raw)
                {
                    // "Wait" pauses pending work with hold priority;
                    // it is not a cancellation. The partial path
                    // already signalled Hold, so a final-only decode
                    // (short word, endpoint before any partial) must
                    // do the same instead of cancelling the task.
                    drop_continuation = true;
                    if speech_epoch == hub.cancel_epoch() {
                        hub.set_paused(true);
                        accepted_next = true;
                        ui.write().last_heard = chosen_raw.clone();
                        let mut ev = SteerEvent::voice_final(
                            chosen_raw.clone(),
                            chosen_raw.split_whitespace().count(),
                        )
                        .in_session(session)
                        .in_utterance(utterance)
                        .with_revision(steerer.revision() + 1)
                        .with_intent_generation(hub.intent_generation())
                        .with_audio_sample_offset(session_samples_16k)
                        .with_signal(SteerSignal::Hold)
                        .with_raw_transcript(chosen_raw.clone());
                        if let Some(onset) = utterance_onset_ms {
                            ev = ev.with_speech_onset_ms(onset);
                        }
                        if let Some(lv) = last_voiced_ms {
                            ev = ev.with_last_voiced_ms(lv);
                        }
                        partials.send_final(ev, speech_epoch);
                    }
                } else if route == ConfirmRoute::Steer
                    && !sealed_raw.is_empty()
                    && !is_filler_noise(&sealed_raw)
                    && (segment_accepted || in_audience(&chosen_raw))
                {
                    // Cancel commands were handled above, so this is
                    // never a stop for speaker/echo purposes.
                    // A held-word flush inherits the sealed
                    // segment's speaker/echo/audience verdicts; it
                    // is the tail of that accepted speech, not a
                    // new unaddressed utterance.
                    let inherit_verdict = held_flush && segment_accepted;
                    let spk_ok = inherit_verdict
                        || speaker_verifier.verify(utterance_pcm.as_slice(), false).should_accept_for_capture();
                    let echo = !inherit_verdict
                        && speech_guard.is_likely_self_echo(&chosen_raw, false);
                    let corr = if contextual_correction {
                        corrector.correct_with(&sealed_raw, fuzzy_names)
                    } else {
                        crate::corrector::CorrectionOutcome {
                            raw_transcript: sealed_raw.clone(),
                            corrected: sealed_raw.clone(),
                            applied_replacements: Vec::new(),
                        }
                    };
                    let chosen = corr.corrected;
                    if echo || !spk_ok {
                        tracing::debug!("Ignored utterance (echo={} speaker_ok={})", echo, spk_ok);
                    } else if let Some(commands) = buadive_core::app_command::parse(&sealed_raw)
                        .filter(|_| held_word.is_empty() && !steerer.has_started())
                    {
                        // Before the check for a cancel, because "Stop" may be heard before "listening".
                        tracing::info!("App commands: {commands:?}");
                        drop_continuation = true;
                        hub.send_app_commands(&commands);
                    } else if speech_epoch != hub.cancel_epoch() {
                        // Stop must also suppress a late confirmation after cancellation.
                    } else if let Some(fin) = steerer.finalize_utterance(&chosen) {
                        accepted_next = true;
                        ui.write().last_heard = chosen.clone();
                        let mut ev = final_event(fin)
                            .in_session(session)
                            .in_utterance(utterance)
                            .with_intent_generation(hub.intent_generation())
                            .with_audio_sample_offset(session_samples_16k)
                            .with_raw_transcript(corr.raw_transcript);
                        if let Some(onset) = utterance_onset_ms {
                            ev = ev.with_speech_onset_ms(onset);
                        }
                        if let Some(lv) = last_voiced_ms {
                            ev = ev.with_last_voiced_ms(lv);
                        }
                        partials.send_final(ev, speech_epoch);
                    }
                }
                if route == ConfirmRoute::Steer
                    && !cap_split
                    && steerer_started
                    && !accepted_next
                    && partials.event.is_none()
                    && !is_cancel_command(&chosen_raw)
                    && !hold_command(&chosen_raw)
                {
                    // Partials already steered, but the final was
                    // rejected (backchannel tail, aside, echo,
                    // speaker): seal the dispatched clause with an
                    // utterance-end instead of leaving the agent
                    // waiting out its lost-stream timeout.
                    seal_teardown_utterance(
                        hub, steerer, &steerable_partial, session, utterance,
                        speech_epoch, true,
                    );
                }
                if route == ConfirmRoute::Quarantine && partials.event.is_none() {
                    // Partials dispatched before the card intervened
                    // still get their utterance-end seal, from the
                    // last steerable partial only — never from text
                    // spoken while quarantined.
                    seal_teardown_utterance(
                        hub, steerer, &steerable_partial, session, utterance, speech_epoch, true,
                    );
                }
                partials.finish();
                ui.write().partial_transcript.clear();
                if cap_split && !drop_continuation {
                    pending_continuation = Some(CapContinuation {
                        stamp: confirm_stamp,
                        speech_epoch,
                        active_at_onset,
                        utterance_onset_ms,
                        stop_dispatched,
                        sealed_suffix: last_words(&sealed_raw, 6),
                        confirm_prefix: if confirm_stamp.active {
                            sealed_raw.clone()
                        } else {
                            String::new()
                        },
                        held: held_word.clone(),
                        // Single-token segment held entire: partials
                        // already dispatched in this segment carry
                        // the acceptance verdict for the held word.
                        accepted: accepted_next
                            || (steerer_started
                                && route == ConfirmRoute::Steer
                                && sealed_raw.is_empty()),
                        quiet_frames: 0,
                    });
                } else {
                    cap_tail.clear();
                }
                segment = None;
                steerable_partial.clear();

                // Reset ONLY this utterance and STAY ALWAYS LISTENING!
                stt.reset();
                steerer.reset();
                vad.reset_utterance();
                utterance_pcm.clear();
                utterance_onset_ms = None;
                last_voiced_ms = None;
                last_partial.clear();
                agreement.reset(stt.decode_revision());
                stop_dispatched = false;
                resume_dispatched = false;
                stream_active = false;
                speech_frames = 0;
                quiet_frames = 0;
            }
        }
    }

    // Seal a dispatched in-flight utterance on every teardown path
    // (mute, device switch, mic failure) instead of dropping it: the
    // agent otherwise waits out its lost-stream timeout. The idle
    // navigation clause seals itself via PartialCapture::finish, and
    // a pending confirmation owns its transcript, so skip both.
    if stream_active
        && partials.event.is_none()
        && !stop_dispatched
        && !matches!(confirm.route(confirm_stamp), ConfirmRoute::Confirm(_))
    {
        let voluntary = exit_error.is_none()
            && matches!(exit_reason, ListenExit::Muted | ListenExit::Shutdown);
        seal_teardown_utterance(
            hub,
            steerer,
            &last_partial,
            session,
            utterance,
            speech_epoch,
            voluntary,
        );
    }
    if let Some(cont) = pending_continuation.take() {
        let involuntary =
            exit_error.is_some() || matches!(exit_reason, ListenExit::SwitchDevice);
        flush_held_continuation(
            hub, steerer, confirm, &cont, session, session_samples_16k, involuntary,
        );
    }
    match exit_error {
        Some(e) => Err(e),
        None => Ok(exit_reason),
    }
}

/// Flush a cap-held word when speech never resumed (or the session
/// tore down involuntarily): it completes the sealed segment's
/// speech act under that segment's verdicts. A confirm answer is
/// completed regardless of teardown voluntariness — the words were
/// already spoken for the card; a steer final is dispatched only
/// when `allow_steer_flush` (silence endpoint or involuntary
/// teardown, never after a voluntary mute).
#[allow(clippy::too_many_arguments)]
fn flush_held_continuation(
    hub: &SteeringHub,
    steerer: &mut IncrementalWordSteerer,
    confirm: &ConfirmIntercept,
    cont: &CapContinuation,
    session: u64,
    session_samples_16k: u64,
    allow_steer_flush: bool,
) {
    if cont.held.is_empty() || is_filler_noise(&cont.held) {
        return;
    }
    match confirm.route(cont.stamp) {
        ConfirmRoute::Confirm(generation) => {
            confirm.offer(
                generation,
                &continuation_confirm_text(&cont.confirm_prefix, &cont.held),
            );
        }
        ConfirmRoute::Steer if allow_steer_flush && cont.accepted => {
            if is_cancel_command(&cont.held) {
                if cont.speech_epoch == hub.cancel_epoch() {
                    hub.request_cancel();
                }
                return;
            }
            if cont.speech_epoch != hub.cancel_epoch() {
                return;
            }
            if let Some(fin) = steerer.finalize_utterance(&cont.held) {
                let mut ev = final_event(fin)
                    .in_session(session)
                    .in_utterance(crate::steerer::next_session())
                    .with_intent_generation(hub.intent_generation())
                    .with_audio_sample_offset(session_samples_16k)
                    .with_raw_transcript(cont.held.clone());
                if let Some(onset) = cont.utterance_onset_ms {
                    ev = ev.with_speech_onset_ms(onset);
                }
                set_queued_epoch(&mut ev, cont.speech_epoch);
                hub.send(ev);
            }
        }
        _ => {}
    }
}

// Preserve the revision allocated before reset. An unchanged partial needs
// one explicit end, so pending work can finish without scheduling it again.
fn final_event(fin: crate::steerer::FinalizedSpeech) -> SteerEvent {
    if fin.text_changed {
        let sig = classify_speech_signal(&fin.full);
        SteerEvent::voice_final(fin.full, fin.word_count)
            .with_revision(fin.revision)
            .with_signal(sig)
    } else {
        SteerEvent::utterance_end(fin.full, fin.word_count, fin.revision)
    }
}

/// Final-transcript audience gate, shared by every platform. A task
/// that was active at speech onset keeps the strict gate even if it
/// ended during the final decode, so an aside heard during that task
/// cannot become a new goal. (This was Linux-only; Windows and macOS
/// accepted every final, so other people's speech could steer.)
fn final_audience_ok(text: &str, active_at_onset: bool, task_active: bool) -> bool {
    crate::audience::accept_final(text, active_at_onset || task_active)
}

// Hub signals are cross-platform: task activity feeds the audience
// gate on Windows too (a bystander command during a run must not pass
// the idle gate), and the short-pause / early-navigation allowlists
// are consulted wherever the app wires them. Unwired hubs default to
// no allowlist, so consulting them is safe on every platform; the
// allowlists themselves exclude Linux-only workspace commands off
// Linux (see buadive-agent controller).
fn hub_task_active(hub: &SteeringHub) -> bool {
    hub.task_active()
}

fn hub_accepts_early_navigation(hub: &SteeringHub, head: &str) -> bool {
    hub.accepts_early_navigation(head)
}

fn hub_accepts_short_pause(hub: &SteeringHub, text: &str) -> bool {
    hub.accepts_short_pause(text)
}

/// Short-pause endpoint window: 13 quiet frames (416 ms) up to the
/// configured silence limit. Re-checked every quiet frame, so a tail
/// decode landing just after frame 13 still endpoints early; any
/// silence limit above the short pause benefits.
fn navigation_pause_due(quiet_frames: usize, silence_limit: usize) -> bool {
    quiet_frames >= 13 && quiet_frames < silence_limit
}

fn set_queued_epoch(ev: &mut SteerEvent, epoch: u64) {
    ev.queued_epoch = Some(epoch);
}

#[derive(Clone, Copy)]
struct PartialFrame {
    blocked: bool,
    user_activated: bool,
    active_at_onset: bool,
    speech_epoch: u64,
    session: u64,
    utterance: u64,
    session_samples_16k: u64,
    utterance_onset_ms: Option<u64>,
    last_voiced_ms: Option<u64>,
    /// Continuation of an accepted cap-split segment: the fragment
    /// inherits the sealed segment's audience verdict.
    continuation_accepted: bool,
}

struct PartialCapture<'a> {
    hub: &'a SteeringHub,
    event: Option<SteerEvent>,
    /// Epoch the pending clause was accepted under, tracked here so
    /// the seal check works where core has no queued_epoch field.
    event_epoch: Option<u64>,
    prepared: bool,
}

/// What a partial achieved, so the agreement gate knows whether a
/// same-text repeat was actually delivered or must be redelivered
/// when the block clears.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartialOutcome {
    /// Normal adaptive steering may run on this partial.
    Steering,
    /// Delivered without steering: ack sent, idle navigation
    /// dispatched, or a sealed clause already owns the ending.
    /// Consumes an agreement repeat.
    Delivered,
    /// Blocked (speaker/echo/confirm/epoch) or audience-gated.
    /// An agreement repeat is NOT consumed: the next decode of the
    /// same hypothesis redelivers it once the block clears.
    Blocked,
}

/// Same-text agreement repeats across distinct decodes: delivered
/// once, but only consumed on delivery. The old inline flags set
/// `agreement_sent` before the blocked checks, so a repeat that
/// arrived while speaker verification / echo / confirm blocked the
/// partial was lost forever -- and because speaker retry only runs
/// inside the delivery attempt, verification never re-ran either;
/// the trailing token waited for a new word or final silence.
/// Speaker-verification PCM for one utterance, capped at 48k
/// samples without letting the opening own the verdict: the old
/// head-only cap kept the first ~3 s and dropped the rest, so on a
/// long utterance whoever spoke first decided the final verdict no
/// matter how the embedding strided within the cap. Frames are kept
/// at a doubling stride (drop alternate 512-sample chunks when
/// full), so the reservoir always spans the whole utterance at
/// coarser density. `voiced_samples` counts all voiced audio seen,
/// so early-verify retries keep spacing by new speech even after
/// the reservoir stops growing.
struct SpeakerPcm {
    samples: Vec<f32>,
    keep_every: usize,
    frames_seen: usize,
    voiced_samples: usize,
}

impl SpeakerPcm {
    const CAP: usize = 48_000;

    fn new() -> Self {
        Self { samples: Vec::with_capacity(16_000), keep_every: 1, frames_seen: 0, voiced_samples: 0 }
    }

    fn clear(&mut self) {
        self.samples.clear();
        self.keep_every = 1;
        self.frames_seen = 0;
        self.voiced_samples = 0;
    }

    fn as_slice(&self) -> &[f32] {
        &self.samples
    }

    fn push_frame(&mut self, frame: &[f32], voiced: bool) {
        if voiced {
            self.voiced_samples += frame.len();
        }
        let index = self.frames_seen;
        self.frames_seen += 1;
        if index % self.keep_every != 0 {
            return;
        }
        if self.samples.len() + frame.len() > Self::CAP {
            let mut kept = Vec::with_capacity(self.samples.len() / 2 + frame.len());
            for (i, chunk) in self.samples.chunks(512).enumerate() {
                if i % 2 == 0 {
                    kept.extend_from_slice(chunk);
                }
            }
            self.samples = kept;
            self.keep_every *= 2;
        }
        self.samples.extend_from_slice(frame);
    }
}

struct AgreementGate {
    sent: bool,
    last_revision: u64,
}

impl AgreementGate {
    fn new(revision: u64) -> Self {
        Self { sent: false, last_revision: revision }
    }

    fn reset(&mut self, revision: u64) {
        self.sent = false;
        self.last_revision = revision;
    }

    /// Attempt delivery for changed text, or for an unconsumed
    /// agreement repeat from a newer decode. Cached text between
    /// decodes (same revision) is no evidence and never attempts.
    fn attempt(&self, text_changed: bool, revision: u64) -> bool {
        text_changed || (!self.sent && revision != self.last_revision)
    }

    fn record(&mut self, text_changed: bool, revision: u64, delivered: bool) {
        self.last_revision = revision;
        // Changed text re-arms the agreement for its own hypothesis;
        // an agreement repeat is consumed only when delivered.
        self.sent = !text_changed && delivered;
    }
}

impl PartialCapture<'_> {
    /// Instant ack / warm readiness, once per utterance, without
    /// disclosing speculative text to a planner.
    fn ack_once(&mut self, frame: PartialFrame) {
        if self.prepared {
            return;
        }
        self.prepared = true;
        let mut ev = SteerEvent::prepare_session("")
            .in_session(frame.session)
            .in_utterance(frame.utterance)
            .with_audio_sample_offset(frame.session_samples_16k);
        if let Some(onset) = frame.utterance_onset_ms {
            ev = ev.with_speech_onset_ms(onset);
        }
        set_queued_epoch(&mut ev, frame.speech_epoch);
        self.hub.send(ev);
    }

    /// Steering only for normal adaptive steering. An idle, unaddressed
    /// request may dispatch one local prerequisite, never the entire partial.
    fn on_partial(
        &mut self,
        ui: &RwLock<VoiceUiState>,
        steerer: &mut IncrementalWordSteerer,
        previous: &str,
        text: &str,
        frame: PartialFrame,
    ) -> PartialOutcome {
        use crate::audience;
        let active = hub_task_active(self.hub);
        let blocked = frame.blocked || frame.speech_epoch != self.hub.cancel_epoch();
        if !blocked && audience::show_partial(text, active, frame.user_activated) {
            ui.write().partial_transcript = text.to_owned();
        } else {
            ui.write().partial_transcript.clear();
        }
        if blocked {
            return PartialOutcome::Blocked;
        }
        if self.event.is_some() {
            // Sealed navigation clause owns the ending; the remainder
            // waits for the final by design, so this is terminal for
            // partials, not a block to redeliver against.
            return PartialOutcome::Delivered;
        }
        if audience::backchannel(text) {
            // Pure acknowledgement while a task runs: consumed with
            // no ack, no steering, and no agreement redelivery. A
            // clause growing out of it arrives as changed text and
            // attempts normally.
            return PartialOutcome::Delivered;
        }
        if frame.continuation_accepted {
            // Same speech act as the accepted sealed segment; the
            // fragment alone ("and search for cats") is not an
            // unaddressed aside to re-gate.
            ui.write().partial_transcript = text.to_owned();
            self.ack_once(frame);
            return PartialOutcome::Steering;
        }
        let addressed = audience::addressed(text);
        if active || addressed {
            let steer = audience::can_steer_early(text, active);
            // Ack in this branch too, once per utterance: speech
            // during an active task or addressed to Dive previously
            // got no ack/warm until the word stride crossed -- and
            // preparatory filler ("arre matlab", "uh can you") or a
            // bare wake word never crosses it. A bystander aside or
            // reaction (not steerable, not addressed, not filler)
            // still gets nothing.
            if steer || addressed {
                self.ack_once(frame);
            }
            if steer {
                return PartialOutcome::Steering;
            }
            if addressed
                || classify_speech_signal(text) == SteerSignal::PrepareSession
            {
                self.ack_once(frame);
                return PartialOutcome::Delivered;
            }
            return PartialOutcome::Blocked;
        }
        if frame.active_at_onset || steerer.has_started() || !audience::direct_request(text) {
            return PartialOutcome::Blocked;
        }
        self.ack_once(frame);
        if let Some(head) = audience::navigation_head(previous, text, frame.user_activated)
            && hub_accepts_early_navigation(self.hub, &head)
            && let (SteerDecision::EmitPartial { full, delta, word_count, .. }, _) =
                steerer.on_partial_adaptive(&format!("{head} "), true)
            && full == head
        {
            let mut ev = SteerEvent::voice_partial(full, delta, word_count)
                .in_session(frame.session)
                .in_utterance(frame.utterance)
                .with_revision(steerer.revision())
                .with_intent_generation(self.hub.intent_generation())
                .with_audio_sample_offset(frame.session_samples_16k)
                .with_signal(SteerSignal::DirectLocal);
            if let Some(t) = frame.utterance_onset_ms { ev = ev.with_speech_onset_ms(t); }
            if let Some(t) = frame.last_voiced_ms { ev = ev.with_last_voiced_ms(t); }
            set_queued_epoch(&mut ev, frame.speech_epoch);
            let mut end = SteerEvent::utterance_end(head, word_count, ev.revision + 1)
                .in_session(frame.session).in_utterance(frame.utterance);
            set_queued_epoch(&mut end, frame.speech_epoch);
            self.event = Some(end);
            self.event_epoch = Some(frame.speech_epoch);
            self.hub.send(ev);
        }
        PartialOutcome::Delivered
    }

    fn send_final(&mut self, mut ev: SteerEvent, speech_epoch: u64) {
        self.event = None;
        self.event_epoch = None;
        if speech_epoch == self.hub.cancel_epoch() {
            set_queued_epoch(&mut ev, speech_epoch);
            self.hub.send(ev);
        }
    }

    // On mute, disconnect or a filtered final, seal only the accepted clause.
    fn finish(&mut self) {
        if let Some(end) = self.event.take()
            && self.event_epoch.take() == Some(self.hub.cancel_epoch())
        {
            self.hub.send(end);
        }
    }
}

impl Drop for PartialCapture<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

#[test]
fn idle_microphone_shows_the_request_then_dispatches_one_navigation() {
    let hub = SteeringHub::new().with_early_navigation(|head| head == "open youtube");
    let mut rx = hub.subscribe();
    let ui = RwLock::new(VoiceUiState::default());
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = PartialCapture { hub: &hub, event: None, event_epoch: None, prepared: false };
    let frame = PartialFrame {
        blocked: false, user_activated: true, active_at_onset: false,
        speech_epoch: hub.cancel_epoch(), session: 31, utterance: 32, session_samples_16k: 8000,
        utterance_onset_ms: Some(20), last_voiced_ms: Some(500),
        continuation_accepted: false,
    };
    let first = "Open YouTube";
    let boundary = "Open YouTube and";
    let request = "Open YouTube and search for cats";
    assert!(!hub.task_active());
    assert_ne!(partials.on_partial(&ui, &mut steerer, "", first, frame), PartialOutcome::Steering);
    assert_eq!(ui.read().partial_transcript, first);
    let prep = rx.try_recv().unwrap();
    assert_eq!(prep.signal, SteerSignal::PrepareSession);
    assert!(prep.text.is_empty() && rx.try_recv().is_err());
    assert_ne!(partials.on_partial(&ui, &mut steerer, first, boundary, frame), PartialOutcome::Steering);
    assert_eq!(ui.read().partial_transcript, boundary);
    let nav = rx.try_recv().unwrap();
    assert_eq!(nav.signal, SteerSignal::DirectLocal);
    assert_eq!(nav.text, "open youtube");
    assert!(!nav.is_final);
    hub.set_task_active(true);
    assert_ne!(partials.on_partial(&ui, &mut steerer, boundary, request, frame), PartialOutcome::Steering);
    assert_eq!(ui.read().partial_transcript, request);
    assert!(rx.try_recv().is_err());
    let fin = steerer.finalize_utterance(request).unwrap();
    assert_eq!(fin.delta.as_deref(), Some("and search for cats"));
    partials.send_final(final_event(fin).in_session(frame.session).in_utterance(frame.utterance), frame.speech_epoch);
    partials.finish();
    let end = rx.try_recv().unwrap();
    assert!(end.extends(&nav) && end.is_final && end.revision > nav.revision);
    assert_eq!(end.signal, SteerSignal::Speech);
    assert!(rx.try_recv().is_err());
}

#[test]
fn active_or_addressed_partial_acks_once_per_utterance() {
    // Instant ack (PrepareSession, empty text, no planning turn) used
    // to fire only on the idle-unaddressed path: speech during an
    // active task, or explicitly addressed to Dive, got no ack/warm
    // until the steerer crossed its word stride -- if it ever did
    // ("Hey Dive" alone never steers). The ack must fire once per
    // utterance in the active/addressed branch too, and never for a
    // bystander aside during a task or a blocked partial.
    let hub = SteeringHub::new();
    let mut rx = hub.subscribe();
    let ui = RwLock::new(VoiceUiState::default());
    let frame = PartialFrame {
        blocked: false, user_activated: true, active_at_onset: false,
        speech_epoch: hub.cancel_epoch(), session: 31, utterance: 32, session_samples_16k: 8000,
        utterance_onset_ms: Some(20), last_voiced_ms: Some(500),
        continuation_accepted: false,
    };
    fn fresh<'a>(hub: &'a SteeringHub) -> PartialCapture<'a> {
        PartialCapture { hub, event: None, event_epoch: None, prepared: false }
    }

    // Active task, Hindi instruction: ack once, steering continues.
    hub.set_task_active(true);
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = fresh(&hub);
    assert_eq!(partials.on_partial(&ui, &mut steerer, "", "YouTube kholo aur", frame), PartialOutcome::Steering);
    let prep = rx.try_recv().expect("active partial must ack");
    assert_eq!(prep.signal, SteerSignal::PrepareSession);
    assert!(prep.text.is_empty(), "ack discloses no speculative text");
    assert_eq!(prep.session, Some(31));
    assert_eq!(prep.utterance, Some(32));
    assert_eq!(partials.on_partial(
        &ui, &mut steerer, "YouTube kholo aur",
        "YouTube kholo aur mrbeast search karo", frame,
    ), PartialOutcome::Steering);
    assert!(rx.try_recv().is_err(), "ack is once per utterance");

    // Preparatory Hinglish filler during the active task acks
    // without steering; the payload then steers with no second ack.
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = fresh(&hub);
    assert_eq!(partials.on_partial(&ui, &mut steerer, "", "Arre matlab", frame), PartialOutcome::Delivered);
    assert_eq!(rx.try_recv().expect("filler must ack").signal,
        SteerSignal::PrepareSession);
    assert_eq!(partials.on_partial(
        &ui, &mut steerer, "Arre matlab", "Arre matlab youtube kholo", frame,
    ), PartialOutcome::Steering);
    assert!(rx.try_recv().is_err(), "ack is once per utterance");

    // Bystander aside during the active task: no ack, no steering.
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = fresh(&hub);
    assert_eq!(partials.on_partial(&ui, &mut steerer, "", "Hey Sam, open YouTube", frame), PartialOutcome::Blocked);
    assert!(rx.try_recv().is_err(), "aside must not ack");

    // Addressed while idle: the wake word itself acks, the payload
    // steers when it is complete enough, still one ack total.
    hub.set_task_active(false);
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = fresh(&hub);
    assert_eq!(partials.on_partial(&ui, &mut steerer, "", "Hey Dive", frame), PartialOutcome::Delivered);
    assert_eq!(rx.try_recv().expect("addressed partial must ack").signal,
        SteerSignal::PrepareSession);
    assert_ne!(partials.on_partial(&ui, &mut steerer, "Hey Dive", "Hey Dive, youtube", frame), PartialOutcome::Steering);
    assert_eq!(partials.on_partial(
        &ui, &mut steerer, "Hey Dive, youtube", "Hey Dive, youtube kholo", frame,
    ), PartialOutcome::Steering);
    assert!(rx.try_recv().is_err(), "ack is once per utterance");

    // Blocked (speaker/echo/confirm) addressed partial: no ack is
    // consumed; the same hypothesis redelivered unblocked acks and
    // steers. This is the delivery the agreement gate must preserve.
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = fresh(&hub);
    assert_ne!(partials.on_partial(
        &ui, &mut steerer, "", "Dive, youtube kholo",
        PartialFrame { blocked: true, ..frame },
    ), PartialOutcome::Steering);
    assert!(rx.try_recv().is_err(), "blocked partial must not ack");
    assert_eq!(partials.on_partial(&ui, &mut steerer, "Dive, youtube kholo", "Dive, youtube kholo", frame), PartialOutcome::Steering);
    assert_eq!(rx.try_recv().expect("redelivery must ack").signal,
        SteerSignal::PrepareSession);
    assert!(rx.try_recv().is_err());
}

#[test]
fn idle_hindi_site_clause_acks_and_dispatches_navigation() {
    // English idle "open youtube and search..." acks and dispatches
    // the navigation head on the clause break; the Hindi form was
    // blocked at the direct_request gate, so no ack and no early
    // navigation until final silence.
    let hub = SteeringHub::new().with_early_navigation(|head| head == "youtube kholo");
    let mut rx = hub.subscribe();
    let ui = RwLock::new(VoiceUiState::default());
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = PartialCapture { hub: &hub, event: None, event_epoch: None, prepared: false };
    let frame = PartialFrame {
        blocked: false, user_activated: true, active_at_onset: false,
        speech_epoch: hub.cancel_epoch(), session: 31, utterance: 32, session_samples_16k: 8000,
        utterance_onset_ms: Some(20), last_voiced_ms: Some(500),
        continuation_accepted: false,
    };
    assert_eq!(
        partials.on_partial(&ui, &mut steerer, "", "YouTube kholo", frame),
        PartialOutcome::Delivered
    );
    assert_eq!(rx.try_recv().expect("idle Hindi partial must ack").signal,
        SteerSignal::PrepareSession);
    assert_eq!(
        partials.on_partial(
            &ui, &mut steerer, "YouTube kholo",
            "YouTube kholo aur mrbeast search karo", frame,
        ),
        PartialOutcome::Delivered
    );
    let nav = rx.try_recv().expect("navigation head must dispatch early");
    assert_eq!(nav.signal, SteerSignal::DirectLocal);
    assert_eq!(nav.text, "youtube kholo");
    assert!(rx.try_recv().is_err(), "ack is once per utterance");
}

#[test]
fn speaker_pcm_reservoir_spans_the_whole_long_utterance() {
    // Head-only cap: first ~3 s kept, rest dropped, so the opening
    // speaker owned the final verdict on long utterances however
    // the embedding strided within the cap.
    let mut pcm = SpeakerPcm::new();
    for i in 0..400 {
        pcm.push_frame(&vec![i as f32; 512], true);
    }
    assert!(pcm.as_slice().len() <= SpeakerPcm::CAP, "{}", pcm.as_slice().len());
    assert_eq!(pcm.as_slice()[0], 0.0, "opening frame retained");
    assert!(
        *pcm.as_slice().last().unwrap() >= 392.0,
        "tail retained within one reservoir stride: {}",
        pcm.as_slice().last().unwrap()
    );
    assert_eq!(pcm.voiced_samples, 400 * 512, "retry spacing counts all voiced audio");
    pcm.clear();
    assert!(pcm.as_slice().is_empty() && pcm.voiced_samples == 0);
    pcm.push_frame(&vec![7.0; 512], false);
    assert_eq!(pcm.as_slice().len(), 512);
    assert_eq!(pcm.voiced_samples, 0, "lead silence is not voiced retry spacing");
}

#[test]
fn blocked_agreement_repeat_redelivers_until_delivered() {
    // "youtube kholo" agreed by two decodes while speaker
    // verification still blocks partials: the repeat must not be
    // consumed, or the trailing token (and the speaker retry that
    // only runs inside an attempt) waits for final silence.
    let mut gate = AgreementGate::new(10);
    // First hypothesis (changed text) arrives blocked.
    assert!(gate.attempt(true, 11));
    gate.record(true, 11, false);
    // Cached text between decodes is not agreement evidence.
    assert!(!gate.attempt(false, 11));
    // Agreement repeat, still blocked: attempted, not consumed.
    assert!(gate.attempt(false, 12));
    gate.record(false, 12, false);
    assert!(!gate.attempt(false, 12), "same decode never re-attempts");
    // Next decode, block cleared (speaker matched): redelivered.
    assert!(gate.attempt(false, 13));
    gate.record(false, 13, true);
    // Consumed on delivery: further repeats are not evidence again.
    assert!(!gate.attempt(false, 14));
    // New text re-arms agreement for the new hypothesis, even when
    // that first delivery was blocked.
    assert!(gate.attempt(true, 15));
    gate.record(true, 15, false);
    assert!(gate.attempt(false, 16));
    gate.record(false, 16, true);
    assert!(!gate.attempt(false, 17));
    // Utterance reset re-arms from the current decode revision.
    gate.reset(20);
    assert!(!gate.attempt(false, 20));
    assert!(gate.attempt(false, 21));
}

#[test]
fn idle_navigation_requires_a_manual_mic_and_accepted_speech() {
    let hub = SteeringHub::new().with_early_navigation(|_| true);
    let mut rx = hub.subscribe();
    let ui = RwLock::new(VoiceUiState::default());
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = PartialCapture { hub: &hub, event: None, event_epoch: None, prepared: false };
    let frame = PartialFrame {
        blocked: false, user_activated: true, active_at_onset: false,
        speech_epoch: hub.cancel_epoch(), session: 31, utterance: 32, session_samples_16k: 8000,
        utterance_onset_ms: None, last_voiced_ms: None,
        continuation_accepted: false,
    };
    let aside = "I told him to open YouTube";
    for active in [true, false] {
        hub.set_task_active(active);
        assert_ne!(partials.on_partial(&ui, &mut steerer, "I told him", aside, frame), PartialOutcome::Steering);
        assert!(ui.read().partial_transcript.is_empty());
        assert!(!crate::audience::accept_final(aside, active));
        assert!(rx.try_recv().is_err());
    }
    let first = "Open YouTube";
    let next = "Open YouTube and";
    assert_ne!(partials.on_partial(&ui, &mut steerer, first, next, PartialFrame { blocked: true, ..frame }), PartialOutcome::Steering);
    assert!(ui.read().partial_transcript.is_empty() && rx.try_recv().is_err());
    assert_ne!(partials.on_partial(&ui, &mut steerer, first, next, PartialFrame { user_activated: false, ..frame }), PartialOutcome::Steering);
    assert_eq!(rx.try_recv().unwrap().signal, SteerSignal::PrepareSession);
    assert!(ui.read().partial_transcript.is_empty() && rx.try_recv().is_err());
    assert_ne!(partials.on_partial(&ui, &mut steerer, "", "Delete the file", frame), PartialOutcome::Steering);
    assert_eq!(ui.read().partial_transcript, "Delete the file");
    assert!(!steerer.has_started() && rx.try_recv().is_err());
    hub.request_cancel();
    assert_eq!(rx.try_recv().unwrap().signal, SteerSignal::Stop);
    assert_ne!(partials.on_partial(&ui, &mut steerer, first, next, frame), PartialOutcome::Steering);
    assert!(ui.read().partial_transcript.is_empty() && rx.try_recv().is_err());
}

#[test]
fn interrupted_navigation_seals_the_clause_once_unless_stopped() {
    let hub = SteeringHub::new();
    let mut rx = hub.subscribe();
    let pending = || {
        let event = SteerEvent::utterance_end("go to workspace two", 4, 2);
        PartialCapture { hub: &hub, event: Some(event), event_epoch: Some(hub.cancel_epoch()), prepared: false }
    };
    let mut end = pending();
    end.finish();
    drop(end);
    assert_eq!(rx.try_recv().unwrap().signal, SteerSignal::UtteranceEnd);
    assert!(rx.try_recv().is_err());
    let end = pending();
    hub.request_cancel();
    drop(end);
    assert_eq!(rx.try_recv().unwrap().signal, SteerSignal::Stop);
    assert!(rx.try_recv().is_err());
}

/// Seal an in-flight utterance when the listening session tears down
/// (mute, device switch, mic failure) instead of dropping it: partials
/// already dispatched under act-as-he-speaks otherwise never receive a
/// final/end, and the agent waits out its lost-stream timeout marking
/// the request incomplete. Involuntary teardown finalizes the heard
/// remainder; voluntary mute/shutdown sends utterance-end only, so
/// nothing new is dispatched after the user stopped listening. No-op
/// when nothing was dispatched or the cancel epoch moved (a stop
/// already owns the ending).
fn seal_teardown_utterance(
    hub: &SteeringHub,
    steerer: &mut IncrementalWordSteerer,
    last_partial: &str,
    session: u64,
    utterance: u64,
    speech_epoch: u64,
    voluntary: bool,
) -> bool {
    if !steerer.has_started()
        || last_partial.trim().is_empty()
        || speech_epoch != hub.cancel_epoch()
    {
        return false;
    }
    let mut ev = if voluntary {
        SteerEvent::utterance_end(
            last_partial.trim(),
            last_partial.split_whitespace().count(),
            steerer.revision() + 1,
        )
    } else {
        match steerer.finalize_utterance(last_partial) {
            Some(fin) => final_event(fin),
            None => return false,
        }
    };
    ev = ev
        .in_session(session)
        .in_utterance(utterance)
        .with_intent_generation(hub.intent_generation());
    set_queued_epoch(&mut ev, speech_epoch);
    hub.send(ev);
    true
}

#[test]
fn teardown_seals_dispatched_partial_instead_of_dropping_it() {
    // Device switch / mute mid-utterance used to drop the in-flight
    // utterance silently: partials already dispatched (act-as-he-speaks)
    // never got a final/end, so the agent waited out its lost-stream
    // timeout and marked the request incomplete.
    let hub = SteeringHub::new();
    let mut rx = hub.subscribe();
    let mut steerer = IncrementalWordSteerer::new(3);
    let (decision, _) = steerer.on_partial_adaptive("open youtube and search for cats ", true);
    assert!(matches!(decision, SteerDecision::EmitPartial { .. }), "{decision:?}");
    assert!(steerer.has_started());
    // Involuntary teardown (device switch): heard remainder finalizes.
    assert!(seal_teardown_utterance(
        &hub, &mut steerer, "open youtube and search for cats", 31, 32,
        hub.cancel_epoch(), false,
    ));
    let ev = rx.try_recv().unwrap();
    assert!(ev.is_final && ev.text.contains("cats"), "{ev:?}");
    assert!(rx.try_recv().is_err());

    // Voluntary mute: seal with utterance-end only, dispatch nothing new.
    let mut steerer = IncrementalWordSteerer::new(3);
    let _ = steerer.on_partial_adaptive("open youtube and search for cats ", true);
    assert!(seal_teardown_utterance(
        &hub, &mut steerer, "open youtube and search for cats", 31, 33,
        hub.cancel_epoch(), true,
    ));
    let ev = rx.try_recv().unwrap();
    assert_eq!(ev.signal, SteerSignal::UtteranceEnd);
    assert!(!ev.text_changed && ev.is_final);

    // Nothing dispatched yet, or a stale cancel epoch: no seal.
    let mut steerer = IncrementalWordSteerer::new(3);
    assert!(!seal_teardown_utterance(
        &hub, &mut steerer, "open youtube", 31, 34, hub.cancel_epoch(), false,
    ));
    let mut steerer = IncrementalWordSteerer::new(3);
    let _ = steerer.on_partial_adaptive("open youtube and search for cats ", true);
    assert!(!seal_teardown_utterance(
        &hub, &mut steerer, "open youtube and search for cats", 31, 35,
        hub.cancel_epoch() + 1, false,
    ));
    assert!(rx.try_recv().is_err());
}

/// Start index of the onset replay lead: keep 14 frames (~448 ms) of
/// pre-roll before the first VAD-voiced frame so a soft opening the
/// VAD catches late is not trimmed away.
fn onset_lead_start(first_voiced: Option<usize>) -> usize {
    first_voiced.map_or(0, |first| first.saturating_sub(14))
}

/// Wall-clock instant of the audio at `onset_sample`, anchored to
/// the newest received sample (`latest_sample`, processed + queued)
/// rather than to session start. Cumulative processed samples drift
/// from the wall clock by every mic-start delay, gap, and evicted
/// backlog chunk, shifting speech earlier than it was spoken -- an
/// answer begun just after a confirm card armed read as predating
/// it and was quarantined. Samples are 16 kHz (16 per ms).
fn audio_onset_instant(now: Instant, onset_sample: u64, latest_sample: u64) -> Instant {
    let age_ms = latest_sample.saturating_sub(onset_sample) / 16;
    now.checked_sub(Duration::from_millis(age_ms)).unwrap_or(now)
}

/// Whether to run an early speaker verification on the partial
/// path: only when verification is required, not yet passed, at
/// least ~0.5 s of voiced PCM exists, and 0.5 s of new voiced PCM
/// has arrived since the last attempt.
fn speaker_partial_due(requires: bool, ok: bool, pcm_len: usize, try_at_len: usize) -> bool {
    requires && !ok && pcm_len >= 8_000 && pcm_len >= try_at_len
}

/// Only a positive owner match unblocks partials early; every other
/// verdict keeps the status quo (partials blocked, final decides),
/// so early verification never adds a rejection.
fn speaker_partial_unblocks(verdict: &SpeakerVerdict) -> bool {
    matches!(verdict, SpeakerVerdict::OwnerMatch { .. })
}

#[test]
fn early_speaker_verification_only_unblocks_on_owner_match() {
    assert!(!speaker_partial_due(false, false, 48_000, 0), "filter off: never");
    assert!(!speaker_partial_due(true, true, 48_000, 0), "already passed");
    assert!(!speaker_partial_due(true, false, 7_999, 0), "not enough voiced PCM");
    assert!(speaker_partial_due(true, false, 8_000, 0));
    assert!(!speaker_partial_due(true, false, 15_999, 16_000), "retry spacing");
    assert!(speaker_partial_due(true, false, 16_000, 16_000));
    assert!(speaker_partial_unblocks(&SpeakerVerdict::OwnerMatch { similarity: 0.9 }));
    for verdict in [
        SpeakerVerdict::NonOwner { similarity: 0.4 },
        SpeakerVerdict::InsufficientAudio,
        SpeakerVerdict::Disabled,
        SpeakerVerdict::BypassedForStop,
    ] {
        assert!(!speaker_partial_unblocks(&verdict), "{verdict:?}");
    }
}

/// True when speech that began as a stop has grown a real command
/// payload ("ruko chrome kholo"). Bare stops, repetitions and
/// confirmations ("stop yes please") do not re-arm steering.
fn stop_payload_follows(text: &str) -> bool {
    if text.split_whitespace().count() < 3 || is_cancel_command(text) {
        return false;
    }
    // At least two content words beyond the stop/filler/confirmation
    // vocabulary: "stop yes please" has none, "ruko chrome kholo" has
    // "chrome kholo".
    let content = text
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| {
                matches!(c, '.' | ',' | '!' | '?' | ';' | ':' | '।' | '॥' | '…')
            })
                .to_ascii_lowercase()
        })
        .filter(|w| {
            !matches!(
                w.as_str(),
                "stop" | "cancel" | "abort" | "halt" | "ruko" | "roko" | "bas" | "band" | "karo"
                    | "kar" | "do" | "sab" | "kuch" | "khatam" | "khatm" | "tham" | "ja" | "ise"
                    | "isko" | "please" | "yes" | "yeah" | "okay"
                    | "ok" | "theek" | "hai" | "na" | "abhi" | "bhai" | "yaar" | "arre"
                    | "just" | "now" | "haan" | "han" | "acha" | "achha" | "matlab"
                    | "never" | "mind" | "forget" | "scratch" | "that" | "this"
                    | "रुको" | "बंद" | "करो" | "कर" | "दो" | "सब" | "कुछ" | "बस" | "खत्म"
                    | "हाँ" | "हां" | "ठीक" | "है" | "ना" | "अभी" | "भाई" | "यार" | "अरे"
                    | "मतलब" | "रहने" | "जाने" | "छोड़"
            )
        })
        .count();
    content >= 2 && crate::steerer::has_actionable_text(text)
}


fn is_immediate_stop(text: &str) -> bool {
    // A provisional "wait" or "never mind" can introduce a correction.
    // Cancelling the utterance here would discard everything after it.
    let clean = text
        .trim()
        .trim_end_matches(['.', '!', '?', ',', ';', ':', '।', '॥', '…'])
        .to_lowercase();
    !matches!(clean.as_str(), "wait" | "hold on" | "hold up" | "never mind" | "nevermind"
        | "cancel that" | "forget it" | "dont do that" | "don't do that"
        // Hindi hold / never-mind openings can introduce a correction payload.
        | "ek minute" | "zara ruko" | "thoda ruko" | "hold karo" | "rehne do" | "jaane do"
        | "chhod do" | "एक मिनट" | "ज़रा रुको" | "थोड़ा रुको" | "रहने दो" | "जाने दो" | "छोड़ दो")
        && (crate::steerer::tail_stop(text)
            || (is_cancel_command(text) && !crate::steerer::tail_discard(text)))
}

#[test]
fn wait_for_a_possible_correction_but_stop_immediately() {
    assert!(!is_immediate_stop("Wait,"));
    assert!(!is_immediate_stop("Never mind."));
    for text in ["Stop", "Cancel!", "Skydive, stop!", "Stop nu", "Afbryd", "Hej Skydive, annuller"] {
        assert!(is_immediate_stop(text), "{text}");
    }
    assert!(!is_immediate_stop("Don't stop"));
    assert!(!is_immediate_stop("Han sagde stop"));
}

fn is_cancel_command(text: &str) -> bool {
    // English/Hindi stop phrases, repetitions included ("ruko ruko",
    // "sab band kar do"), share one definition with the steerer so the
    // partial-cancel path and the steering path can never disagree.
    if crate::steerer::stop_phrase(text)
        || crate::steerer::tail_stop(text)
        || crate::steerer::tail_discard(text)
    {
        return true;
    }
    let clean: String = text
        .chars()
        .filter(|c| c.is_alphanumeric() || c.is_whitespace())
        .collect::<String>()
        .trim()
        .to_ascii_lowercase();
    // "wait" / "hold on" pause pending work (hold_command); they
    // never cancel it. Cancelling here made the outcome depend on
    // whether a partial decoded before the endpoint.
    let clean = buadive_core::russian::command(&clean)
        .or_else(|| buadive_core::arabic::command(&clean))
        .or_else(|| buadive_core::hindi::command(text))
        .or_else(|| buadive_core::indonesian::command(text).map(Into::into))
        .or_else(|| buadive_core::romanian::command(text))
        .unwrap_or(clean);
    // A translated "wait" ("ek minute", "tunggu") is a Hold for the steerer,
    // not a cancel here — only the English forms above cancel.
    let mut command = clean.as_str();
    let prefixes = ["okay ", "ok ", "hey ", "no ", "wait ", "please ", "just ",
        "yeah ", "hmm ", "haan ", "acha ", "theek hai ", "got it ", "right ", "sure ",
        "skydive ", "sky dive ", "bua dive ", "buadive ", "dive "].into_iter();
    let prefixes = prefixes.chain(["hej ", "nej "]);
    while let Some(rest) = prefixes.clone().find_map(|p| command.strip_prefix(p)) {
        command = rest.trim_start();
    }
    let command = command.strip_suffix(" please").unwrap_or(command);
    if matches!(command, "never mind" | "nevermind" | "forget it" | "lets stop"
        | "cancel all" | "stop everything" | "stop doing that" | "stop right now"
        | "dont do that" | "dont do it" | "do not do that" | "dont click" | "dont send it"
        | "i said stop" | "afbryd" | "annuller" | "stop nu" | "stop lige" | "stop det" | "stop alt")
    {
        return true;
    }
    matches!(command, "stop" | "cancel" | "abort" | "stop now" | "cancel that" | "stop it" | "stop that" | "stop this"
        | "stop stop" | "stop stop stop" | "stop drawing" | "stop typing" | "stop clicking" | "cancel it" | "cancel this"
        | "cancel all" | "stop everything" | "stop right now")
}

/// Bare or tail-clause hold ("wait", "ek minute", "open chrome.
/// Wait."): pause pending work with hold priority, never cancel.
fn hold_command(text: &str) -> bool {
    crate::audience::hold_phrase(text) || crate::steerer::tail_hold(text)
}

#[test]
fn resume_keyword_lane_matches_whole_utterance_only() {
    // Tier-0 while paused; capture gates on hub.is_paused(), so
    // these forms only ever unpause, never capture media speech.
    for text in [
        "Continue", "resume.", "keep going", "Okay, continue please",
        "aage badho", "jaari rakho", "आगे बढ़ो", "जारी रखो", "bhai chalo",
    ] {
        assert!(crate::steerer::resume_command(text), "{text}");
    }
    // Longer requests containing the word are not the keyword lane:
    // they steer normally (and "resume the video" is media control).
    for text in [
        "resume the video", "continue watching", "continue the drawing",
        "open chrome and continue", "chalo chrome kholo", "continuing",
    ] {
        assert!(!crate::steerer::resume_command(text), "{text}");
    }
}

#[test]
fn natural_stop_phrases_cancel_but_other_uses_of_stop_do_not() {
    for text in ["Stop.", "Okay, stop.", "No, wait, stop it!", "Stop please", "stop drawing",
                 "Hey Skydive, stop!", "Stop everything", "stop stop stop stop"] {
        assert!(is_cancel_command(text), "{text}");
    }
    for text in ["Never mind.", "Don't do that"] {
        assert!(is_cancel_command(text), "{text}");
    }
    // Wait pauses with hold priority; it never cancels, whether it
    // arrives as a partial or only as the final decode.
    for text in ["Wait!", "Hold on", "please wait", "hmm wait", "ek minute",
                 "open chrome. Wait.", "chrome kholo. Zara ruko."] {
        assert!(!is_cancel_command(text), "{text}");
        assert!(hold_command(text), "{text}");
        assert!(!is_immediate_stop(text), "{text}");
    }
    for text in ["Stop the music", "Don't stop", "Open the bus stop page", "Okay"] {
        assert!(!is_cancel_command(text), "{text}");
    }
}

#[test]
fn indonesian_stop_words_cancel_but_requests_that_contain_them_do_not() {
    for text in ["Berhenti.", "Berhenti, berhenti!", "Oke, stop dulu.", "Tolong hentikan", "Batal."] {
        assert!(is_cancel_command(text), "{text}");
    }
    for text in ["Jangan berhenti", "Jangan tutup jendela", "Batalkan", "Batalkan pesanan ini", "Berhenti berlangganan", "Tunggu"] {
        assert!(!is_cancel_command(text), "{text}");
    }
}

#[test]
fn hindi_stop_words_cancel_but_requests_that_contain_them_do_not() {
    for text in ["Ruko.", "Band karo!", "Arre ruko na", "रुको।", "बंद करो", "Sab band karo",
                 "Ruko ruko", "Band karo band karo", "रुको रुको", "Stop kar do",
                 "Sab band kar do", "Bas bas",
                 // Common shouted forms the table missed (exact whole
                 // utterance only, so requests containing them are safe).
                 "Ruk ja", "रुक जा", "Tham jao", "थम जाओ", "Bas kar do", "बस कर दो",
                 "Khatam karo", "खत्म करो", "Abhi band karo", "अभी बंद करो",
                 "Sab rok do", "Ise band karo", "इसे बंद करो", "Band karo ise",
                 "Abort abort", "Halt", "Cancel everything", "Stop immediately",
                 "Stop doing it"] {
        assert!(is_cancel_command(text), "{text}");
        assert!(is_immediate_stop(text), "immediate: {text}");
    }
    for text in ["Tab band karo", "YouTube kholo", "Nahi dusra wala", "Band practice kal hai", "Ek minute",
                 "YouTube mat kholo", "Stop the music",
                 // The new forms inside a real request must not cancel.
                 "Khatam karo homework", "Ruk ja station par", "Ise band karo aur youtube kholo",
                 "Halt the process", "Cancel everything on my calendar"] {
        assert!(!is_cancel_command(text), "{text}");
    }
}

#[test]
fn danda_punctuated_hindi_hold_and_payload_route_like_roman() {
    // The danda is Hindi sentence punctuation: a hold opening
    // punctuated with it can still introduce a correction, so it
    // must not cancel immediately like a bare stop.
    for text in ["ज़रा रुको।", "थोड़ा रुको।", "एक मिनट।", "रहने दो।"] {
        assert!(!is_immediate_stop(text), "{text}");
    }
    assert!(is_immediate_stop("रुको।"));
    // A confirmation after a stop is not a new command payload,
    // danda or not; a real payload after it still re-arms.
    assert!(!stop_payload_follows("रुको ठीक है।"));
    assert!(!stop_payload_follows("ruko haan theek hai"));
    assert!(stop_payload_follows("रुको। क्रोम खोलो।"));
}

#[test]
fn romanian_stop_words_cancel_but_requests_that_contain_them_do_not() {
    for text in ["Oprește.", "Oprește-te!", "Opreste", "Gata, oprește-te, te rog.", "Ajunge!", "Anulare"] {
        assert!(is_cancel_command(text), "{text}");
    }
    for text in ["Nu te opri", "Oprește muzica", "Anulează", "Anulează comanda", "Așteaptă", "Nu închide fereastra"] {
        assert!(!is_cancel_command(text), "{text}");
    }
}

#[cfg(test)]
fn same_transcript(a: &str, b: &str) -> bool {
    let normalized = |s: &str| s.trim().trim_end_matches(['.', '?', '!', ',']).to_lowercase();
    normalized(a) == normalized(b)
}

#[test]
fn confirmation_and_stray_speech_do_not_redirect_a_command() {
    assert!(same_transcript("Like this video.", "like this video"));
    assert!(!same_transcript("play this video", "pause this video"));
    assert!(is_filler_noise("I."));
    assert!(is_filler_noise("Uh, can you"));
    assert!(is_filler_noise("And you know"));
    assert!(!is_filler_noise("Pause."));
    assert!(!is_filler_noise("Open Google Docs"));
    assert!(is_filler_noise("Ну, эм"));
    assert!(!is_filler_noise("Да."));
    assert!(is_cancel_command("Стоп.") && is_cancel_command("Отмена."));
    // The start of "отмени последнее действие" must not cancel the run.
    assert!(!is_cancel_command("Отмени.") && !is_cancel_command("Отмени последнее действие"));
}

fn is_filler_noise(text: &str) -> bool {
    !crate::steerer::has_actionable_text(text)
}

/// Live diagnostic probe for `buadive test-mic`: opens default WASAPI input, records `duration_ms`,
/// resamples to 16 kHz, and reports device info, sample count, ambient/peak RMS, and Silero neural VAD probabilities.
pub fn probe_microphone(duration_ms: u64) -> Result<String> {
    let cfg = buadive_core::VoiceConfig::default();
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| anyhow!("no default microphone found"))?;
    let dev_name = device.name().unwrap_or_else(|_| "Default Mic".into());
    let (stream_cfg, sample_fmt) = open_default_input_config(&device)?;
    let (pcm_tx, pcm_rx) = pcm_channel(PCM_CAPACITY_SAMPLES);
    let stream = build_resampled_input_stream(&device, &stream_cfg, sample_fmt, pcm_tx)?;
    stream.play()?;

    let mut vad = VadEngine::load_or_fallback(Path::new(&cfg.vad_model_path), 512, 32);
    let mut acc = Vec::new();
    let mut total_samples = 0usize;
    let mut peak_rms = 0.0f32;
    let mut min_rms = f32::MAX;
    let mut peak_prob = 0.0f32;
    let mut voiced_frames = 0usize;
    let mut total_frames = 0usize;
    let started = Instant::now();
    let target = Duration::from_millis(duration_ms.max(300));

    while started.elapsed() < target {
        if let Ok(chunk) = pcm_rx.recv_timeout(Duration::from_millis(40)) {
            total_samples += chunk.len();
            acc.extend_from_slice(&chunk);
            while acc.len() >= 512 {
                let frame: Vec<f32> = acc.drain(..512).collect();
                let (voiced, rms, prob, _) = vad.process(&frame);
                peak_rms = peak_rms.max(rms);
                min_rms = min_rms.min(rms);
                peak_prob = peak_prob.max(prob);
                if voiced {
                    voiced_frames += 1;
                }
                total_frames += 1;
            }
        }
    }
    drop(stream);

    Ok(format!(
        "Device: {} | Native: {}Hz {}ch {:?} | VAD: {} | 16kHz samples: {} ({} frames) | min_rms={:.5} peak_rms={:.5} | peak_speech_prob={:.3} | voiced_frames={}/{}",
        dev_name,
        stream_cfg.sample_rate.0,
        stream_cfg.channels,
        sample_fmt,
        vad.label(),
        total_samples,
        total_frames,
        if min_rms == f32::MAX { 0.0 } else { min_rms },
        peak_rms,
        peak_prob,
        voiced_frames,
        total_frames
    ))
}

#[test]
fn mic_gap_detector_bounds_windows_and_macos_but_not_linux() {
    assert!(!mic_gap_dead(99, Some(100)));
    assert!(mic_gap_dead(100, Some(100)));
    assert!(!mic_gap_dead(285, Some(286)), "Windows bound is ~10s of 35ms timeouts");
    assert!(mic_gap_dead(286, Some(286)));
    assert!(!mic_gap_dead(u32::MAX, None), "no bound where silence can be legitimate");
}

#[test]
fn mic_denied_is_terminal_and_transient_failures_back_off() {
    for denied in [
        "Access is denied. (os error 5)",
        "permission denied by WASAPI",
        "0x80070005",
    ] {
        assert!(mic_error_is_denied(denied), "{denied}");
    }
    // A device invalidated by sleep/USB replug is transient: backoff
    // retry must get its chance instead of dying on the first failure.
    assert!(!mic_error_is_denied("AUDCLNT_E_DEVICE_INVALIDATED"));
    assert!(!mic_error_is_denied("the microphone stopped sending sound"));
    assert_eq!(mic_retry_delay(1), Some(Duration::from_secs(2)));
    assert_eq!(mic_retry_delay(4), Some(Duration::from_secs(16)));
    assert_eq!(mic_retry_delay(5), None, "retries exhausted: terminal until user re-enables");
    assert_eq!(mic_retry_delay(50), None);
}

#[test]
fn short_pause_window_stays_open_until_the_full_silence_limit() {
    // The short-pause endpoint must re-check on every quiet frame: if
    // the tail decode lands a frame or two after frame 13, finalizing
    // then still beats waiting out the whole 780 ms silence limit.
    assert!(!navigation_pause_due(12, 780 / 32));
    assert!(navigation_pause_due(13, 780 / 32));
    assert!(navigation_pause_due(20, 780 / 32));
    assert!(!navigation_pause_due(24, 780 / 32), "full limit endpoints anyway");
    // Any configured silence limit above the short pause benefits;
    // at or below it the normal endpoint is already sooner.
    assert!(navigation_pause_due(13, 600 / 32));
    assert!(!navigation_pause_due(13, 13));
}

#[test]
fn onset_lead_keeps_soft_opening_words() {
    // A soft Hindi opening the VAD only catches once it gets loud:
    // keep ~448 ms of pre-roll, not 128 ms, or the opening words are
    // trimmed out of the replay before the decoder ever sees them.
    assert_eq!(onset_lead_start(Some(40)), 26);
    assert_eq!(onset_lead_start(Some(3)), 0);
    assert_eq!(onset_lead_start(None), 0);
}

#[test]
fn command_after_a_dispatched_stop_rearms_steering() {
    assert!(stop_payload_follows("ruko chrome kholo"));
    assert!(stop_payload_follows("stop open chrome"));
    assert!(!stop_payload_follows("ruko"));
    assert!(!stop_payload_follows("ruko ruko"));
    assert!(!stop_payload_follows("stop yes please"));
}

#[test]
fn runtime_device_pick_survives_reload_until_settings_change_it() {
    let mut selected = Some("USB Mic".to_string());
    let mut overridden = true;
    // Reload with the same settings value: the runtime pick stands.
    reload_device_choice(&None, &None, &mut selected, &mut overridden);
    assert_eq!(selected.as_deref(), Some("USB Mic"));
    assert!(overridden);
    // Settings changed the device: the new settings value wins.
    reload_device_choice(
        &None,
        &Some("Headset".to_string()),
        &mut selected,
        &mut overridden,
    );
    assert_eq!(selected.as_deref(), Some("Headset"));
    assert!(!overridden);
}

#[test]
fn queued_commands_replay_in_order_across_an_exit() {
    let (tx, rx) = mpsc::channel::<VoiceCmd>();
    let flag = Arc::new(AtomicBool::new(true));
    let mut device = None;
    let mut overridden = false;
    tx.send(VoiceCmd::StopListening).unwrap();
    tx.send(VoiceCmd::StartListening).unwrap();
    // The exit command is taken; the unmute stays queued for idle state
    // instead of collapsing into the mute.
    assert!(matches!(
        poll_voice_cmds(
            &rx,
            &flag,
            &mut device,
            &mut overridden,
            &mut false,
        ),
        Some(ListenExit::Muted)
    ));
    assert!(!flag.load(Ordering::SeqCst));
    assert!(matches!(rx.try_recv(), Ok(VoiceCmd::StartListening)));
}

#[test]
fn audience_gate_is_shared_logic_not_linux_only() {
    // The same gate the Windows/macOS paths call: another person's speech
    // must not steer or finalize, whether a task is running or not.
    for active_at_onset in [false, true] {
        for task_active in [false, true] {
            assert!(!final_audience_ok("Hey Sam, open YouTube", active_at_onset, task_active));
            assert!(!final_audience_ok("I told him to open mail", active_at_onset, task_active));
        }
    }
    // The user's own instruction during a task, and a question while idle,
    // still pass.
    assert!(final_audience_ok("Actually make it blue", true, false));
    assert!(final_audience_ok("YouTube kholo", false, true));
    assert!(final_audience_ok("What is that on the screen?", false, false));
    // A task ending mid-decode does not launder an aside into a new goal:
    // active_at_onset alone keeps the strict gate.
    assert!(!final_audience_ok("And he tried to open a terminal", true, false));
}

#[test]
fn partial_audience_gate_is_shared_logic_not_linux_only() {
    // Runs on every platform (no core Linux-only hub wiring): a
    // bystander's partial neither shows nor steers, an addressed
    // request steers, and an unaddressed idle request only prepares.
    let hub = SteeringHub::new();
    let mut rx = hub.subscribe();
    let ui = RwLock::new(VoiceUiState::default());
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = PartialCapture { hub: &hub, event: None, event_epoch: None, prepared: false };
    let frame = PartialFrame {
        blocked: false, user_activated: true, active_at_onset: false,
        speech_epoch: hub.cancel_epoch(), session: 31, utterance: 32, session_samples_16k: 8000,
        utterance_onset_ms: None, last_voiced_ms: None,
        continuation_accepted: false,
    };
    assert_ne!(partials.on_partial(&ui, &mut steerer, "I told him", "I told him to open YouTube", frame), PartialOutcome::Steering);
    assert!(ui.read().partial_transcript.is_empty(), "aside is never displayed");
    assert!(rx.try_recv().is_err(), "aside never reaches the hub");
    assert_ne!(partials.on_partial(&ui, &mut steerer, "", "Hey Sam, open YouTube", frame), PartialOutcome::Steering);
    assert!(ui.read().partial_transcript.is_empty() && rx.try_recv().is_err());
    assert_eq!(partials.on_partial(&ui, &mut steerer, "", "Hey Skydive, open Firefox", frame), PartialOutcome::Steering,
        "addressed request may steer early");
    assert_ne!(partials.on_partial(&ui, &mut steerer, "", "Open YouTube and search for cats", frame), PartialOutcome::Steering,
        "unaddressed idle partial waits for the final");
    assert_eq!(ui.read().partial_transcript, "Open YouTube and search for cats");
}

#[test]
fn pcm_backlog_evicts_oldest_silence_and_keeps_the_newest_speech() {
    // Capacity 1_200 samples stands in for the ~10 s production bound.
    // 300-sample chunks stay uncoalesced (300 + 300 > 512).
    let (tx, rx) = pcm_channel(1_200);
    // Near-silence chunks (RMS below the audible floor), identifiable by value.
    for i in 1..=4 {
        tx.send_slice(&vec![i as f32 * 0.0001; 300]);
    }
    assert_eq!(rx.queued_samples(), 1_200);
    // Decode backlog full: the newest speech must survive, oldest silence goes.
    tx.send_slice(&vec![0.5; 300]);
    assert_eq!(rx.queued_samples(), 1_200);
    let first = rx.recv_timeout(Duration::from_millis(10)).unwrap();
    assert_eq!(first[0], 0.0002, "oldest silence evicted, not the newest chunk");
    let mut last = first;
    while let Ok(chunk) = rx.try_recv() {
        last = chunk;
    }
    assert_eq!(last[0], 0.5, "latest speech is still queued");
}

#[test]
fn pcm_backlog_of_pure_speech_evicts_oldest_never_newest() {
    let (tx, rx) = pcm_channel(1_200);
    for i in 1..=6 {
        tx.send_slice(&vec![i as f32 * 0.1; 300]);
    }
    assert_eq!(rx.queued_samples(), 1_200);
    let mut values = Vec::new();
    while let Ok(chunk) = rx.try_recv() {
        values.push(chunk[0]);
    }
    assert_eq!(values.len(), 4);
    assert!((values[0] - 0.3).abs() < 1e-6, "stale speech evicted first: {values:?}");
    assert!((values[3] - 0.6).abs() < 1e-6, "newest speech kept: {values:?}");
}

#[test]
fn pcm_queue_coalesces_small_chunks_and_bounds_total_samples() {
    let (tx, rx) = pcm_channel(160_000);
    for _ in 0..100 {
        tx.send_slice(&vec![0.05; 160]); // ~10 ms chunks
    }
    assert_eq!(rx.queued_samples(), 16_000);
    let first = rx.recv_timeout(Duration::from_millis(10)).unwrap();
    assert!(first.len() > 160 && first.len() <= 512,
        "small chunks coalesce toward one 512-sample frame, got {}", first.len());
    // A single oversized chunk keeps its tail (the latest speech), bounded.
    let (tx, rx) = pcm_channel(100);
    tx.send_slice(&(0..250).map(|i| i as f32 / 250.0).collect::<Vec<_>>());
    assert_eq!(rx.queued_samples(), 100);
    let only = rx.recv_timeout(Duration::from_millis(10)).unwrap();
    assert_eq!(only.len(), 100);
    assert!((only[0] - 150.0 / 250.0).abs() < 1e-6);
}

#[test]
fn pcm_recycled_buffers_are_reused_and_the_pool_stays_bounded() {
    let (tx, rx) = pcm_channel(160_000);
    tx.send_slice(&vec![0.05; 512]);
    let chunk = rx.recv_timeout(Duration::from_millis(10)).unwrap();
    let ptr = chunk.as_ptr();
    rx.recycle(chunk);
    tx.send_slice(&vec![0.06; 512]);
    let again = rx.recv_timeout(Duration::from_millis(10)).unwrap();
    assert_eq!(again.as_ptr(), ptr, "steady-state send reuses the recycled buffer");
    // Pool is bounded however many buffers are handed back.
    for _ in 0..64 {
        rx.recycle(vec![0.0; 512]);
    }
    assert!(rx.0.state.lock().free.len() <= PCM_FREE_BUFFERS);
}

#[test]
fn ui_state_assign_from_reuses_string_capacity() {
    let src = VoiceUiState {
        ready: true,
        mic_name: "Mic".into(),
        partial_transcript: "open youtube".into(),
        last_error: Some("boom".into()),
        ..Default::default()
    };
    let mut dst = VoiceUiState::default();
    dst.assign_from(&src);
    assert_eq!(dst.partial_transcript, "open youtube");
    let ptr = dst.partial_transcript.as_ptr();
    dst.assign_from(&src);
    assert_eq!(dst.partial_transcript.as_ptr(), ptr);
    let cleared = VoiceUiState::default();
    dst.assign_from(&cleared);
    assert!(!dst.ready && dst.partial_transcript.is_empty() && dst.last_error.is_none());
}

#[test]
fn pcm_queue_timeout_and_disconnect_match_the_old_channel() {
    let (tx, rx) = pcm_channel(1_000);
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(10)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    tx.send_slice(&vec![0.05; 160]);
    drop(tx);
    assert_eq!(rx.recv_timeout(Duration::from_millis(10)).unwrap().len(), 160);
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(10)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn pcm_close_drains_queued_audio_then_disconnects() {
    // Device-not-available must end the session at once (retry /
    // terminal surface), not after the ~10 s Windows gap detector:
    // the error callback closes the queue, already-queued speech
    // still drains, then the receiver sees Disconnected.
    let (tx, rx) = pcm_channel(160_000);
    tx.send_slice(&vec![0.05; 512]);
    tx.send_slice(&vec![0.06; 512]);
    tx.close();
    tx.send_slice(&vec![0.07; 512]); // after close: dropped
    assert_eq!(rx.recv_timeout(Duration::from_millis(10)).unwrap().len(), 512);
    assert_eq!(rx.recv_timeout(Duration::from_millis(10)).unwrap().len(), 512);
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(10)),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn every_cpal_sample_format_converts_to_full_scale_f32() {
    // Devices whose default format is i32/f64/u8/... used to fail
    // stream open entirely ("unsupported mic sample format") and
    // burn the retry budget to terminal. Conversion is generic
    // over cpal's Sample trait; f32 keeps its zero-copy path.
    let mut out = Vec::new();
    convert_samples(&[i8::MIN, 0, i8::MAX], &mut out);
    assert_eq!(out[0], -1.0);
    assert_eq!(out[1], 0.0);
    assert!(out[2] > 0.99 && out[2] <= 1.0);
    convert_samples(&[i16::MIN, 0, i16::MAX], &mut out);
    assert_eq!(out, vec![-1.0, 0.0, i16::MAX as f32 / 32768.0]);
    convert_samples(&[i32::MIN, 0, i32::MAX], &mut out);
    assert_eq!(out[0], -1.0);
    assert!(out[2] > 0.999 && out[2] <= 1.0);
    convert_samples(&[i64::MIN, 0], &mut out);
    assert_eq!(out, vec![-1.0, 0.0]);
    convert_samples(&[0u8, 128, 255], &mut out);
    assert_eq!(out[0], -1.0);
    assert_eq!(out[1], 0.0);
    assert!(out[2] > 0.99 && out[2] <= 1.0);
    convert_samples(&[0u16, 32768, u16::MAX], &mut out);
    assert_eq!(out[0], -1.0);
    assert_eq!(out[1], 0.0);
    convert_samples(&[0u32, 1 << 31, u32::MAX], &mut out);
    assert_eq!(out[0], -1.0);
    assert_eq!(out[1], 0.0);
    convert_samples(&[0u64, 1 << 63], &mut out);
    assert_eq!(out, vec![-1.0, 0.0]);
    convert_samples(&[-0.5f64, 0.25], &mut out);
    assert_eq!(out, vec![-0.5, 0.25]);
}

#[test]
fn confirm_intercept_is_fenced_by_the_generation_at_speech_onset() {
    // An utterance that began before the consent card appeared must
    // never answer it: its cumulative partial still contains words
    // spoken before the question existed ("yes delete it" said to
    // someone else). Same class in reverse: speech begun for the
    // card must not steer as a fresh command once the card closes,
    // and a re-armed card must not inherit the previous answer.
    let confirm = ConfirmIntercept::new();
    let before_card = confirm.snapshot(None);
    assert_eq!(confirm.route(before_card), ConfirmRoute::Steer);
    confirm.set(true);
    assert_eq!(confirm.route(before_card), ConfirmRoute::Quarantine);
    assert!(!confirm.offer(before_card.generation, "yes delete it"));
    assert!(confirm.transcript().is_empty());

    // Speech that begins while this card is up answers it.
    let for_card = confirm.snapshot(None);
    let ConfirmRoute::Confirm(generation) = confirm.route(for_card) else {
        panic!("onset during the card must route to confirm");
    };
    assert!(confirm.offer(generation, "yes"));
    assert_eq!(confirm.transcript(), "yes");

    // Card closes mid-utterance: the remainder is quarantined, and
    // a late write for the old generation cannot land after re-arm.
    confirm.set(false);
    assert_eq!(confirm.route(for_card), ConfirmRoute::Quarantine);
    assert!(confirm.transcript().is_empty(), "closing clears the answer");
    confirm.set(true);
    assert_eq!(confirm.route(for_card), ConfirmRoute::Quarantine);
    assert!(!confirm.offer(generation, "yes"), "stale generation write must not land");
    assert!(confirm.transcript().is_empty());

    // Speech whose audio onset predates the arm instant (VAD caught
    // it late, pre-roll replayed) is quarantined even though the
    // snapshot itself was taken while the card was up.
    let armed_before_speech = confirm.snapshot(Some(Instant::now()));
    assert!(matches!(confirm.route(armed_before_speech), ConfirmRoute::Confirm(_)));
    let speech_began_first = confirm.snapshot(Some(Instant::now() - Duration::from_secs(2)));
    assert_eq!(confirm.route(speech_began_first), ConfirmRoute::Quarantine);
}

#[test]
fn redundant_disarm_does_not_quarantine_speech_in_flight() {
    // Every `set` bumped the generation, including a disarm when no
    // card was armed (double guard drop, cleanup paths): normal
    // speech already in flight was quarantined for its whole
    // utterance by a card that never existed. Disarming an already
    // disarmed intercept is a no-op; arming still always fences.
    let confirm = ConfirmIntercept::new();
    let in_flight = confirm.snapshot(None);
    confirm.set(false);
    confirm.set(false);
    assert_eq!(confirm.route(in_flight), ConfirmRoute::Steer);
    confirm.set(true);
    assert_eq!(confirm.route(in_flight), ConfirmRoute::Quarantine);
    let for_card = confirm.snapshot(None);
    confirm.set(false);
    assert_eq!(confirm.route(for_card), ConfirmRoute::Quarantine);
    let after = confirm.snapshot(None);
    confirm.set(false);
    assert_eq!(confirm.route(after), ConfirmRoute::Steer);
}

#[test]
fn audio_onset_is_anchored_to_received_audio_not_session_start() {
    // The onset estimate used cumulative processed samples from
    // session start, so any mic-start delay, gap, or evicted
    // backlog shifted speech earlier than it was spoken -- an
    // answer begun just after the card armed read as predating it
    // and was quarantined. Anchoring to the newest received sample
    // keeps the estimate on the wall clock however much audio is
    // still queued behind the onset.
    let now = Instant::now();
    // Onset 16_000 samples (1 s) behind the newest received audio.
    let onset = audio_onset_instant(now, 48_000, 64_000);
    assert_eq!(now.duration_since(onset), Duration::from_secs(1));
    // No backlog: onset is the newest audio, i.e. now.
    assert_eq!(audio_onset_instant(now, 64_000, 64_000), now);
    // Inconsistent counters never move onset into the future.
    assert_eq!(audio_onset_instant(now, 64_001, 64_000), now);
}

#[test]
fn cap_continuation_tail_is_bounded_and_recycles_buffers() {
    // The hard-cap overlap tail keeps the last ~1 s of frames so the
    // word the cap cut is re-heard whole. It is pushed every active
    // frame, so it must be bounded and allocation-free once warm.
    let mut tail = FrameTail::new(32);
    for i in 0..200 {
        tail.push(i % 3 != 0, &[i as f32; 512]);
    }
    assert_eq!(tail.len(), 32);
    let lead = tail.take();
    assert_eq!(lead.len(), 32);
    assert_eq!(lead[0].1[0], 168.0, "oldest retained frame");
    assert_eq!(lead[31].1[0], 199.0, "newest frame is the cap frame");
    assert!(tail.is_empty());
    // Buffers handed out in the lead come back through push recycling:
    // after warm-up the tail reuses its own evicted buffers.
    let mut tail = FrameTail::new(4);
    for i in 0..4 {
        tail.push(true, &[i as f32; 512]);
    }
    let warm: Vec<_> = tail.frames.iter().map(|(_, f)| f.as_ptr()).collect();
    for i in 4..40 {
        tail.push(true, &[i as f32; 512]);
    }
    assert!(tail.frames.iter().all(|(_, f)| warm.contains(&f.as_ptr())));
}

#[test]
fn cap_continuation_text_holds_the_cut_word_and_dedupes_overlap() {
    // Sealed segment excludes the possibly-cut trailing word; the
    // overlap re-decode supplies it whole, and words the overlap
    // repeats from the sealed suffix are dropped exactly once.
    let (sealed, held) = split_cap_text("open youtube and search for cat", 0);
    assert_eq!((sealed.as_str(), held.as_str()), ("open youtube and search for", "cat"));
    assert_eq!(continuation_segment_text(&sealed, "for cats videos"), "cats videos");
    assert_eq!(continuation_segment_text(&sealed, "search for cats"), "cats");
    // Hindi cut word: Devanagari token held and re-heard whole.
    let (sealed, held) = split_cap_text("यूट्यूब खोलो और गा", 0);
    assert_eq!((sealed.as_str(), held.as_str()), ("यूट्यूब खोलो और", "गा"));
    assert_eq!(continuation_segment_text(&sealed, "और गाना चलाओ"), "गाना चलाओ");
    // A cap landing in a real pause (>=4 quiet frames) seals the
    // complete last word; overlap dedupe still prevents its repeat.
    let (sealed, held) = split_cap_text("open youtube", 6);
    assert_eq!((sealed.as_str(), held.as_str()), ("open youtube", ""));
    assert_eq!(continuation_segment_text(&sealed, "youtube and search"), "and search");
    // Single-token segment is held entire, never sealed as a fragment.
    let (sealed, held) = split_cap_text("yout", 0);
    assert_eq!((sealed.as_str(), held.as_str()), ("", "yout"));
    // Confirm cumulative: prefix plus deduped continuation.
    assert_eq!(
        continuation_confirm_text("yes delete the", "the file please"),
        "yes delete the file please"
    );
}

#[test]
fn zero_rate_or_channel_mic_is_an_error_not_garbage_audio() {
    assert!(validate_stream_config(48_000, 2).is_ok());
    assert!(validate_stream_config(16_000, 1).is_ok());
    assert!(validate_stream_config(0, 2).is_err());
    assert!(validate_stream_config(48_000, 0).is_err());
    // Below 8 kHz the resampler's clamp silently re-timed the audio
    // (a 4 kHz device decoded at double speed); absurd rates/channel
    // counts are a broken driver report, not a microphone. Both must
    // surface as mic errors instead of garbage transcription.
    assert!(validate_stream_config(4_000, 1).is_err());
    assert!(validate_stream_config(7_999, 1).is_err());
    assert!(validate_stream_config(8_000, 1).is_ok());
    assert!(validate_stream_config(192_000, 8).is_ok());
    assert!(validate_stream_config(768_000, 2).is_err());
    assert!(validate_stream_config(48_000, 256).is_err());
}

#[test]
fn tail_stop_clause_cancels_and_backchannel_partial_is_consumed() {
    for text in ["search cats. Stop.", "chrome kholo. Ruko.", "open chrome, stop",
                 "open chrome. Never mind.", "yeah stop", "hmm stop"] {
        assert!(is_cancel_command(text), "{text}");
    }
    assert!(is_immediate_stop("search cats. Stop."));
    assert!(!is_immediate_stop("open chrome. Never mind."));
    for text in ["he said stop", "stop the music", "don't stop"] {
        assert!(!is_cancel_command(text), "{text}");
    }
    assert!(!stop_payload_follows("stop never mind"));

    // Backchannel during a task: no ack, no steering, consumed so
    // the agreement gate does not redeliver it every decode.
    let hub = SteeringHub::new();
    hub.set_task_active(true);
    let mut rx = hub.subscribe();
    let ui = RwLock::new(VoiceUiState::default());
    let mut steerer = IncrementalWordSteerer::new(3);
    let mut partials = PartialCapture { hub: &hub, event: None, event_epoch: None, prepared: false };
    let frame = PartialFrame {
        blocked: false, user_activated: true, active_at_onset: true,
        speech_epoch: hub.cancel_epoch(), session: 31, utterance: 32,
        session_samples_16k: 8000, utterance_onset_ms: Some(20),
        last_voiced_ms: Some(500), continuation_accepted: false,
    };
    for text in ["hmm", "theek hai", "हाँ", "got it"] {
        assert_eq!(
            partials.on_partial(&ui, &mut steerer, "", text, frame),
            PartialOutcome::Delivered, "{text}"
        );
        assert!(ui.read().partial_transcript.is_empty(), "{text}");
    }
    assert!(rx.try_recv().is_err(), "backchannel must not ack or steer");
    // A clause growing out of the acknowledgement steers.
    assert_eq!(
        partials.on_partial(&ui, &mut steerer, "hmm", "hmm open chrome", frame),
        PartialOutcome::Steering
    );
}
