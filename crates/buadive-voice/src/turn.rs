//! Smart-Turn-pattern endpointing (hybrid wave 8).
//!
//! Pipecat's Smart Turn v3 (BSD-2-Clause, 8 MB int8 ONNX, Whisper-tiny
//! encoder + linear head) sits *behind* a VAD: when the VAD reports
//! silence, the turn model judges from the audio whether the speaker
//! actually sounds finished; "not complete" means the pause was
//! mid-thought and capture continues, with the configured silence as a
//! hard ceiling. The model itself is deferred (see
//! `docs/research/hybrid-wave8-voice.md`): it needs a Whisper mel
//! frontend this crate does not have and a new hashed artifact in the
//! voice pack, neither verifiable on the owner's machine from here.
//!
//! What is implemented is the pattern, judged from the partial
//! transcript the recognizer already produced — no new dependency, no
//! model, no audio re-read:
//!
//! - Clearly complete (terminal punctuation, a control phrase, an
//!   app command): endpoint after a short quiet window instead of the
//!   full configured silence. The final decode still runs, so the
//!   tail is recovered exactly as at a full-silence endpoint.
//! - Clearly incomplete (trailing conjunction/preposition/article,
//!   an object-less verb lead-in, an open quote, a trailing comma):
//!   the VAD's endpoint is held for a bounded extension so a thinking
//!   pause does not split "open youtube and … search for …" into two
//!   utterances. The extension is capped, so a speaker who simply
//!   stopped mid-phrase still endpoints.
//! - Anything else: the configured silence, unchanged. Unknown text
//!   must never move the endpoint in either direction — that is the
//!   no-regression invariant the tests pin.

use buadive_core::SteerSignal;

/// Quiet frames (32 ms each) a clearly-complete turn needs before it
/// endpoints: 9 × 32 ms = 288 ms, against the 450 ms default silence.
/// Shorter than this and a breath between two clauses of one command
/// ("open chrome. [breath] Search cats") splits the utterance; the
/// decoder-tail gate in capture additionally holds the short endpoint
/// until a decode includes the speech tail.
pub const COMPLETE_QUIET_FRAMES: usize = 9;

/// Extra quiet frames a clearly-incomplete turn may hold past the
/// configured silence: 16 × 32 ms = 512 ms, and never more than the
/// configured silence itself, so the total endpoint wait is at most
/// twice what the user configured.
const INCOMPLETE_EXTRA_FRAMES: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnAssessment {
    Complete,
    Incomplete,
    Unknown,
}

/// Judge whether the partial transcript sounds like a finished turn.
///
/// Deliberately conservative in both directions: only signals that
/// cannot plausibly continue shorten the endpoint, and only signals
/// that cannot plausibly be finished extend it.
pub fn assess_turn(text: &str) -> TurnAssessment {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return TurnAssessment::Unknown;
    }
    // Structural signals first: they are allocation-free and decide
    // most turns. The control/app-command classification below is
    // the expensive half (whole-utterance tables) and only runs
    // when structure cannot decide, or when a control phrase could
    // override a trailing-punctuation hold ("stop," / "wait...").
    // An open quote/bracket is unfinished however it ends: the user
    // is dictating something whose closing half has not arrived.
    if has_unbalanced_opener(trimmed) {
        return TurnAssessment::Incomplete;
    }
    // Closing quotes/brackets after the terminal mark belong to the
    // finished sentence: "\"open youtube.\"" and "(open youtube.)"
    // end at the period, not at the closer.
    let core = trimmed.trim_end_matches(['"', '\'', '”', '’', ')', ']', '}']);
    let Some(last) = core.chars().last() else {
        return TurnAssessment::Unknown;
    };
    // An ASCII ellipsis is a trailing-off, not a sentence end: the
    // single '.' check below read "open youtube..." as complete and
    // sealed the turn early, splitting the thought it was holding.
    if core.ends_with("..") || matches!(last, ',' | ';' | ':' | '…' | '-' | '—') {
        return if is_control_or_app_command(trimmed) {
            TurnAssessment::Complete
        } else {
            TurnAssessment::Incomplete
        };
    }
    if matches!(last, '.' | '!' | '?' | '।' | '॥') && !ends_with_abbreviation(core) {
        return TurnAssessment::Complete;
    }
    // Dangling tail: normalize only the last word, not the whole
    // hypothesis (this runs per quiet frame while the pause lasts).
    let tail_raw = core.rsplit(char::is_whitespace).next().unwrap_or(core);
    let tail = buadive_core::hindi::normalize(tail_raw);
    if dangling_tail(tail.trim()) {
        return TurnAssessment::Incomplete;
    }
    // Lead-ins are whole-utterance forms of at most four words.
    let mut words = core.split_whitespace();
    if words.by_ref().take(5).count() <= 4 {
        let norm = buadive_core::hindi::normalize(core);
        let norm_words: Vec<&str> = norm.split_whitespace().collect();
        if dangling_lead_in(&norm_words) {
            return TurnAssessment::Incomplete;
        }
    }
    // Control phrases already dispatched on the partial (stop/hold)
    // and whole-utterance app commands ("hide the notch") are
    // finished by construction: nothing the user adds after a pause
    // belongs to the same control act, and sealing early frees the
    // next utterance's onset.
    if is_control_or_app_command(trimmed) {
        return TurnAssessment::Complete;
    }
    TurnAssessment::Unknown
}

