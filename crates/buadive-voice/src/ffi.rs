use anyhow::{anyhow, Context, Result};
use libloading::Library;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::Path;
use std::time::{Duration, Instant};

pub const TRANSCRIBE_OK: c_int = 0;
pub const TRANSCRIBE_ERR_OUTPUT_REPETITION: c_int = 19;
pub const TRANSCRIBE_BACKEND_AUTO: c_int = 0;
pub const TRANSCRIBE_BACKEND_CPU: c_int = 1;
pub const TRANSCRIBE_BACKEND_VULKAN: c_int = 3;

pub const TRANSCRIBE_ABI_MODEL_LOAD_PARAMS: c_int = 0;
pub const TRANSCRIBE_ABI_SESSION_PARAMS: c_int = 1;
pub const TRANSCRIBE_ABI_RUN_PARAMS: c_int = 2;
pub const TRANSCRIBE_ABI_STREAM_PARAMS: c_int = 3;
pub const TRANSCRIBE_ABI_STREAM_UPDATE: c_int = 9;
pub const TRANSCRIBE_ABI_STREAM_TEXT: c_int = 10;

pub const TRANSCRIBE_EXT_KIND_MOONSHINE_STREAMING_STREAM: u32 = 1414746957;
pub const TRANSCRIBE_EXT_KIND_PARAKEET_STREAM: u32 = 1414744912;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct TranscribeExt {
    pub size: u64,
    pub kind: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TranscribeMoonshineStreamingStreamExt {
    pub ext: TranscribeExt,
    pub min_decode_interval_ms: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TranscribeParakeetStreamExt {
    pub ext: TranscribeExt,
    pub att_context_right: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TranscribeModelLoadParams {
    pub struct_size: u64,
    pub backend: c_int,
    pub device: *mut c_void,
    pub no_mmap: bool,
    pub metadata_only: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TranscribeSessionParams {
    pub struct_size: u64,
    pub n_threads: c_int,
    pub kv_type: c_int,
    pub n_ctx: i32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TranscribeRunParams {
    pub struct_size: u64,
    pub task: c_int,
    pub timestamps: c_int,
    pub pnc: c_int,
    pub itn: c_int,
    pub diarize: c_int,
    pub language: *const c_char,
    pub target_language: *const c_char,
    pub keep_special_tags: bool,
    pub family: *const TranscribeExt,
    pub spec_k_drafts: i32,
    pub vocabulary: *const *const c_char,
    pub n_vocabulary: i32,
    pub prompt: *const c_char,
    pub prefix: *const c_char,
    pub transcript_style: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TranscribeStreamParams {
    pub struct_size: u64,
    pub family: *const TranscribeExt,
    pub commit_policy: c_int,
    pub stable_prefix_agreement_n: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct TranscribeStreamUpdate {
    pub struct_size: u64,
    pub result_changed: bool,
    pub is_final: bool,
    pub revision: i32,
    pub input_received_ms: i64,
    pub audio_committed_ms: i64,
    pub buffered_ms: i64,
    pub committed_changed: bool,
    pub tentative_changed: bool,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TranscribeStreamText {
    pub struct_size: u64,
    pub full_text: *const c_char,
    pub full_text_bytes: u64,
    pub committed_text: *const c_char,
    pub committed_text_bytes: u64,
    pub tentative_text: *const c_char,
    pub tentative_text_bytes: u64,
    pub raw_tentative_start_bytes: u64,
}

type FnAbiStructSize = unsafe extern "C" fn(c_int) -> usize;
type FnInitBackends = unsafe extern "C" fn(*const c_char) -> c_int;
type FnVersion = unsafe extern "C" fn() -> *const c_char;
type FnStatusString = unsafe extern "C" fn(c_int) -> *const c_char;
type FnModelLoadParamsInit = unsafe extern "C" fn(*mut TranscribeModelLoadParams);
type FnSessionParamsInit = unsafe extern "C" fn(*mut TranscribeSessionParams);
type FnRunParamsInit = unsafe extern "C" fn(*mut TranscribeRunParams);
type FnStreamParamsInit = unsafe extern "C" fn(*mut TranscribeStreamParams);
type FnStreamUpdateInit = unsafe extern "C" fn(*mut TranscribeStreamUpdate);
type FnStreamTextInit = unsafe extern "C" fn(*mut TranscribeStreamText);
type FnMoonshineExtInit = unsafe extern "C" fn(*mut TranscribeMoonshineStreamingStreamExt);
type FnParakeetExtInit = unsafe extern "C" fn(*mut TranscribeParakeetStreamExt);
type FnOpen = unsafe extern "C" fn(
    *const c_char,
    *const TranscribeModelLoadParams,
    *const TranscribeSessionParams,
    *mut *mut c_void,
) -> c_int;
type FnClose = unsafe extern "C" fn(*mut c_void);
type FnRun = unsafe extern "C" fn(
    *mut c_void,
    *const f32,
    c_int,
    *const TranscribeRunParams,
) -> c_int;
type FnFullText = unsafe extern "C" fn(*mut c_void) -> *const c_char;
type FnStreamBegin = unsafe extern "C" fn(
    *mut c_void,
    *const TranscribeRunParams,
    *const TranscribeStreamParams,
) -> c_int;
type FnStreamFeed = unsafe extern "C" fn(
    *mut c_void,
    *const f32,
    c_int,
    *mut TranscribeStreamUpdate,
) -> c_int;
type FnStreamFinalize =
    unsafe extern "C" fn(*mut c_void, *mut TranscribeStreamUpdate) -> c_int;
type FnStreamGetText =
    unsafe extern "C" fn(*mut c_void, *mut TranscribeStreamText) -> c_int;
type FnStreamReset = unsafe extern "C" fn(*mut c_void);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SttModelFamily {
    CohereTranscribe2,
    MoonshineStreaming,
    ParakeetNemotron,
    ParakeetUltra,
    GigaAm,
    Qwen3Asr,
    WhisperUrdu,
    WhisperHindi,
    Generic,
}

impl SttModelFamily {
    /// Samples to collect before the first partial of a window.
    fn first_decode_len_on(self, windows: bool) -> usize {
        // Windows command onset: first decode at 320 ms voiced (5_120
        // samples) for the command-capable families, so a speculative local
        // head can dispatch while the user is still speaking. Qwen3/Whisper
        // and GigaAM keep their longer first windows -- below ~1 s / 600 ms
        // they hallucinate unrelated words (see below).
        if windows && matches!(self, Self::CohereTranscribe2 | Self::ParakeetUltra | Self::MoonshineStreaming) {
            return 5_120;
        }
        match self {
            // On the first ~400 ms GigaAM guesses words such as "Okay." for Russian speech.
            // From 600 ms on it returns the start of the real word, and a full "Стоп".
            Self::GigaAm => 9_600,
            // Wait 500 ms before the first Cohere 2 partial so clicks/breaths never trigger junk.
            Self::CohereTranscribe2 | Self::ParakeetUltra => 8_000,
            // Below about a second Qwen3 turns Indonesian speech into unrelated words.
            Self::Qwen3Asr | Self::WhisperUrdu | Self::WhisperHindi => 16_000,
            _ => 0,
        }
    }

    /// Has no usable streaming mode here, so partials come from repeated `transcribe_run()` calls.
    fn is_windowed(self) -> bool {
        matches!(self, Self::CohereTranscribe2 | Self::MoonshineStreaming | Self::ParakeetUltra
            | Self::GigaAm | Self::Qwen3Asr | Self::WhisperUrdu | Self::WhisperHindi)
    }

    /// Moonshine is English-only and GigaAM detects its two languages itself. Both reject a language tag.
    /// Cohere 2 detects its 14 languages when there is none, and Parakeet Ultra always detects its 25.
    /// Qwen3 accepts one, but with "id" it translates some English speech into Indonesian, so a
    /// tag is pinned only when the user asked for that language: Hindi speech pins "hi" on
    /// Qwen3 (and on a generic Whisper), a Hindi Whisper model always pins "hi", and the Urdu
    /// Whisper model keeps "ur" — pinning "hi" there would break the model it was built for.
    fn language(self, cohere_vietnamese: bool, hindi: bool) -> Option<&'static CStr> {
        match self {
            Self::WhisperUrdu => Some(c"ur"),
            Self::WhisperHindi => Some(c"hi"),
            Self::CohereTranscribe2 if cohere_vietnamese => Some(c"vi"),
            Self::Qwen3Asr if hindi => Some(c"hi"),
            Self::CohereTranscribe2 | Self::MoonshineStreaming | Self::ParakeetUltra | Self::GigaAm
            | Self::Qwen3Asr => None,
            Self::ParakeetNemotron => Some(c"en"),
            Self::Generic if hindi => Some(c"hi"),
            Self::Generic => Some(c"en"),
        }
    }

    /// When output starts looping, the engine drops the repeats and keeps the text before them.
    /// Qwen3 does this now and then on real speech, and losing the whole window would be worse.
    fn has_transcript(self, status: c_int) -> bool {
        status == TRANSCRIBE_OK || (self == Self::Qwen3Asr && status == TRANSCRIBE_ERR_OUTPUT_REPETITION)
    }

    /// Longest window to decode in one go. Qwen3 needs over a second for 12 s of audio even on a fast CPU.
    fn max_window_len(self) -> usize {
        match self {
            Self::Qwen3Asr => 128_000,
            _ => 192_000,
        }
    }

    /// How much of the silence after the last word to decode. While the app waits to see whether the
    /// speaker goes on, Parakeet Ultra turns a correct "Derulează în sus." into "Derulea zansus.".
    fn max_quiet_tail(self) -> usize {
        match self {
            Self::ParakeetUltra => 2_048, // 128 ms @ 16kHz
            _ => usize::MAX,
        }
    }

    /// Cohere spaces decodes by measured cost on every platform (first
    /// proven on Linux; Windows already does this for every family).
    fn uses_measured_cadence(self) -> bool {
        self == Self::CohereTranscribe2
    }

    /// Wait for at least 1.5x as much new audio as the previous decode took,
    /// so synchronous partials don't build up a backlog on slower CPUs.
    /// Applies to Parakeet Ultra/Qwen3/Whisper and Cohere everywhere, and
    /// every windowed family on Windows (measured-cost cadence instead of
    /// the old fixed Windows interval).
    fn decode_cadence_on(self, window_len: usize, last_decode: Duration, windows: bool) -> usize {
        let base = if window_len <= 48_000 {
            6_720 // 420ms @ 16kHz
        } else if window_len <= 80_000 {
            11_200 // 700ms @ 16kHz
        } else {
            16_000 // 1000ms @ 16kHz
        };
        if windows
            || matches!(self, Self::ParakeetUltra | Self::Qwen3Asr | Self::WhisperUrdu | Self::WhisperHindi)
            || self.uses_measured_cadence()
        {
            base.max((last_decode.as_secs_f64() * 1.5 * 16_000.0) as usize)
        } else {
            base
        }
    }
}

fn detect_model_family_and_label(model_path: &Path) -> (SttModelFamily, String) {
    let stem = model_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Local STT");
    let lower = stem.to_ascii_lowercase();
    if lower.contains("cohere") {
        let label = if lower.contains("nano") {
            "Cohere Transcribe 2 Nano"
        } else if lower.contains("2.0") || lower.contains("2-") {
            "Cohere Transcribe 2"
        } else {
            "Cohere Transcribe"
        };
        (SttModelFamily::CohereTranscribe2, label.to_string())
    } else if lower.contains("moonshine") {
        let label = if lower.contains("medium") {
            "Moonshine Medium Streaming"
        } else if lower.contains("small") {
            "Moonshine Small Streaming"
        } else if lower.contains("tiny") {
            "Moonshine Tiny Streaming"
        } else {
            "Moonshine Streaming"
        };
        (SttModelFamily::MoonshineStreaming, label.to_string())
    } else if lower.contains("gigaam") {
        let label = if lower.contains("v4") { "GigaAM v4" } else { "GigaAM" };
        (SttModelFamily::GigaAm, label.to_string())
    } else if lower.contains("whisper") && lower.contains("hindi") {
        (SttModelFamily::WhisperHindi, "Whisper (Hindi)".to_string())
    } else if lower == "whisper-small-q5_k_m" {
        (SttModelFamily::WhisperUrdu, "Whisper Small (Urdu, Pakistan)".to_string())
    } else if lower.contains("qwen3-asr") {
        (SttModelFamily::Qwen3Asr, "Qwen3-ASR".to_string())
    } else if lower.contains("parakeet-ultra") {
        (SttModelFamily::ParakeetUltra, "Parakeet Ultra".to_string())
    } else if lower.contains("nemotron") {
        (
            SttModelFamily::ParakeetNemotron,
            "Nemotron 3.5 Streaming".to_string(),
        )
    } else if lower.contains("parakeet") {
        (
            SttModelFamily::ParakeetNemotron,
            "Parakeet Streaming".to_string(),
        )
    } else {
        (SttModelFamily::Generic, stem.to_string())
    }
}

/// Bounded sliding-window incremental decoder for Moonshine Streaming, GigaAM and Qwen3-ASR GGUF.
///
/// GigaAM and Qwen3-ASR have no streaming mode in transcribe.cpp, so repeated `transcribe_run()` is the only way to get partials.
///
/// `transcribe.cpp 0.6.0`'s `stream_feed()` re-runs the full Moonshine encoder on every
/// `feed()` call (~0.5x real-time on CPU), whereas `transcribe_run()` runs at ~7–8x real-time!
/// Buffering PCM and invoking `transcribe_run()` every ~800ms (with automatic clause commits at
/// >=260ms breath pauses and an 8s window cap) delivers ~2x real-time streaming with 200–600ms
/// partial latency and zero silence hallucinations.
#[derive(Default)]
struct MoonshineWindowedStream {
    committed: String,
    active_text: String,
    window_pcm: Vec<f32>,
    preroll_pcm: Vec<f32>,
    voiced_samples: usize,
    quiet_samples: usize,
    last_voiced_end: usize,
    /// End of the last frame with audible energy, voiced or not. A soft
    /// word tail the VAD called non-voiced is still speech the decoder
    /// must see; quiet-tail trimming / decoded-tail shortcuts keyed
    /// only on VAD-voiced frames cut it.
    last_audible_end: usize,
    last_decoded_len: usize,
    last_decode: Duration,
    /// Last partial/commit decode failed; the final must retry even
    /// when no new audio arrived after the failure point.
    decode_failed: bool,
    /// Window length at the last failed clause-commit decode. The audio
    /// is kept for a retry (never silently dropped), spaced by the
    /// decode cadence so a failing decoder is not hammered per frame.
    commit_failed_len: Option<usize>,
    /// Trailing word held back by a hard-cap commit: the cap can land
    /// mid-word, so the last decoded token may be a fragment. It stays
    /// visible in `combined_text` until the overlap re-decode replaces
    /// it with the whole word, and survives a silent final.
    held_tail: String,
    /// The window was seeded with overlap audio from a hard-cap commit,
    /// so its decode repeats the last committed word(s); merges dedupe
    /// the suffix/prefix overlap instead of doubling them.
    overlap_pending: bool,
}

impl MoonshineWindowedStream {
    // Let Cohere decode the last word during the existing VAD wait. Keep all
    // samples until the utterance ends in case the speaker continues.
    const COHERE_TAIL: usize = 5_120; // 320 ms at 16 kHz

    fn reset(&mut self) {
        self.committed.clear();
        self.clear_window();
    }

    fn clear_window(&mut self) {
        self.active_text.clear();
        self.window_pcm.clear();
        self.preroll_pcm.clear();
        self.voiced_samples = 0;
        self.quiet_samples = 0;
        self.last_decoded_len = 0;
        // Measured decode cost is per-window: a slow decode of a long window
        // must not inflate the cadence of the next utterance's onset.
        self.last_decode = Duration::ZERO;
        self.last_voiced_end = 0;
        self.last_audible_end = 0;
        self.decode_failed = false;
        self.commit_failed_len = None;
        self.held_tail.clear();
        self.overlap_pending = false;
    }

    /// Overlap retained across a hard-cap commit: 1 s covers a whole
    /// Hindi/English word plus the previous word's tail for context, so
    /// the word the cap cut is re-decoded whole in the next window.
    const HARD_COMMIT_OVERLAP: usize = 16_000;

    /// Seal a decoded clause. A breath-pause commit sits on a word
    /// boundary and clears the window. A hard-cap commit (nonstop
    /// speech, no pause) must not: the cap can split a word, and
    /// clearing the window would feed the next window a word fragment
    /// with no onset. Instead the trailing decoded word is held back
    /// (it may be that fragment), the last second of audio seeds the
    /// next window, and the overlap decode replaces the held word —
    /// deduped against the committed suffix it repeats.
    fn commit_decoded(&mut self, decoded: String, hard_cap: bool) {
        // An empty clause decode (transient model hiccup on the grown
        // window) must not erase the partial already known: seal that
        // instead of clearing the window around nothing.
        let decoded = if decoded.trim().is_empty() && !self.active_text.trim().is_empty() {
            self.active_text.clone()
        } else {
            decoded
        };
        if !hard_cap {
            if !decoded.trim().is_empty() {
                self.committed = if self.overlap_pending {
                    join_overlap(&self.committed, &decoded)
                } else {
                    join_clauses(&self.committed, &decoded)
                };
            }
            self.clear_window();
            return;
        }
        let overlap_start = self.window_pcm.len().saturating_sub(Self::HARD_COMMIT_OVERLAP);
        let overlap: Vec<f32> = self.window_pcm[overlap_start..].to_vec();
        // Truthful offsets into the overlap: speech may have ended
        // before the cap (breathy tail), and seeding silence as a full
        // second of voiced speech would decode it at once and claim a
        // decoded tail that never happened.
        let voiced_end = self.last_voiced_end.saturating_sub(overlap_start);
        let audible_end = self.last_audible_end.saturating_sub(overlap_start);
        let voiced_samples = self.voiced_samples.min(voiced_end);
        let (sealed, held) = split_held_tail(&decoded);
        if !sealed.is_empty() {
            self.committed = if self.overlap_pending {
                join_overlap(&self.committed, sealed)
            } else {
                join_clauses(&self.committed, sealed)
            };
        }
        self.clear_window();
        // Seed the next window with the overlap and its truthful
        // voiced/audible offsets (above): when speech really is
        // nonstop the overlap counts as voiced and the first decode
        // is due on the next frame, replacing the held fragment with
        // the whole word at no added latency.
        self.voiced_samples = voiced_samples;
        self.last_voiced_end = voiced_end;
        self.last_audible_end = audible_end;
        // Trailing quiet inside the overlap, same invariant
        // append_frame maintains (quiet == len - last_voiced_end):
        // seeding 0 made speech_len decode the whole silent overlap
        // tail the quiet trim exists to exclude.
        self.quiet_samples = overlap.len() - voiced_end;
        self.window_pcm = overlap;
        self.held_tail = held.to_string();
        self.overlap_pending = true;
    }

    fn append_frame(&mut self, samples: &[f32], voiced: bool) {
        self.window_pcm.extend_from_slice(samples);
        if !samples.is_empty() {
            let energy = samples
                .iter()
                .map(|s| if s.is_finite() { s * s } else { 0.0 })
                .sum::<f32>()
                / samples.len() as f32;
            if energy.sqrt() >= 0.002 {
                self.last_audible_end = self.window_pcm.len();
            }
        }
        if voiced {
            self.voiced_samples += samples.len();
            // Even soft voiced audio invalidates an earlier tail decode. The
            // RMS-based breath detector alone cannot establish that here.
            self.last_voiced_end = self.window_pcm.len();
        }
        // Only frames the VAD called non-voiced count as quiet. Counting
        // soft-but-voiced frames (the old RMS<0.002 clause) let a quiet
        // speaker accumulate a fake "pause" mid-sentence: clause commits
        // fired inside soft speech and Parakeet Ultra's tail trim cut it.
        if !voiced {
            self.quiet_samples += samples.len();
        } else {
            self.quiet_samples = 0;
        }
    }

    /// Samples worth decoding: everything except silence at the end that only confuses the model.
    fn speech_len(&self, family: SttModelFamily) -> usize {
        let trimmed = self.window_pcm.len()
            - self
                .quiet_samples
                .saturating_sub(family.max_quiet_tail())
                .min(self.window_pcm.len());
        // Never trim into audible audio, even if the VAD called the
        // soft tail non-voiced.
        let audible = self
            .last_audible_end
            .saturating_add(family.max_quiet_tail())
            .min(self.window_pcm.len());
        trimmed.max(audible)
    }

    fn has_decoded_tail(&self) -> bool {
        // Any family whose decode already covered the speech tail plus
        // 320 ms of pause has decoded everything finalize would.
        !self.decode_failed
            && self.last_decoded_len >= self.last_voiced_end + Self::COHERE_TAIL
            && self.last_decoded_len >= self.last_audible_end + Self::COHERE_TAIL
            && !self.active_text.is_empty()
    }

    /// Whether finalize must run a decode: new audio since the last
    /// decode, a retained failed clause, or a failed partial decode
    /// whose cadence marker would otherwise suppress the retry.
    fn needs_final_decode(&self) -> bool {
        self.voiced_samples >= 1_600
            && (self.window_pcm.len() > self.last_decoded_len
                || self.commit_failed_len.is_some()
                || self.decode_failed)
            && !self.has_decoded_tail()
    }

    fn partial_due(&self, family: SttModelFamily) -> bool {
        self.partial_due_on(family, cfg!(windows))
    }

    /// Fast stop-word decode: a short segment whose speech has clearly
    /// ended must not wait for the full VAD silence endpoint just
    /// because it never reached the 1 s first-decode gate ("ruko" is
    /// ~300-500 ms voiced; the gate exists because Qwen3/Whisper
    /// hallucinate on a *partial* word still being spoken). Once
    /// 240 ms of consecutive non-voiced frames AND 160 ms with no
    /// audible energy have passed, the whole word is in the window --
    /// this decodes exactly the audio `finalize` would decode at the
    /// endpoint, only ~one silence-limit sooner, so it adds no new
    /// hallucination surface. It is a partial decode only: the window
    /// is retained, nothing is committed/sealed (pause-commit needs
    /// >=3.2 s), speech that resumes ("ruko chrome kholo") keeps
    /// accumulating and re-decodes on cadence, and finalize still
    /// re-decodes the grown window, so a wrong early hypothesis can
    /// never cut or replace normal speech. Bounds: 240-800 ms voiced
    /// (below 240 ms a breath/click could decode as a word; above
    /// 800 ms the ordinary 1 s gate is imminent anyway), first decode
    /// of the window only, never on an overlap-seeded window.
    fn fast_stop_decode_due(&self, family: SttModelFamily) -> bool {
        matches!(family, SttModelFamily::Qwen3Asr | SttModelFamily::WhisperHindi)
            && self.last_decoded_len == 0
            && !self.overlap_pending
            && (3_840..=12_800).contains(&self.voiced_samples)
            && self.quiet_samples >= 3_840
            && self.window_pcm.len().saturating_sub(self.last_audible_end) >= 2_560
    }

    fn partial_due_on(&self, family: SttModelFamily, windows: bool) -> bool {
        if self.fast_stop_decode_due(family) {
            return true;
        }
        let len = self.window_pcm.len();
        // The first decode is gated on TRUE voiced samples only: onset
        // pre-roll (silence replayed so the first consonant is not clipped)
        // sits in the window but must never count toward the gate, or a
        // breath plus 160 ms of pre-roll decodes as if it were 320 ms of
        // speech. 5_120 voiced samples = 320 ms of actual speech is the
        // floor everywhere; hallucination-prone families need more voiced.
        // Tail decode: once 320 ms of pause follows the last voiced
        // frame, decode the whole tail during the pause (once per
        // pause) so a complete command can endpoint at the short pause
        // and finalize can skip re-decoding. Cohere/Parakeet/Moonshine
        // are trusted at their first-decode gate; the hallucination-
        // prone families additionally need the audible tail ended
        // (160 ms inaudible, like the fast stop decode), which also
        // lets a short ended segment decode below the first gate.
        let tail_end = self.last_voiced_end + Self::COHERE_TAIL;
        if self.last_voiced_end > 0 && len >= tail_end && self.last_decoded_len < tail_end {
            let trusted = matches!(
                family,
                SttModelFamily::CohereTranscribe2
                    | SttModelFamily::ParakeetUltra
                    | SttModelFamily::MoonshineStreaming
            );
            // The below-gate branch is only for the fast-stop families:
            // GigaAM/Whisper-Urdu guess words on 240 ms segments (their
            // first-decode gates exist for exactly that), so an ended
            // short segment must not tail-decode for them either.
            if (trusted
                && self.voiced_samples >= family.first_decode_len_on(windows).max(5_120))
                || (matches!(family, SttModelFamily::Qwen3Asr | SttModelFamily::WhisperHindi)
                    && self.voiced_samples >= 3_840
                    && len.saturating_sub(self.last_audible_end) >= 2_560)
            {
                return true;
            }
        }
        if self.voiced_samples < family.first_decode_len_on(windows).max(5_120) {
            return false;
        }
        // First decode of a window is due as soon as the onset gate passes;
        // the cadence interval only spaces subsequent decodes. Without this
        // the 420 ms base interval would push the Windows first decode past
        // its 320 ms voiced target.
        if self.last_decoded_len == 0 {
            return true;
        }
        len.saturating_sub(self.last_decoded_len)
            >= family.decode_cadence_on(len, self.last_decode, windows)
    }

    /// A decode (partial, clause or final) that returns nothing keeps
    /// the known text: empty is a model hiccup on the grown window,
    /// not evidence the user said nothing.
    fn apply_decoded_text(&mut self, decoded: String) {
        if !decoded.trim().is_empty() || self.active_text.trim().is_empty() {
            self.active_text = decoded;
        }
    }

    fn combined_text(&self) -> String {
        if self.active_text.trim().is_empty() {
            // Before the overlap re-decode (or if it heard nothing), the
            // held word keeps the transcript whole instead of shrinking.
            return join_clauses(&self.committed, &self.held_tail);
        }
        if self.overlap_pending {
            join_overlap(&self.committed, &self.active_text)
        } else {
            join_clauses(&self.committed, &self.active_text)
        }
    }

    fn push_preroll(&mut self, samples: &[f32]) {
        const MAX_PREROLL: usize = 2_560; // 160ms @ 16kHz
        self.preroll_pcm.extend_from_slice(samples);
        if self.preroll_pcm.len() > MAX_PREROLL {
            let excess = self.preroll_pcm.len() - MAX_PREROLL;
            self.preroll_pcm.drain(..excess);
        }
    }
}

/// Split decoded text into the part safe to seal at a hard cap and the
/// trailing word to hold back. The last token may be a fragment of a
/// word the cap split ("yout", "खो"); holding exactly that token lets
/// the overlap decode re-hear it whole. A single-token decode is held
/// entire rather than sealed as a fragment.
pub(crate) fn split_held_tail(decoded: &str) -> (&str, &str) {
    let text = decoded.trim();
    match text.rfind(char::is_whitespace) {
        Some(pos) => (text[..pos].trim_end(), text[pos..].trim_start()),
        None => ("", text),
    }
}

/// Token identity for overlap dedupe: case- and punctuation-insensitive,
/// Devanagari kept whole (vowel signs are not alphanumeric).
/// Allocation-free: combined_text() runs on every audio frame while an
/// overlap is pending, so this must not build Strings per comparison.
pub(crate) fn overlap_token_eq(a: &str, b: &str) -> bool {
    fn kept(c: char) -> bool {
        c.is_alphanumeric()
            || (matches!(c, '\u{0900}'..='\u{097F}') && !matches!(c, '\u{0964}' | '\u{0965}'))
    }
    // Punctuation-only tokens keep no characters: without this they
    // all reduce to "" and compare equal to each other, so a
    // continuation starting "..." deduped against a sealed "!" --
    // eating a token the overlap never repeated.
    if !a.chars().any(kept) || !b.chars().any(kept) {
        return a == b;
    }
    // Same word, variant spelling: Devanagari/fullwidth digits fold
    // to ASCII, the nukta is optional in ASR output ("ज़रा"/"जरा"),
    // and anusvara/chandrabindu flip freely ("हैं"/"हैँ").
    fn canonical(c: char) -> Option<char> {
        match c {
            '\u{093C}' => None,
            // Precomposed nukta letters are the base letter plus the
            // optional nukta above.
            '\u{0958}' => Some('\u{0915}'),
            '\u{0959}' => Some('\u{0916}'),
            '\u{095A}' => Some('\u{0917}'),
            '\u{095B}' => Some('\u{091C}'),
            '\u{095C}' => Some('\u{0921}'),
            '\u{095D}' => Some('\u{0922}'),
            '\u{095E}' => Some('\u{092B}'),
            '\u{095F}' => Some('\u{092F}'),
            '\u{0901}' => Some('\u{0902}'),
            '०'..='९' => Some(char::from(b'0' + (c as u32 - '०' as u32) as u8)),
            '０'..='９' => Some(char::from(b'0' + (c as u32 - '０' as u32) as u8)),
            'Ａ'..='Ｚ' => Some(char::from(b'a' + (c as u32 - 'Ａ' as u32) as u8)),
            'ａ'..='ｚ' => Some(char::from(b'a' + (c as u32 - 'ａ' as u32) as u8)),
            _ if kept(c) => c.to_lowercase().next(),
            _ => None,
        }
    }
    a.chars()
        .filter_map(canonical)
        .eq(b.chars().filter_map(canonical))
}

/// Join an overlap decode onto committed text, dropping the words it
/// repeats from the committed suffix (the seeded second re-hears the
/// previous word). Only a true suffix/prefix match is dropped, at most
/// six words — one second of fast Hindi is more than four short
/// words, and a four-word cap duplicated the whole repeated clause.
/// Only the last six committed words are examined, however long the
/// clause.
pub(crate) fn join_overlap(left: &str, right: &str) -> String {
    let mut suffix: Vec<&str> = left.split_whitespace().rev().take(6).collect();
    suffix.reverse();
    let prefix: Vec<&str> = right.split_whitespace().take(6).collect();
    if suffix.is_empty() || prefix.is_empty() {
        return join_clauses(left, right);
    }
    let max = suffix.len().min(prefix.len());
    let overlap = (1..=max)
        .rev()
        .find(|&k| {
            suffix[suffix.len() - k..]
                .iter()
                .zip(&prefix[..k])
                .all(|(a, b)| overlap_token_eq(a, b))
        })
        .unwrap_or(0);
    if overlap == 0 {
        return join_clauses(left, right);
    }
    let rest = right
        .split_whitespace()
        .skip(overlap)
        .collect::<Vec<_>>()
        .join(" ");
    join_clauses(left, &rest)
}

fn join_clauses(left: &str, right: &str) -> String {
    let l = left.trim();
    let r = right.trim();
    match (l.is_empty(), r.is_empty()) {
        (true, true) => String::new(),
        (false, true) => l.to_string(),
        (true, false) => r.to_string(),
        (false, false) => format!("{l} {r}"),
    }
}

/// Safe Rust wrapper around native `transcribe.dll` for local streaming ASR
/// (Moonshine Medium Streaming, Nemotron 3.5 Streaming, Parakeet, etc.).
pub struct TranscribeEngine {
    _lib: Library,
    session: *mut c_void,
    version: String,
    model_family: SttModelFamily,
    cohere_vietnamese: bool,
    romanian_speech: bool,
    hindi_speech: bool,
    model_label: String,
    fn_status_string: FnStatusString,
    fn_run_params_init: FnRunParamsInit,
    fn_stream_params_init: FnStreamParamsInit,
    fn_stream_update_init: FnStreamUpdateInit,
    fn_stream_text_init: FnStreamTextInit,
    fn_moonshine_ext_init: Option<FnMoonshineExtInit>,
    fn_parakeet_ext_init: Option<FnParakeetExtInit>,
    fn_close: FnClose,
    fn_run: Option<FnRun>,
    fn_full_text: Option<FnFullText>,
    fn_stream_begin: FnStreamBegin,
    fn_stream_feed: FnStreamFeed,
    fn_stream_finalize: FnStreamFinalize,
    fn_stream_get_text: FnStreamGetText,
    fn_stream_reset: FnStreamReset,
    stream_active: bool,
    moonshine_window: MoonshineWindowedStream,
    /// Bumped only when a decode actually ran and produced text (windowed
    /// partial/commit/final) or the native stream reported a new result
    /// revision. Capture uses it to tell a genuine second decoder
    /// hypothesis that agrees with the first (release the trailing
    /// token / correction hold / local head) from the same cached text
    /// returned between decodes, which is no evidence at all.
    decode_revision: u64,
    last_native_revision: i32,
}

// TranscribeEngine owns its session pointer exclusively and is accessed from a single voice worker thread.
unsafe impl Send for TranscribeEngine {}

/// Backends to try at model open, in order. Vulkan is an accelerator
/// request, not a requirement: failure falls back to CPU so a missing
/// GPU/driver degrades STT speed, never STT existence.
fn backend_attempts(use_vulkan: bool) -> &'static [c_int] {
    if use_vulkan {
        &[TRANSCRIBE_BACKEND_VULKAN, TRANSCRIBE_BACKEND_CPU]
    } else {
        &[TRANSCRIBE_BACKEND_CPU]
    }
}

impl TranscribeEngine {
    pub fn load_for_voice(cfg: &buadive_core::VoiceConfig) -> Result<Self> {
        let mut engine = Self::load(
            Path::new(&cfg.transcribe_dll_path),
            Path::new(&cfg.stt_model_path),
            cfg.n_threads,
            cfg.use_vulkan,
        )?;
        engine.cohere_vietnamese = cfg.cohere_vietnamese;
        engine.romanian_speech = cfg.romanian_speech;
        engine.set_hindi_speech(cfg.hindi_speech);
        Ok(engine)
    }

    /// Pin the source language to Hindi where the model supports a tag
    /// (Qwen3-ASR, generic Whisper). A Hindi Whisper model pins "hi" from its
    /// file name alone; the Urdu Whisper model keeps "ur" either way.
    /// Driven by the `hindi_speech` voice setting (on by default) through
    /// `load_for_voice`.
    pub fn set_hindi_speech(&mut self, hindi: bool) {
        self.hindi_speech = hindi;
    }

    pub fn load(dll_path: &Path, model_path: &Path, n_threads: i32, use_vulkan: bool) -> Result<Self> {
        if !dll_path.is_file() {
            return Err(anyhow!("Speech library not found at {}", dll_path.display()));
        }
        if !model_path.is_file() {
            return Err(anyhow!("STT model not found at {}", model_path.display()));
        }

        // Ensure sibling DLLs (ggml.dll, ggml-cpu-*.dll, ggml-vulkan.dll) next to transcribe.dll resolve cleanly
        #[cfg(windows)]
        if let Some(dir) = dll_path.parent() {
            let current_path = std::env::var("PATH").unwrap_or_default();
            let dir_str = dir.to_string_lossy();
            if !current_path.contains(dir_str.as_ref()) {
                unsafe {
                    std::env::set_var("PATH", format!("{};{}", dir_str, current_path));
                }
            }
        }

        let lib = unsafe {
            Library::new(dll_path)
                .with_context(|| format!("failed to load {}", dll_path.display()))?
        };

        unsafe {
            let fn_abi_size: FnAbiStructSize = *lib.get(b"transcribe_abi_struct_size\0")?;
            verify_struct_size(fn_abi_size, "transcribe_model_load_params", TRANSCRIBE_ABI_MODEL_LOAD_PARAMS, std::mem::size_of::<TranscribeModelLoadParams>())?;
            verify_struct_size(fn_abi_size, "transcribe_session_params", TRANSCRIBE_ABI_SESSION_PARAMS, std::mem::size_of::<TranscribeSessionParams>())?;
            verify_struct_size(fn_abi_size, "transcribe_run_params", TRANSCRIBE_ABI_RUN_PARAMS, std::mem::size_of::<TranscribeRunParams>())?;
            verify_struct_size(fn_abi_size, "transcribe_stream_params", TRANSCRIBE_ABI_STREAM_PARAMS, std::mem::size_of::<TranscribeStreamParams>())?;
            verify_struct_size(fn_abi_size, "transcribe_stream_update", TRANSCRIBE_ABI_STREAM_UPDATE, std::mem::size_of::<TranscribeStreamUpdate>())?;
            verify_struct_size(fn_abi_size, "transcribe_stream_text", TRANSCRIBE_ABI_STREAM_TEXT, std::mem::size_of::<TranscribeStreamText>())?;

            let fn_init_backends: FnInitBackends = *lib.get(b"transcribe_init_backends\0")?;
            let fn_version: FnVersion = *lib.get(b"transcribe_version\0")?;
            let fn_status_string: FnStatusString = *lib.get(b"transcribe_status_string\0")?;
            let fn_load_init: FnModelLoadParamsInit = *lib.get(b"transcribe_model_load_params_init\0")?;
            let fn_sess_init: FnSessionParamsInit = *lib.get(b"transcribe_session_params_init\0")?;
            let fn_run_params_init: FnRunParamsInit = *lib.get(b"transcribe_run_params_init\0")?;
            let fn_stream_params_init: FnStreamParamsInit = *lib.get(b"transcribe_stream_params_init\0")?;
            let fn_stream_update_init: FnStreamUpdateInit = *lib.get(b"transcribe_stream_update_init\0")?;
            let fn_stream_text_init: FnStreamTextInit = *lib.get(b"transcribe_stream_text_init\0")?;
            let fn_moonshine_ext_init: Option<FnMoonshineExtInit> = lib
                .get::<FnMoonshineExtInit>(b"transcribe_moonshine_streaming_stream_ext_init\0")
                .ok()
                .map(|sym| *sym);
            let fn_parakeet_ext_init: Option<FnParakeetExtInit> = lib
                .get::<FnParakeetExtInit>(b"transcribe_parakeet_stream_ext_init\0")
                .ok()
                .map(|sym| *sym);
            let fn_open: FnOpen = *lib.get(b"transcribe_open\0")?;
            let fn_close: FnClose = *lib.get(b"transcribe_close\0")?;
            let fn_run: Option<FnRun> = lib
                .get::<FnRun>(b"transcribe_run\0")
                .ok()
                .map(|sym| *sym);
            let fn_full_text: Option<FnFullText> = lib
                .get::<FnFullText>(b"transcribe_full_text\0")
                .ok()
                .map(|sym| *sym);
            let fn_stream_begin: FnStreamBegin = *lib.get(b"transcribe_stream_begin\0")?;
            let fn_stream_feed: FnStreamFeed = *lib.get(b"transcribe_stream_feed\0")?;
            let fn_stream_finalize: FnStreamFinalize = *lib.get(b"transcribe_stream_finalize\0")?;
            let fn_stream_get_text: FnStreamGetText = *lib.get(b"transcribe_stream_get_text\0")?;
            let fn_stream_reset: FnStreamReset = *lib.get(b"transcribe_stream_reset\0")?;

            let dir_c = dll_path
                .parent()
                .map(|p| CString::new(p.to_string_lossy().as_ref()).unwrap_or_default())
                .unwrap_or_default();
            let _ = fn_init_backends(dir_c.as_ptr());

            let ver_ptr = fn_version();
            let version = if ver_ptr.is_null() {
                "unknown".to_string()
            } else {
                CStr::from_ptr(ver_ptr).to_string_lossy().to_string()
            };

            let mut sess_params = std::mem::zeroed::<TranscribeSessionParams>();
            fn_sess_init(&mut sess_params);
            sess_params.n_threads = n_threads.clamp(1, 16);

            let model_c = CString::new(model_path.to_string_lossy().as_ref())?;
            let mut session: *mut c_void = std::ptr::null_mut();
            let mut last_rc = TRANSCRIBE_OK;
            for &backend in backend_attempts(use_vulkan) {
                let mut load_params = std::mem::zeroed::<TranscribeModelLoadParams>();
                fn_load_init(&mut load_params);
                load_params.backend = backend;
                let rc = fn_open(model_c.as_ptr(), &load_params, &sess_params, &mut session);
                if rc == TRANSCRIBE_OK && !session.is_null() {
                    last_rc = rc;
                    break;
                }
                last_rc = rc;
                // A failed open may still hand back a session: close
                // it before retrying/returning instead of leaking it.
                if !session.is_null() {
                    fn_close(session);
                    session = std::ptr::null_mut();
                }
                if backend == TRANSCRIBE_BACKEND_VULKAN {
                    tracing::warn!(
                        "transcribe_open on Vulkan failed ({}); retrying on CPU",
                        status_to_str(fn_status_string, rc)
                    );
                }
            }
            if session.is_null() {
                let err = status_to_str(fn_status_string, last_rc);
                return Err(anyhow!(
                    "transcribe_open failed for {}: {} (code {})",
                    model_path.display(),
                    err,
                    last_rc
                ));
            }

            let (model_family, model_label) = detect_model_family_and_label(model_path);

            Ok(Self {
                _lib: lib,
                session,
                version,
                model_family,
                cohere_vietnamese: false,
                romanian_speech: false,
                hindi_speech: false,
                model_label,
                fn_status_string,
                fn_run_params_init,
                fn_stream_params_init,
                fn_stream_update_init,
                fn_stream_text_init,
                fn_moonshine_ext_init,
                fn_parakeet_ext_init,
                fn_close,
                fn_run,
                fn_full_text,
                fn_stream_begin,
                fn_stream_feed,
                fn_stream_finalize,
                fn_stream_get_text,
                fn_stream_reset,
                stream_active: false,
                moonshine_window: MoonshineWindowedStream::default(),
                decode_revision: 0,
                last_native_revision: i32::MIN,
            })
        }
    }

    pub(crate) fn decode_revision(&self) -> u64 {
        self.decode_revision
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn model_label(&self) -> &str {
        &self.model_label
    }

    /// Fuzzy name matching only knows which English words to leave alone, so it could turn an
    /// Indonesian or Romanian word into a similar app name.
    pub fn allows_fuzzy_names(&self) -> bool {
        !matches!(self.model_family,
            SttModelFamily::ParakeetUltra | SttModelFamily::Qwen3Asr | SttModelFamily::WhisperUrdu
            | SttModelFamily::WhisperHindi)
    }

    fn uses_windowed_run(&self) -> bool {
        self.model_family.is_windowed()
            && self.fn_run.is_some()
            && self.fn_full_text.is_some()
    }

    fn run_oneshot(&mut self, samples_16k: &[f32]) -> Result<String> {
        if samples_16k.len() < 1_600 {
            return Ok(String::new());
        }
        let fn_run = self
            .fn_run
            .ok_or_else(|| anyhow!("transcribe_run symbol unavailable"))?;
        let fn_full_text = self
            .fn_full_text
            .ok_or_else(|| anyhow!("transcribe_full_text symbol unavailable"))?;
        unsafe {
            let mut run_params = std::mem::zeroed::<TranscribeRunParams>();
            (self.fn_run_params_init)(&mut run_params);
            if let Some(language) = self.model_family.language(self.cohere_vietnamese, self.hindi_speech) {
                run_params.language = language.as_ptr();
            }
            let rc = fn_run(
                self.session,
                samples_16k.as_ptr(),
                samples_16k.len() as c_int,
                &run_params,
            );
            if !self.model_family.has_transcript(rc) {
                return Err(anyhow!(
                    "transcribe_run failed: {}",
                    status_to_str(self.fn_status_string, rc)
                ));
            }
            let ptr = fn_full_text(self.session);
            if ptr.is_null() {
                return Ok(String::new());
            }
            let text = CStr::from_ptr(ptr).to_string_lossy();
            if self.romanian_speech && self.model_family == SttModelFamily::ParakeetUltra {
                return Ok(buadive_core::romanian::spelled(text.trim()));
            }
            Ok(text.trim().to_string())
        }
    }

    pub fn begin_stream(&mut self) -> Result<()> {
        if self.stream_active {
            self.reset();
        }
        if self.uses_windowed_run() {
            self.moonshine_window.reset();
            self.stream_active = true;
            return Ok(());
        }
        unsafe {
            let mut run_params = std::mem::zeroed::<TranscribeRunParams>();
            (self.fn_run_params_init)(&mut run_params);
            if let Some(language) = self.model_family.language(self.cohere_vietnamese, self.hindi_speech) {
                run_params.language = language.as_ptr();
            }

            let mut stream_params = std::mem::zeroed::<TranscribeStreamParams>();
            (self.fn_stream_params_init)(&mut stream_params);

            let mut ms_ext = std::mem::zeroed::<TranscribeMoonshineStreamingStreamExt>();
            let mut pk_ext = std::mem::zeroed::<TranscribeParakeetStreamExt>();

            match self.model_family {
                SttModelFamily::MoonshineStreaming => {
                    if let Some(init_fn) = self.fn_moonshine_ext_init {
                        init_fn(&mut ms_ext);
                        ms_ext.min_decode_interval_ms = 600;
                        stream_params.family = &ms_ext.ext as *const TranscribeExt;
                    }
                }
                SttModelFamily::ParakeetNemotron => {
                    if let Some(init_fn) = self.fn_parakeet_ext_init {
                        init_fn(&mut pk_ext);
                        // att_context_right = 6 (560ms lookahead): high accuracy at 2x faster cadence than 1120ms.
                        pk_ext.att_context_right = 6;
                        stream_params.family = &pk_ext.ext as *const TranscribeExt;
                    }
                }
                SttModelFamily::CohereTranscribe2
                | SttModelFamily::ParakeetUltra
                | SttModelFamily::GigaAm
                | SttModelFamily::Qwen3Asr
                | SttModelFamily::WhisperUrdu
                | SttModelFamily::WhisperHindi
                | SttModelFamily::Generic => {}
            }

            let rc = (self.fn_stream_begin)(self.session, &run_params, &stream_params);
            if rc != TRANSCRIBE_OK && !stream_params.family.is_null() {
                // Retry without family extension if this DLL/model expects default stream params
                stream_params.family = std::ptr::null();
                let rc2 = (self.fn_stream_begin)(self.session, &run_params, &stream_params);
                if rc2 != TRANSCRIBE_OK {
                    return Err(anyhow!(
                        "transcribe_stream_begin failed: {}",
                        status_to_str(self.fn_status_string, rc2)
                    ));
                }
            } else if rc != TRANSCRIBE_OK {
                return Err(anyhow!(
                    "transcribe_stream_begin failed: {}",
                    status_to_str(self.fn_status_string, rc)
                ));
            }
            self.stream_active = true;
            self.last_native_revision = i32::MIN;
            Ok(())
        }
    }

    pub fn feed(&mut self, samples_16k: &[f32]) -> Result<String> {
        let voiced = if samples_16k.is_empty() {
            false
        } else {
            let energy: f32 =
                samples_16k.iter().map(|s| s * s).sum::<f32>() / samples_16k.len() as f32;
            energy.sqrt() >= 0.0022
        };
        self.feed_voiced(samples_16k, voiced)
    }

    /// Feed a 16 kHz mono audio chunk together with the caller's Silero VAD `voiced` decision.
    /// For Moonshine Streaming, runs bounded sliding-window `transcribe_run()` (~2–7x real-time on CPU)
    /// and skips empty post-commit silence so no hallucinations ever appear.
    pub fn feed_voiced(&mut self, samples_16k: &[f32], voiced: bool) -> Result<String> {
        if !self.stream_active {
            self.begin_stream()?;
        }
        if self.uses_windowed_run() {
            if samples_16k.is_empty() {
                return Ok(self.moonshine_window.combined_text());
            }
            // Wait for voiced onset before opening a fresh post-commit window (keeps 160ms pre-roll
            // so leading consonants are preserved, while preventing silence hallucinations).
            if self.moonshine_window.window_pcm.is_empty() {
                if !voiced {
                    self.moonshine_window.push_preroll(samples_16k);
                    return Ok(self.moonshine_window.combined_text());
                }
                if !self.moonshine_window.preroll_pcm.is_empty() {
                    let pre = std::mem::take(&mut self.moonshine_window.preroll_pcm);
                    self.moonshine_window.window_pcm.extend_from_slice(&pre);
                }
            }

            self.moonshine_window.append_frame(samples_16k, voiced);
            return self.windowed_after_append();
        }
        self.stream_feed(samples_16k)
    }

    /// Replay the ring-buffer frames from before VAD onset, each with its own
    /// voiced flag. Feeding the whole lead as one voiced blob (the old path)
    /// counted up to ~448 ms of pre-onset silence as speech, so the first
    /// decode fired on a breath. Here pre-roll lands in the window for
    /// context but only truly voiced frames count toward the decode gate.
    pub fn feed_onset_replay(&mut self, frames: &[(bool, Vec<f32>)]) -> Result<String> {
        if !self.stream_active {
            self.begin_stream()?;
        }
        if !self.uses_windowed_run() {
            let pcm: Vec<f32> = frames.iter().flat_map(|(_, f)| f.iter().copied()).collect();
            return self.stream_feed(&pcm);
        }
        if self.moonshine_window.window_pcm.is_empty()
            && !self.moonshine_window.preroll_pcm.is_empty()
        {
            let pre = std::mem::take(&mut self.moonshine_window.preroll_pcm);
            self.moonshine_window.window_pcm.extend_from_slice(&pre);
        }
        for (voiced, frame) in frames {
            self.moonshine_window.append_frame(frame, *voiced);
        }
        self.windowed_after_append()
    }

    fn stream_feed(&mut self, samples_16k: &[f32]) -> Result<String> {
        unsafe {
            let mut update = std::mem::zeroed::<TranscribeStreamUpdate>();
            (self.fn_stream_update_init)(&mut update);
            let rc = (self.fn_stream_feed)(
                self.session,
                samples_16k.as_ptr(),
                samples_16k.len() as c_int,
                &mut update,
            );
            if rc != TRANSCRIBE_OK {
                // Degrade, never kill the session: reset the native stream
                // (begin on a half-dead stream can fail or append to the
                // old utterance) so the next feed re-begins cleanly.
                (self.fn_stream_reset)(self.session);
                self.stream_active = false;
                self.last_native_revision = i32::MIN;
                return Err(anyhow!(
                    "transcribe_stream_feed failed: {}",
                    status_to_str(self.fn_status_string, rc)
                ));
            }
            if update.result_changed && update.revision != self.last_native_revision {
                self.last_native_revision = update.revision;
                self.decode_revision += 1;
            }
            self.current_text()
        }
    }

    /// Commit/partial policy after audio landed in the window. A decode error
    /// logs and degrades — the last good text stands, the cadence spaces the
    /// retry — it never propagates and kills the listening session.
    fn windowed_after_append(&mut self) -> Result<String> {
        let cur_len = self.moonshine_window.window_pcm.len();
        let voiced_len = self.moonshine_window.voiced_samples;
        let quiet_len = if self.model_family == SttModelFamily::CohereTranscribe2 {
            // A quiet correction after a pause is still part of the window.
            cur_len - self.moonshine_window.last_voiced_end
        } else {
            self.moonshine_window.quiet_samples
        };

        // Commit cleanly on natural breath pauses:
        // - >=224ms dip after >=3.2s of audio, OR
        // - >=128ms dip once window >=6.0s (eagerly seeks the nearest word boundary), OR
        // - hard cap at 12.0s (8.0s for Qwen3) if speaking nonstop without any pause.
        let pause_commit = (cur_len >= 51_200 && voiced_len >= 16_000 && quiet_len >= 3_584)
            || (cur_len >= 96_000 && voiced_len >= 32_000 && quiet_len >= 2_048);
        let hard_commit = cur_len >= self.model_family.max_window_len();
        // Padding alone can push a completed phrase past the clause threshold.
        // Keep the entire window available for a correction without re-decoding it.
        let cached_tail = self.moonshine_window.has_decoded_tail();
        if !hard_commit && cached_tail {
            return Ok(self.moonshine_window.combined_text());
        }
        // A failed commit decode keeps its audio for a cadence-spaced
        // retry instead of committing the stale partial and dropping the
        // clause. The hard cap still forces a commit once the window has
        // grown a full cadence past the failure, so it cannot grow forever.
        let commit_retry_due = self
            .moonshine_window
            .commit_failed_len
            .is_none_or(|failed| {
                cur_len >= failed + self.model_family.decode_cadence_on(cur_len, self.moonshine_window.last_decode, cfg!(windows))
            });
        if (pause_commit || hard_commit) && commit_retry_due {
            let decoded = if cached_tail {
                std::mem::take(&mut self.moonshine_window.active_text)
            } else {
                let len = self.moonshine_window.speech_len(self.model_family);
                let pcm = std::mem::take(&mut self.moonshine_window.window_pcm);
                let started = Instant::now();
                match self.run_oneshot(&pcm[..len]) {
                    Ok(decoded) => {
                        self.decode_revision += 1;
                        decoded
                    }
                    Err(e) => {
                        tracing::warn!(
                            "STT clause decode failed ({:?}); keeping audio for retry: {e:#}",
                            self.model_family
                        );
                        self.moonshine_window.window_pcm = pcm;
                        self.moonshine_window.decode_failed = true;
                        self.moonshine_window.commit_failed_len = Some(cur_len);
                        self.moonshine_window.last_decode = started.elapsed();
                        self.moonshine_window.last_decoded_len = cur_len;
                        return Ok(self.moonshine_window.combined_text());
                    }
                }
            };
            // A pause commit is a word boundary; a bare hard-cap commit
            // is not, so it keeps overlap audio and holds the cut word.
            self.moonshine_window
                .commit_decoded(decoded, hard_commit && !pause_commit);
            return Ok(self.moonshine_window.combined_text());
        }

        if self.moonshine_window.partial_due(self.model_family) {
            // Take/restore instead of cloning up to 768 KB of window PCM
            // on every partial decode.
            let len = self.moonshine_window.speech_len(self.model_family);
            let pcm = std::mem::take(&mut self.moonshine_window.window_pcm);
            let started = Instant::now();
            match self.run_oneshot(&pcm[..len]) {
                Ok(decoded) => {
                    self.moonshine_window.apply_decoded_text(decoded);
                    self.moonshine_window.decode_failed = false;
                    self.decode_revision += 1;
                }
                Err(e) => {
                    self.moonshine_window.decode_failed = true;
                    tracing::warn!(
                        "STT partial decode failed ({:?}); keeping last partial: {e:#}",
                        self.model_family
                    )
                }
            }
            self.moonshine_window.window_pcm = pcm;
            // Mark the attempt either way: the measured-cost cadence
            // spaces the retry instead of hammering a failing decode
            // on every 32 ms frame.
            self.moonshine_window.last_decode = started.elapsed();
            self.moonshine_window.last_decoded_len = cur_len;
        }
        Ok(self.moonshine_window.combined_text())
    }

    /// A cadence partial may lag the user's last word. Only a decode that
    /// includes the speech tail is suitable for a shorter endpoint.
    /// The short-pause endpoint that consults it is shared capture logic.
    pub(crate) fn decoded_through_pause(&self) -> bool {
        let w = &self.moonshine_window;
        w.has_decoded_tail()
            || (w.window_pcm.is_empty() && !w.committed.is_empty())
    }

    pub fn finalize(&mut self) -> Result<String> {
        if !self.stream_active {
            return Ok(String::new());
        }
        if self.uses_windowed_run() {
            // 100 ms of true voiced audio is enough for a final decode:
            // the old 200 ms gate silently dropped short stops ("ruko",
            // a clipped "stop") whose VAD-voiced core is brief, returning
            // the empty partial instead of decoding them at all. A
            // retained failed clause / failed partial also decodes here
            // even though no new audio spaced its retry.
            if self.moonshine_window.needs_final_decode() {
                let len = self.moonshine_window.speech_len(self.model_family);
                let pcm = std::mem::take(&mut self.moonshine_window.window_pcm);
                match self.run_oneshot(&pcm[..len]) {
                    Ok(decoded) => {
                        self.moonshine_window.apply_decoded_text(decoded);
                        self.decode_revision += 1;
                    }
                    Err(e) => tracing::warn!(
                        "STT final decode failed ({:?}); keeping last partial: {e:#}",
                        self.model_family
                    ),
                }
            }
            let full = self.moonshine_window.combined_text();
            self.moonshine_window.reset();
            self.stream_active = false;
            return Ok(full);
        }
        unsafe {
            let mut update = std::mem::zeroed::<TranscribeStreamUpdate>();
            (self.fn_stream_update_init)(&mut update);
            let _ = (self.fn_stream_finalize)(self.session, &mut update);
            let text = self.current_text().unwrap_or_default();
            (self.fn_stream_reset)(self.session);
            self.stream_active = false;
            self.last_native_revision = i32::MIN;
            Ok(text)
        }
    }

    pub fn reset(&mut self) {
        if self.stream_active {
            if self.uses_windowed_run() {
                self.moonshine_window.reset();
            } else {
                unsafe {
                    (self.fn_stream_reset)(self.session);
                }
            }
            self.stream_active = false;
            self.last_native_revision = i32::MIN;
        }
    }

    pub fn current_text(&self) -> Result<String> {
        if self.uses_windowed_run() {
            return Ok(self.moonshine_window.combined_text());
        }
        unsafe {
            let mut st = std::mem::zeroed::<TranscribeStreamText>();
            (self.fn_stream_text_init)(&mut st);
            let rc = (self.fn_stream_get_text)(self.session, &mut st);
            if rc != TRANSCRIBE_OK {
                return Err(anyhow!(
                    "transcribe_stream_get_text failed: {}",
                    status_to_str(self.fn_status_string, rc)
                ));
            }
            if st.full_text.is_null() {
                return Ok(String::new());
            }
            let text = if st.full_text_bytes > 0 {
                let slice =
                    std::slice::from_raw_parts(st.full_text as *const u8, st.full_text_bytes as usize);
                String::from_utf8_lossy(slice).trim().to_string()
            } else {
                CStr::from_ptr(st.full_text)
                    .to_string_lossy()
                    .trim()
                    .to_string()
            };
            Ok(text)
        }
    }
}

impl Drop for TranscribeEngine {
    fn drop(&mut self) {
        if !self.session.is_null() {
            unsafe {
                (self.fn_close)(self.session);
            }
            self.session = std::ptr::null_mut();
        }
    }
}

unsafe fn verify_struct_size(
    fn_abi_size: FnAbiStructSize,
    name: &str,
    abi_id: c_int,
    rust_size: usize,
) -> Result<()> {
    let native = unsafe { fn_abi_size(abi_id) };
    if native != 0 && native != rust_size {
        return Err(anyhow!(
            "ABI size mismatch for {}: rust={} vs native={}",
            name,
            rust_size,
            native
        ));
    }
    Ok(())
}

unsafe fn status_to_str(fn_status: FnStatusString, rc: c_int) -> String {
    let ptr = unsafe { fn_status(rc) };
    if ptr.is_null() {
        format!("code {}", rc)
    } else {
        unsafe { CStr::from_ptr(ptr) }.to_string_lossy().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn punctuation_only_tokens_are_not_overlap_repeats() {
        // overlap_token_eq compared only kept characters, so two
        // different punctuation-only tokens both reduced to the
        // empty string and compared equal: a cap continuation
        // starting with "..." deduped against a sealed suffix
        // ending in "!" and ate a token it never repeated.
        assert!(!overlap_token_eq("...", "!"));
        assert!(!overlap_token_eq("—", "..."));
        assert!(overlap_token_eq("...", "..."));
        assert!(overlap_token_eq("Cats,", "cats"));
        assert_eq!(join_overlap("search for cats !", "... videos"), "search for cats ! ... videos");
    }

    #[test]
    fn fast_hindi_overlap_repeats_dedupe_beyond_four_words() {
        // One second of fast Hindi is more than four short words:
        // capping the overlap dedupe at four duplicated the whole
        // repeated clause after a hard-cap commit.
        assert_eq!(
            join_overlap(
                "abhi turant chrome kholo aur search",
                "abhi turant chrome kholo aur search karo"
            ),
            "abhi turant chrome kholo aur search karo"
        );
        // Script/diacritic variants of the same word are one word:
        // Devanagari digits, nukta spellings and anusvara forms
        // flip between decodes of the same audio.
        assert!(overlap_token_eq("२", "2"));
        assert!(overlap_token_eq("ज़रा", "जरा"));
        assert!(overlap_token_eq("हैं", "हैँ"));
        // Precomposed nukta letters and format controls are the
        // same word too; without this the overlap repeat survived
        // as a duplicated clause.
        assert!(overlap_token_eq("\u{095b}रा", "जरा"));
        assert!(overlap_token_eq("रु\u{200c}को", "रुको"));
        assert_eq!(
            join_overlap("workspace २ kholo", "workspace 2 kholo aur search karo"),
            "workspace २ kholo aur search karo"
        );
    }

    #[test]
    fn vulkan_open_failure_falls_back_to_cpu() {
        // A Vulkan request on a machine without a usable GPU/driver
        // must degrade to CPU STT, not no STT at all.
        assert_eq!(backend_attempts(true), &[TRANSCRIBE_BACKEND_VULKAN, TRANSCRIBE_BACKEND_CPU]);
        assert_eq!(backend_attempts(false), &[TRANSCRIBE_BACKEND_CPU]);
    }

    #[test]
    fn model_family_comes_from_the_file_name() {
        for (file, family, label) in [
            ("cohere-transcribe-2.0-nano-Q4_K_M.gguf", SttModelFamily::CohereTranscribe2, "Cohere Transcribe 2 Nano"),
            ("cohere-transcribe-2.0-Q4_K_M.gguf", SttModelFamily::CohereTranscribe2, "Cohere Transcribe 2"),
            ("gigaam-v4-e2e-rnnt-Q8_0.gguf", SttModelFamily::GigaAm, "GigaAM v4"),
            ("Qwen3-ASR-0.6B-Q4_K_M.gguf", SttModelFamily::Qwen3Asr, "Qwen3-ASR"),
            ("parakeet-ultra-Q4_K_M.gguf", SttModelFamily::ParakeetUltra, "Parakeet Ultra"),
            ("parakeet-tdt-0.6b-v3-Q4_K_M.gguf", SttModelFamily::ParakeetNemotron, "Parakeet Streaming"),
            ("moonshine-streaming-medium-Q8_0.gguf", SttModelFamily::MoonshineStreaming, "Moonshine Medium Streaming"),
        ] {
            assert_eq!(detect_model_family_and_label(Path::new(file)), (family, label.to_string()));
        }
    }

    #[test]
    fn qwen3_detects_the_language_and_decodes_short_windows() {
        let qwen = SttModelFamily::Qwen3Asr;
        assert!(qwen.is_windowed());
        assert_eq!(qwen.language(false, false), None, "a fixed language makes it translate");
        assert_eq!(qwen.first_decode_len_on(cfg!(windows)), 16_000);
        assert_eq!(qwen.max_window_len(), 128_000);
    }

    #[test]
    fn only_qwen3_keeps_the_text_before_a_loop() {
        let (qwen, moonshine) = (SttModelFamily::Qwen3Asr, SttModelFamily::MoonshineStreaming);
        assert!(qwen.has_transcript(TRANSCRIBE_OK) && moonshine.has_transcript(TRANSCRIBE_OK));
        assert!(qwen.has_transcript(TRANSCRIBE_ERR_OUTPUT_REPETITION));
        assert!(!moonshine.has_transcript(TRANSCRIBE_ERR_OUTPUT_REPETITION));
        assert!(!qwen.has_transcript(TRANSCRIBE_ERR_OUTPUT_REPETITION - 1));
    }

    #[test]
    fn urdu_model_transcribes_with_source_language_even_after_switching_from_vietnamese() {
        let path = Path::new("whisper-small-Q5_K_M.gguf");
        let (family, _) = detect_model_family_and_label(path);
        assert!(family.is_windowed());
        assert_eq!(family.language(false, false), Some(c"ur"));
        assert_eq!(family.language(true, false), Some(c"ur"));
        // Even a Hindi request never repins the Urdu model.
        assert_eq!(family.language(false, true), Some(c"ur"));
        assert_eq!(family.first_decode_len_on(cfg!(windows)), 16_000);
    }

    #[test]
    fn only_parakeet_ultra_leaves_out_the_silence_after_speech() {
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&[0.1; 16_000], true);
        assert_eq!(window.speech_len(SttModelFamily::ParakeetUltra), 16_000);
        window.append_frame(&[0.0; 1_024], false);
        assert_eq!(window.speech_len(SttModelFamily::ParakeetUltra), 17_024);
        window.append_frame(&[0.0; 12_000], false);
        assert_eq!(window.speech_len(SttModelFamily::ParakeetUltra), 18_048);
        assert_eq!(window.speech_len(SttModelFamily::CohereTranscribe2), 29_024);
        // A pause inside a sentence stays.
        window.append_frame(&[0.1; 512], true);
        assert_eq!(window.speech_len(SttModelFamily::ParakeetUltra), 29_536);
    }

    #[test]
    fn vietnamese_only_changes_cohere_source_language() {
        assert_eq!(SttModelFamily::CohereTranscribe2.language(true, false), Some(c"vi"));
        for family in [
            SttModelFamily::MoonshineStreaming, SttModelFamily::GigaAm, SttModelFamily::ParakeetUltra,
            SttModelFamily::Qwen3Asr, SttModelFamily::ParakeetNemotron, SttModelFamily::Generic,
        ] {
            assert_eq!(family.language(true, false), family.language(false, false));
        }
    }

    #[test]
    fn the_other_models_keep_their_language_and_window() {
        for (family, windowed, language) in [
            (SttModelFamily::CohereTranscribe2, true, None),
            (SttModelFamily::MoonshineStreaming, true, None),
            (SttModelFamily::GigaAm, true, None),
            (SttModelFamily::ParakeetUltra, true, None),
            (SttModelFamily::ParakeetNemotron, false, Some(c"en")),
            (SttModelFamily::Generic, false, Some(c"en")),
        ] {
            assert_eq!((family.is_windowed(), family.language(false, false)), (windowed, language), "{family:?}");
            assert_eq!(family.max_window_len(), 192_000, "{family:?}");
        }
    }

    #[test]
    fn adaptive_cadence_applies_to_qwen3_parakeet_ultra_cohere_and_windows() {
        let (fast, slow) = (Duration::from_millis(100), Duration::from_secs(1));
        for family in [SttModelFamily::Qwen3Asr, SttModelFamily::CohereTranscribe2, SttModelFamily::MoonshineStreaming] {
            for (window, expected) in [(48_000, 6_720), (80_000, 11_200), (80_001, 16_000)] {
                assert_eq!(family.decode_cadence_on(window, fast, cfg!(windows)), expected, "{family:?}");
            }
        }
        assert_eq!(SttModelFamily::Qwen3Asr.decode_cadence_on(48_000, slow, cfg!(windows)), 24_000);
        assert_eq!(SttModelFamily::ParakeetUltra.decode_cadence_on(48_000, slow, cfg!(windows)), 24_000);
        // Cohere scales everywhere (tail decode is no longer Linux-only);
        // Moonshine only on Windows.
        assert_eq!(SttModelFamily::CohereTranscribe2.decode_cadence_on(48_000, slow, cfg!(windows)), 24_000);
        let moonshine = if cfg!(windows) { 24_000 } else { 6_720 };
        assert_eq!(SttModelFamily::MoonshineStreaming.decode_cadence_on(48_000, slow, cfg!(windows)), moonshine);
    }

    #[test]
    fn windows_cadence_scales_with_measured_decode_cost_and_first_decode_is_320ms_voiced() {
        let slow = Duration::from_secs(1);
        // Every windowed family scales on Windows, like Linux Cohere.
        for family in [
            SttModelFamily::CohereTranscribe2,
            SttModelFamily::MoonshineStreaming,
            SttModelFamily::GigaAm,
            SttModelFamily::ParakeetUltra,
            SttModelFamily::Qwen3Asr,
        ] {
            assert_eq!(family.decode_cadence_on(48_000, slow, true), 24_000, "{family:?}");
            assert_eq!(
                family.decode_cadence_on(48_000, Duration::from_millis(100), true),
                6_720,
                "{family:?} fast decode keeps the base interval"
            );
        }
        // First decode at 320 ms voiced on Windows for command families;
        // hallucination-prone families keep their longer first windows.
        for family in [SttModelFamily::CohereTranscribe2, SttModelFamily::ParakeetUltra] {
            assert_eq!(family.first_decode_len_on(true), 5_120, "{family:?}");
            assert_eq!(family.first_decode_len_on(false), 8_000, "{family:?}");
        }
        assert_eq!(SttModelFamily::Qwen3Asr.first_decode_len_on(true), 16_000);
        assert_eq!(SttModelFamily::GigaAm.first_decode_len_on(true), 9_600);

        // 320 ms voiced is due immediately on Windows even though the base
        // cadence interval (420 ms) has not elapsed; not due before it, and
        // not due at 320 ms under the non-Windows first-decode length.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 4_608], true);
        assert!(!window.partial_due_on(SttModelFamily::CohereTranscribe2, true));
        window.append_frame(&[0.05; 512], true);
        assert!(window.partial_due_on(SttModelFamily::CohereTranscribe2, true));
        assert!(!window.partial_due_on(SttModelFamily::CohereTranscribe2, false));
        // Subsequent decodes space by measured cost: a 1 s decode holds the
        // next partial until 1.5 s of new audio has arrived.
        window.last_decoded_len = window.window_pcm.len();
        window.last_decode = slow;
        window.append_frame(&vec![0.05; 16_000], true);
        assert!(!window.partial_due_on(SttModelFamily::CohereTranscribe2, true));
        window.append_frame(&vec![0.05; 8_000], true);
        assert!(window.partial_due_on(SttModelFamily::CohereTranscribe2, true));
    }

    #[test]
    fn cohere_decodes_once_during_silence_and_keeps_audio_for_corrections() {
        let family = SttModelFamily::CohereTranscribe2;
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 44_032], true);
        window.last_decoded_len = window.window_pcm.len();
        window.active_text = "workspace".into();
        window.last_decode = Duration::from_secs(1);
        window.append_frame(&[0.0; 4_608], false);
        assert!(!window.partial_due(family));
        assert!(!window.has_decoded_tail());
        window.append_frame(&[0.0; 512], false);
        assert!(window.partial_due(family));
        window.last_decoded_len = window.window_pcm.len();
        window.active_text = "workspace two".into();
        window.append_frame(&[0.0; 4_096], false);
        assert!(window.window_pcm.len() >= 51_200);
        assert!(window.has_decoded_tail());
        assert!(!window.partial_due(family));
        // The decoded-tail shortcut is shared by every windowed family.
        assert!(window.has_decoded_tail());

        // Even a very soft voiced correction invalidates the previous result.
        window.append_frame(&[0.0001; 512], true);
        assert!(!window.has_decoded_tail());
        assert_eq!(window.window_pcm.len(), 53_760);
        window.append_frame(&[0.0; 5_120], false);
        assert!(window.partial_due(family));
        assert!(!window.has_decoded_tail());
    }

    #[test]
    fn cohere_never_reuses_an_empty_decode_or_delays_the_next_utterance() {
        let family = SttModelFamily::CohereTranscribe2;
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&[0.1; 8_192], true);
        window.append_frame(&[0.0; 5_120], false);
        window.last_decoded_len = window.window_pcm.len();
        window.last_decode = Duration::from_secs(1);
        window.append_frame(&[0.0; 512], false);
        assert!(!window.has_decoded_tail());
        assert!(!window.partial_due(family));
        window.reset();
        window.append_frame(&[0.1; 8_192], true);
        assert!(window.partial_due(family));
        assert!(!window.has_decoded_tail());
    }

    #[test]
    fn soft_voiced_frames_are_not_quiet() {
        let mut window = MoonshineWindowedStream::default();
        // Soft but VAD-voiced speech must not accumulate a fake pause.
        window.append_frame(&[0.001; 16_000], true);
        assert_eq!(window.quiet_samples, 0);
        assert_eq!(window.speech_len(SttModelFamily::ParakeetUltra), 16_000);
        window.append_frame(&[0.0; 4_096], false);
        assert_eq!(window.quiet_samples, 4_096);
        window.append_frame(&[0.001; 512], true);
        assert_eq!(window.quiet_samples, 0);
    }

    #[test]
    fn hindi_pins_hi_only_where_the_model_supports_a_tag() {
        // Qwen3: no tag by default (it would translate), "hi" when Hindi is asked for.
        assert_eq!(SttModelFamily::Qwen3Asr.language(false, true), Some(c"hi"));
        assert_eq!(SttModelFamily::Generic.language(false, true), Some(c"hi"));
        assert_eq!(SttModelFamily::Generic.language(false, false), Some(c"en"));
        // Tag-rejecting / self-detecting families stay untagged even for Hindi.
        for family in [
            SttModelFamily::MoonshineStreaming, SttModelFamily::GigaAm,
            SttModelFamily::ParakeetUltra, SttModelFamily::CohereTranscribe2,
        ] {
            assert_eq!(family.language(false, true), None, "{family:?}");
        }
        // A Hindi Whisper file pins "hi" from its name, like the Urdu one pins "ur".
        let (family, label) = detect_model_family_and_label(Path::new("whisper-small-hindi-Q5_K_M.gguf"));
        assert_eq!((family, label.as_str()), (SttModelFamily::WhisperHindi, "Whisper (Hindi)"));
        assert!(family.is_windowed());
        assert_eq!(family.language(false, false), Some(c"hi"));
        assert_eq!(family.first_decode_len_on(true), 16_000);
    }

    #[test]
    fn onset_preroll_never_counts_toward_the_first_decode() {
        // 160 ms of replayed silence + 160 ms voiced = a full 320 ms window,
        // but only half of it is speech: no first decode yet, on any platform.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&[0.0; 2_560], false);
        window.append_frame(&vec![0.05; 2_560], true);
        assert_eq!(window.window_pcm.len(), 5_120);
        assert!(!window.partial_due_on(SttModelFamily::CohereTranscribe2, true));
        assert!(!window.partial_due_on(SttModelFamily::MoonshineStreaming, true));
        // Another 160 ms of true voiced speech reaches the 320 ms gate.
        window.append_frame(&vec![0.05; 2_560], true);
        assert!(window.partial_due_on(SttModelFamily::CohereTranscribe2, true));
        // Non-Windows Cohere needs 500 ms voiced, however much pre-roll precedes it.
        assert!(!window.partial_due_on(SttModelFamily::CohereTranscribe2, false));
        window.append_frame(&vec![0.05; 2_880], true);
        assert!(window.partial_due_on(SttModelFamily::CohereTranscribe2, false));
        // Qwen3 needs a full second of voiced speech while speech may
        // still continue: a brief intra-sentence pause does not shorten it.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 8_000], true);
        window.append_frame(&[0.0; 1_600], false);
        assert!(!window.partial_due_on(SttModelFamily::Qwen3Asr, true));
        window.append_frame(&vec![0.05; 8_000], true);
        assert!(window.partial_due_on(SttModelFamily::Qwen3Asr, true));
    }

    #[test]
    fn short_ended_segment_decodes_before_the_vad_endpoint() {
        // "ruko": ~400 ms voiced, then silence. It never reaches the 1 s
        // first-decode gate, so without the fast path it waits out the
        // whole VAD silence limit for finalize.
        for family in [SttModelFamily::Qwen3Asr, SttModelFamily::WhisperHindi] {
            let mut w = MoonshineWindowedStream::default();
            w.append_frame(&vec![0.05; 6_400], true);
            assert!(!w.partial_due(family), "{family:?}: still speaking");
            w.append_frame(&[0.0; 3_328], false); // 208 ms quiet: not yet ended
            assert!(!w.partial_due(family), "{family:?}: pause too short to call ended");
            w.append_frame(&[0.0; 512], false); // 240 ms quiet, 240 ms inaudible
            assert!(w.partial_due(family), "{family:?}: ended short segment decodes now");
            // Once only: after the decode, cadence governs; finalize
            // still re-decodes because quiet frames keep growing the window.
            w.last_decoded_len = w.window_pcm.len();
            assert!(!w.partial_due(family), "{family:?}: no repeat decode per quiet frame");
            w.append_frame(&[0.0; 512], false);
            assert!(w.needs_final_decode(), "{family:?}: final can correct the early decode");
        }
        // Normal speech is never cut: resuming after the pause resets
        // quiet, the window is retained whole, and no second fast decode
        // fires mid-sentence.
        let mut w = MoonshineWindowedStream::default();
        w.append_frame(&vec![0.05; 6_400], true);
        w.append_frame(&[0.0; 4_096], false);
        assert!(w.partial_due(SttModelFamily::Qwen3Asr));
        w.last_decoded_len = w.window_pcm.len();
        w.append_frame(&vec![0.05; 6_400], true); // "chrome kholo" resumes
        assert_eq!(w.quiet_samples, 0);
        assert_eq!(w.window_pcm.len(), 16_896, "nothing sealed or dropped");
        assert!(!w.fast_stop_decode_due(SttModelFamily::Qwen3Asr));
        // Guards: breath/click too short, long segment uses the 1 s gate,
        // soft audible tail means speech has not ended, other families
        // keep their existing gates.
        let mut breath = MoonshineWindowedStream::default();
        breath.append_frame(&vec![0.05; 2_560], true);
        breath.append_frame(&[0.0; 8_000], false);
        assert!(!breath.partial_due(SttModelFamily::Qwen3Asr), "160 ms voiced is not a word");
        let mut long = MoonshineWindowedStream::default();
        long.append_frame(&vec![0.05; 14_400], true);
        long.append_frame(&[0.0; 4_096], false);
        assert!(!long.partial_due(SttModelFamily::Qwen3Asr), "900 ms voiced waits for the 1 s gate");
        let mut tail = MoonshineWindowedStream::default();
        tail.append_frame(&vec![0.05; 6_400], true);
        tail.append_frame(&vec![0.01; 4_096], false); // non-voiced but audible tail
        assert!(!tail.partial_due(SttModelFamily::Qwen3Asr), "audible tail: not ended");
        tail.append_frame(&[0.0; 2_048], false); // 128 ms inaudible: still not enough
        assert!(!tail.partial_due(SttModelFamily::Qwen3Asr));
        tail.append_frame(&[0.0; 512], false);
        assert!(tail.partial_due(SttModelFamily::Qwen3Asr));
        let mut other = MoonshineWindowedStream::default();
        other.append_frame(&vec![0.05; 6_400], true);
        other.append_frame(&[0.0; 4_096], false);
        assert!(!other.fast_stop_decode_due(SttModelFamily::WhisperUrdu));
        assert!(!other.fast_stop_decode_due(SttModelFamily::GigaAm));
    }

    #[test]
    fn soft_audible_tail_is_not_trimmed_or_treated_as_decoded() {
        // VAD misses a soft word tail (non-voiced) that is still clearly
        // audible: Parakeet's quiet-tail trim must keep it, and Cohere's
        // decoded-tail shortcut must not skip the final decode over it.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 8_000], true);
        window.append_frame(&[0.0; 4_096], false);
        window.append_frame(&vec![0.01; 512], false); // soft tail
        window.append_frame(&[0.0; 4_096], false);
        let len = window.window_pcm.len();
        assert!(
            window.speech_len(SttModelFamily::ParakeetUltra) >= len - 4_096,
            "speech_len {} of {len}",
            window.speech_len(SttModelFamily::ParakeetUltra)
        );
        window.active_text = "chrome kholo".into();
        window.last_decoded_len = 8_000 + 5_120;
        assert!(!window.has_decoded_tail());
        assert!(window.needs_final_decode());
    }

    #[test]
    fn failed_partial_decode_still_gets_a_final_decode() {
        // A transient partial-decode error marks the cadence point; with
        // no new audio the final must still retry, not keep stale text.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 8_000], true);
        window.active_text = "chrome".into();
        window.last_decoded_len = window.window_pcm.len();
        assert!(!window.needs_final_decode());
        window.decode_failed = true;
        assert!(window.needs_final_decode());
        assert!(!window.has_decoded_tail());
    }

    #[test]
    fn hard_cap_overlap_seed_keeps_the_truthful_quiet_tail() {
        // Speech ended well before the cap (breathy tail / cached-tail
        // path): the seeded overlap is mostly silence. Seeding
        // quiet_samples=0 made speech_len decode the whole silent
        // second for Parakeet Ultra -- exactly the quiet tail its
        // 128 ms trim exists to keep away from the model.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 4_000], true);
        window.append_frame(&[0.0; 16_000], false);
        window.commit_decoded("hello world".into(), true);
        assert_eq!(window.window_pcm.len(), 16_000);
        assert_eq!(window.quiet_samples, 16_000);
        assert!(
            window.speech_len(SttModelFamily::ParakeetUltra) <= 2_048,
            "speech_len {}",
            window.speech_len(SttModelFamily::ParakeetUltra)
        );
    }

    #[test]
    fn hard_cap_commit_keeps_overlap_and_holds_the_cut_word() {
        // Nonstop speech hits the window cap mid-word: the trailing word
        // may be a fragment ("yout"), so it must not be committed as-is.
        // The last second of audio seeds the next window (overlap) and
        // the held word is re-decoded whole there, without duplication.
        let mut window = MoonshineWindowedStream::default();
        let pcm: Vec<f32> = (0..192_000).map(|i| (i % 997) as f32 / 997.0 * 0.1).collect();
        window.append_frame(&pcm, true);
        window.commit_decoded("open chrome and then open yout".into(), true);
        // Committed text excludes the possibly-cut trailing word, but the
        // visible transcript does not shrink while the overlap re-decodes.
        assert_eq!(window.committed, "open chrome and then open");
        assert_eq!(window.combined_text(), "open chrome and then open yout");
        // Exactly the overlap tail survives into the next window.
        assert_eq!(window.window_pcm, pcm[192_000 - 16_000..]);
        assert!(window.partial_due(SttModelFamily::MoonshineStreaming),
            "overlap decode is due at once, no added latency");
        // The overlap decode hears the previous word again plus the whole
        // held word: merge must not duplicate "open".
        window.active_text = "open youtube and search".into();
        assert_eq!(window.combined_text(), "open chrome and then open youtube and search");
    }

    #[test]
    fn hard_cap_commit_holds_a_cut_hindi_word() {
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 128_000], true);
        window.commit_decoded("क्रोम खोलो और यूट्यूब खो".into(), true);
        assert_eq!(window.committed, "क्रोम खोलो और यूट्यूब");
        assert_eq!(window.combined_text(), "क्रोम खोलो और यूट्यूब खो");
        assert_eq!(window.window_pcm.len(), 16_000);
        window.active_text = "यूट्यूब खोलो".into();
        assert_eq!(window.combined_text(), "क्रोम खोलो और यूट्यूब खोलो");
        // A following pause commit seals the merged text exactly once.
        window.commit_decoded("यूट्यूब खोलो".into(), false);
        assert_eq!(window.committed, "क्रोम खोलो और यूट्यूब खोलो");
        assert!(window.window_pcm.is_empty());
        assert_eq!(window.combined_text(), "क्रोम खोलो और यूट्यूब खोलो");
    }

    #[test]
    fn pause_commit_has_no_overlap_and_held_word_survives_a_silent_final() {
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 64_000], true);
        window.commit_decoded("open youtube".into(), false);
        assert_eq!(window.committed, "open youtube");
        assert!(window.window_pcm.is_empty(), "breath pause is a word boundary");

        // Hard commit, then the speaker stops: even if the overlap decode
        // returns nothing, the held word stays in the final transcript.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 192_000], true);
        window.commit_decoded("youtube kholo aur mrbeast search ka".into(), true);
        assert_eq!(window.combined_text(), "youtube kholo aur mrbeast search ka");
        assert!(window.needs_final_decode(),
            "final must decode the retained overlap");
    }

    #[test]
    fn empty_decode_never_erases_known_text() {
        // A clause/final decode that returns nothing (transient model
        // hiccup on the grown window) must not wipe the partial the user
        // already saw steering: committed + active stay whole.
        let mut window = MoonshineWindowedStream::default();
        window.committed = "open youtube".into();
        window.active_text = "and search mrbeast".into();
        window.append_frame(&vec![0.05; 64_000], true);
        window.commit_decoded(String::new(), false);
        assert_eq!(window.committed, "open youtube and search mrbeast");
        assert_eq!(window.combined_text(), "open youtube and search mrbeast");

        let mut window = MoonshineWindowedStream::default();
        window.active_text = "chrome kholo".into();
        window.apply_decoded_text(String::new());
        assert_eq!(window.combined_text(), "chrome kholo");
        window.apply_decoded_text("chrome kholo aur search karo".into());
        assert_eq!(window.combined_text(), "chrome kholo aur search karo");
    }

    #[test]
    fn hard_commit_overlap_keeps_truthful_voiced_offsets() {
        // Speech ended well before the cap (breathy tail the VAD called
        // non-voiced): the seeded overlap is silence, so it must not
        // count as a second of voiced speech that decodes at once and
        // hallucinates, nor claim a decoded tail it never had.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 176_000], true);
        window.append_frame(&[0.0; 16_000], false);
        window.commit_decoded("open chrome and then".into(), true);
        assert_eq!(window.window_pcm.len(), 16_000);
        assert_eq!(window.voiced_samples, 0);
        assert_eq!(window.last_voiced_end, 0);
        assert_eq!(window.last_audible_end, 0);
        assert!(!window.partial_due(SttModelFamily::MoonshineStreaming));
        // The held word still shows; no final decode of pure silence.
        assert_eq!(window.combined_text(), "open chrome and then");
        assert!(!window.needs_final_decode());
    }

    #[test]
    fn tail_decode_and_short_pause_are_not_cohere_only() {
        // Every windowed family decodes the speech tail once during the
        // pause, so a complete navigation command can endpoint at the
        // short pause instead of the full silence limit -- including the
        // Hindi families (Qwen3/Whisper), whose tail decode waits for
        // the audible tail to end like the fast stop decode does.
        for family in [
            SttModelFamily::ParakeetUltra,
            SttModelFamily::MoonshineStreaming,
            SttModelFamily::Qwen3Asr,
            SttModelFamily::WhisperHindi,
        ] {
            let mut window = MoonshineWindowedStream::default();
            window.append_frame(&vec![0.05; 24_000], true); // 1.5 s voiced
            window.last_decoded_len = window.window_pcm.len();
            window.active_text = "scroll down".into();
            window.last_decode = Duration::from_secs(1); // cadence would wait
            window.append_frame(&[0.0; 4_608], false);
            assert!(!window.partial_due_on(family, true), "{family:?}: tail not yet in");
            window.append_frame(&[0.0; 512], false); // 320 ms quiet
            assert!(window.partial_due_on(family, true), "{family:?}: tail decode due");
            window.last_decoded_len = window.window_pcm.len();
            assert!(window.has_decoded_tail(), "{family:?}: decoded tail counts");
            assert!(!window.needs_final_decode(), "{family:?}: final can skip");
        }
        // An audible soft tail still being spoken blocks the Hindi
        // families' tail decode until it actually ends.
        let mut window = MoonshineWindowedStream::default();
        window.append_frame(&vec![0.05; 24_000], true);
        window.last_decoded_len = window.window_pcm.len();
        window.active_text = "neeche scroll".into();
        window.append_frame(&vec![0.01; 5_120], false); // non-voiced but audible
        assert!(!window.partial_due_on(SttModelFamily::Qwen3Asr, true));
        window.append_frame(&[0.0; 2_560], false); // 160 ms inaudible
        assert!(window.partial_due_on(SttModelFamily::Qwen3Asr, true));

        // GigaAM / Whisper-Urdu guess words on short segments: an ended
        // 240 ms segment must not tail-decode below their first gates.
        for family in [SttModelFamily::GigaAm, SttModelFamily::WhisperUrdu] {
            let mut window = MoonshineWindowedStream::default();
            window.append_frame(&vec![0.05; 3_840], true);
            window.append_frame(&[0.0; 5_120], false);
            assert!(!window.partial_due_on(family, true), "{family:?}");
        }
    }

    #[test]
    fn ffi_struct_sizes_match_transcribe_cpp_abi() {
        assert_eq!(std::mem::size_of::<TranscribeExt>(), 16);
        assert_eq!(std::mem::size_of::<TranscribeModelLoadParams>(), 32);
        assert_eq!(std::mem::size_of::<TranscribeSessionParams>(), 24);
        assert_eq!(std::mem::size_of::<TranscribeRunParams>(), 112);
        assert_eq!(std::mem::size_of::<TranscribeStreamParams>(), 24);
        assert_eq!(std::mem::size_of::<TranscribeStreamUpdate>(), 48);
        assert_eq!(std::mem::size_of::<TranscribeStreamText>(), 64);
        assert_eq!(std::mem::size_of::<TranscribeMoonshineStreamingStreamExt>(), 24);
        assert_eq!(std::mem::size_of::<TranscribeParakeetStreamExt>(), 24);
    }
}
