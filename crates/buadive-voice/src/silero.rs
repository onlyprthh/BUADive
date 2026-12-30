use crate::vad::SimpleVad;
use anyhow::{anyhow, Result};
use ort::session::Session;
use ort::value::TensorRef;
use ort::environment::Environment;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

static ORT_ENV: OnceLock<std::result::Result<Environment, String>> = OnceLock::new();

#[cfg(not(windows))]
fn find_onnxruntime_dll(model: &Path) -> Option<PathBuf> {
    Some(model.with_file_name(buadive_core::paths::ONNX_LIB)).filter(|p| p.is_file())
}

#[cfg(windows)]
fn find_onnxruntime_dll(model: &Path) -> Option<PathBuf> {
    let local_app_data = std::env::var("LOCALAPPDATA")
        .unwrap_or_else(|_| r"C:\Users\alish\AppData\Local".to_string());
    let candidates = [
        model.with_file_name("onnxruntime.dll"),
        PathBuf::from(r"C:\AppsNew\LocalJarvis\.venv\Lib\site-packages\onnxruntime\capi\onnxruntime.dll"),
        PathBuf::from(format!(r"{local_app_data}\Handy\onnxruntime.dll")),
    ];
    candidates.into_iter().find(|p| p.is_file())
}

fn ensure_ort_env(model: &Path) -> Result<Environment> {
    let res = ORT_ENV.get_or_init(|| {
        let Some(dll) = find_onnxruntime_dll(model) else {
            return Err("ONNX Runtime is missing. Install the voice pack in Settings.".to_string());
        };
        let env = ort::init_from(&dll)
            .map_err(|e| format!("ort::init_from({}): {e}", dll.display()))?
            .build()
            .map_err(|e| format!("ort::EnvironmentBuilder::build: {e}"))?;
        tracing::info!("Loaded native ONNX Runtime dynamically from {}", dll.display());
        Ok(env)
    });
    match res {
        Ok(env) => Ok(env.clone()),
        Err(msg) => Err(anyhow!("{msg}")),
    }
}

/// Real neural Silero VAD (`silero_vad.onnx`) running locally on CPU via `onnxruntime.dll`.
/// Matches LocalJarvis's exact 512-sample (32ms @ 16kHz) streaming inference with 64-sample context
/// and `[2, 1, 128]` recurrent state, cleanly rejecting USB mic hum & fan noise while catching
/// natural speech at `p >= 0.50`.
pub struct SileroVad {
    session: Session,
    state: Vec<f32>,   // [2, 1, 128] = 256 f32s
    context: Vec<f32>, // 64 f32s
    /// Reused inference input (context + frame); borrowed by TensorRef
    /// views so a frame allocates nothing.
    input_buf: [f32; 576],
    in_speech: bool,
    silence_frames: usize,
    silence_limit_frames: usize,
    threshold: f32,
    weak_voiced_frames: usize,
    /// RMS fallback used once inference fails repeatedly: a broken
    /// Silero session must degrade to energy VAD, never deafen the
    /// listener (the old path returned non-voiced forever, logging a
    /// warning 31x/second).
    fallback: SimpleVad,
    degrade: DegradeAfter,
    gate: QuietGate,
}

/// Near-digital-silence gate: after ~1 s of frames the neural model
/// itself scores as non-speech at RMS below any plausible voice
/// (SimpleVad's minimum voiced RMS is 0.002), inference is skipped
/// until energy returns. Hours of silence otherwise burn 31 neural
/// inferences/second forever. Audible hum/noise never gates — the
/// neural model is exactly what rejects it. Entry resets the
/// recurrent state, so waking is a clean session-start onset, and
/// the 64-sample context keeps tracking while gated.
#[derive(Debug, Clone, Default)]
struct QuietGate {
    quiet_frames: usize,
    gated: bool,
}