fn is_control_or_app_command(trimmed: &str) -> bool {
    // Stop/hold phrases are short whole utterances, or a short
    // final clause ("open youtube, stop"). A long turn with no
    // short tail clause cannot classify as either, and running
    // the full signal classifier on it every quiet frame was the
    // dominant endpoint cost. App commands chain a few phrases;
    // past sixteen words the normal silence applies either way.
    let words = trimmed.split_whitespace().count();
    let tail_clause_words = trimmed
        .rsplit(['.', ',', ';'])
        .next()
        .map(|tail| tail.split_whitespace().count())
        .unwrap_or(words);
    let control = (words <= 8 || tail_clause_words <= 4)
        && matches!(
            crate::steerer::classify_speech_signal(trimmed),
            SteerSignal::Stop | SteerSignal::Hold
        );
    control || (words <= 16 && buadive_core::app_command::parse(trimmed).is_some())
}

/// Quiet frames required before this turn endpoints, given the
/// configured VAD silence limit in frames.
pub fn required_quiet_frames(text: &str, silence_limit: usize) -> usize {
    match assess_turn(text) {
        TurnAssessment::Complete => COMPLETE_QUIET_FRAMES.min(silence_limit),
        TurnAssessment::Incomplete => silence_limit + INCOMPLETE_EXTRA_FRAMES.min(silence_limit),
        TurnAssessment::Unknown => silence_limit,
    }
}

/// Last word cannot end a turn: conjunctions, prepositions, articles,
/// auxiliaries and modals (English), conjunctions/postpositions
/// (Hindi roman + Devanagari — Hindi is verb-final, so a complete
/// Hindi command ends in its verb, never in "ko/mein/aur"), and
/// thinking fillers. Content words are never listed here: a turn
/// ending in one is Unknown and keeps the configured silence.
fn dangling_tail(word: &str) -> bool {
    matches!(
        word,
        // English function words.
        "and" | "or" | "but" | "so" | "because" | "if" | "when" | "while" | "then"
            | "to" | "for" | "with" | "without" | "in" | "on" | "at" | "of" | "from"
            | "into" | "onto" | "over" | "under" | "about" | "the" | "a" | "an"
            | "this" | "that" | "these" | "those" | "my" | "your" | "his" | "her"
            | "is" | "are" | "was" | "were" | "be" | "been" | "will" | "would"
            | "can" | "could" | "should" | "shall" | "may" | "might" | "do" | "does"
            | "did" | "have" | "has" | "had" | "uh" | "um" | "erm" | "like"
            // Hindi (roman): conjunctions, postpositions, auxiliaries.
            | "aur" | "ya" | "lekin" | "magar" | "kyunki" | "agar" | "jab" | "phir"
            | "ko" | "mein" | "me" | "par" | "pe" | "se" | "ke" | "ka" | "ki"
            | "liye" | "saath" | "bina" | "matlab" | "wala" | "wali" | "wale"
            // Hindi (Devanagari), same classes.
            | "और" | "या" | "लेकिन" | "मगर" | "क्योंकि" | "अगर" | "जब" | "फिर"
            | "को" | "में" | "पर" | "पे" | "से" | "के" | "का" | "की" | "लिए"
            | "साथ" | "बिना" | "मतलब" | "वाला" | "वाली" | "वाले"
    )
}

/// Whole-utterance lead-ins that name an action but not its object
/// ("open", "can you open", "search for" is caught by the tail rule).
/// Only when the lead-in is *all* the user has said: "open chrome"
/// ends in a content word and stays Unknown.
fn dangling_lead_in(words: &[&str]) -> bool {
    let joined = words.join(" ");
    matches!(
        joined.as_str(),
        "open"
            | "launch"
            | "start"
            | "close"
            | "search"
            | "type"
            | "write"
            | "click"
            | "play"
            | "show"
            | "find"
            | "go"
            | "scroll"
            | "switch"
            | "can you"
            | "could you"
            | "would you"
            | "will you"
            | "please"
            | "can you open"
            | "could you open"
            | "can you search"
            | "could you search"
            | "i want"
            | "i want to"
            | "i need"
            | "i need to"
            | "mujhe"
            | "मुझे"
    )
}

