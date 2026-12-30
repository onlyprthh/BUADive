use buadive_core::VoiceFeedbackMode;
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct FeedbackState {
    mode: VoiceFeedbackMode,
    speaking: bool,
    last_spoken_text: String,
    echo_suppress_until: Option<Instant>,
    cancel_count: u64,
}

/// Controls optional spoken feedback (DIVE2.md §Voice / AmphionLive).
///
/// Defaults strictly to `Silent`. When `Brief` or `Conversational` is explicitly enabled,
/// tracks an echo-suppression window to prevent self-triggering and immediately cancels
/// speech output on user barge-in without delaying desktop execution or listening.
#[derive(Clone)]
pub struct SpeechFeedbackGuard {
    state: Arc<Mutex<FeedbackState>>,
    /// Lock-free mirror of `state.speaking` so the capture loop can
    /// check for barge-in on every voiced frame (including frames
    /// inside an already-active utterance, where the onset-only
    /// cancel never re-fires) for one relaxed atomic load.
    speaking_fast: Arc<AtomicBool>,
}

impl Default for SpeechFeedbackGuard {
    fn default() -> Self {
        Self::new(VoiceFeedbackMode::Silent)
    }
}

impl SpeechFeedbackGuard {
    pub fn new(mode: VoiceFeedbackMode) -> Self {
        Self {
            state: Arc::new(Mutex::new(FeedbackState {
                mode,
                speaking: false,
                last_spoken_text: String::new(),
                echo_suppress_until: None,
                cancel_count: 0,
            })),
            speaking_fast: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn mode(&self) -> VoiceFeedbackMode {
        self.state.lock().mode
    }

    pub fn set_mode(&self, mode: VoiceFeedbackMode) {
        let mut g = self.state.lock();
        g.mode = mode;
        if mode == VoiceFeedbackMode::Silent {
            g.speaking = false;
            self.speaking_fast.store(false, Ordering::Relaxed);
            g.echo_suppress_until = None;
        }
    }

    /// Formats a status/reply according to the active feedback mode (`None` when Silent).
    pub fn begin_utterance(&self, text: &str, estimated_duration_ms: u64) -> Option<String> {
        let mut g = self.state.lock();
        let clean = text.trim();
        if clean.is_empty() || g.mode == VoiceFeedbackMode::Silent {
            return None;
        }
        let spoken = match g.mode {
            VoiceFeedbackMode::Silent => return None,
            VoiceFeedbackMode::Brief => clean.chars().take(90).collect::<String>(),
            VoiceFeedbackMode::Conversational => clean.chars().take(280).collect::<String>(),
        };
        g.speaking = true;
        self.speaking_fast.store(true, Ordering::Relaxed);
        g.last_spoken_text = spoken.clone();
        // Hold a short 350ms post-playback echo tail so room reverb never self-triggers commands
        g.echo_suppress_until = Some(
            Instant::now() + Duration::from_millis(estimated_duration_ms.clamp(200, 12_000) + 350),
        );
        Some(spoken)
    }

    pub fn finish_utterance(&self) {
        let mut g = self.state.lock();
        g.speaking = false;
        self.speaking_fast.store(false, Ordering::Relaxed);
        g.echo_suppress_until = Some(Instant::now() + Duration::from_millis(260));
    }

    /// Immediately cancels spoken output when the user interrupts / barges in.
    pub fn cancel_on_barge_in(&self) -> bool {
        if !self.speaking_fast.load(Ordering::Relaxed) {
            return false;
        }
        let mut g = self.state.lock();
        let was_speaking = g.speaking;
        g.speaking = false;
        self.speaking_fast.store(false, Ordering::Relaxed);
        if was_speaking {
            // Playback stops, but its tail/reverb is still in the
            // room: keep a short echo window from the cancel moment
            // (not the full estimated duration) so the tail cannot
            // transcribe as a fresh command. The user's own words
            // only match if they repeat the spoken text verbatim.
            g.echo_suppress_until = Some(Instant::now() + Duration::from_millis(350));
        }
        if was_speaking {
            g.cancel_count += 1;
        }
        was_speaking
    }

    pub fn is_speaking(&self) -> bool {
        self.state.lock().speaking
    }

    /// Returns true if a heard transcript is likely echo of our own just-spoken output
    /// (never suppresses Stop / Cancel commands!).
    pub fn is_likely_self_echo(&self, heard: &str, is_stop_command: bool) -> bool {
        if is_stop_command {
            return false;
        }
        let g = self.state.lock();
        let active_window = g.speaking
            || g.echo_suppress_until
                .is_some_and(|until| Instant::now() <= until);
        if !active_window || g.last_spoken_text.is_empty() {
            return false;
        }
        // Token overlap, not substring: substring matching ate any
        // user command whose text sat inside the spoken feedback
        // ("close youtube", even bare "open", during "Opened
        // YouTube..."). Echo is a transcript whose words mostly
        // come from the spoken text -- a lone fragment counts, a
        // command merely sharing a word does not. Runs per partial
        // (~2/s), never per frame.
        fn tokens(text: &str) -> Vec<String> {
            text.split(|c: char| !c.is_alphanumeric())
                .filter(|t| !t.is_empty())
                .map(|t| t.to_ascii_lowercase())
                .collect()
        }
        let heard_tokens = tokens(heard);
        if heard_tokens.is_empty() {
            return false;
        }
        let spoken_tokens = tokens(&g.last_spoken_text);
        let matched = heard_tokens
            .iter()
            .filter(|t| spoken_tokens.contains(t))
            .count();
        matched * 3 >= heard_tokens.len() * 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_silent_suppresses_self_echo_and_cancels_on_barge_in() {
        let guard = SpeechFeedbackGuard::default();
        assert_eq!(guard.mode(), VoiceFeedbackMode::Silent);
        assert!(guard.begin_utterance("Draft ready", 800).is_none());

        guard.set_mode(VoiceFeedbackMode::Brief);
        assert_eq!(
            guard.begin_utterance("Opened YouTube and found Popular", 800).as_deref(),
            Some("Opened YouTube and found Popular")
        );
        assert!(guard.is_speaking());
        assert!(guard.is_likely_self_echo("opened youtube", false));
        // Stop is NEVER suppressed as self-echo!
        assert!(!guard.is_likely_self_echo("stop", true));

        assert!(guard.cancel_on_barge_in());
        assert!(!guard.is_speaking());
        // Cancelling playback does not clear the room: the spoken
        // tail/reverb is still in the air, and clearing the echo
        // window on barge-in let that tail transcribe as a fresh
        // command. The user's own different words are unaffected
        // (the check is a substring match against the spoken text).
        assert!(guard.is_likely_self_echo("opened youtube", false));
        assert!(!guard.is_likely_self_echo("open spotify instead", false));
    }

    #[test]
    fn a_user_command_sharing_one_word_with_feedback_is_not_echo() {
        // Substring matching suppressed any command whose text
        // happened to sit inside the spoken feedback: "close
        // youtube" and even bare "open" were eaten while "Opened
        // YouTube..." was in its echo window. Echo is a transcript
        // whose words mostly come from the spoken text; a command
        // that merely shares a word with it is the user.
        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Brief);
        guard.begin_utterance("Opened YouTube and found Popular", 800);
        assert!(guard.is_likely_self_echo("opened youtube and found", false));
        assert!(guard.is_likely_self_echo("youtube", false), "lone echo fragment");
        assert!(!guard.is_likely_self_echo("close youtube", false));
        assert!(!guard.is_likely_self_echo("open", false));
        assert!(!guard.is_likely_self_echo("youtube kholo", false));
        assert!(!guard.is_likely_self_echo("search for popular cats", false));
    }
}