const GATE_RMS: f32 = 0.0006;
/// Wake floor only 1.5x the entry floor: sustained soft speech at
/// RMS ~0.001 from a quiet/far mic is exactly what the neural model
/// is for, and a higher wake floor skipped every such frame before
/// inference, deafening that speaker for the whole session. The
/// onset peak wakes even softer speech (crest factor 3-5x) while
/// steady hum at the same RMS (peak ~1.4x RMS) stays gated.
const GATE_WAKE_RMS: f32 = 0.0009;
const GATE_WAKE_PEAK: f32 = 0.0035;
const GATE_ENTER_FRAMES: usize = 31; // ~1 s at 32 ms/frame

impl QuietGate {
    /// Feed a neural verdict; returns true on the frame the gate
    /// engages (caller resets recurrent state).
    fn observe_neural(&mut self, rms: f32, prob: f32, in_speech: bool) -> bool {
        if !in_speech && prob < 0.10 && rms < GATE_RMS {
            self.quiet_frames += 1;
            if self.quiet_frames >= GATE_ENTER_FRAMES && !self.gated {
                self.gated = true;
                return true;
            }
        } else {
            self.quiet_frames = 0;
        }
        false
    }

    /// While gated: true = stay gated (skip inference). Energy at or
    /// above the wake floor ungates immediately, same frame.
    fn stay_gated(&mut self, rms: f32, peak: f32) -> bool {
        if !self.gated {
            return false;
        }
        if rms >= GATE_WAKE_RMS || peak >= GATE_WAKE_PEAK {
            self.gated = false;
            self.quiet_frames = 0;
            return false;
        }
        true
    }

    fn reset(&mut self) {
        self.quiet_frames = 0;
        self.gated = false;
    }
}

fn frame_rms_peak(frame: &[f32]) -> (f32, f32) {
    if frame.is_empty() {
        return (0.0, 0.0);
    }
    let mut sum_sq = 0.0f32;
    let mut peak = 0.0f32;
    for s in frame {
        let c = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
        sum_sq += c * c;
        peak = peak.max(c.abs());
    }
    ((sum_sq / frame.len() as f32).sqrt(), peak)
}

/// Consecutive-error counter that flips to degraded at a limit and
/// stays there until an explicit reset.
#[derive(Debug, Clone)]
struct DegradeAfter {
    consecutive_errors: u32,
    limit: u32,
    degraded: bool,
}

impl DegradeAfter {
    fn new(limit: u32) -> Self {
        Self { consecutive_errors: 0, limit: limit.max(1), degraded: false }
    }
    fn success(&mut self) {
        self.consecutive_errors = 0;
    }
    /// Returns true on the error that trips degradation.
    fn error(&mut self) -> bool {
        self.consecutive_errors += 1;
        if !self.degraded && self.consecutive_errors >= self.limit {
            self.degraded = true;
            return true;
        }
        false
    }
    fn reset(&mut self) {
        self.consecutive_errors = 0;
        self.degraded = false;
    }
}

/// Consecutive weak (hysteresis-only) frames allowed before the onset
/// threshold applies again: ~192 ms of soft tail, bounded so marginal
/// probability from fan/TV murmur cannot reset the silence counter and
/// postpone the endpoint indefinitely.
const MAX_WEAK_VOICED_FRAMES: usize = 6;

/// Onset needs the full threshold; continuing speech uses a lower one
/// (hysteresis), so a soft Hindi tail ("...karo" trailing off) is not
/// clipped by probability flutter around a single threshold.
fn voiced_decision(prob: f32, in_speech: bool, threshold: f32, weak_frames: usize) -> bool {
    prob >= threshold
        || (in_speech
            && weak_frames < MAX_WEAK_VOICED_FRAMES
            && prob >= threshold - 0.18)
}

/// Consecutive weak-frame budget: only a weak voiced frame spends
/// it. A strong frame or a silence frame resets it -- counting
/// weak frames cumulatively across an utterance let early flutter
/// exhaust the budget and clip a later soft tail.
fn next_weak_frames(prob: f32, threshold: f32, voiced: bool, weak_frames: usize) -> usize {
    if voiced && prob < threshold {
        weak_frames + 1
    } else {
        0
    }
}

/// A speech probability outside [0, 1] is a broken model output,
/// in the same class as a non-finite one.
fn prob_is_valid(prob: f32) -> bool {
    prob.is_finite() && (0.0..=1.0).contains(&prob)
}