fn has_unbalanced_opener(text: &str) -> bool {
    let count = |open: char, close: char| {
        text.chars().filter(|&c| c == open).count() > text.chars().filter(|&c| c == close).count()
    };
    count('(', ')') || count('[', ']') || count('{', '}')
        // Straight double quotes pair up; an odd count is an open quote.
        || text.chars().filter(|&c| c == '"').count() % 2 == 1
}

/// "e.g." / "Mr." style endings: a single letter or a known title
/// before the final dot is an abbreviation, not a sentence end, so it
/// must not shorten the endpoint. It also must not extend it — the
/// turn falls through to Unknown.
fn ends_with_abbreviation(text: &str) -> bool {
    let Some(stem) = text.strip_suffix('.') else {
        return false;
    };
    let last_word = stem
        .rsplit(|c: char| c.is_whitespace())
        .next()
        .unwrap_or(stem);
    last_word.chars().count() == 1
        || matches!(
            last_word.to_ascii_lowercase().as_str(),
            "mr" | "mrs" | "ms" | "dr" | "st" | "vs" | "etc" | "e.g" | "i.e"
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_turns_endpoint_before_the_full_silence() {
        // Default silence 450 ms = 14 frames; a finished turn seals
        // at 9 frames (288 ms).
        for text in [
            "Open YouTube.",
            "search for rust tutorials?",
            "Stop",
            "wait",
            "hide the notch",
            "chrome kholo।",
        ] {
            assert_eq!(assess_turn(text), TurnAssessment::Complete, "{text}");
            assert_eq!(required_quiet_frames(text, 14), 9, "{text}");
        }
        // A user who configured a shorter silence keeps it: the
        // short endpoint never *lengthens* their setting.
        assert_eq!(required_quiet_frames("Open YouTube.", 12), 9);
        assert_eq!(required_quiet_frames("Open YouTube.", 8), 8);
    }

    #[test]
    fn incomplete_turns_hold_the_endpoint_for_a_thinking_pause() {
        for text in [
            "open youtube and",
            "search for",
            "can you open",
            "open",
            "type the message in",
            "chrome kholo aur",
            "youtube par",
            "क्रोम खोलो और",
            "open youtube,",
            "write \"hello",
            "uh",
        ] {
            assert_eq!(assess_turn(text), TurnAssessment::Incomplete, "{text}");
            assert_eq!(required_quiet_frames(text, 14), 28, "{text}");
        }
        // The hold is bounded by the configured silence itself: at
        // most twice the wait, however the user configured it.
        assert_eq!(required_quiet_frames("open youtube and", 34), 50);
        assert_eq!(required_quiet_frames("open youtube and", 12), 24);
    }

    #[test]
    fn unknown_turns_keep_the_configured_silence_exactly() {
        // The no-regression invariant: ordinary commands without
        // terminal punctuation, content-word endings, abbreviations
        // and empty partials move the endpoint in neither direction.
        for text in [
            "open youtube",
            "search for rust tutorials",
            "scroll down",
            "youtube kholo",
            "क्रोम खोलो",
            "ask Mr.",
            "use e.g.",
            "",
            "   ",
        ] {
            assert_eq!(assess_turn(text), TurnAssessment::Unknown, "{text:?}");
            assert_eq!(required_quiet_frames(text, 14), 14, "{text:?}");
            assert_eq!(required_quiet_frames(text, 34), 34, "{text:?}");
        }
    }

    #[test]
    fn ellipsis_trails_off_and_closers_do_not_hide_the_terminal_mark() {
        // ASCII "..." is the recognizer's trailing-off: it must hold
        // like "…", never seal early as a sentence-final period.
        for text in ["open youtube...", "open youtube..", "search for cats..."] {
            assert_eq!(assess_turn(text), TurnAssessment::Incomplete, "{text}");
        }
        // A shouted control with trailing punctuation is still the
        // control, finished by construction.
        for text in ["stop,", "wait...", "ruko,"] {
            assert_eq!(assess_turn(text), TurnAssessment::Complete, "{text}");
        }
        // Closing quote/bracket after the period: the sentence ended.
        for text in ["\"open youtube.\"", "(open youtube.)", "search cats?'"] {
            assert_eq!(assess_turn(text), TurnAssessment::Complete, "{text}");
        }
        // An open quote still holds, closers notwithstanding.
        assert_eq!(
            assess_turn("write \"hello."),
            TurnAssessment::Incomplete
        );
    }

    #[test]
    fn a_resumed_turn_rejudges_from_its_new_tail() {
        // The assessment is a pure function of the current partial:
        // speech resuming inside the hold replaces the dangling tail
        // and the next pause endpoints normally.
        assert_eq!(assess_turn("open youtube and"), TurnAssessment::Incomplete);
        assert_eq!(
            assess_turn("open youtube and search for cats"),
            TurnAssessment::Unknown
        );
        assert_eq!(
            assess_turn("open youtube and search for cats."),
            TurnAssessment::Complete
        );
    }
}
