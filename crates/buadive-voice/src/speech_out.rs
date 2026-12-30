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
    /// check for barge-in on every partial/final transcript for one
    /// relaxed atomic load when nothing is speaking.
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

    /// Barge-in evidence from a transcript: voiced energy alone
    /// cannot tell the user from our own speakers, and cancelling
    /// on it cut spoken feedback off at its first syllable wherever
    /// no AEC removed it from the mic (Windows raw mic, Linux). A
    /// transcript that is not our own echo -- or a stop, always --
    /// is the user interrupting.
    pub fn should_cancel_for_transcript(&self, heard: &str, is_stop_command: bool) -> bool {
        self.speaking_fast.load(Ordering::Relaxed)
            && (is_stop_command || !self.is_likely_self_echo(heard, false))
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
        fn tokens(text: &str, stem: bool) -> Vec<String> {
            // Keep the Devanagari block whole (vowel signs are not
            // alphanumeric; splitting on them shreds Hindi words),
            // then canonicalise: the recognizer may return spoken
            // feedback in the other script ("khol diya" heard as
            // "खोल दिया") or another tense ("opened" heard as
            // "open"), and that is still our own voice coming back.
            let canonical = |token: &str| -> String {
                let mapped = match token {
                    "यूट्यूब" => "youtube",
                    "खोल" => "khol",
                    "खोलो" => "kholo",
                    "खोला" => "khola",
                    "दिया" => "diya",
                    "है" => "hai",
                    "बंद" => "band",
                    "कर" => "kar",
                    "करो" => "karo",
                    "किया" => "kiya",
                    "टैब" => "tab",
                    "क्रोम" => "chrome",
                    "गिटहब" => "github",
                    "हो" => "ho",
                    "गया" => "gaya",
                    "तैयार" => "taiyaar",
                    other => other,
                };
                let lower = mapped.to_ascii_lowercase();
                if !stem {
                    return lower;
                }
                let stem = if lower.len() > 5 && lower.ends_with("ing") {
                    &lower[..lower.len() - 3]
                } else if lower.len() > 4 && lower.ends_with("ed") {
                    &lower[..lower.len() - 2]
                } else {
                    &lower
                };
                stem.strip_suffix('e')
                    .filter(|s| s.len() > 3)
                    .unwrap_or(stem)
                    .to_string()
            };
            // Format controls carry no word boundary (a ZWNJ inside
            // "खोल" must not shred the echo token into fragments
            // that match nothing) and fullwidth IME forms fold to
            // ASCII, exactly as hindi::normalize defines word
            // identity for the command tables.
            let cleaned: String = text
                .chars()
                .filter(|c| {
                    !matches!(
                        c,
                        '\u{00ad}' | '\u{200b}'..='\u{200d}' | '\u{2060}'
                            | '\u{fe0e}' | '\u{fe0f}' | '\u{feff}'
                            | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                    )
                })
                .map(|c| match c {
                    '\u{ff01}'..='\u{ff5e}' => {
                        char::from_u32(c as u32 - 0xfee0).unwrap_or(c)
                    }
                    other => other,
                })
                .collect();
            cleaned
                .split(|c: char| {
                    !c.is_alphanumeric()
                        && !(matches!(c, '\u{0900}'..='\u{097F}')
                            && !matches!(c, '\u{0964}' | '\u{0965}'))
                })
                .filter(|t| !t.is_empty())
                .map(canonical)
                .collect()
        }
        // A lone fragment must match exactly (script-mapped): with
        // stemming, bare "open" would match spoken "opened" and a
        // one-word command would be eaten as echo. Tense variants
        // only count inside a multi-word transcript.
        let heard_probe = tokens(heard, false);
        if heard_probe.is_empty() {
            return false;
        }
        let stem = heard_probe.len() > 1;
        let heard_tokens = if stem { tokens(heard, true) } else { heard_probe };
        let spoken_tokens = tokens(&g.last_spoken_text, stem);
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

    #[test]
    fn echo_matches_across_script_and_tense_variants() {
        // The recognizer may return the spoken feedback in the
        // other script or another tense: that is still our own
        // voice coming back, not a fresh command.
        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Brief);
        guard.begin_utterance("YouTube khol diya hai", 800);
        assert!(guard.is_likely_self_echo("यूट्यूब खोल दिया है", false));
        assert!(!guard.is_likely_self_echo("chrome kholo", false));

        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Brief);
        guard.begin_utterance("Opened YouTube", 800);
        assert!(guard.is_likely_self_echo("open youtube", false));
        assert!(!guard.is_likely_self_echo("close youtube", false));
        assert!(!guard.is_likely_self_echo("open", false));
    }

    #[test]
    fn echo_tokens_survive_format_controls_and_barge_in_needs_a_user_transcript() {
        // A ZWNJ inside a Devanagari word split the echo token into
        // fragments that matched nothing, so our own feedback came
        // back as a fresh command.
        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Brief);
        guard.begin_utterance("YouTube khol diya hai", 800);
        assert!(guard.is_likely_self_echo("यूट्यूब खो\u{200c}ल दिया है", false));
        // Frame-level voiced energy cannot tell the user from our own
        // speakers: cancelling on it cut the feedback off at its
        // first syllable wherever no AEC removed it (Windows raw mic,
        // Linux). Only a transcript that is not our own echo -- or a
        // stop, always -- is barge-in evidence.
        assert!(!guard.should_cancel_for_transcript("यूट्यूब खो\u{200c}ल दिया है", false));
        assert!(guard.should_cancel_for_transcript("chrome kholo", false));
        assert!(guard.should_cancel_for_transcript("youtube khol diya hai", true));
        guard.cancel_on_barge_in();
        assert!(
            !guard.should_cancel_for_transcript("chrome kholo", false),
            "nothing speaking: nothing to cancel"
        );
    }
}