/// Clamp a frame for inference: a NaN/Inf sample fed raw poisons the
/// recurrent state and degrades the session to RMS VAD, when the frame
/// itself was the only fault.
fn sanitize_frame(frame: &[f32], out: &mut [f32]) -> f32 {
    let mut sum_sq = 0.0f32;
    let mut count = 0usize;
    for (dst, &src) in out.iter_mut().zip(frame) {
        let clean = if src.is_finite() { src.clamp(-1.0, 1.0) } else { 0.0 };
        *dst = clean;
        sum_sq += clean * clean;
        count += 1;
    }
    if count == 0 {
        0.0
    } else {
        (sum_sq / count as f32).sqrt()
    }
}

impl SileroVad {
    pub fn load(model_path: &Path, silence_ms: u64, frame_ms: u64) -> Result<Self> {
        if !model_path.is_file() {
            return Err(anyhow!("silero_vad.onnx not found at {}", model_path.display()));
        }
        let env = ensure_ort_env(model_path)?;
        let session = Session::builder(&env)
            .map_err(|e| anyhow!("Session::builder: {e}"))?
            .with_intra_threads(2)
            .map_err(|e| anyhow!("with_intra_threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| anyhow!("with_inter_threads: {e}"))?
            .commit_from_file(model_path)
            .map_err(|e| anyhow!("failed to load {}: {e}", model_path.display()))?;

        let silence_limit_frames = ((silence_ms / frame_ms.max(1)).max(12)) as usize;
        Ok(Self {
            session,
            state: vec![0.0f32; 2 * 1 * 128],
            context: vec![0.0f32; 64],
            input_buf: [0.0f32; 576],
            in_speech: false,
            silence_frames: 0,
            silence_limit_frames,
            threshold: 0.53,
            weak_voiced_frames: 0,
            fallback: SimpleVad::new(silence_ms, frame_ms),
            degrade: DegradeAfter::new(3),
            gate: QuietGate::default(),
        })
    }

    pub fn reset(&mut self) {
        self.state.fill(0.0);
        self.context.fill(0.0);
        self.in_speech = false;
        self.silence_frames = 0;
        self.weak_voiced_frames = 0;
        self.fallback.reset();
        self.gate.reset();
        // A fresh listening session retries the neural model once; if it
        // is still broken it re-degrades within 3 frames.
        self.degrade.reset();
    }

    /// New listening session (unmute / device switch): clear recurrent
    /// state, but keep the fallback's learned noise floor and the
    /// degrade verdict — relearning a hum for 6 s (or re-failing the
    /// neural model) on every unmute manufactures phantom utterances.
    pub fn reset_session(&mut self) {
        self.state.fill(0.0);
        self.context.fill(0.0);
        self.in_speech = false;
        self.silence_frames = 0;
        self.weak_voiced_frames = 0;
        self.gate.reset();
        self.fallback.reset_utterance();
    }

    pub(crate) fn is_degraded(&self) -> bool {
        self.degrade.degraded
    }

    fn fallback_frame(&mut self, frame: &[f32]) -> (bool, f32, f32, bool) {
        let (voiced, rms, ended) = self.fallback.process(frame);
        (voiced, rms, if voiced { 1.0 } else { 0.0 }, ended)
    }

    pub fn reset_utterance(&mut self) {
        self.in_speech = false;
        self.silence_frames = 0;
        self.weak_voiced_frames = 0;
        // The degraded fallback must reset with the utterance too, or
        // its stale in-speech/silence state leaks into the next one
        // when capture force-finalizes (max length, navigation pause).
        self.gate.reset();
        self.fallback.reset_utterance();
    }

    pub fn silence_limit_frames(&self) -> usize {
        self.silence_limit_frames
    }

    /// Runs Silero VAD on a 512-sample 16 kHz mono frame.
    /// Returns `(is_voiced_now, rms, speech_prob, utterance_ended)`.
    pub fn process(&mut self, frame: &[f32]) -> Result<(bool, f32, f32, bool)> {
        if self.degrade.degraded || frame.len() != 512 {
            return Ok(self.fallback_frame(frame));
        }
        if self.gate.gated {
            let (rms, peak) = frame_rms_peak(frame);
            if self.gate.stay_gated(rms, peak) {
                // Keep the context tail current so the waking frame
                // sees the same 64 samples it would have ungated.
                sanitize_frame(&frame[512 - 64..], &mut self.context);
                return Ok((false, rms, 0.0, false));
            }
        }
        match self.process_neural(frame) {
            Ok(v) => {
                self.degrade.success();
                Ok(v)
            }
            Err(e) => {
                if self.degrade.error() {
                    // The fallback inherits the utterance the neural
                    // model had opened, or trailing silence never
                    // endpoints it (fallback starts not-in-speech).
                    self.fallback
                        .seed_speech_state(self.in_speech, self.silence_frames);
                    tracing::warn!(
                        "Silero VAD inference failing repeatedly ({e:#});                          degrading to adaptive RMS VAD for this session"
                    );
                }
                Ok(self.fallback_frame(frame))
            }
        }
    }

    fn process_neural(&mut self, frame: &[f32]) -> Result<(bool, f32, f32, bool)> {
        // One pass: sanitize straight into the inference buffer and
        // accumulate RMS on the way (no scratch copy, no second pass).
        self.input_buf[..64].copy_from_slice(&self.context);
        let rms = sanitize_frame(frame, &mut self.input_buf[64..]);
        let sr = [16000_i64];
        let input_tensor = TensorRef::from_array_view(([1usize, 576usize], &self.input_buf[..]))?;
        let state_tensor =
            TensorRef::from_array_view(([2usize, 1usize, 128usize], &self.state[..]))?;
        let sr_tensor = TensorRef::from_array_view((Vec::<usize>::new(), &sr[..]))?;

        let outputs = self.session.run(ort::inputs![
            "input" => input_tensor,
            "state" => state_tensor,
            "sr" => sr_tensor,
        ])?;

        let (_, prob_slice) = outputs[0].try_extract_tensor::<f32>()?;
        let (_, next_state) = outputs[1].try_extract_tensor::<f32>()?;
        // Wrong-shaped outputs (a mismatched model file) must count as
        // inference errors and degrade to RMS VAD: silently reading
        // prob=0 / keeping stale state deafens the listener forever.
        let Some(&prob) = prob_slice.first() else {
            return Err(anyhow!("Silero VAD produced no probability"));
        };
        if next_state.len() != self.state.len() {
            return Err(anyhow!(
                "Silero VAD state has {} values, expected {}",
                next_state.len(),
                self.state.len()
            ));
        }
        // A non-finite probability/state poisons every later frame; treat
        // it as an inference error (counted toward degradation) and clear
        // the recurrent state so a retry starts clean.
        if !prob_is_valid(prob) || next_state.iter().any(|v| !v.is_finite()) {
            self.state.fill(0.0);
            self.context.fill(0.0);
            return Err(anyhow!("Silero VAD produced non-finite output"));
        }
        self.state.copy_from_slice(next_state);
        self.context.copy_from_slice(&self.input_buf[576 - 64..]);

        if self.gate.observe_neural(rms, prob, self.in_speech) {
            // Clean recurrent state for the eventual wake onset; the
            // context tail (near-silence) stays as tracked.
            self.state.fill(0.0);
        }
        let voiced = voiced_decision(
            prob,
            self.in_speech,
            self.threshold,
            self.weak_voiced_frames,
        );
        self.weak_voiced_frames =
            next_weak_frames(prob, self.threshold, voiced, self.weak_voiced_frames);
        if voiced {
            self.in_speech = true;
            self.silence_frames = 0;
            Ok((true, rms, prob, false))
        } else if self.in_speech {
            self.silence_frames += 1;
            if self.silence_frames >= self.silence_limit_frames {
                self.in_speech = false;
                self.silence_frames = 0;
                self.weak_voiced_frames = 0;
                return Ok((false, rms, prob, true));
            }
            Ok((false, rms, prob, false))
        } else {
            Ok((false, rms, prob, false))
        }
    }
}

/// Unified VAD that uses neural `SileroVad` whenever `silero_vad.onnx` + `onnxruntime.dll` are
/// available, and falls back to `SimpleVad` otherwise.
pub enum VadEngine {
    Silero(SileroVad),
    Fallback(SimpleVad),
}

impl VadEngine {
    pub fn load_or_fallback(vad_model_path: &Path, silence_ms: u64, frame_ms: u64) -> Self {
        match SileroVad::load(vad_model_path, silence_ms, frame_ms) {
            Ok(s) => {
                tracing::info!("Neural Silero VAD ready ({})", vad_model_path.display());
                Self::Silero(s)
            }
            Err(e) => {
                tracing::warn!("Silero VAD unavailable, using fallback RMS VAD: {e:#}");
                Self::Fallback(SimpleVad::new(silence_ms, frame_ms))
            }
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Self::Silero(s) if s.is_degraded() => "Adaptive RMS VAD (Silero degraded)",
            Self::Silero(_) => "Silero Neural VAD",
            Self::Fallback(_) => "Adaptive RMS VAD",
        }
    }

    pub fn reset(&mut self) {
        match self {
            Self::Silero(s) => s.reset(),
            Self::Fallback(f) => f.reset(),
        }
    }

    /// Session restart that preserves learned ambient state (see
    /// `SileroVad::reset_session`).
    pub fn reset_session(&mut self) {
        match self {
            Self::Silero(s) => s.reset_session(),
            Self::Fallback(f) => f.reset_utterance(),
        }
    }

    pub fn reset_utterance(&mut self) {
        match self {
            Self::Silero(s) => s.reset_utterance(),
            Self::Fallback(f) => f.reset_utterance(),
        }
    }

    pub fn silence_limit_frames(&self) -> usize {
        match self {
            Self::Silero(s) => s.silence_limit_frames(),
            Self::Fallback(f) => f.silence_limit_frames(),
        }
    }

    /// Returns `(is_voiced_now, rms, speech_prob, utterance_ended)`
    pub fn process(&mut self, frame: &[f32]) -> (bool, f32, f32, bool) {
        match self {
            // SileroVad degrades internally; an Err here is defensive only.
            Self::Silero(s) => s.process(frame).unwrap_or((false, 0.0, 0.0, false)),
            Self::Fallback(f) => {
                let (v, rms, ended) = f.process(frame);
                (v, rms, if v { 1.0 } else { 0.0 }, ended)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degradation_trips_after_consecutive_errors_and_resets() {
        let mut d = DegradeAfter::new(3);
        assert!(!d.error());
        d.success();
        assert!(!d.error() && !d.error());
        assert!(d.error(), "third consecutive error degrades");
        assert!(d.degraded);
        assert!(!d.error(), "already degraded: no re-trip");
        d.reset();
        assert!(!d.degraded);
        assert!(!d.error());
    }

    #[test]
    fn hysteresis_keeps_soft_speech_tail_voiced() {
        // Onset needs the full threshold.
        assert!(!voiced_decision(0.45, false, 0.53, 0));
        assert!(voiced_decision(0.53, false, 0.53, 0));
        // Continuing speech survives probability flutter below it.
        assert!(voiced_decision(0.45, true, 0.53, 0));
        assert!(voiced_decision(0.35, true, 0.53, 0));
        assert!(!voiced_decision(0.30, true, 0.53, 0));
    }

    #[test]
    fn weak_frame_budget_is_consecutive_and_probability_is_bounded() {
        // The weak budget counts CONSECUTIVE weak frames: a silence
        // frame between soft syllables must not spend the budget a
        // later soft tail needs, or Hindi tails clip after any
        // earlier flutter in the same utterance.
        assert_eq!(next_weak_frames(0.45, 0.53, true, 3), 4);
        assert_eq!(next_weak_frames(0.60, 0.53, true, 3), 0, "strong resets");
        assert_eq!(next_weak_frames(0.10, 0.53, false, 3), 0, "silence resets");
        // A probability outside [0, 1] is a broken model output,
        // not speech: it must degrade like a non-finite one.
        assert!(prob_is_valid(0.0) && prob_is_valid(1.0) && prob_is_valid(0.53));
        assert!(!prob_is_valid(1.5) && !prob_is_valid(-0.2));
        assert!(!prob_is_valid(f32::NAN) && !prob_is_valid(f32::INFINITY));
    }

    #[test]
    fn hysteresis_cannot_postpone_the_endpoint_forever() {
        // Marginal probability (fan/TV murmur at p=0.40) may extend the
        // tail briefly, but must not reset the silence counter forever:
        // after the weak-frame budget, onset threshold applies again.
        assert!(voiced_decision(0.40, true, 0.53, MAX_WEAK_VOICED_FRAMES - 1));
        assert!(!voiced_decision(0.40, true, 0.53, MAX_WEAK_VOICED_FRAMES));
        assert!(voiced_decision(0.60, true, 0.53, MAX_WEAK_VOICED_FRAMES));
    }

    #[test]
    fn non_finite_samples_are_sanitized_before_inference() {
        let mut frame = [0.25f32; 512];
        frame[0] = f32::NAN;
        frame[1] = f32::INFINITY;
        frame[2] = -2.0;
        let mut out = [0.0f32; 512];
        sanitize_frame(&frame, &mut out);
        assert_eq!(out[0], 0.0);
        assert_eq!(out[1], 0.0);
        assert_eq!(out[2], -1.0);
        assert_eq!(out[3], 0.25);
        // RMS is over the samples actually written, even when the
        // frame and buffer lengths disagree.
        let mut short = [0.0f32; 2];
        assert_eq!(sanitize_frame(&[1.0, 0.0, 1.0, 1.0], &mut short), (0.5f32).sqrt());
        assert_eq!(sanitize_frame(&[], &mut short), 0.0);
    }

    #[test]
    fn quiet_gate_engages_only_on_sustained_near_silence_and_wakes_on_energy() {
        let mut g = QuietGate::default();
        // Audible hum never gates, however long / however low prob.
        for _ in 0..500 {
            assert!(!g.observe_neural(0.03, 0.01, false));
        }
        assert!(!g.gated);
        // Speech resets the quiet run.
        for _ in 0..GATE_ENTER_FRAMES - 1 {
            assert!(!g.observe_neural(0.0002, 0.01, false));
        }
        assert!(!g.observe_neural(0.0002, 0.9, true));
        for _ in 0..GATE_ENTER_FRAMES - 1 {
            assert!(!g.observe_neural(0.0002, 0.01, false));
        }
        assert!(g.observe_neural(0.0002, 0.01, false), "gate engages at ~1 s");
        // Stays gated through silence, wakes same-frame on energy.
        // Sustained soft speech at RMS 0.001 (a quiet/far mic the
        // neural model can still score) must wake the gate: a wake
        // floor above it deafens that speaker for the whole session,
        // because every frame is skipped before inference.
        assert!(g.stay_gated(0.0002, 0.0003));
        assert!(!g.stay_gated(0.001, 0.0014), "soft speech RMS must wake the gate");
        g.gated = true;
        assert!(!g.stay_gated(0.002, 0.003));
        assert!(!g.gated);
        // A soft onset peak wakes even below the RMS floor; steady
        // quiet hum at the same RMS does not.
        g.gated = true;
        assert!(g.stay_gated(0.0007, 0.001));
        assert!(!g.stay_gated(0.0007, 0.004));
        // Reset always ungates.
        g.gated = true;
        g.reset();
        assert!(!g.stay_gated(0.0, 0.0));
        // NaN frames read as silence, never as wake energy.
        assert_eq!(frame_rms_peak(&[f32::NAN; 512]), (0.0, 0.0));
    }

    #[test]
    fn reset_session_preserves_the_learned_fallback_floor() {
        // Mute/unmute must not make the fallback VAD relearn a hum for
        // 6 s (phantom utterance) on every session.
        let mut vad = VadEngine::Fallback(SimpleVad::new(450, 32));
        let hum = vec![0.03f32; 512];
        for _ in 0..400 {
            if vad.process(&hum).3 {
                break;
            }
        }
        vad.reset_session();
        assert!(!vad.process(&hum).0, "learned hum stays non-voiced");
        assert!(vad.process(&vec![0.09f32; 512]).0);
    }
}
