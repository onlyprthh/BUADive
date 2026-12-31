use buadive_core::VoiceFeedbackMode;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
struct FeedbackState {
    mode: VoiceFeedbackMode,
    speaking: bool,
    last_spoken_text: String,
    echo_suppress_until: Option<Instant>,
    cancel_count: u64,
    /// Fences the sentence-chunk loop: barge-in, a superseding
    /// reply and switching feedback off all bump it, so a worker
    /// between chunks can never re-arm speech that was interrupted
    /// (the kill poll only stops the chunk already playing).
    generation: u64,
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
                generation: 0,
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
            g.generation = g.generation.wrapping_add(1);
        }
    }

    /// Total spoken-character cap for the active mode (`None` when
    /// Silent): Brief speaks a headline, Conversational a short
    /// paragraph. The cap is applied at sentence/clause boundaries
    /// by `plan_chunks`, never mid-word as the old char truncation
    /// did ("Opened YouTube and found Popu…").
    fn spoken_cap(&self, mode: VoiceFeedbackMode) -> Option<usize> {
        match mode {
            VoiceFeedbackMode::Silent => None,
            VoiceFeedbackMode::Brief => Some(90),
            VoiceFeedbackMode::Conversational => Some(280),
        }
    }

    /// Sentence chunks to speak for a reply, in order. This is the
    /// Kokoro-pattern interrupt granularity (hybrid wave 8): speech
    /// is synthesized/spawned one sentence at a time, so barge-in
    /// stops the *next* sentence even if killing the current TTS
    /// process fails, first audio does not wait for the whole reply
    /// to synthesize, and the echo guard's reference text is the
    /// chunk actually playing — not future sentences the user may
    /// legitimately say, nor past ones already finished.
    pub fn plan_chunks(&self, text: &str) -> Vec<String> {
        let mode = self.mode();
        let Some(cap) = self.spoken_cap(mode) else {
            return Vec::new();
        };
        // Bound one chunk well under the Conversational cap so a
        // single long sentence still interrupts at a clause.
        let chunk_max = cap.min(160);
        // Only the first cap+chunk_max collapsed chars can ever be
        // spoken; chunking a whole long reply (split_long rescans
        // per piece) paid quadratic time for text past the cap
        // that is discarded unread. Words are pulled lazily until
        // the bound, so whitespace runs cannot inflate it either.
        let bounded = bounded_collapsed_prefix(text, cap + chunk_max);
        let mut planned: Vec<String> = Vec::new();
        let mut used = 0usize;
        for chunk in sentence_chunks(&bounded, chunk_max) {
            let len = chunk.chars().count();
            if used + len <= cap {
                used += len + 1;
                planned.push(chunk);
            } else {
                // Fit what remains of the cap at a word boundary;
                // a stub under 20 chars is not worth speaking.
                let remaining = cap.saturating_sub(used);
                if remaining >= 20 {
                    let fitted: String = chunk
                        .split_whitespace()
                        .scan(0usize, |total, word| {
                            *total += word.chars().count() + 1;
                            (*total <= remaining + 1).then_some(word)
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    if fitted.chars().count() >= 20 {
                        planned.push(fitted);
                    }
                }
                break;
            }
        }
        planned
    }

    /// Current chunk-loop generation. A queued reply captures it
    /// (via `interrupt`) so speech superseded before the worker
    /// woke is fenced before its first chunk, not after it.
    pub fn generation(&self) -> u64 {
        self.state.lock().generation
    }

    /// Fence any chunk loop in flight and cancel current speech,
    /// returning the new generation for the superseding reply.
    /// Called when a newer reply queues: the old reply must not
    /// speak another sentence, however the worker is timed.
    pub fn interrupt(&self) -> u64 {
        let mut g = self.state.lock();
        g.generation = g.generation.wrapping_add(1);
        if g.speaking {
            g.speaking = false;
            self.speaking_fast.store(false, Ordering::Relaxed);
            g.echo_suppress_until = Some(Instant::now() + Duration::from_millis(350));
            g.cancel_count += 1;
        }
        g.generation
    }

    /// Arm the echo guard for one chunk about to play. `generation`
    /// must still be current: a barge-in/supersede/mode-off since
    /// the chunk was planned refuses the arm, and the caller must
    /// not speak the chunk. Speaking stays true across chunks of
    /// one reply; `finish_utterance` ends the last one.
    pub fn arm_chunk(
        &self,
        chunk: &str,
        estimated_duration_ms: u64,
        generation: u64,
    ) -> Option<u64> {
        let mut g = self.state.lock();
        if g.mode == VoiceFeedbackMode::Silent
            || g.generation != generation
            || chunk.trim().is_empty()
        {
            return None;
        }
        g.speaking = true;
        self.speaking_fast.store(true, Ordering::Relaxed);
        g.last_spoken_text = chunk.to_string();
        // Hold a short 350ms post-playback echo tail so room
        // reverb never self-triggers commands.
        g.echo_suppress_until = Some(
            Instant::now() + Duration::from_millis(estimated_duration_ms.clamp(200, 12_000) + 350),
        );
        Some(g.generation)
    }

    /// Formats a status/reply according to the active feedback mode
    /// (`None` when Silent), arming the guard for the whole reply as
    /// one chunk. The app worker speaks `plan_chunks` instead; this
    /// stays for single-utterance callers and tests.
    pub fn begin_utterance(&self, text: &str, estimated_duration_ms: u64) -> Option<String> {
        let chunks = self.plan_chunks(text);
        if chunks.is_empty() {
            return None;
        }
        let spoken = chunks.join(" ");
        let generation = self.interrupt();
        self.arm_chunk(&spoken, estimated_duration_ms, generation)?;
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
            // Fence the chunk loop: no next sentence after barge-in.
            g.generation = g.generation.wrapping_add(1);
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
                    '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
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
        let heard_tokens = if stem {
            tokens(heard, true)
        } else {
            heard_probe
        };
        let spoken_tokens = tokens(&g.last_spoken_text, stem);
        // Ordered subsequence match: echo is our own words coming
        // back in the order we spoke them. A bag-of-words count let
        // any command assembled from spoken words ("youtube opened"
        // after "Opened YouTube", a repeat counting one spoken
        // token twice) reach the threshold and be eaten; here each
        // spoken token explains at most one heard token, in order.
        // Longest common subsequence, not a greedy scan: one early
        // recognizer error must not exhaust the spoken text and
        // unmatch every later word. Both sides are one spoken
        // chunk / one partial transcript, so the table is tiny.
        let mut dp = vec![vec![0usize; spoken_tokens.len() + 1]; heard_tokens.len() + 1];
        for (i, heard_token) in heard_tokens.iter().enumerate() {
            for (j, spoken_token) in spoken_tokens.iter().enumerate() {
                dp[i + 1][j + 1] = if heard_token == spoken_token {
                    dp[i][j] + 1
                } else {
                    dp[i][j + 1].max(dp[i + 1][j])
                };
            }
        }
        let matched = dp[heard_tokens.len()][spoken_tokens.len()];
        // Threshold: at least three quarters of the heard tokens
        // explained, in order. The old two-thirds bar ate short
        // commands sharing two content words with the feedback
        // ("close youtube tab" during "Opened YouTube in a tab":
        // 2 of 3 matched) while a 3-of-5 true echo escaped — the
        // bar was loosest exactly where commands are shortest.
        // Three quarters still tolerates one recognizer error in
        // four words; a shorter transcript must match whole, which
        // is the safe direction: eating the user's command (and
        // their barge-in) is worse than hearing our own tail once,
        // and stop is never suppressed either way.
        matched * 4 >= heard_tokens.len() * 3
    }
}

/// Whitespace-collapsed prefix of `text` of at most `limit`
/// chars, built word by word so a huge reply (or huge whitespace
/// runs) costs only the prefix that can actually be spoken. A
/// single word longer than the limit is cut at the limit; the
/// chunker's hard split handles it from there.
fn bounded_collapsed_prefix(text: &str, limit: usize) -> String {
    let mut out = String::new();
    let mut used = 0usize;
    for word in text.split_whitespace() {
        let word_len = word.chars().count();
        let add = if used == 0 { word_len } else { word_len + 1 };
        if used + add > limit {
            let room = limit.saturating_sub(used + usize::from(used > 0));
            if room > 0 {
                if used > 0 {
                    out.push(' ');
                }
                out.extend(word.chars().take(room));
            }
            break;
        }
        if used > 0 {
            out.push(' ');
        }
        out.push_str(word);
        used += add;
        if used >= limit {
            break;
        }
    }
    out
}

/// Split reply text into speakable sentence chunks of at most
/// `max_chars` characters each.
///
/// Boundaries: sentence terminators (`. ! ? । ॥ …`) followed by
/// whitespace or end-of-text, then clause separators (`, ; : —`)
/// for over-long sentences, then word boundaries, then a hard
/// character split for a single over-long word. Decimals
/// ("3.5 percent"), abbreviations ("e.g.", "Mr.") and domains
/// ("youtube.com") are not sentence ends. Whitespace collapses to
/// single spaces; chunk text is otherwise verbatim, so the echo
/// guard compares against what was actually spoken.
pub fn sentence_chunks(text: &str, max_chars: usize) -> Vec<String> {
    let max_chars = max_chars.max(1);
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return Vec::new();
    }
    let mut chunks: Vec<String> = Vec::new();
    for sentence in split_sentences(&collapsed) {
        for piece in split_long(&sentence, max_chars) {
            // Pack short consecutive sentences into one chunk: a
            // TTS spawn per "Done." would gap the speech, and
            // interrupt granularity only needs sentence scale.
            match chunks.last_mut() {
                Some(last) if last.chars().count() + 1 + piece.chars().count() <= max_chars => {
                    last.push(' ');
                    last.push_str(&piece);
                }
                _ => chunks.push(piece),
            }
        }
    }
    chunks
}

