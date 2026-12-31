pub mod aec;
pub mod audience;
pub mod capture;
pub mod corrector;
#[cfg(target_os = "macos")]
mod echo;
pub mod ffi;
pub mod raw_mic;
pub mod resampler;
pub mod ring;
pub mod silero;
pub mod speaker;
pub mod speech_out;
pub mod steerer;
pub mod turn;
pub mod vad;

pub use aec::EchoCanceller;
pub use capture::{VoiceEngine, VoiceUiState, list_input_devices, probe_microphone};
pub use corrector::{ContextSpeechCorrector, CorrectionContext, CorrectionOutcome};
#[cfg(target_os = "macos")]
pub use echo::show_microphone_modes;
pub use ffi::TranscribeEngine;
pub use resampler::Resampler16k;
pub use ring::{AudioRingBuffer, TimestampedFrame};
pub use silero::{SileroVad, VadEngine};
pub use speaker::{SpeakerProfile, SpeakerVerdict, SpeakerVerifier, extract_voice_embedding};
pub use speech_out::{SpeechFeedbackGuard, sentence_chunks};
pub use steerer::{
    DormantWakeDecision, FinalizedSpeech, IncrementalWordSteerer, SteerDecision,
    classify_dormant_wake, classify_speech_signal,
};
pub use turn::{TurnAssessment, assess_turn, required_quiet_frames};
pub use vad::SimpleVad;

pub use steerer::next_session;