fn split_sentences(text: &str) -> Vec<String> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let mut out: Vec<String> = Vec::new();
    let mut start = 0usize;
    for (i, &(pos, c)) in chars.iter().enumerate() {
        if !matches!(c, '.' | '!' | '?' | '।' | '॥' | '…') {
            continue;
        }
        let end = pos + c.len_utf8();
        let next = chars.get(i + 1).map(|&(_, c)| c);
        // Terminator must close the sentence: whitespace or end.
        // This alone spares decimals and domains ("3.5", "a.com").
        if next.is_some_and(|c| !c.is_whitespace()) {
            continue;
        }
        if c == '.' {
            // Abbreviation/initial before the dot ("e.g. this",
            // "Mr. Smith"): not a sentence end.
            let before = &text[start..pos];
            let last_word = before.rsplit(' ').next().unwrap_or(before);
            if last_word.chars().count() == 1
                || matches!(
                    last_word.to_ascii_lowercase().as_str(),
                    "mr" | "mrs" | "ms" | "dr" | "st" | "vs" | "etc" | "e.g" | "i.e"
                )
            {
                continue;
            }
        }
        let sentence = text[start..end].trim();
        if !sentence.is_empty() {
            out.push(sentence.to_string());
        }
        start = end;
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

/// Split one sentence to `max_chars`: clause separators first, then
/// words, then characters for a single over-long word.
fn split_long(sentence: &str, max_chars: usize) -> Vec<String> {
    // Count once and track the remainder: recounting `rest` per
    // piece made a long sentence quadratic in its length.
    let mut remaining = sentence.chars().count();
    if remaining <= max_chars {
        return vec![sentence.to_string()];
    }
    let mut pieces: Vec<String> = Vec::new();
    let mut rest = sentence;
    while remaining > max_chars {
        // Last clause separator inside the limit, else last word
        // boundary inside the limit, else hard character split.
        let limit_byte = rest
            .char_indices()
            .nth(max_chars)
            .map(|(pos, _)| pos)
            .unwrap_or(rest.len());
        let window = &rest[..limit_byte];
        let cut = window
            .rfind(|c| matches!(c, ',' | ';' | ':' | '—'))
            .map(|pos| pos + window[pos..].chars().next().expect("separator").len_utf8())
            .filter(|&pos| pos > max_chars / 3)
            .or_else(|| window.rfind(' '))
            .filter(|&pos| pos > 0)
            .unwrap_or(limit_byte);
        let piece = rest[..cut].trim();
        if !piece.is_empty() {
            pieces.push(piece.to_string());
        }
        let tail = &rest[cut..];
        let skipped = tail.len() - tail.trim_start().len();
        remaining -= rest[..cut + skipped].chars().count();
        rest = &tail[skipped..];
    }
    if !rest.is_empty() {
        pieces.push(rest.to_string());
    }
    pieces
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
            guard
                .begin_utterance("Opened YouTube and found Popular", 800)
                .as_deref(),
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
        assert!(
            guard.is_likely_self_echo("youtube", false),
            "lone echo fragment"
        );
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

    #[test]
    fn sentence_chunks_split_on_sentences_not_decimals_or_abbreviations() {
        assert_eq!(
            sentence_chunks(
                "Opened YouTube. Found 3.5k results on youtube.com. Done!",
                160
            ),
            vec!["Opened YouTube. Found 3.5k results on youtube.com. Done!"],
            "short sentences pack into one chunk"
        );
        let long = format!("{}. {}.", "a ".repeat(60).trim(), "b ".repeat(60).trim());
        let chunks = sentence_chunks(&long, 160);
        assert_eq!(
            chunks.len(),
            2,
            "long sentences stay separate chunks: {chunks:?}"
        );
        assert!(chunks.iter().all(|c| c.chars().count() <= 160));
        // Abbreviations and initials do not end a sentence.
        assert_eq!(
            sentence_chunks("Ask Mr. Smith, e.g. tomorrow. Then report back.", 40),
            vec!["Ask Mr. Smith, e.g. tomorrow.", "Then report back."]
        );
        // An over-long sentence splits at a clause, then words.
        let clause = format!(
            "{}, and then {}.",
            "word ".repeat(20).trim(),
            "more ".repeat(20).trim()
        );
        let chunks = sentence_chunks(&clause, 80);
        assert!(
            chunks.len() >= 2 && chunks.iter().all(|c| c.chars().count() <= 80),
            "{chunks:?}"
        );
        assert!(sentence_chunks("   ", 80).is_empty());
        // Devanagari danda is a sentence end.
        let hindi = sentence_chunks("क्रोम खोल दिया। अब खोज रहा हूँ।", 20);
        assert_eq!(hindi.len(), 2, "{hindi:?}");
    }

    #[test]
    fn plan_chunks_caps_at_boundaries_and_barge_in_fences_the_next_chunk() {
        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Brief);
        let reply = "Opened YouTube and found the Rust ownership tutorial you asked for yesterday evening. It is the long video from last week with the chapter markers in the description. Playing it now in the first tab so you can watch it from the very beginning.";
        let chunks = guard.plan_chunks(reply);
        let spoken: usize = chunks.iter().map(|c| c.chars().count()).sum();
        assert!(spoken <= 90, "Brief cap holds: {chunks:?}");
        assert!(
            !chunks.last().expect("chunks").ends_with("Popu"),
            "cap lands on a boundary, never mid-word"
        );
        assert_eq!(
            SpeechFeedbackGuard::default().plan_chunks(reply),
            Vec::<String>::new(),
            "Silent plans nothing"
        );

        // Chunk loop: arm chunk 1, barge in, chunk 2 must refuse.
        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Conversational);
        let chunks = guard.plan_chunks(reply);
        assert!(chunks.len() >= 2, "{chunks:?}");
        let generation = guard.interrupt();
        assert!(guard.arm_chunk(&chunks[0], 800, generation).is_some());
        assert!(guard.is_likely_self_echo("opened youtube and found", false));
        assert!(guard.cancel_on_barge_in());
        assert!(
            guard.arm_chunk(&chunks[1], 800, generation).is_none(),
            "no next sentence after barge-in"
        );
        // A superseding reply fences a worker that had not armed yet.
        let stale = guard.generation();
        let fresh = guard.interrupt();
        assert!(guard.arm_chunk(&chunks[0], 800, stale).is_none());
        assert!(guard.arm_chunk(&chunks[0], 800, fresh).is_some());
        // Echo reference is the playing chunk only: words from a
        // later, unspoken chunk are the user, not echo.
        assert!(!guard.is_likely_self_echo("playing it now in the first tab", false));
    }

    #[test]
    fn echo_threshold_does_not_eat_short_commands_sharing_content_words() {
        // Two-thirds matched used to be enough: "close youtube tab"
        // (2 of 3 words in the feedback) was suppressed as echo and
        // the user's barge-in command vanished. Order matters too:
        // our words rearranged are a new command, not our voice
        // coming back.
        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Brief);
        guard.begin_utterance("Opened YouTube in a tab", 800);
        assert!(!guard.is_likely_self_echo("close youtube tab", false));
        assert!(!guard.is_likely_self_echo("youtube opened", false));
        assert!(!guard.is_likely_self_echo("tab youtube", false));
        // One recognizer error in four words is still our tail.
        assert!(guard.is_likely_self_echo("opened youtube in tab", false));
        assert!(guard.is_likely_self_echo("opened youtube in cab", false));
        // An early recognizer error does not unmatch the tail.
        assert!(guard.is_likely_self_echo("cab youtube in a tab", false));
        // Two errors in four is the user talking over us.
        assert!(!guard.is_likely_self_echo("close youtube in spotify", false));
    }

    #[test]
    fn repeated_command_words_are_not_echo_and_long_replies_plan_bounded() {
        // One spoken "tab" cannot explain a heard "tab tab": the
        // repeat is the user, and barge-in must hear it.
        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Brief);
        guard.begin_utterance("Opened the tab", 800);
        assert!(guard.is_likely_self_echo("opened the tab", false));
        assert!(!guard.is_likely_self_echo("tab tab", false));
        assert!(!guard.is_likely_self_echo("open open", false));

        // Planning a huge reply yields the same chunks as planning
        // its speakable prefix: past-cap text is never chunked.
        let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Conversational);
        let head = "Opened YouTube and found the video you asked for. ".repeat(6);
        let huge = format!("{head}{}", "More detail follows here. ".repeat(4_000));
        assert_eq!(guard.plan_chunks(&huge), guard.plan_chunks(&head));
        // Whitespace runs cannot starve the bounded prefix.
        let spaced = format!("Opened{}YouTube and found it", " ".repeat(50_000));
        assert_eq!(
            guard.plan_chunks(&spaced),
            guard.plan_chunks("Opened YouTube and found it")
        );
    }
}
