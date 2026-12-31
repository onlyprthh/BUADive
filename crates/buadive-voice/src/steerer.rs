use buadive_core::SteerSignal;
use std::sync::atomic::{AtomicU64, Ordering};

pub fn next_session() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Incremental ~3-word mid-flight steerer shared by BOTH local streaming voice and live notch text input.
///
/// Example:
/// - User speaks `"open youtube and"` (3 words) -> immediately fires `SteerDecision::StartOrSteer`
///   so the agent starts opening YouTube while the user is still talking!
/// - User continues `"... go to mrbeast"` (6 words) -> fires `SteerDecision::StartOrSteer`
///   with `delta = "go to mrbeast"`, `full = "open youtube and go to mrbeast"`.
/// - On VAD silence / Enter -> fires `SteerDecision::Finalize` with the complete utterance.
#[derive(Debug, Clone)]
pub struct IncrementalWordSteerer {
    stride: usize,
    last_steered_words: Vec<String>,
    prev_hypothesis_words: Vec<String>,
    stable_prefix_words: Vec<String>,
    has_started: bool,
    revision: u64,
    prepared_emitted: bool,
    /// A reversible local head ("open youtube") was dispatched speculatively at
    /// 2 stable words; the provider stride boundary is unchanged, so the next
    /// provider partial still lands on the next stride multiple.
    speculative_local_emitted: bool,
    /// Correction prefix already signalled (Hold) for this utterance; the
    /// payload that follows steers normally instead of re-signalling.
    correction_signalled: bool,
    /// Word index just past the last signalled correction marker, so a
    /// second correction later in the same utterance ("... no wait,
    /// firefox") signals Hold again instead of steering silently.
    last_correction_end: usize,
    /// Stop already signalled for this utterance: repeats (decoder
    /// re-emitting "stop", capture re-calling) must not dispatch a
    /// second cancellation or bump the revision again.
    stop_signalled: bool,
    /// Hypothesis that just produced a speculative-local or correction signal.
    /// Capture loops re-call with the identical text to drain stride bursts;
    /// that re-call is not a second decoder agreement and must not release
    /// the trailing token or fire the provider stride early.
    signalled_hypothesis: Vec<String>,
    /// State before the last EmitPartial, so capture can roll back a
    /// slice it rejects instead of resetting the whole utterance
    /// (which also cleared stop/correction/prepared/stable state).
    emitted_snapshot: Option<(Vec<String>, bool, bool)>,
}

/// Complete final utterance result carrying the strictly monotonic revision allocated
/// *before* the steerer resets for the next utterance (D4.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalizedSpeech {
    pub full: String,
    pub delta: Option<String>,
    pub word_count: usize,
    pub is_initial: bool,
    pub revision: u64,
    /// False when final transcript matches the last emitted partial verbatim; callers
    /// still emit an explicit `UtteranceEnd` event without scheduling duplicate work.
    pub text_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SteerDecision {
    None,
    /// Filler speech detected ("Uh, can you...") -> prepare readiness & screen concurrently with 0 LLM turns.
    PrepareSession {
        raw: String,
    },
    /// User said "Wait" / "Hold on" / "Actually..." -> pause pending actions while resolving intent.
    Hold {
        raw: String,
    },
    /// Immediate local cancellation ("Stop" / "Cancel" / "Abort").
    Stop {
        raw: String,
    },
    /// Fired every `stride` (~3) new words while speaking/typing, or earlier on stable 2-word commands.
    EmitPartial {
        full: String,
        delta: String,
        word_count: usize,
        is_initial: bool,
    },
    /// Fired on VAD silence or Enter
    Finalize {
        full: String,
        delta: Option<String>,
        word_count: usize,
        is_initial: bool,
    },
}

impl IncrementalWordSteerer {
    pub fn new(stride: usize) -> Self {
        Self {
            stride: stride.max(1),
            last_steered_words: Vec::new(),
            prev_hypothesis_words: Vec::new(),
            stable_prefix_words: Vec::new(),
            has_started: false,
            revision: 0,
            prepared_emitted: false,
            speculative_local_emitted: false,
            correction_signalled: false,
            last_correction_end: 0,
            stop_signalled: false,
            signalled_hypothesis: Vec::new(),
            emitted_snapshot: None,
        }
    }

    pub fn reset(&mut self) {
        self.last_steered_words.clear();
        self.prev_hypothesis_words.clear();
        self.stable_prefix_words.clear();
        self.has_started = false;
        self.revision = 0;
        self.prepared_emitted = false;
        self.speculative_local_emitted = false;
        self.correction_signalled = false;
        self.last_correction_end = 0;
        self.stop_signalled = false;
        self.signalled_hypothesis.clear();
        self.emitted_snapshot = None;
    }

    /// Undo the last EmitPartial's steering state after capture
    /// rejected the slice. Revision stays monotonic (a gap is fine),
    /// and stop/correction/prepared/stable-prefix state survives, so
    /// the agreement repeat or the next longer hypothesis re-emits
    /// from the same utterance instead of a reset one.
    pub fn rollback_emitted(&mut self) {
        if let Some((words, started, speculative)) = self.emitted_snapshot.take() {
            self.last_steered_words = words;
            self.has_started = started;
            self.speculative_local_emitted = speculative;
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn has_started(&self) -> bool {
        self.has_started
    }

    /// Stable normalized prefix shared across successive hypotheses of this utterance.
    pub fn stable_prefix(&self) -> String {
        self.stable_prefix_words.join(" ")
    }

    /// Active provisional tail following `stable_prefix`.
    pub fn provisional_tail(&self) -> String {
        if self.last_steered_words.len() <= self.stable_prefix_words.len() {
            return String::new();
        }
        self.last_steered_words[self.stable_prefix_words.len()..].join(" ")
    }

    /// Adaptive Dive 2 steering policy (DIVE2.md §Voice):
    /// - "Stop" -> immediate Stop without waiting for word count
    /// - Correction prefix ("Actually...", "No, I said...") -> Hold revision
    ///   signal immediately, once; the payload steers on the next partial/final
    /// - "Wait" -> Hold pending action (once per utterance)
    /// - "Uh, can you..." -> PrepareSession once per utterance (0 planning turns!)
    /// - Speculative local: a reversible router head ("open youtube",
    ///   "scroll down", "switch to github") dispatches as DirectLocal as soon
    ///   as its 2 words are stable (word boundary, a following token closing
    ///   the head, or two successive hypotheses agreeing on it) -- including
    ///   mid-sentence, e.g. "open youtube and". The provider stride is
    ///   unchanged: ordinary speech still steers every `stride` (~3) words.
    pub fn on_partial_adaptive(&mut self, raw_text: &str, require_word_boundary: bool) -> (SteerDecision, SteerSignal) {
        let trimmed = raw_text.trim();
        if trimmed.is_empty() {
            return (SteerDecision::None, SteerSignal::Speech);
        }
        let words: Vec<String> = trimmed.split_whitespace().map(|s| s.to_string()).collect();
        // Capture drains stride bursts by re-calling with the identical text.
        // After a speculative-local / correction signal that re-call carries no
        // new decoder evidence, so it must not count as double-agreement.
        if !self.signalled_hypothesis.is_empty()
            && normalized_tokens_eq(&words, &self.signalled_hypothesis)
        {
            self.signalled_hypothesis.clear();
            // A correction's payload is already in this hypothesis: a
            // repeat is decoder agreement on it, so fall through and let
            // the payload steer now instead of at final silence. (No
            // caller drain-re-calls after a Hold; capture breaks on it.)
            // A speculative head already dispatched, so its repeat stays
            // suppressed below.
            if !self.correction_signalled {
                return (SteerDecision::None, SteerSignal::Speech);
            }
        }
        let has_boundary = has_word_boundary(raw_text);
        // Words closed by a boundary or by a following token's onset; the
        // trailing token itself may still be a subword stem.
        let closed_len = if has_boundary {
            words.len()
        } else {
            words.len().saturating_sub(1)
        };
        let agreed_len = common_normalized_prefix_len(&self.prev_hypothesis_words, &words);

        let signal = classify_speech_signal(trimmed);
        if signal == SteerSignal::Stop {
            if self.stop_signalled {
                return (SteerDecision::None, SteerSignal::Stop);
            }
            self.stop_signalled = true;
            self.revision += 1;
            return (SteerDecision::Stop { raw: trimmed.to_string() }, SteerSignal::Stop);
        }

        // Pure backchannel while a task runs ("hmm", "theek hai",
        // "हाँ") is acknowledged, never steered: no planning turn,
        // no ack event, and it must not consume the stride. A clause
        // growing out of it ("hmm, open chrome") is not backchannel
        // and steers normally.
        if !self.has_started
            && !self.correction_signalled
            && crate::audience::backchannel(trimmed)
        {
            self.prev_hypothesis_words = words.clone();
            return (SteerDecision::None, SteerSignal::PrepareSession);
        }

        // A stop/discard clause at the end of the same breath
        // ("search cats. Stop.", "open chrome. Never mind.") has
        // emergency priority over the instruction before it, even
        // when the decoder delivers both in one burst.
        if tail_stop(trimmed) || tail_discard(trimmed) {
            if self.stop_signalled {
                return (SteerDecision::None, SteerSignal::Stop);
            }
            self.stop_signalled = true;
            self.revision += 1;
            return (SteerDecision::Stop { raw: trimmed.to_string() }, SteerSignal::Stop);
        }

        // Correction revision signal first, payload later: pause pending work
        // the moment the prefix is stable instead of holding the whole
        // correction until final silence. SteerSignal::Hold is the existing
        // CorrectionOrHold-priority signal, so no new type is needed; the
        // payload follows as the next revision via stride/finalize.
        if !self.correction_signalled {
            if let Some(prefix_len) = correction_prefix_len(&words) {
                if closed_len >= prefix_len || agreed_len >= prefix_len {
                    self.correction_signalled = true;
                    self.last_correction_end = prefix_len;
                    self.signalled_hypothesis = words.clone();
                    self.prev_hypothesis_words = words.clone();
                    self.stable_prefix_words = words[..agreed_len.max(prefix_len).min(words.len())].to_vec();
                    self.revision += 1;
                    return (
                        SteerDecision::Hold { raw: trimmed.to_string() },
                        SteerSignal::Hold,
                    );
                }
            }
        }

        // A second correction later in the same utterance: the marker sits
        // past the first correction, so the opening check above cannot see
        // it. Signal Hold once per marker, payload steers after it. Only
        // once the first payload has actually steered: before that, a
        // marker like "dusra wala" is the first correction's payload
        // itself, not a second correction.
        if self.correction_signalled && self.has_started {
            if let Some(marker_end) =
                tail_correction_end(&words, self.last_correction_end.max(1))
            {
                if closed_len >= marker_end || agreed_len >= marker_end {
                    self.last_correction_end = marker_end;
                    self.signalled_hypothesis = words.clone();
                    self.prev_hypothesis_words = words.clone();
                    self.revision += 1;
                    return (
                        SteerDecision::Hold { raw: trimmed.to_string() },
                        SteerSignal::Hold,
                    );
                }
            }
        }

        // A hold clause at the end of the same breath ("open
        // chrome. Wait.") pauses pending work once per marker; the
        // clause before it stays in the hypothesis and steers with
        // whatever follows the hold instead of being dropped.
        if tail_hold(trimmed) && self.last_correction_end < words.len() {
            self.correction_signalled = true;
            self.last_correction_end = words.len();
            self.signalled_hypothesis = words.clone();
            self.prev_hypothesis_words = words.clone();
            self.revision += 1;
            return (
                SteerDecision::Hold { raw: trimmed.to_string() },
                SteerSignal::Hold,
            );
        }

        match signal {
            SteerSignal::Hold => {
                if self.correction_signalled {
                    // Already signalled; let any payload steer normally.
                } else {
                    self.correction_signalled = true;
                    self.last_correction_end = words.len();
                    self.signalled_hypothesis = words.clone();
                    self.prev_hypothesis_words = words.clone();
                    self.revision += 1;
                    return (SteerDecision::Hold { raw: trimmed.to_string() }, SteerSignal::Hold);
                }
            }
            SteerSignal::PrepareSession => {
                if !self.prepared_emitted && !self.has_started {
                    self.prepared_emitted = true;
                    return (
                        SteerDecision::PrepareSession { raw: trimmed.to_string() },
                        SteerSignal::PrepareSession,
                    );
                }
                return (SteerDecision::None, SteerSignal::PrepareSession);
            }
            _ => {}
        }

        // Speculative reversible-local dispatch at 2 stable words. Only at
        // command onset (nothing steered yet, no correction in flight): a
        // negated/filler-led clause never matches because the verb must lead.
        if !self.has_started && !self.correction_signalled {
            if let Some(head_len) = speculative_local_head_len(&words) {
                if closed_len >= head_len || agreed_len >= head_len {
                    let head = words[..head_len].to_vec();
                    self.prev_hypothesis_words = words.clone();
                    self.stable_prefix_words = head.clone();
                    self.last_steered_words = head.clone();
                    self.has_started = true;
                    self.speculative_local_emitted = true;
                    self.signalled_hypothesis = words.clone();
                    self.revision += 1;
                    let full = head.join(" ");
                    return (
                        SteerDecision::EmitPartial {
                            full: full.clone(),
                            delta: full,
                            word_count: head_len,
                            is_initial: true,
                        },
                        SteerSignal::DirectLocal,
                    );
                }
            }
        }

        // Translated complete 2-word local commands ("Открой калькулятор.")
        // classify as DirectLocal without matching the English head table.
        if signal == SteerSignal::DirectLocal
            && !self.has_started
            && words.len() >= 2
            && words.len() < self.stride
            && (has_boundary || agreed_len >= words.len())
        {
            self.prev_hypothesis_words = words.clone();
            self.stable_prefix_words = words.clone();
            self.last_steered_words = words.clone();
            self.has_started = true;
            self.speculative_local_emitted = true;
            self.signalled_hypothesis = words.clone();
            self.revision += 1;
            let full = words.join(" ");
            return (
                SteerDecision::EmitPartial {
                    full: full.clone(),
                    delta: full,
                    word_count: words.len(),
                    is_initial: true,
                },
                SteerSignal::DirectLocal,
            );
        }

        let decision = self.on_partial(raw_text, require_word_boundary);
        if matches!(decision, SteerDecision::EmitPartial { .. }) {
            self.revision += 1;
        }
        // A divergence revision that lands exactly on a reversible head
        // ("open youtube" -> "open spotify") is still a local dispatch.
        let signal = match &decision {
            SteerDecision::EmitPartial { full, word_count, .. }
                if speculative_local_head_len(
                    &full.split_whitespace().map(|s| s.to_string()).collect::<Vec<_>>(),
                ) == Some(*word_count) =>
            {
                SteerSignal::DirectLocal
            }
            _ => signal,
        };
        (decision, signal)
    }

    /// Feed a live streaming partial transcript or live text-box buffer (with `trailing_space` true when
    /// a word boundary was just completed, or `is_voice = true` for STT output).
    pub fn on_partial(&mut self, raw_text: &str, require_word_boundary: bool) -> SteerDecision {
        let trimmed = raw_text.trim();
        if trimmed.is_empty() {
            return SteerDecision::None;
        }
        // "Don't do the ..." or "Okay okay scratch this ..." can refer to a paused task.
        // Strip leading conversational filler before checking control phrases so a partial
        // never spawns a zombie discard fragment onto the task stack.
        let lower = trimmed.to_ascii_lowercase().replace('’', "'");
        let lower = buadive_core::to_english(&lower).unwrap_or(lower);
        let mut command = lower.as_str();
        loop {
            let before = command;
            for filler in [
                "please", "okay", "ok", "alright", "oh", "well", "uh", "um", "so", "no", "bro",
            ] {
                if let Some(rest) = command.strip_prefix(filler) {
                    if rest.starts_with([' ', ',']) {
                        command = rest.trim_start_matches([' ', ',']);
                    }
                }
            }
            if command == before {
                break;
            }
        }
        // Hold mid-sentence conversational correction/complaint partials ("No, I said...",
        // "No, I told you...", "No, this is...", "No, not...", "No way...") until the
        // correction has been signalled (adaptive Hold) -- after that the payload
        // steers at the normal stride instead of waiting for final silence, and
        // one spoken correction still never fires 5-7 wasted cloud turns.
        if !self.correction_signalled && [
            "no, i said",
            "no i said",
            "no, i told",
            "no i told",
            "no, this is",
            "no this is",
            "no, that's",
            "no that's",
            "no, not ",
            "no not ",
            "no way",
            "no, switch ",
            "no switch ",
        ]
        .iter()
        .any(|p| lower.starts_with(p))
        {
            return SteerDecision::None;
        }
        if !self.has_started
            && !self.correction_signalled
            && [
                "scratch ",
                "cancel ",
                "forget ",
                "drop ",
                "skip ",
                "don't ",
                "do not ",
                "never mind",
                "nevermind",
                "stop ",
            ]
            .iter()
            .any(|p| command.starts_with(p))
        {
            return SteerDecision::None;
        }
        // "Hide the notch" is for the app, not the agent. Wait until it is clear which one is meant.
        if !self.has_started && buadive_core::app_command::may_become(trimmed) {
            return SteerDecision::None;
        }
        let all_words: Vec<String> = trimmed.split_whitespace().map(|s| s.to_string()).collect();

        // Update longest common stable prefix across successive raw hypotheses.
        let agreed_len = common_normalized_prefix_len(&self.prev_hypothesis_words, &all_words);
        self.stable_prefix_words = all_words[..agreed_len].to_vec();
        let trailing_agreed = agreed_len == all_words.len() && !self.prev_hypothesis_words.is_empty();
        self.prev_hypothesis_words = all_words.clone();

        // Exclude the trailing potentially-incomplete token when typing without trailing space
        // OR when streaming subword ASR partials (e.g. "Open Google Do" -> wait until "Docs" completes!).
        // Release it on stable-prefix agreement: when the previous hypothesis
        // already contained this exact token sequence as its prefix (verbatim
        // repeat, or a longer hypothesis the decoder shortened back to), the
        // trailing token is agreed-stable even without a boundary -- in typing
        // mode too. A genuinely new trailing token is never released this way.
        let has_boundary = has_word_boundary(raw_text);
        let hold_trailing = !has_boundary && !trailing_agreed;
        let complete_words: &[String] = if hold_trailing {
            if all_words.len() <= 1 {
                return SteerDecision::None;
            }
            &all_words[..all_words.len() - 1]
        } else {
            &all_words
        };

        let prev_len = self.last_steered_words.len();

        // D4.1 §1: Compare normalized tokens BEFORE the stride check!
        // Any equal-length target replacement ("Go to X." -> "Go to Excalidraw."),
        // changed qualifier/negation, or shortened hypothesis emits a revision IMMEDIATELY!
        if self.has_started && !complete_words.is_empty() {
            let lcp = common_normalized_prefix_len(&self.last_steered_words, complete_words);
            let diverged = lcp < prev_len;
            let exact_same = lcp == prev_len && complete_words.len() == prev_len;
            if exact_same {
                return SteerDecision::None;
            }
            if diverged {
                let delta = complete_words[lcp..].join(" ");
                let full = complete_words.join(" ");
                let wc = complete_words.len();
                self.emitted_snapshot = Some((
                    self.last_steered_words.clone(),
                    self.has_started,
                    self.speculative_local_emitted,
                ));
                self.last_steered_words = complete_words.to_vec();
                return SteerDecision::EmitPartial {
                    full,
                    delta,
                    word_count: wc,
                    is_initial: false,
                };
            }
        }

        // After a speculative local head the provider stride stays anchored
        // to utterance multiples (3, 6, 9...): the head did not consume a
        // provider turn, and a hypothesis jump coalesces to the largest
        // stride multiple it has reached instead of replaying stale turns.
        let mut stride_target = if self.speculative_local_emitted && prev_len < self.stride {
            (complete_words.len() / self.stride) * self.stride
        } else {
            prev_len + self.stride
        };
        if prev_len == 0 {
            // Lead words are not payload: counting them toward the
            // stride cut steerable hypotheses to a meaningless head
            // ("arre matlab youtube", "hey dive youtube", "uh can
            // you") that capture rejected and reset, and agreement
            // repeats re-cut the same head forever. The first emit
            // waits for two payload words past the lead.
            stride_target = stride_target.max(preparatory_lead_len(complete_words) + 2);
            if self.correction_signalled {
                // The first slice after a Hold must carry payload past
                // the marker: a marker-only slice ("no, i said") fails
                // the audience re-gate in capture, and every longer
                // hypothesis re-cut the same slice, so the correction
                // payload never steered until final silence.
                stride_target = stride_target.max(self.last_correction_end + 1);
            }
        }
        if complete_words.len() < stride_target.max(prev_len + 1) {
            return SteerDecision::None;
        }

        // Nemotron often releases 2–5 words at once. Keep the stride anchored
        // to the utterance, even when one decoder update crosses two boundaries.
        let mut stride_target = stride_target;
        let complete_words = if require_word_boundary {
            complete_words
        } else if !self.has_started && !has_actionable_starter(&complete_words[..stride_target]) {
            // Skip pure conversational filler ("Uh, can you") AND bare objectless verbs
            // ("Can you open", "Can you draw") so Turn 1 always fires with the first real target!
            if !has_actionable_starter(complete_words) {
                return SteerDecision::None;
            }
            complete_words
        } else {
            // A stride slice whose whole delta is conjunction/filler ("open
            // youtube" dispatched locally, next slice adds only "and") is a
            // wasted provider turn: advance to the next stride multiple the
            // hypothesis has already reached, or wait for more speech.
            while self.has_started
                && complete_words[prev_len..stride_target]
                    .iter()
                    .all(|w| is_delta_filler(w))
            {
                if stride_target >= complete_words.len() {
                    return SteerDecision::None;
                }
                stride_target = (stride_target + self.stride).min(complete_words.len());
            }
            &complete_words[..stride_target]
        };
        // Same guard for the un-sliced (typing / initial-filler) paths.
        if self.has_started
            && complete_words.len() > prev_len
            && complete_words[prev_len..].iter().all(|w| is_delta_filler(w))
        {
            return SteerDecision::None;
        }
        let delta_words = &complete_words[prev_len..];
        let delta = delta_words.join(" ");
        let full = complete_words.join(" ");
        let is_initial = !self.has_started;

        self.emitted_snapshot = Some((
            self.last_steered_words.clone(),
            self.has_started,
            self.speculative_local_emitted,
        ));
        self.last_steered_words = complete_words.to_vec();
        self.has_started = true;

        SteerDecision::EmitPartial {
            full,
            delta,
            word_count: complete_words.len(),
            is_initial,
        }
    }

    /// Allocates the strictly monotonic final revision BEFORE resetting the steerer (D4.1 §3).
    /// Always returns `Some(FinalizedSpeech)` for non-empty utterances — even when final text
    /// matches the last partial verbatim (`text_changed: false`) — so callers emit one explicit
    /// end-of-utterance event without scheduling duplicate actions.
    pub fn finalize_utterance(&mut self, raw_text: &str) -> Option<FinalizedSpeech> {
        let trimmed = raw_text.trim();
        if trimmed.is_empty() {
            self.reset();
            return None;
        }
        let words: Vec<String> = trimmed.split_whitespace().map(|s| s.to_string()).collect();
        let prev_len = self.last_steered_words.len();
        // A stop already signalled makes only a bare-stop final a
        // confirmation; a command after it in the same utterance
        // ("ruko chrome kholo") is new work and must finalize.
        let exact_match = (self.stop_signalled && stop_phrase(trimmed))
            || words == self.last_steered_words
            || (self.has_started && normalized_tokens_eq(&words, &self.last_steered_words))
            // "open youtube and" / "youtube kholo abhi" after the head (or
            // any partial) already steered: a trailing conjunction/filler
            // alone adds no instruction, so the final is an utterance-end
            // confirmation, not duplicate work.
            || (words.len() > prev_len
                && common_normalized_prefix_len(&self.last_steered_words, &words) == prev_len
                && words[prev_len..].iter().all(|w| is_delta_filler(w)));
        let final_rev = self.revision + 1;
        let is_initial = !self.has_started;
        let full = words.join(" ");
        let word_count = words.len();
        let delta = if exact_match {
            None
        } else if words.len() > prev_len
            && common_normalized_prefix_len(&self.last_steered_words, &words) == prev_len
        {
            Some(words[prev_len..].join(" "))
        } else {
            Some(full.clone())
        };
        self.reset();
        Some(FinalizedSpeech {
            full,
            delta,
            word_count,
            is_initial,
            revision: final_rev,
            text_changed: !exact_match,
        })
    }

    /// Finalize the utterance on VAD end-of-speech or Enter press.
    pub fn on_final(&mut self, raw_text: &str) -> SteerDecision {
        let Some(fin) = self.finalize_utterance(raw_text) else {
            return SteerDecision::None;
        };
        if !fin.text_changed {
            return SteerDecision::None;
        }
        SteerDecision::Finalize {
            full: fin.full,
            delta: fin.delta,
            word_count: fin.word_count,
            is_initial: fin.is_initial,
        }
    }
}

/// A trailing boundary closes the last word: whitespace or sentence
/// punctuation, including the Devanagari danda -- "यूट्यूब खोलो।" is
/// as finished as "open youtube." and must not wait for a repeat
/// hypothesis to release its trailing token.
fn has_word_boundary(raw: &str) -> bool {
    raw.ends_with(char::is_whitespace)
        || raw.ends_with(['.', '!', '?', ',', ';', ':', '।', '॥', '…', ')', ']', '”'])
}

fn is_norm_trim(c: char) -> bool {
    matches!(
        c,
        '.' | ',' | '!' | '?' | ';' | ':' | '"' | '“' | '”' | '‘' | '’' | '।' | '॥' | '…'
            | '(' | ')' | '[' | ']' | '{' | '}'
    )
}

/// One normalized token character: Devanagari and fullwidth digits /
/// letters fold to ASCII, so a script flip between hypotheses
/// ("workspace २" -> "workspace 2") is agreement, not divergence.
/// Hindi spelling variants share the overlap dedupe's identity:
/// the nukta is optional in ASR output ("ज़रा"/"जरा", precomposed
/// or not), anusvara/chandrabindu flip freely ("हैं"/"हैँ"), and
/// format controls inside a word carry no boundary at all.
fn norm_char(c: char) -> Option<char> {
    match c {
        '\u{00ad}' | '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{fe0e}' | '\u{fe0f}'
        | '\u{feff}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
        | '\u{093c}' => None,
        '\u{0958}' => Some('\u{0915}'),
        '\u{0959}' => Some('\u{0916}'),
        '\u{095a}' => Some('\u{0917}'),
        '\u{095b}' => Some('\u{091c}'),
        '\u{095c}' => Some('\u{0921}'),
        '\u{095d}' => Some('\u{0922}'),
        '\u{095e}' => Some('\u{092b}'),
        '\u{095f}' => Some('\u{092f}'),
        '\u{0901}' => Some('\u{0902}'),
        '०'..='९' => Some(char::from(b'0' + (c as u32 - '०' as u32) as u8)),
        '０'..='９' => Some(char::from(b'0' + (c as u32 - '０' as u32) as u8)),
        'Ａ'..='Ｚ' => Some(char::from(b'a' + (c as u32 - 'Ａ' as u32) as u8)),
        'ａ'..='ｚ' => Some(char::from(b'a' + (c as u32 - 'ａ' as u32) as u8)),
        _ => Some(c.to_ascii_lowercase()),
    }
}

fn norm_token(w: &str) -> String {
    // Apostrophes are dropped entirely: ASR writes "that's"/"thats" and
    // "don't"/"dont" interchangeably, and keeping them made the
    // correction pattern ["no", "thats"] unreachable and every such
    // variant a spurious divergence revision.
    w.trim()
        .trim_matches(is_norm_trim)
        .chars()
        .filter(|c| !matches!(c, '’' | '\''))
        .filter_map(norm_char)
        .collect()
}

/// Allocation-free `norm_token(a) == norm_token(b)`: this runs per token
/// pair on every partial, and the allocating form built two Strings each.
fn norm_token_eq(a: &str, b: &str) -> bool {
    fn norm_chars(w: &str) -> impl Iterator<Item = char> + '_ {
        w.trim()
            .trim_matches(is_norm_trim)
            .chars()
            .filter(|c| !matches!(c, '’' | '\''))
            .filter_map(norm_char)
    }
    norm_chars(a).eq(norm_chars(b))
}

fn common_normalized_prefix_len(a: &[String], b: &[String]) -> usize {
    a.iter()
        .zip(b.iter())
        .take_while(|(x, y)| norm_token_eq(x, y))
        .count()
}

/// Conjunctions / urging particles / polite fillers that carry no new
/// instruction on their own, in either language. Confirmations and
/// copulas are NOT filler: "theek hai" / "okay" answer a question and
/// "hai" completes one ("yeh kya hai"), so dropping them as a delta
/// silently eats the end of the utterance.
fn is_delta_filler(w: &str) -> bool {
    matches!(
        norm_token(w).as_str(),
        "and" | "then" | "please" | "now" | "aur" | "phir" | "na" | "abhi" | "bhai"
            | "yaar" | "और" | "फिर" | "ना" | "अभी" | "भाई" | "यार"
    )
}

fn normalized_tokens_eq(a: &[String], b: &[String]) -> bool {
    a.len() == b.len() && common_normalized_prefix_len(a, b) == a.len()
}

/// Initial partial starter check: in addition to skipping filler words, also waits 1 more word
/// if the ONLY non-filler token so far is a bare transitive verb with no target yet
/// (e.g. `"Can you open"` -> waits ~250ms for `"Can you open Paint"`!).
/// Clean one token for filler/actionable checks, keeping the
/// Devanagari block whole (vowel signs are not alphanumeric and
/// filtering on alphanumeric shreds Hindi words, so they never match
/// the Hindi filler / bare-verb tables). Same rule as audience.
fn clean_word(w: &str) -> String {
    w.chars()
        .filter(|c| {
            c.is_alphanumeric()
                || (matches!(c, '\u{0900}'..='\u{097F}') && !matches!(c, '\u{0964}' | '\u{0965}'))
        })
        .collect::<String>()
        .to_ascii_lowercase()
}

fn has_actionable_starter(words: &[String]) -> bool {
    // Only 0 / 1 / >=2 meaningful words matters, so stop at the second:
    // long partials no longer allocate a cleaned copy of every word.
    let mut meaningful: Vec<String> = Vec::with_capacity(2);
    for w in words {
        let clean = clean_word(w);
        if !clean.is_empty() && !is_filler_word(&clean) {
            meaningful.push(clean);
            if meaningful.len() == 2 {
                return true;
            }
        }
    }
    if meaningful.is_empty() {
        return false;
    }
    if meaningful.len() == 1
        && (buadive_core::russian::is_bare_verb(&meaningful[0])
            || buadive_core::arabic::is_bare_verb(&meaningful[0])
            || buadive_core::hindi::is_bare_verb(&meaningful[0])
            || buadive_core::romanian::is_bare_verb(&meaningful[0]))
    {
        return false;
    }
    if meaningful.len() == 1
        && matches!(
            meaningful[0].as_str(),
            "open"
                | "launch"
                | "start"
                | "close"
                | "draw"
                | "build"
                | "built"
                | "create"
                | "add"
                | "click"
                | "press"
                | "type"
                | "write"
                | "search"
                | "find"
                | "play"
                | "watch"
                | "highlight"
                | "annotate"
                | "scroll"
                | "drag"
                | "drop"
                | "copy"
                | "paste"
                | "send"
                | "text"
                | "message"
                | "see"
                | "cant"
                | "dont"
                | "first"
                | "sure"
                | "going"
                | "good"
                | "enough"
                | "easier"
                | "bro"
                | "app"
                | "then"
                | "which"
        )
    {
        return false;
    }
    true
}

pub fn has_actionable_text(raw: &str) -> bool {
    let words: Vec<String> = raw.split_whitespace().map(|s| s.to_string()).collect();
    has_actionable_content(&words)
}


/// Words before the payload that carry no instruction of their own:
/// conversational filler, the Hinglish preparatory lead, connective
/// frames ("can you", "i want you to"), and the wake name itself.
/// Correction markers (actually/no/wait/nahi) are payload here only
/// for stride counting; `correction_prefix_len` skips a narrower run
/// so it never consumes its own marker.
fn preparatory_lead_len(words: &[String]) -> usize {
    lead_run_len(words, true)
}

fn lead_run_len(words: &[String], include_actually: bool) -> usize {
    let norm: Vec<String> = words.iter().map(|w| norm_token(w)).collect();
    let mut i = 0;
    while i < norm.len() {
        let rest = &norm[i..];
        let phrase = [
            &["can", "you"][..],
            &["could", "you"][..],
            &["would", "you"][..],
            &["will", "you"][..],
            &["i", "want", "you", "to"][..],
            &["i", "need", "you", "to"][..],
            &["id", "like", "you", "to"][..],
            &["i", "would", "like", "you", "to"][..],
            &["one", "more", "thing"][..],
            &["go", "ahead", "and"][..],
            &["while", "that", "loads"][..],
            &["while", "it", "loads"][..],
            &["while", "thats", "loading"][..],
            &["while", "that", "is", "loading"][..],
            &["in", "the", "meantime"][..],
            &["after", "that"][..],
            &["before", "that"][..],
            &["once", "thats", "done"][..],
            &["once", "done"][..],
            &["when", "done"][..],
            &["uske", "baad"][..],
            &["iske", "baad"][..],
            &["tab", "tak"][..],
            &["उसके", "बाद"][..],
            &["इसके", "बाद"][..],
            &["theek", "hai"][..],
            &["thik", "hai"][..],
            &["sahi", "hai"][..],
            &["ठीक", "है"][..],
            &["सही", "है"][..],
            &["got", "it"][..],
            &["thank", "you"][..],
            &["bua", "dive"][..],
            &["sky", "dive"][..],
        ]
        .iter()
        .find(|pat| rest.len() >= pat.len() && rest[..pat.len()].iter().zip(pat.iter()).all(|(w, p)| w == p))
        .map(|pat| pat.len());
        if let Some(len) = phrase {
            i += len;
            continue;
        }
        let single = matches!(
            rest[0].as_str(),
            "uh" | "um" | "erm" | "ah" | "oh" | "hey" | "hi" | "hello" | "yo" | "ok"
                | "okay" | "please" | "just" | "now" | "so" | "well" | "and" | "also"
                | "then" | "but" | "hmm" | "hm" | "yeah" | "yep" | "yup" | "right"
                | "sure" | "haan" | "han" | "ji" | "meanwhile" | "thanks" | "हाँ" | "हां"
                | "हम्म" | "जी" | "arre" | "arey" | "aray" | "bhai" | "yaar" | "dekho"
                | "suno" | "achha" | "accha" | "acha" | "matlab" | "अरे" | "भाई"
                | "यार" | "देखो" | "सुनो" | "अच्छा" | "मतलब"
        ) || matches!(rest[0].as_str(), "dive" | "skydive" | "buadive")
            || (include_actually && rest[0] == "actually");
        if !single {
            break;
        }
        i += 1;
    }
    i
}

/// True for a complete stop/cancel phrase in English or Hindi/Hinglish,
/// including the forms people actually shout at a running agent:
/// repetitions ("ruko ruko", "stop stop stop stop", "band karo band
/// karo"), Hinglish verb forms the core table does not carry ("stop kar
/// do", "sab band kar do"), and filler-wrapped forms ("arre ruko na",
/// "okay stop please"). A stop word inside a longer request ("stop the
/// music", "tab band karo", "don't stop") is never a stop phrase.
pub(crate) fn stop_phrase(raw: &str) -> bool {
    if matches!(
        buadive_core::hindi::command(raw).as_deref(),
        Some("stop" | "cancel" | "stop everything")
    ) {
        return true;
    }
    let norm = buadive_core::hindi::normalize(raw);
    let mut words: Vec<&str> = norm.split_whitespace().collect();
    // Backchannel before the stop ("hmm stop", "theek hai band
    // karo", "yeah, ruko") is the same stop shouted after an
    // acknowledgement; it must not mask the cancellation.
    loop {
        if words.len() > 2
            && matches!(
                (words[0], words[1]),
                ("theek", "hai") | ("thik", "hai") | ("sahi", "hai") | ("ठीक", "है")
                    | ("सही", "है") | ("got", "it") | ("thank", "you")
            )
        {
            words.drain(..2);
            continue;
        }
        if words.len() > 1
            && matches!(
                words[0],
                "please" | "okay" | "ok" | "hey" | "arre" | "arey" | "bhai" | "yaar" | "acha"
                    | "achha" | "accha" | "just" | "now" | "no" | "wait" | "matlab" | "suno"
                    | "dekho" | "hmm" | "hm" | "yeah" | "yep" | "yup" | "haan" | "han" | "ji"
                    | "right" | "sure" | "fine" | "cool" | "great" | "thanks" | "understood"
                    | "bilkul" | "अरे" | "भाई" | "यार" | "अच्छा" | "मतलब" | "सुनो" | "देखो"
                    | "हाँ" | "हां" | "हम्म" | "जी"
            )
        {
            words.remove(0);
            continue;
        }
        break;
    }
    while words.len() > 1
        && matches!(
            words[words.len() - 1],
            "please" | "na" | "abhi" | "bhai" | "yaar" | "now" | "haan" | "han" | "ji"
                | "प्लीज़" | "ना" | "अभी" | "भाई" | "यार" | "हाँ" | "हां" | "जी"
        )
    {
        words.pop();
    }
    let text = words.join(" ");
    // Exact whole-utterance forms only: a stop word inside a longer
    // request ("khatam karo homework", "halt the process") is never
    // a stop phrase, so every addition here is a complete shouted
    // form, checked after filler stripping above.
    if matches!(
        text.as_str(),
        "stop" | "cancel" | "abort" | "halt" | "stop now" | "stop everything" | "cancel all"
            | "cancel everything" | "stop immediately" | "immediately stop" | "stop doing it"
            | "stop it" | "stop that" | "stop this" | "stop right now" | "stop karo"
            | "stop kar do" | "stop kardo" | "sab band karo" | "sab band kar do"
            | "sab kuch band karo" | "sab kuch band kar do" | "sab stop karo"
            | "sab cancel karo" | "sab rok do" | "bandh kar do" | "ruko" | "ruk jao" | "rukjao"
            | "ruk ja" | "tham jao" | "roko" | "band karo" | "band kar do" | "bas" | "bas karo"
            | "bas kar do" | "khatam karo" | "khatm karo" | "abhi band karo" | "ise band karo"
            | "isko band karo" | "band karo ise" | "band karo isko" | "cancel karo"
            | "cancel kar do" | "रुको" | "रुक जाओ" | "रुक जा" | "थम जाओ" | "रोको" | "बंद करो"
            | "बंद कर दो" | "बन्द करो" | "बस" | "बस करो" | "बस कर दो" | "खत्म करो"
            | "अभी बंद करो" | "इसे बंद करो" | "सब बंद करो" | "सब बंद कर दो"
            | "सब कुछ बंद करो" | "कैंसिल करो" | "रद्द करो"
    ) {
        return true;
    }
    // Repetition of one stop unit: "ruko ruko", "band karo band karo".
    if words.len() >= 2 {
        for unit_len in 1..=3.min(words.len() / 2) {
            if words.len() % unit_len != 0 {
                continue;
            }
            let unit = words[..unit_len].join(" ");
            if matches!(
                unit.as_str(),
                "stop" | "cancel" | "abort" | "halt" | "ruko" | "ruk" | "ruk ja" | "roko"
                    | "bas" | "band karo" | "band kar do" | "bas kar do" | "khatam karo"
                    | "stop karo" | "रुको" | "रुक जा" | "रोको" | "बस" | "बंद करो" | "खत्म करो"
            ) && words
                .chunks_exact(unit_len)
                .all(|chunk| chunk == &words[..unit_len])
            {
                return true;
            }
        }
    }
    false
}

/// End index (exclusive) of a strong correction marker that starts at or
/// after `from`, for a second correction inside one utterance.
fn tail_correction_end(words: &[String], from: usize) -> Option<usize> {
    const MARKERS: &[&[&str]] = &[
        &["no", "i", "said"],
        &["no", "wait"],
        &["wait", "no"],
        &["nahi", "dusra", "wala"],
        &["nahi", "dusra"],
        &["dusra", "wala"],
        &["mera", "matlab"],
        &["नहीं", "दूसरा"],
        &["दूसरा", "वाला"],
    ];
    let norm: Vec<String> = words.iter().map(|w| norm_token(w)).collect();
    (from..norm.len()).find_map(|start| {
        MARKERS.iter().find_map(|marker| {
            let end = start + marker.len();
            (end <= norm.len()
                && norm[start..end]
                    .iter()
                    .zip(marker.iter())
                    .all(|(w, m)| w == m))
            .then_some(end)
        })
    })
}


/// Strip a leading acknowledgement ("hmm", "acha", "theek hai",
/// "got it") so the control/correction phrase behind it decides.
/// Ambiguous words ("right", "sure") only strip before a control or
/// correction opener, so "right click" keeps its meaning.
fn strip_backchannel_lead(text: &str) -> &str {
    let mut rest = text;
    loop {
        let Some((first_word, after_first)) = rest.split_once(' ') else { return rest };
        let first = first_word.trim_end_matches(',');
        let second = after_first.split(' ').next().unwrap_or("").trim_end_matches(',');
        if matches!(
            (first, second),
            ("theek", "hai") | ("thik", "hai") | ("sahi", "hai") | ("got", "it")
                | ("thank", "you")
        ) {
            rest = after_first
                .split_once(' ')
                .map(|(_, tail)| tail)
                .unwrap_or("");
            if rest.is_empty() {
                return text;
            }
            continue;
        }
        let plain = matches!(
            first,
            "hmm" | "hm" | "yeah" | "yep" | "yup" | "haan" | "han" | "ji" | "acha"
                | "accha" | "achha" | "okay" | "ok" | "uh" | "um" | "erm" | "thanks"
        );
        let ambiguous = matches!(first, "right" | "sure" | "fine" | "cool" | "great")
            && matches!(
                second,
                "wait" | "hold" | "stop" | "cancel" | "actually" | "no" | "sorry" | "ek"
                    | "zara" | "ruko" | "band" | "nahi"
            );
        if plain || ambiguous {
            rest = after_first;
            continue;
        }
        return rest;
    }
}

/// Last clause segment after a sentence/comma boundary, with a
/// spoken prefix before it: ("search cats. Stop.", "stop"). A
/// control phrase there governs the whole utterance with stop/hold
/// priority, however much instruction precedes it in the same
/// breath. Reported speech has no boundary ("he said stop") and
/// never matches.
fn tail_segment(raw: &str) -> Option<&str> {
    let trimmed = raw
        .trim()
        .trim_end_matches(['.', '!', '?', ',', ';', ':', '।', '॥', '…']);
    let (pos, sep) = trimmed
        .char_indices()
        .rev()
        .find(|(_, c)| matches!(c, '.' | '!' | '?' | ',' | ';' | ':' | '।' | '॥'))?;
    let prefix = &trimmed[..pos];
    let segment = trimmed[pos + sep.len_utf8()..].trim();
    (prefix.chars().any(char::is_alphanumeric)
        && segment.chars().any(char::is_alphanumeric))
    .then_some(segment)
}

/// Tail clause is a stop phrase: "chrome kholo. Ruko."
pub(crate) fn tail_stop(raw: &str) -> bool {
    tail_segment(raw).is_some_and(stop_phrase)
}

/// Tail clause discards what preceded it: "open chrome. Never mind."
pub(crate) fn tail_discard(raw: &str) -> bool {
    tail_segment(raw).is_some_and(|segment| {
        matches!(
            segment
                .trim_end_matches(['.', '!', '?', ',', ';', ':', '।', '॥', '…'])
                .to_ascii_lowercase()
                .as_str(),
            "never mind" | "nevermind" | "forget it" | "cancel that" | "scratch that"
                | "rehne do" | "jaane do" | "chhod do" | "रहने दो" | "जाने दो" | "छोड़ दो"
        )
    })
}

/// Whole-utterance resume phrase: the keyword control lane's
/// missing half (hybrid wave 8). Stop/hold already fire tier-0 on a
/// partial, but "continue" while paused fell through to the steerer
/// and cost a planner turn — while paused, the one state where the
/// word is unambiguous. Capture only consults this when the hub is
/// actually paused, so media meanings ("resume the video",
/// "continue watching") are never captured by it: those are longer
/// utterances and do not match the whole-utterance forms here.
/// Unlike stop, resume must not bypass the echo guard or speaker
/// verification in capture: our own feedback saying "continuing"
/// must never unpause the task it is reporting on.
pub(crate) fn resume_command(raw: &str) -> bool {
    let norm = buadive_core::hindi::normalize(raw);
    let mut words: Vec<&str> = norm.split_whitespace().collect();
    while words.len() > 1
        && matches!(
            words[0],
            "please" | "okay" | "ok" | "hey" | "arre" | "bhai" | "yaar" | "acha"
                | "achha" | "haan" | "ji" | "now" | "अरे" | "भाई" | "यार" | "अच्छा"
                | "हाँ" | "जी"
        )
    {
        words.remove(0);
    }
    while words.len() > 1
        && matches!(
            words[words.len() - 1],
            "please" | "now" | "na" | "abhi" | "bhai" | "yaar" | "प्लीज़" | "ना"
                | "अभी" | "भाई" | "यार"
        )
    {
        words.pop();
    }
    matches!(
        words.join(" ").as_str(),
        "resume" | "continue" | "keep going" | "go on" | "carry on"
            | "continue karo" | "resume karo" | "aage badho" | "aage chalo"
            | "jaari rakho" | "jari rakho" | "chalte raho" | "chalo"
            | "आगे बढ़ो" | "आगे चलो" | "जारी रखो" | "चलते रहो" | "चलो"
            | "lanjut" | "lanjutkan" | "teruskan" | "continua"
    )
}

/// Tail clause is a hold phrase: "open chrome. Wait."
pub(crate) fn tail_hold(raw: &str) -> bool {
    tail_segment(raw)
        .is_some_and(|segment| classify_speech_signal(segment) == SteerSignal::Hold)
}

/// Classifies an utterance or partial transcript into its Dive 2 steering signal.
pub fn classify_speech_signal(raw: &str) -> SteerSignal {
    let clean = raw
        .trim()
        .trim_end_matches(['.', '!', '?', ',', ';', ':', '।', '॥', '…'])
        .to_ascii_lowercase()
        .replace('’', "'");
    // "hmm wait" / "acha ek minute": the acknowledgement lead must
    // not mask the control phrase behind it. It only decides
    // stop/hold; payload classification keeps the original words
    // ("okay scroll down" is still a local head, not filler).
    let stripped = strip_backchannel_lead(&clean);
    if stripped != clean {
        let control = buadive_core::to_english(stripped);
        let control = control.as_deref().unwrap_or(stripped);
        if stop_phrase(control) {
            return SteerSignal::Stop;
        }
        if matches!(
            control,
            "wait" | "hold on" | "hold up" | "wait a second" | "wait a minute"
                | "wait a moment" | "ek minute" | "zara ruko" | "thoda ruko" | "hold karo"
        ) {
            return SteerSignal::Hold;
        }
    }
    let translated = buadive_core::to_english(&clean);
    let clean = translated.as_deref().unwrap_or(&clean);
    let text = clean.strip_prefix("please ").unwrap_or(clean).trim();

    if stop_phrase(text) || stop_phrase(raw) {
        return SteerSignal::Stop;
    }

    #[cfg(any())]
    if matches!(text, "wait" | "hold on" | "wait a second" | "hold up" | "actually")
        || ["wait,", "wait ", "hold on", "actually,", "actually ", "no, wait", "no wait"]
            .iter().any(|p| text.starts_with(p))
    {
        return SteerSignal::Hold;
    }

    {
        // A correction with a payload must reach the agenda. A Hold ends the
        // current turn, so using it for "actually, use Chrome" loses the request.
        if matches!(text, "wait" | "hold on" | "wait a second" | "hold up" | "actually"
            | "no, wait" | "no wait" | "wait a minute" | "wait a moment" | "wait please")
            || text.starts_with("hold on ")
            || text.strip_prefix("wait").is_some_and(|tail| {
                tail.starts_with([' ', ',']) && (translated.is_some()
                    || matches!(tail.trim_start_matches([' ', ',']), "pause" | "pause it" | "stop" | "not that" | "no"))
            })
        {
            return SteerSignal::Hold;
        }
        if ["actually ", "actually, ", "wait, ", "wait ", "no, wait ", "no, wait, "]
            .iter().any(|p| text.starts_with(p))
        {
            return SteerSignal::Speech;
        }
    }

    if ["while that loads", "while it loads", "while that's loading", "while that is loading", "in the meantime"]
        .iter()
        .any(|p| text.starts_with(p) || text.contains(&format!(" {p}")))
    {
        return SteerSignal::ParallelPrep;
    }

    if ["and then ", "after that ", "after that, ", "then after that "]
        .iter()
        .any(|p| text.starts_with(p) || text.contains(&format!(" {p}")))
    {
        return SteerSignal::AppendDependency;
    }

    let words: Vec<String> = text.split_whitespace().map(|s| s.to_string()).collect();
    if !has_actionable_starter(&words) {
        return SteerSignal::PrepareSession;
    }

    if is_complete_two_word_local(text)
        && !buadive_core::russian::may_continue(raw)
        && !buadive_core::arabic::may_continue(raw)
        && !buadive_core::hindi::may_continue(raw)
        && !buadive_core::romanian::may_continue(raw)
    {
        return SteerSignal::DirectLocal;
    }

    SteerSignal::Speech
}

/// Single-token targets the deterministic local router resolves reversibly
/// (`open_url` / `open_app` / `open_path` / `switch_tab` in buadive-agent's
/// local router, mirrored here because voice cannot depend on agent).
/// Targets that commonly continue into a different destination are excluded:
/// "google" (Docs/Sheets/...), "file" (explorer), "ms" (paint), "you" (tube).
fn is_reversible_local_target(target: &str) -> bool {
    if matches!(
        target,
        "calculator" | "calc" | "notepad" | "youtube" | "docs" | "sheets" | "slides"
            | "gmail" | "whatsapp" | "github" | "spotify" | "discord" | "paint" | "blender"
            | "excalidraw" | "figma" | "settings" | "terminal" | "powershell" | "explorer"
            | "files" | "browser" | "downloads" | "desktop" | "documents" | "pictures"
            | "videos" | "music" | "dia" | "chrome" | "edge" | "firefox" | "brave" | "vscode"
            | "amazon" | "tradingview" | "reddit" | "linkedin" | "notion" | "vercel"
            | "netflix" | "twitch" | "instagram" | "wikipedia" | "chatgpt" | "claude"
            | "gemini" | "twitter" | "chess" | "audacity" | "capcut"
    ) {
        return true;
    }
    // Bare domain ("excalidraw.com") -- router opens it directly, reversible.
    [".com", ".ai", ".io", ".org", ".dev", ".app", ".net", ".co", ".gg", ".tv", ".so"]
        .iter()
        .any(|tld| target.ends_with(tld) && target.len() > tld.len() + 1)
}

/// Length of a reversible local-router head at command onset, if any:
/// "open/launch/start <target>", "scroll <direction>", "pause/play it",
/// "switch to <target>", and the Hindi verb-final forms of the same heads
/// ("youtube kholo", "neeche scroll karo"). Closing a tab is NOT here:
/// it is not reversible (form state, scroll and session go with it), so
/// "close tab …" / "tab band karo …" only run as a complete utterance,
/// never speculatively from a partial head.
/// The head may be followed by more speech
/// ("open youtube and go to ..."); only the head is dispatched locally.
fn speculative_local_head_len(words: &[String]) -> Option<usize> {
    // Natural speech leads with a filler ("please open youtube", "okay
    // scroll down"): the reversible head behind it is the same head, and
    // the local router strips exactly these fillers itself. (Hindi
    // fillers need no entry: "bhai youtube kholo" already dispatches
    // through the verb-final branch below.)
    // Negation/correction openers (no/wait/nahi/actually) are NOT fillers
    // here -- they change the intent and must never dispatch the head.
    let filler = words
        .iter()
        .take(2)
        .take_while(|w| {
            matches!(
                norm_token(w).as_str(),
                "please" | "okay" | "ok" | "hey" | "uh" | "um" | "just" | "now"
            )
        })
        .count();
    if filler > 0 {
        return speculative_local_head_len(&words[filler..]).map(|len| len + filler);
    }
    let norm: Vec<String> = words.iter().map(|w| norm_token(w)).collect();
    // A following word that is not a conjunction may modify the destination
    // ("open youtube music", "scroll down menu"): never dispatch the bare head.
    // Hindi conjunctions/particles close a verb-final head the same way
    // ("youtube kholo aur …", "tab band karo na").
    let head_closed = |len: usize| match norm.get(len).map(String::as_str) {
        None => true,
        Some(
            "and" | "then" | "please" | "now" | "aur" | "phir" | "na" | "abhi" | "bhai"
                | "yaar" | "और" | "फिर" | "ना" | "अभी" | "भाई" | "यार" | "प्लीज़",
        ) => true,
        _ => false,
    };
    // Hindi is verb-final: "youtube kholo", "tab band karo", "neeche scroll
    // karo" (and Devanagari forms). The head is speculative exactly when its
    // English command is one of the reversible heads below, so the Hindi
    // table stays the single source for both scripts.
    for len in 2..=3.min(norm.len()) {
        if head_closed(len) {
            if let Some(english) = buadive_core::hindi::command(&norm[..len].join(" ")) {
                let english_words: Vec<String> =
                    english.split_whitespace().map(|w| w.to_string()).collect();
                if english_words.len() <= 3
                    && speculative_english_head_len(&english_words) == Some(english_words.len())
                {
                    return Some(len);
                }
            }
        }
    }
    speculative_english_head_len(words)
}

fn speculative_english_head_len(words: &[String]) -> Option<usize> {
    let norm: Vec<String> = words.iter().map(|w| norm_token(w)).collect();
    let head_closed = |len: usize| match norm.get(len).map(String::as_str) {
        None => true,
        Some("and" | "then" | "please" | "now") => true,
        _ => false,
    };
    match norm.first().map(String::as_str) {
        Some("open" | "launch" | "start")
            if norm.get(1).is_some_and(|t| is_reversible_local_target(t)) =>
        {
            if head_closed(2) { Some(2) } else { None }
        }
        Some("scroll")
            if matches!(norm.get(1).map(String::as_str), Some("up" | "down" | "left" | "right")) =>
        {
            if head_closed(2) { Some(2) } else { None }
        }
        Some("pause") if matches!(norm.get(1).map(String::as_str), Some("it" | "video")) => {
            if head_closed(2) { Some(2) } else { None }
        }
        Some("play") if norm.get(1).map(String::as_str) == Some("it") => {
            if head_closed(2) { Some(2) } else { None }
        }
        Some("switch")
            if norm.get(1).map(String::as_str) == Some("to")
                && norm.get(2).is_some_and(|t| is_reversible_local_target(t)) =>
        {
            if head_closed(3) { Some(3) } else { None }
        }
        _ => None,
    }
}

/// Explicit correction prefix length, if the utterance opens with one.
/// Signalling Hold on the prefix pauses pending work immediately; the
/// payload after it steers as the next revision.
fn correction_prefix_len(words: &[String]) -> Option<usize> {
    // A preparatory lead must not mask the marker: "arre matlab
    // nahi dusra wala kholo" is the same correction as "nahi dusra
    // wala kholo", and pending work pauses on the marker either way.
    let skip = lead_run_len(words, false);
    let norm: Vec<String> = words.iter().map(|w| norm_token(w)).collect();
    let norm = &norm[skip.min(norm.len())..];
    let head = |pat: &[&str]| {
        norm.len() >= pat.len()
            && norm.iter().zip(pat).all(|(w, p)| w == p)
    };
    for pat in [
        &["dont", "do", "that"][..],
        &["do", "not", "do", "that"][..],
        &["yeh", "wala", "nahi"][..],
        &["ye", "wala", "nahi"][..],
        &["woh", "wala", "nahi"][..],
        &["wo", "wala", "nahi"][..],
        &["no", "no"][..],
        &["wait", "wait"][..],
        &["hold", "on"][..],
        &["sorry", "i", "meant"][..],
        &["sorry", "i", "mean"][..],
        &["what", "i", "meant", "was"][..],
        &["what", "i", "meant"][..],
        &["change", "that", "to"][..],
        &["change", "it", "to"][..],
        &["instead", "of"][..],
        &["rather", "than"][..],
        &["scratch", "this"][..],
        &["cancel", "that"][..],
        &["forget", "this"][..],
        &["drop", "that"][..],
        &["galat", "hai"][..],
        &["गलत", "है"][..],
        &["ye", "वाला", "नहीं"][..],
        &["bhai", "nahi"][..],
        &["yaar", "nahi"][..],
        &["no", "i", "said"][..],
        &["no", "i", "told"][..],
        &["wait", "no"][..],
        &["no", "wait"][..],
        &["no", "not"][..],
        &["no", "this"][..],
        &["no", "that"][..],
        &["no", "thats"][..],
        &["scratch", "that"][..],
        &["forget", "that"][..],
        &["never", "mind"][..],
        &["i", "meant"][..],
        &["actually"][..],
        &["sorry"][..],
        &["galat"][..],
        &["गलत"][..],
        &["instead"][..],
        &["rather"][..],
        &["nevermind"][..],
        // Hindi correction/hold openings: "nahi, dusra wala …" pauses pending
        // work on the opening, the payload steers as the next revision.
        &["nahi", "dusra", "wala"][..],
        &["nahin", "dusra", "wala"][..],
        &["नहीं", "दूसरा", "वाला"][..],
        &["nahi", "dusra"][..],
        &["nahin", "dusra"][..],
        &["नहीं", "दूसरा"][..],
        &["dusra", "wala"][..],
        &["दूसरा", "वाला"][..],
        &["mera", "matlab"][..],
        &["मेरा", "मतलब"][..],
        &["ruko", "nahi"][..],
        &["arre", "nahi"][..],
        &["ek", "minute"][..],
        &["ek", "second"][..],
        &["एक", "मिनट"][..],
        &["zara", "ruko"][..],
        &["ज़रा", "रुको"][..],
        &["thoda", "ruko"][..],
        &["थोड़ा", "रुको"][..],
        &["hold", "karo"][..],
        &["nahi"][..],
        &["nahin"][..],
        &["नहीं"][..],
    ] {
        if head(pat) {
            // A bare apology / "instead" with nothing after it yet is
            // not a correction; the payload word must be present.
            if matches!(pat, ["sorry"] | ["galat"] | ["गलत"] | ["instead"] | ["rather"])
                && norm.len() <= pat.len()
            {
                continue;
            }
            return Some(skip + pat.len());
        }
    }
    // "not chrome, firefox": marker is the rejected target; a
    // payload word after it must exist ("not now" is a deferral).
    if norm.first().map(String::as_str) == Some("not")
        && norm.len() >= 3
        && !matches!(
            norm[1].as_str(),
            "now" | "today" | "yet" | "sure" | "really" | "again" | "going" | "coming"
                | "here" | "there"
        )
    {
        return Some(skip + 2);
    }
    // "chrome nahi dusra wala": rejected target, then replacement.
    if norm.len() >= 3
        && matches!(norm[1].as_str(), "nahi" | "nahin" | "नहीं")
        && matches!(norm[2].as_str(), "dusra" | "दूसरा")
    {
        return Some(skip + 2);
    }
    // "No, use Chrome" / "Wait, open Firefox": correction marker + imperative
    // verb (but not "wait for ..." instructions).
    if matches!(norm.first().map(String::as_str), Some("no" | "wait"))
        && matches!(
            norm.get(1).map(String::as_str),
            Some("use" | "switch" | "open" | "go" | "make" | "do" | "play" | "scroll" | "close")
        )
    {
        return Some(skip + 2);
    }
    None
}

fn is_complete_two_word_local(text: &str) -> bool {
    let words: Vec<String> = text.split_whitespace().map(|s| s.to_string()).collect();
    words.len() == 2 && speculative_local_head_len(&words) == Some(2)
}

pub(crate) fn has_actionable_content(words: &[String]) -> bool {
    words.iter().any(|w| {
        let clean = clean_word(w);
        !clean.is_empty() && !is_filler_word(&clean)
    })
}

fn is_filler_word(clean: &str) -> bool {
    buadive_core::russian::is_filler(clean)
        || buadive_core::arabic::is_filler(clean)
        || buadive_core::hindi::is_filler(clean)
        || buadive_core::romanian::is_filler(clean)
        || matches!(
        clean,
        "uh" | "um"
            | "erm"
            | "ah"
            | "oh"
            | "hmm"
            | "hm"
            | "like"
            | "can"
            | "could"
            | "would"
            | "you"
            | "please"
            | "hey"
            | "and"
            | "so"
            | "well"
            | "know"
            | "i"
            | "youre"
            | "were"
            | "just"
            | "want"
            | "to"
            | "what"
            | "whats"
            | "how"
            | "okay"
            | "ok"
            | "actually"
            | "the"
            | "a"
            | "an"
            | "on"
            | "in"
            | "at"
            | "of"
            | "as"
            | "is"
            | "it"
            | "have"
            | "my"
            | "this"
            | "that"
            | "thats"
            | "also"
            | "here"
            | "there"
            | "theres"
            | "but"
            | "if"
            | "or"
            | "for"
            | "with"
            | "nah"
            | "mean"
            | "meant"
            | "didnt"
            | "without"
            | "put"
            | "go"
            | "get"
            | "make"
            | "take"
            | "one"
            | "no"
            | "now"
            | "let"
            | "me"
            | "us"
            | "we"
            | "do"
            | "does"
            | "did"
            | "some"
            | "then"
            | "its"
            | "im"
            | "cool"
            | "nice"
            | "great"
            | "alright"
            | "all"
            | "right"
            | "yeah"
            | "yes"
            | "yep"
            | "yup"
            | "bro"
            | "man"
            | "yo"
            | "wait"
    )
}

/// DIVE3 §3.4: Grammar-guarded dormant wake-word classifier (inspired by Benson).
/// Distinguishes direct address (`"Dive, open YouTube"`, `"Hey Dive pause"`) from
/// third-person side-talk (`"the Dive repo"`, `"this is Dive"`, `"about Dive"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DormantWakeDecision {
    /// Side talk or no wake word — remain dormant.
    None,
    /// Clear direct address with command payload ready to dispatch.
    Direct { command: String },
    /// Bare wake word alone (`"Dive"`, `"Hey Dive"`) — prompt/listen briefly without acting.
    AmbiguousBare,
}

pub fn classify_dormant_wake(transcript: &str, wake_word: &str) -> DormantWakeDecision {
    let wake = wake_word.trim().to_ascii_lowercase();
    if wake.is_empty() {
        return DormantWakeDecision::None;
    }
    let clean = transcript.trim().replace('’', "'");
    if clean.is_empty() {
        return DormantWakeDecision::None;
    }
    let low = clean.to_ascii_lowercase();
    let tokens: Vec<&str> = low.split_whitespace().collect();
    if tokens.is_empty() {
        return DormantWakeDecision::None;
    }

    // Strip optional polite vocative greeting ONLY at the very start of the utterance
    let mut start_idx = 0usize;
    if matches!(tokens[0].trim_matches([',', '.', '!', '?']), "hey" | "ok" | "okay" | "yo" | "hi" | "hello") {
        start_idx = 1;
    }
    let Some(candidate) = tokens.get(start_idx) else {
        return DormantWakeDecision::None;
    };
    let cand_word = candidate.trim_matches([',', '.', '!', '?', ':', ';', '"', '\'']);
    if cand_word != wake {
        // Wake word mentioned mid-sentence (e.g. "open the Dive repo", "this is Dive") -> side talk!
        return DormantWakeDecision::None;
    }

    // Bare wake word ("Dive", "Hey Dive.") -> AmbiguousBare
    if start_idx + 1 >= tokens.len() {
        return DormantWakeDecision::AmbiguousBare;
    }

    // Reject possessive or noun-compound side talk right after the wake word ("Dive's repo", "Dive repo is...")
    let next_tok = tokens[start_idx + 1].trim_matches([',', '.', '!', '?']);
    if candidate.ends_with("'s")
        || matches!(
            next_tok,
            "is" | "was" | "has" | "repo" | "project" | "app" | "branch" | "code" | "version" | "build"
        )
    {
        return DormantWakeDecision::None;
    }

    // Extract original-casing command payload after the wake token
    let orig_tokens: Vec<&str> = clean.split_whitespace().collect();
    let cmd = orig_tokens[start_idx + 1..]
        .join(" ")
        .trim_start_matches([',', ':', '-', ' '])
        .trim()
        .to_string();
    if cmd.is_empty() {
        DormantWakeDecision::AmbiguousBare
    } else {
        DormantWakeDecision::Direct { command: cmd }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_commands_do_not_start_a_task_while_they_are_spoken() {
        let mut steerer = IncrementalWordSteerer::new(3);
        for text in ["Could you ask the app to", "Could you ask the app to stop listening and hide the notch."] {
            assert!(!matches!(steerer.on_partial_adaptive(text, false).0, SteerDecision::EmitPartial { .. }), "{text}");
        }
        assert!(!steerer.has_started());
        // The rest of the sentence turned out to be a task.
        let (decision, _) = steerer.on_partial_adaptive("Hide the notch and open YouTube please.", false);
        assert!(matches!(decision, SteerDecision::EmitPartial { .. }), "{decision:?}");
    }

    #[test]
    fn wait_for_the_target_before_discarding_a_task() {
        let mut s = IncrementalWordSteerer::new(3);
        for text in ["don't do the ", "don't do the previous task ", "scratch that and "] {
            assert_eq!(s.on_partial(text, true), SteerDecision::None);
        }
        assert!(matches!(s.on_final("don't do the previous task"), SteerDecision::Finalize { .. }));
    }

    #[test]
    fn skips_pure_filler_initial_partial_and_fires_on_first_real_word() {
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("Uh, can you", false), SteerDecision::None);
        assert_eq!(s.on_partial("And you know", false), SteerDecision::None);
        assert_eq!(s.on_partial("And put this ", false), SteerDecision::None);
        assert_eq!(s.on_partial("Can you go ", false), SteerDecision::None);
        assert_eq!(s.on_partial("No one or ", false), SteerDecision::None);
        // Bare objectless verb waits 1 word for target ("Can you open" -> waits for "Paint")!
        assert_eq!(s.on_partial("Can you open ", false), SteerDecision::None);
        assert_eq!(s.on_partial("But can you open ", false), SteerDecision::None);
        assert_eq!(s.on_partial("Cool so can ", false), SteerDecision::None);
        assert_eq!(s.on_partial("Oh, can you ", false), SteerDecision::None);
        assert_eq!(s.on_partial("Okay, cool, cool. ", false), SteerDecision::None);
        // Subword "Do" is held until the next word starts ("Docs and")!
        assert_eq!(s.on_partial("Open Google Do", false), SteerDecision::None);
        let d = s.on_partial("Uh, can you open YouTube and", false);
        assert!(matches!(
            d,
            SteerDecision::EmitPartial {
                is_initial: true,
                word_count: 5,
                ..
            }
        ));

        // Drawing command fires immediately once real shape word appears!
        let mut s2 = IncrementalWordSteerer::new(3);
        assert_eq!(s2.on_partial("And put this ", false), SteerDecision::None);
        let d2 = s2.on_partial("And put this inside a circle ", false);
        assert!(matches!(
            d2,
            SteerDecision::EmitPartial {
                is_initial: true,
                word_count: 6,
                ..
            }
        ));
    }

    #[test]
    fn uneven_decoder_bursts_keep_three_word_boundaries() {
        let mut s = IncrementalWordSteerer::new(3);
        let mut parts = Vec::new();
        for text in ["Open", "Open YouTube and go to", "Open YouTube and go to his channel and find music"] {
            while let SteerDecision::EmitPartial { word_count, delta, .. } = s.on_partial(text, false) {
                parts.push((word_count, delta));
            }
        }
        assert_eq!(parts, vec![(3,"Open YouTube and".into()),(6,"go to his".into()),(9,"channel and find".into())]);
        assert!(matches!(s.on_final("Open YouTube and go to his channel and find music"),
            SteerDecision::Finalize { delta: Some(tail), .. } if tail == "music"));
    }

    #[test]
    fn steers_every_three_words_like_open_youtube_and_go_to_mrbeast() {
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("open", false), SteerDecision::None);
        assert_eq!(s.on_partial("open youtube", false), SteerDecision::None);
        // Without trailing word/punctuation, "and" may still be a subword stem -> waits for next token
        assert_eq!(s.on_partial("open youtube and", false), SteerDecision::None);

        let d1 = s.on_partial("open youtube and go", false);
        assert_eq!(
            d1,
            SteerDecision::EmitPartial {
                full: "open youtube and".into(),
                delta: "open youtube and".into(),
                word_count: 3,
                is_initial: true,
            }
        );

        assert_eq!(s.on_partial("open youtube and go to", false), SteerDecision::None);
        assert_eq!(s.on_partial("open youtube and go to mrbeast", false), SteerDecision::None);

        let d2 = s.on_partial("open youtube and go to mrbeast videos", false);
        assert_eq!(
            d2,
            SteerDecision::EmitPartial {
                full: "open youtube and go to mrbeast".into(),
                delta: "go to mrbeast".into(),
                word_count: 6,
                is_initial: false,
            }
        );

        let fin = s.on_final("open youtube and go to mrbeast videos");
        assert_eq!(
            fin,
            SteerDecision::Finalize {
                full: "open youtube and go to mrbeast videos".into(),
                delta: Some("videos".into()),
                word_count: 7,
                is_initial: false,
            }
        );
    }

    #[test]
    fn enter_confirms_once_but_a_second_command_still_runs() {
        let mut s = IncrementalWordSteerer::new(3);
        s.on_partial("open the browser ", true);
        assert_eq!(s.on_final("open the browser"), SteerDecision::None);
        assert!(matches!(s.on_final("open the browser"), SteerDecision::Finalize { is_initial: true, .. }));
    }

    #[test]
    fn arabic_speech_follows_the_same_policy() {
        for (text, signal) in [
            ("توقف.", SteerSignal::Stop),
            ("انتظر، ليس هذا", SteerSignal::Hold),
            ("وبعدين افتح WhatsApp", SteerSignal::AppendDependency),
            ("بينما يتحمل افتح Spotify", SteerSignal::ParallelPrep),
            ("يعني ممكن", SteerSignal::PrepareSession),
            ("افتح", SteerSignal::PrepareSession),
            ("افتح الحاسبة.", SteerSignal::DirectLocal),
            ("انزل لتحت.", SteerSignal::DirectLocal),
            ("افتح الإعدادات.", SteerSignal::Speech),
            ("ارسم بيت", SteerSignal::Speech),
        ] {
            assert_eq!(classify_speech_signal(text), signal, "{text}");
        }
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("انسى المهمة السابقة، ", false), SteerDecision::None);
    }

    #[test]
    fn russian_speech_follows_the_same_policy() {
        for (text, signal) in [
            ("Стоп.", SteerSignal::Stop),
            ("Подожди, не то", SteerSignal::Hold),
            ("А потом открой WhatsApp", SteerSignal::AppendDependency),
            ("Пока грузится, открой Spotify", SteerSignal::ParallelPrep),
            ("Ну, можешь", SteerSignal::PrepareSession),
            ("Можешь открыть... открой", SteerSignal::Speech),
            ("Открой", SteerSignal::PrepareSession),
            ("Открой калькулятор.", SteerSignal::DirectLocal),
            ("Прокрути вниз.", SteerSignal::DirectLocal),
            ("Открой настройки.", SteerSignal::Speech),
            ("Нарисуй дом", SteerSignal::Speech),
        ] {
            assert_eq!(classify_speech_signal(text), signal, "{text}");
        }
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("Забудь предыдущую задачу, ", false), SteerDecision::None);
        assert_eq!(s.on_partial("Не надо закрывать окно ", false), SteerDecision::None);
        // The model still gets the original words.
        assert!(matches!(s.on_partial("Нарисуй дом с красной ", false),
            SteerDecision::EmitPartial { full, .. } if full == "Нарисуй дом с"));
    }

    #[test]
    fn indonesian_stop_phrases_follow_the_same_policy() {
        for (text, signal) in [
            ("Berhenti.", SteerSignal::Stop),
            ("Batal", SteerSignal::Stop),
            ("Hentikan semuanya!", SteerSignal::Stop),
            ("Tunggu dulu", SteerSignal::Hold),
            ("Jangan tutup jendela ini", SteerSignal::Speech),
            ("Berhenti berlangganan channel ini", SteerSignal::Speech),
        ] {
            assert_eq!(classify_speech_signal(text), signal, "{text}");
        }
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("Batalkan tugas sebelumnya, ", false), SteerDecision::None);
        // The model gets the user's own words, including "jangan".
        assert!(matches!(s.on_partial("Jangan tutup jendela ini ", false),
            SteerDecision::EmitPartial { full, .. } if full == "Jangan tutup jendela"));
    }

    #[test]
    fn devanagari_filler_and_bare_verbs_are_not_actionable() {
        // Token cleaning must keep the Devanagari block whole: vowel
        // signs are not alphanumeric, so filtering on alphanumeric
        // shredded "अच्छा" -> "अचछ" and "खोलो" -> "खल", neither of
        // which matches the Hindi filler / bare-verb tables. A Hindi
        // acknowledgement then read as an actionable command.
        assert!(!has_actionable_text("अच्छा ठीक है"));
        assert!(!has_actionable_text("हाँ भाई"));
        assert!(has_actionable_text("यूट्यूब खोलो"));
        assert_eq!(classify_speech_signal("खोलो"), SteerSignal::PrepareSession);
    }

    #[test]
    fn hindi_speech_follows_the_same_policy() {
        for (text, signal) in [
            ("Ruko.", SteerSignal::Stop),
            ("Band karo!", SteerSignal::Stop),
            ("रुको।", SteerSignal::Stop),
            ("बंद करो", SteerSignal::Stop),
            ("Ek minute", SteerSignal::Hold),
            ("Zara ruko", SteerSignal::Hold),
            ("Uske baad youtube kholo", SteerSignal::AppendDependency),
            ("Arre matlab", SteerSignal::PrepareSession),
            ("Kholo", SteerSignal::PrepareSession),
            ("YouTube kholo.", SteerSignal::DirectLocal),
            // Closing a tab is not reversible: no speculative DirectLocal
            // head; it runs only as a complete final utterance.
            ("Tab band karo.", SteerSignal::Speech),
            ("Close tab.", SteerSignal::Speech),
            ("Neeche scroll karo.", SteerSignal::DirectLocal),
            ("यूट्यूब खोलो।", SteerSignal::DirectLocal),
            ("Settings kholo.", SteerSignal::Speech),
            ("Ek video dikhao", SteerSignal::Speech),
            ("Band practice kal hai", SteerSignal::Speech),
        ] {
            assert_eq!(classify_speech_signal(text), signal, "{text}");
        }
        // Cancel-previous partials are held, never spawned as a discard fragment.
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("Pichla kaam band karo, ", false), SteerDecision::None);
        // The model still gets the user's own words.
        assert!(matches!(s.on_partial("Ek lamba video dikhao ", false),
            SteerDecision::EmitPartial { full, .. } if full == "Ek lamba video"));
    }

    #[test]
    fn hindi_verb_final_heads_dispatch_speculatively() {
        // "aur" closes the 2-word verb-final head, like "and" closes "open youtube".
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial_adaptive("youtube kholo", false).0, SteerDecision::None);
        let (d, sig) = s.on_partial_adaptive("youtube kholo aur", false);
        assert_eq!(sig, SteerSignal::DirectLocal);
        assert_eq!(d, SteerDecision::EmitPartial {
            full: "youtube kholo".into(), delta: "youtube kholo".into(),
            word_count: 2, is_initial: true,
        });
        // Capture's identical re-call is not double-agreement.
        assert_eq!(s.on_partial_adaptive("youtube kholo aur", false).0, SteerDecision::None);
        // Final with only the trailing conjunction is an end confirmation.
        assert!(!s.finalize_utterance("youtube kholo aur").unwrap().text_changed);

        for (text, head) in [
            ("neeche scroll karo aur", "neeche scroll karo"),
            ("upar scroll karo phir", "upar scroll karo"),
            ("chrome par jao aur", "chrome par jao"),
        ] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, false);
            assert_eq!(sig, SteerSignal::DirectLocal, "{text}");
            assert!(matches!(d, SteerDecision::EmitPartial { ref full, .. } if full == head),
                "{text}: {d:?}");
        }
        // Closing a tab is not reversible: never a speculative head, in
        // either language, however the head is closed.
        for text in ["close tab and", "close tab then", "tab band karo aur", "टैब बंद करो और"] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, false);
            assert_ne!(sig, SteerSignal::DirectLocal, "{text}");
            // A stride EmitPartial to the provider is ordinary speech
            // steering, not a local dispatch; the head alone never emits.
            if let SteerDecision::EmitPartial { word_count, .. } = d {
                assert!(word_count >= 3, "{text}: {d:?}");
            }
        }
        // A following content word may change the destination: no bare head.
        let mut s = IncrementalWordSteerer::new(3);
        let (_, sig) = s.on_partial_adaptive("youtube kholo mrbeast", false);
        assert_ne!(sig, SteerSignal::DirectLocal);
    }

    #[test]
    fn hindi_correction_signals_hold_then_payload_steers() {
        let mut s = IncrementalWordSteerer::new(3);
        // Opening not yet closed: no Hold yet.
        assert!(!matches!(s.on_partial_adaptive("nahi dusra", false).0, SteerDecision::Hold { .. }));
        let (d, sig) = s.on_partial_adaptive("nahi dusra wala kholo", false);
        assert_eq!(sig, SteerSignal::Hold);
        assert!(matches!(d, SteerDecision::Hold { .. }));
        assert!(!s.has_started(), "payload has not steered yet");
        // Payload follows at the normal stride; Hold is not repeated.
        let (d2, sig2) = s.on_partial_adaptive("nahi dusra wala kholo chrome please", false);
        assert_eq!(sig2, SteerSignal::Speech);
        assert!(matches!(d2, SteerDecision::EmitPartial { .. }), "{d2:?}");

        // Stop and hold bypass the stride immediately.
        let mut s = IncrementalWordSteerer::new(3);
        assert!(matches!(s.on_partial_adaptive("ruko", false).0, SteerDecision::Stop { .. }));
        let mut s = IncrementalWordSteerer::new(3);
        assert!(matches!(s.on_partial_adaptive("band karo", false).0, SteerDecision::Stop { .. }));
        let mut s = IncrementalWordSteerer::new(3);
        let (d, sig) = s.on_partial_adaptive("ek minute chrome kholo", false);
        assert_eq!(sig, SteerSignal::Hold);
        assert!(matches!(d, SteerDecision::Hold { .. }));
    }

    #[test]
    fn correction_payload_steers_on_decoder_agreement_not_only_at_final() {
        // The Hold fires on the correction opening; when the next decode
        // agrees on the same hypothesis (capture's agreement repeat), the
        // payload in that hypothesis must steer then -- not wait for the
        // utterance to end or grow.
        let mut s = IncrementalWordSteerer::new(3);
        let (d, sig) = s.on_partial_adaptive("nahi chrome kholo", false);
        assert_eq!(sig, SteerSignal::Hold);
        assert!(matches!(d, SteerDecision::Hold { .. }));
        let (d2, sig2) = s.on_partial_adaptive("nahi chrome kholo", false);
        assert_eq!(sig2, SteerSignal::Speech);
        assert!(matches!(d2, SteerDecision::EmitPartial { .. }), "{d2:?}");
    }

    #[test]
    fn romanian_speech_follows_the_same_policy() {
        for (text, signal) in [
            ("Oprește.", SteerSignal::Stop),
            ("Oprește-te!", SteerSignal::Stop),
            ("Așteaptă puțin", SteerSignal::Hold),
            ("Stai, nu asta", SteerSignal::Hold),
            ("Și apoi deschide WhatsApp", SteerSignal::AppendDependency),
            ("Cât se încarcă, deschide Spotify", SteerSignal::ParallelPrep),
            ("Păi, poți să", SteerSignal::PrepareSession),
            ("Deschide", SteerSignal::PrepareSession),
            ("Deschide calculatorul.", SteerSignal::DirectLocal),
            ("Derulează în jos.", SteerSignal::DirectLocal),
            ("Deschide setările.", SteerSignal::Speech),
            ("Desenează o casă", SteerSignal::Speech),
            ("Oprește muzica", SteerSignal::Speech),
            ("Search AI", SteerSignal::Speech),
        ] {
            assert_eq!(classify_speech_signal(text), signal, "{text}");
        }
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("Uită de sarcina anterioară, ", false), SteerDecision::None);
        assert_eq!(s.on_partial("Nu închide fereastra asta ", false), SteerDecision::None);
        // The model still gets the original words.
        assert!(matches!(s.on_partial("Desenează o casă cu acoperiș ", false),
            SteerDecision::EmitPartial { full, .. } if full == "Desenează o casă"));
    }

    #[test]
    fn typing_mode_waits_for_word_boundary() {
        let mut s = IncrementalWordSteerer::new(3);
        // "open youtube an" has only 2 complete words until space is pressed
        assert_eq!(s.on_partial("open youtube an", true), SteerDecision::None);
        let d = s.on_partial("open youtube and ", true);
        assert!(matches!(d, SteerDecision::EmitPartial { word_count: 3, .. }));
    }

    #[test]
    fn adaptive_policy_handles_stop_hold_filler_prep_two_word_launch_and_dependencies() {
        let mut s = IncrementalWordSteerer::new(3);
        // Filler triggers PrepareSession once without spending a planning turn
        let (d0, sig0) = s.on_partial_adaptive("Uh, can you ", false);
        assert_eq!(sig0, SteerSignal::PrepareSession);
        assert!(matches!(d0, SteerDecision::PrepareSession { .. }));
        // Second filler update coalesces cleanly
        let (d0b, _) = s.on_partial_adaptive("Uh, can you please ", false);
        assert_eq!(d0b, SteerDecision::None);

        // Complete 2-word local command dispatches BEFORE 3 words once boundary arrives!
        let mut s2 = IncrementalWordSteerer::new(3);
        let (d1, sig1) = s2.on_partial_adaptive("Open Calculator.", false);
        assert_eq!(sig1, SteerSignal::DirectLocal);
        assert!(matches!(
            d1,
            SteerDecision::EmitPartial {
                word_count: 2,
                is_initial: true,
                ..
            }
        ));

        // Stop & Hold bypass word stride immediately
        assert_eq!(classify_speech_signal("Stop"), SteerSignal::Stop);
        assert_eq!(classify_speech_signal("Wait, pause it"), SteerSignal::Hold);
        assert_eq!(classify_speech_signal("Actually"), SteerSignal::Hold);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(classify_speech_signal("Actually use Chrome"), SteerSignal::Hold);
        #[cfg(target_os = "linux")]
        for correction in ["Actually use Chrome", "Actually, make it blue", "Wait, open Firefox"] {
            assert_eq!(classify_speech_signal(correction), SteerSignal::Speech, "{correction}");
        }
        assert_eq!(
            classify_speech_signal("And then open WhatsApp"),
            SteerSignal::AppendDependency
        );
        assert_eq!(
            classify_speech_signal("While that loads open Spotify"),
            SteerSignal::ParallelPrep
        );

        // Conversational filler before scratch/discard or incomplete clause starters must NOT fire premature partials!
        let mut s3 = IncrementalWordSteerer::new(3);
        assert_eq!(s3.on_partial("Okay okay scratch this ", false), SteerDecision::None);
        assert_eq!(s3.on_partial("Make sure the ", false), SteerDecision::None);
        assert_eq!(s3.on_partial("Okay now built ", false), SteerDecision::None);
        let d_real = s3.on_partial("Okay now built two boxes ", false);
        assert!(matches!(d_real, SteerDecision::EmitPartial { .. }));
    }

    #[test]
    fn dormant_wake_guard_distinguishes_direct_address_from_side_talk() {
        assert_eq!(
            classify_dormant_wake("Dive, open YouTube", "dive"),
            DormantWakeDecision::Direct {
                command: "open YouTube".into()
            }
        );
        assert_eq!(
            classify_dormant_wake("Hey Dive pause the video", "dive"),
            DormantWakeDecision::Direct {
                command: "pause the video".into()
            }
        );
        assert_eq!(
            classify_dormant_wake("Hey Dive.", "dive"),
            DormantWakeDecision::AmbiguousBare
        );
        // Side talk & third-person references stay dormant!
        for side in [
            "push the Dive repo to GitHub",
            "this is Dive running",
            "Dive is really fast now",
            "Dive branch has twenty commits",
            "what about Dive",
        ] {
            assert_eq!(
                classify_dormant_wake(side, "dive"),
                DormantWakeDecision::None,
                "should ignore side talk: {side}"
            );
        }
    }

    #[test]
    fn d41_emits_equal_length_and_shortened_replacements_and_monotonic_final_revision() {
        let mut s = IncrementalWordSteerer::new(3);
        let (d1, _) = s.on_partial_adaptive("Go to X.", false);
        assert!(matches!(d1, SteerDecision::EmitPartial { ref full, .. } if full == "Go to X."));
        assert_eq!(s.revision(), 1);

        // Equal-length target replacement emits immediately with strictly higher revision!
        let (d2, _) = s.on_partial_adaptive("Go to Excalidraw.", false);
        assert!(matches!(d2, SteerDecision::EmitPartial { ref full, .. } if full == "Go to Excalidraw."));
        assert_eq!(s.revision(), 2);

        // Shortened hypothesis also emits immediately!
        let (d3, _) = s.on_partial_adaptive("Open Docs.", false);
        assert!(matches!(d3, SteerDecision::EmitPartial { ref full, .. } if full == "Open Docs."));
        assert_eq!(s.revision(), 3);

        // Unchanged final still allocates revision 4 BEFORE resetting, with text_changed = false!
        let fin_same = s.finalize_utterance("Open Docs.").unwrap();
        assert_eq!(fin_same.revision, 4);
        assert!(!fin_same.text_changed);
        assert_eq!(s.revision(), 0); // reset happened AFTER revision allocation

        // Changed final after multiple partials allocates strictly higher revision too!
        let mut s2 = IncrementalWordSteerer::new(3);
        let _ = s2.on_partial_adaptive("Open YouTube and show", false);
        let _ = s2.on_partial_adaptive("Open YouTube and show my channels", false);
        let rev_before_final = s2.revision();
        assert!(rev_before_final >= 1);
        let fin_chg = s2
            .finalize_utterance("Open YouTube and show my channels list")
            .unwrap();
        assert_eq!(fin_chg.revision, rev_before_final + 1);
        assert!(fin_chg.text_changed);
    }

    #[test]
    fn d41_agreement_across_hypotheses_releases_short_local_scroll_without_punctuation() {
        let mut s = IncrementalWordSteerer::new(3);
        // First time without trailing space/punct: waits one frame to confirm closed clause
        let (d1, _) = s.on_partial_adaptive("Scroll down", false);
        assert_eq!(d1, SteerDecision::None);
        // Second identical hypothesis confirms agreement -> dispatches early!
        let (d2, sig2) = s.on_partial_adaptive("Scroll down", false);
        assert_eq!(sig2, SteerSignal::DirectLocal);
        assert!(matches!(d2, SteerDecision::EmitPartial { ref full, .. } if full == "Scroll down"));
    }

    #[test]
    fn open_youtube_and_emits_speculative_local_before_provider_stride() {
        let mut s = IncrementalWordSteerer::new(3);
        // One word, then an unclosed 2-word head: no local dispatch yet
        // (bare verb only prepares the session).
        assert!(!matches!(s.on_partial_adaptive("open", false).0, SteerDecision::EmitPartial { .. }));
        assert_eq!(s.on_partial_adaptive("open youtube", false).0, SteerDecision::None);
        // "and" closes the head: dispatch the reversible local action now,
        // at 2 stable words, without waiting for the 3-word provider stride.
        let (d, sig) = s.on_partial_adaptive("open youtube and", false);
        assert_eq!(sig, SteerSignal::DirectLocal);
        assert_eq!(
            d,
            SteerDecision::EmitPartial {
                full: "open youtube".into(),
                delta: "open youtube".into(),
                word_count: 2,
                is_initial: true,
            }
        );
        assert_eq!(s.revision(), 1);
        // Capture's drain re-call with identical text is not double-agreement:
        // no early provider turn for the trailing "and".
        assert_eq!(s.on_partial_adaptive("open youtube and", false).0, SteerDecision::None);
        // Provider stride stays anchored at 3/6: a jump to 6 complete words
        // coalesces to one provider partial carrying the full clause.
        let (d2, sig2) = s.on_partial_adaptive("open youtube and go to mrbeast videos", false);
        assert_eq!(sig2, SteerSignal::Speech);
        assert!(matches!(
            d2,
            SteerDecision::EmitPartial { ref full, word_count: 6, is_initial: false, .. }
                if full == "open youtube and go to mrbeast"
        ));
        assert_eq!(s.revision(), 2);

        // Scroll / switch heads dispatch the same way; ambiguous or negated
        // heads never do.
        for (text, head) in [
            ("scroll down and", "scroll down"),
            ("launch github then", "launch github"),
            ("switch to spotify and", "switch to spotify"),
        ] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, false);
            assert_eq!(sig, SteerSignal::DirectLocal, "{text}");
            assert!(matches!(d, SteerDecision::EmitPartial { ref full, .. } if full == head), "{text}: {d:?}");
        }
        for text in ["open google and", "open file and", "don't open youtube and", "open the and"] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, false);
            assert_ne!(sig, SteerSignal::DirectLocal, "{text}");
            assert!(!matches!(d, SteerDecision::EmitPartial { word_count: 2, .. }), "{text}: {d:?}");
        }

        // Final after only a trailing conjunction is an end confirmation,
        // not duplicate local work.
        let mut s = IncrementalWordSteerer::new(3);
        let _ = s.on_partial_adaptive("open youtube and", false);
        let fin = s.finalize_utterance("open youtube and").unwrap();
        assert!(!fin.text_changed);
        assert_eq!(fin.revision, 2);
    }

    #[test]
    fn correction_prefix_emits_revision_signal_immediately_payload_later() {
        let mut s = IncrementalWordSteerer::new(3);
        // Prefix alone is not yet stable/complete: no Hold signal yet.
        assert!(!matches!(s.on_partial_adaptive("no, i", false).0, SteerDecision::Hold { .. }));
        // As soon as the correction prefix is closed by the next token, the
        // Hold revision signal fires -- before any payload stride/final.
        let (d, sig) = s.on_partial_adaptive("no, i said switch", false);
        assert_eq!(sig, SteerSignal::Hold);
        assert!(matches!(d, SteerDecision::Hold { .. }));
        assert_eq!(s.revision(), 1);
        assert!(!s.has_started(), "payload has not steered yet");
        // Payload follows as the next revision, carrying a payload
        // word past the marker: a marker-only slice ("no, i said")
        // fails capture's audience re-gate and re-cuts forever.
        let (d2, sig2) = s.on_partial_adaptive("no, i said switch to chrome instead", false);
        assert_eq!(sig2, SteerSignal::Speech);
        assert!(matches!(
            d2,
            SteerDecision::EmitPartial { ref full, is_initial: true, .. }
                if full == "no, i said switch"
        ));
        assert_eq!(s.revision(), 2);

        // "Actually <payload>" signals once, then the payload steers; the
        // signal is not repeated for later hypotheses of the same utterance.
        let mut s = IncrementalWordSteerer::new(3);
        let (d, sig) = s.on_partial_adaptive("actually use chrome", false);
        assert_eq!((sig, s.revision()), (SteerSignal::Hold, 1));
        assert!(matches!(d, SteerDecision::Hold { .. }));
        let (d2, _) = s.on_partial_adaptive("actually use chrome instead please", false);
        assert!(matches!(d2, SteerDecision::EmitPartial { .. }), "{d2:?}");
        assert_eq!(s.revision(), 2);
    }

    #[test]
    fn trailing_token_releases_on_stable_prefix_agreement() {
        // Typing mode: no trailing space, but the identical buffer agreed
        // twice, so the trailing token is stable and the stride fires.
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("draw a circle", true), SteerDecision::None);
        assert!(matches!(
            s.on_partial("draw a circle", true),
            SteerDecision::EmitPartial { ref full, word_count: 3, .. } if full == "draw a circle"
        ));
        // A shortened hypothesis that is a prefix of the previous one also
        // releases its trailing token (decoder revised the tail away), so the
        // divergence revision carries the agreed token instead of dropping it.
        let mut s = IncrementalWordSteerer::new(3);
        let _ = s.on_partial("open youtube and go to mrbeast ", false);
        let _ = s.on_partial("open youtube and go to mrbeast ", false);
        assert_eq!(s.on_partial("open youtube and go to mrbeast videos and", false), SteerDecision::None);
        assert!(matches!(
            s.on_partial("open youtube and go to", false),
            SteerDecision::EmitPartial { ref full, word_count: 5, .. }
                if full == "open youtube and go to"
        ));
        // A genuinely new trailing token stays held.
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("draw a circ", false), SteerDecision::None);
        assert_eq!(s.on_partial("draw a circle", false), SteerDecision::None);
    }

    #[test]
    fn holds_oh_scratch_and_mid_sentence_corrections_until_final_silence() {
        let mut s = IncrementalWordSteerer::new(3);
        assert_eq!(s.on_partial("Oh, scratch a ", false), SteerDecision::None);
        assert_eq!(s.on_partial("Oh, scratch everything ", false), SteerDecision::None);
        let fin = s
            .finalize_utterance("Oh, scratch everything. Go to notifications.")
            .unwrap();
        assert_eq!(fin.full, "Oh, scratch everything. Go to notifications.");

        let mut s2 = IncrementalWordSteerer::new(3);
        assert_eq!(s2.on_partial("No, I said ", false), SteerDecision::None);
        assert_eq!(
            s2.on_partial("No, I said switch the account to ", false),
            SteerDecision::None
        );
        let fin2 = s2
            .finalize_utterance("No, I said switch the account to GameSome.")
            .unwrap();
        assert_eq!(fin2.full, "No, I said switch the account to GameSome.");
        assert!(fin2.text_changed);
    }

    #[test]
    fn repeated_and_hinglish_stops_cancel_once() {
        for text in [
            "ruko ruko", "band karo band karo", "रुको रुको", "stop kar do",
            "sab band kar do", "sab band karo", "bas bas", "okay stop",
            "stop stop stop stop", "arre ruko na",
        ] {
            assert_eq!(classify_speech_signal(text), SteerSignal::Stop, "{text}");
            let mut s = IncrementalWordSteerer::new(3);
            assert!(
                matches!(s.on_partial_adaptive(text, false).0, SteerDecision::Stop { .. }),
                "{text}"
            );
            // The same stop re-emitted by the decoder never re-dispatches.
            assert_eq!(s.on_partial_adaptive(text, false).0, SteerDecision::None, "{text}");
            let fin = s.finalize_utterance(text).unwrap();
            assert!(!fin.text_changed && fin.delta.is_none(), "{text}: {fin:?}");
        }
        for text in ["stop the music", "tab band karo", "don't stop", "band practice kal hai"] {
            assert_ne!(classify_speech_signal(text), SteerSignal::Stop, "{text}");
        }
    }

    #[test]
    fn correction_openings_signal_hold_before_the_payload() {
        for text in [
            "no no use chrome", "wait wait open chrome", "no, that's wrong use chrome",
            "scratch this open chrome", "cancel that open chrome",
            "don't do that use chrome", "galat hai dusra wala kholo",
            "yeh wala nahi dusra kholo",
        ] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, false);
            assert_eq!(sig, SteerSignal::Hold, "{text}: {d:?}");
            assert!(matches!(d, SteerDecision::Hold { .. }), "{text}: {d:?}");
            assert!(!s.has_started(), "{text}: payload must not steer yet");
        }
    }

    #[test]
    fn second_correction_in_one_utterance_signals_hold_again() {
        let mut s = IncrementalWordSteerer::new(3);
        assert!(matches!(
            s.on_partial_adaptive("no, i said switch", false).0,
            SteerDecision::Hold { .. }
        ));
        let _ = s.on_partial_adaptive("no, i said switch to chrome instead", false);
        let (d, sig) = s.on_partial_adaptive(
            "no, i said switch to chrome instead no wait firefox please",
            false,
        );
        assert_eq!(sig, SteerSignal::Hold, "{d:?}");
        assert!(matches!(d, SteerDecision::Hold { .. }), "{d:?}");
    }

    #[test]
    fn filler_led_heads_dispatch_locally() {
        for (text, head) in [
            ("please open youtube and", "please open youtube"),
            ("hey open youtube and", "hey open youtube"),
            ("okay scroll down and", "okay scroll down"),
            ("bhai youtube kholo aur", "bhai youtube kholo"),
        ] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, false);
            assert_eq!(sig, SteerSignal::DirectLocal, "{text}: {d:?}");
            assert!(
                matches!(&d, SteerDecision::EmitPartial { full, .. } if full == head),
                "{text}: {d:?}"
            );
        }
        // A negated head behind a filler still never dispatches.
        let mut s = IncrementalWordSteerer::new(3);
        assert_ne!(
            s.on_partial_adaptive("please youtube mat kholo aur", false).1,
            SteerSignal::DirectLocal
        );
    }

    #[test]
    fn conjunction_only_delta_is_not_a_provider_turn() {
        let mut s = IncrementalWordSteerer::new(3);
        let (d, sig) = s.on_partial_adaptive("open youtube and", false);
        assert_eq!(sig, SteerSignal::DirectLocal);
        assert!(matches!(d, SteerDecision::EmitPartial { .. }));
        // Next hypothesis only closes "and": no wasted provider turn.
        assert_eq!(s.on_partial_adaptive("open youtube and go", false).0, SteerDecision::None);
        // Real payload at the next stride boundary steers with full delta.
        let (d, _) = s.on_partial_adaptive("open youtube and go to mrbeast videos", false);
        assert!(
            matches!(&d, SteerDecision::EmitPartial { delta, word_count: 6, .. }
                if delta == "and go to mrbeast"),
            "{d:?}"
        );
    }

    #[test]
    fn trailing_filler_final_is_an_end_confirmation_not_duplicate_work() {
        for fin in [
            "open youtube now", "open youtube abhi", "open youtube bhai",
            "open youtube please",
        ] {
            let mut s = IncrementalWordSteerer::new(3);
            let _ = s.on_partial_adaptive("open youtube and", false);
            let fin = s.finalize_utterance(fin).unwrap();
            assert!(!fin.text_changed && fin.delta.is_none(), "{fin:?}");
        }
        let mut s = IncrementalWordSteerer::new(3);
        let _ = s.on_partial_adaptive("youtube kholo aur", false);
        let fin = s.finalize_utterance("youtube kholo abhi").unwrap();
        assert!(!fin.text_changed && fin.delta.is_none(), "{fin:?}");
    }

    #[test]
    fn first_correction_payload_is_not_a_second_correction() {
        // "dusra wala" here is the payload of the first correction; it
        // must not signal a second Hold before it has even steered.
        let mut s = IncrementalWordSteerer::new(3);
        assert!(matches!(
            s.on_partial_adaptive("no i said dusra wala kholo", false).0,
            SteerDecision::Hold { .. }
        ));
        let (d, _) = s.on_partial_adaptive("no i said dusra wala kholo chrome", false);
        assert!(!matches!(d, SteerDecision::Hold { .. }), "{d:?}");
    }

    #[test]
    fn command_after_a_stop_in_the_same_utterance_still_finalizes() {
        // "ruko" cancels, then the payload in the same breath is a new
        // instruction, not an end confirmation of the stop.
        let mut s = IncrementalWordSteerer::new(3);
        assert!(matches!(
            s.on_partial_adaptive("ruko", false).0,
            SteerDecision::Stop { .. }
        ));
        let fin = s.finalize_utterance("ruko chrome kholo").unwrap();
        assert!(fin.text_changed, "{fin:?}");
        assert_eq!(fin.delta.as_deref(), Some("ruko chrome kholo"));
        // The bare stop repeated at final stays a confirmation.
        let mut s = IncrementalWordSteerer::new(3);
        let _ = s.on_partial_adaptive("ruko", false);
        let fin = s.finalize_utterance("ruko").unwrap();
        assert!(!fin.text_changed && fin.delta.is_none(), "{fin:?}");
    }

    #[test]
    fn lead_words_do_not_consume_the_stride_or_mask_stop_and_correction() {
        // Capture passes require_word_boundary=true. The stride slice
        // counted lead words, so it cut these steerable hypotheses to
        // a meaningless head ("arre matlab youtube", "hey dive
        // youtube", "uh can you") that capture rejected and reset --
        // agreement repeats re-cut the same slice forever and nothing
        // steered until final silence. The first slice must carry
        // two payload words past the lead.
        for text in [
            "arre matlab youtube kholo",
            "hey dive youtube kholo",
            "uh can you open youtube",
            "please okay open youtube",
            "i want you to open youtube",
            "अरे मतलब youtube kholo",
        ] {
            let mut s = IncrementalWordSteerer::new(3);
            let _ = s.on_partial_adaptive(text, true);
            let (decision, _) = s.on_partial_adaptive(text, true);
            assert!(
                matches!(&decision, SteerDecision::EmitPartial { full, .. } if full == text),
                "{text}: {decision:?}"
            );
        }
        // A preparatory lead must not mask an immediate stop or a
        // correction hold: the payload decides.
        for text in ["arre matlab ruko", "matlab band karo", "अरे मतलब रुको"] {
            let mut s = IncrementalWordSteerer::new(3);
            let (decision, signal) = s.on_partial_adaptive(text, true);
            assert_eq!(signal, SteerSignal::Stop, "{text}");
            assert!(matches!(decision, SteerDecision::Stop { .. }), "{text}: {decision:?}");
        }
        let mut s = IncrementalWordSteerer::new(3);
        let (decision, signal) =
            s.on_partial_adaptive("arre matlab nahi dusra wala kholo", true);
        assert_eq!(signal, SteerSignal::Hold);
        assert!(matches!(decision, SteerDecision::Hold { .. }), "{decision:?}");
        // Negated payload after the lead is still not a command head.
        let mut s = IncrementalWordSteerer::new(3);
        let _ = s.on_partial_adaptive("arre matlab youtube mat kholo", true);
        let (decision, signal) =
            s.on_partial_adaptive("arre matlab youtube mat kholo", true);
        assert_ne!(signal, SteerSignal::DirectLocal, "{decision:?}");
    }

    #[test]
    fn rollback_of_a_rejected_slice_preserves_utterance_state() {
        // Capture suppresses a slice the audience gate rejects.
        // Resetting for that also cleared correction/stop/stable
        // state; rollback must keep the utterance so the agreement
        // repeat re-emits the payload without re-signalling Hold.
        let mut s = IncrementalWordSteerer::new(3);
        let (decision, _) = s.on_partial_adaptive("nahi chrome kholo", true);
        assert!(matches!(decision, SteerDecision::Hold { .. }), "{decision:?}");
        let (decision, _) = s.on_partial_adaptive("nahi chrome kholo", true);
        assert!(matches!(decision, SteerDecision::EmitPartial { .. }), "{decision:?}");
        s.rollback_emitted();
        assert!(!s.has_started());
        let (decision, signal) = s.on_partial_adaptive("nahi chrome kholo", true);
        assert_ne!(signal, SteerSignal::Hold, "correction must not re-signal");
        assert!(matches!(decision, SteerDecision::EmitPartial { .. }), "{decision:?}");
        // Final delta still carries the whole payload after rollback.
        s.rollback_emitted();
        let fin = s.finalize_utterance("nahi chrome kholo").unwrap();
        assert_eq!(fin.delta.as_deref(), Some("nahi chrome kholo"));
    }

    #[test]
    fn hindi_copula_and_confirmation_are_not_delta_filler() {
        // "hai" completes the question; dropping it loses the utterance tail.
        let mut s = IncrementalWordSteerer::new(3);
        let _ = s.on_partial_adaptive("yeh video kahan ", false);
        let fin = s.finalize_utterance("yeh video kahan hai").unwrap();
        assert!(fin.text_changed, "{fin:?}");
        assert_eq!(fin.delta.as_deref(), Some("hai"));
        // "theek hai" / "okay" are confirmations, not conjunctions.
        for tail in ["theek hai", "okay"] {
            let mut s = IncrementalWordSteerer::new(3);
            let _ = s.on_partial_adaptive("open youtube and", false);
            let fin = s
                .finalize_utterance(&format!("open youtube {tail}"))
                .unwrap();
            assert!(fin.text_changed, "{tail}: {fin:?}");
        }
    }

    #[test]
    fn devanagari_conjunctions_and_danda_close_a_realtime_head() {
        // A Devanagari conjunction closes a verb-final head exactly
        // like "aur": without it the speculative local dispatch
        // waited for final silence in Devanagari only.
        for text in ["यूट्यूब खोलो और", "यूट्यूब खोलो ना", "youtube kholo bhai"] {
            let mut s = IncrementalWordSteerer::new(3);
            let (decision, signal) = s.on_partial_adaptive(text, true);
            assert_eq!(signal, SteerSignal::DirectLocal, "{text}: {decision:?}");
            assert!(matches!(decision, SteerDecision::EmitPartial { .. }), "{text}");
        }
        // The danda is a word boundary: a finished Devanagari
        // command must not wait for a repeat hypothesis.
        let mut s = IncrementalWordSteerer::new(3);
        let (decision, signal) = s.on_partial_adaptive("यूट्यूब खोलो।", true);
        assert!(matches!(decision, SteerDecision::EmitPartial { .. }), "{decision:?}");
        assert_eq!(signal, SteerSignal::DirectLocal);
        // Correction markers punctuated with a danda still hold.
        let mut s = IncrementalWordSteerer::new(3);
        let (decision, signal) = s.on_partial_adaptive("नहीं। दूसरा वाला खोलो", true);
        assert_eq!(signal, SteerSignal::Hold, "{decision:?}");
        // Devanagari/fullwidth digits are the same token as ASCII:
        // a script flip between hypotheses is agreement, not a
        // divergence revision.
        assert!(norm_token_eq("२", "2"));
        assert!(norm_token_eq("ｙｏｕｔｕｂｅ", "youtube"));
        assert!(norm_token_eq("खोलो।", "खोलो"));
    }

    #[test]
    fn hindi_spelling_variants_are_agreement_not_divergence() {
        // Successive hypotheses flip nukta / chandrabindu / format
        // controls freely ("ज़रा" -> "जरा", "हैं" -> "हैँ", a ZWNJ
        // appearing inside "रुको"). Counting those as divergence
        // broke the stable prefix and re-steered the same words.
        // The overlap dedupe already canonicalised them; the
        // agreement comparison must use the same identity.
        for (a, b) in [
            ("ज़रा", "जरा"),
            ("\u{095b}रा", "जरा"),
            ("हैं", "हैँ"),
            ("रु\u{200c}को", "रुको"),
            ("खो\u{200d}लो", "खोलो"),
        ] {
            assert!(norm_token_eq(a, b), "{a:?} vs {b:?}");
            assert_eq!(norm_token(a), norm_token(b), "{a:?} vs {b:?}");
        }
    }
    #[test]
    fn backchannel_never_steers_and_clause_growing_out_of_it_does() {
        for text in ["hmm", "okay", "got it", "thank you", "theek hai", "haan", "हाँ",
                     "ठीक है", "acha theek hai", "okay okay"] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, true);
            assert_eq!(d, SteerDecision::None, "{text}");
            assert_eq!(sig, SteerSignal::PrepareSession, "{text}");
            assert!(!s.has_started(), "{text}");
        }
        // The clause behind the acknowledgement steers normally.
        let mut s = IncrementalWordSteerer::new(3);
        let _ = s.on_partial_adaptive("hmm", true);
        let (d, _) = s.on_partial_adaptive("hmm open chrome please ", true);
        assert!(matches!(d, SteerDecision::EmitPartial { .. }), "{d:?}");
        // Answers are not backchannel.
        assert!(!crate::audience::backchannel("yes"));
        assert!(!crate::audience::backchannel("no"));
        assert!(!crate::audience::backchannel("okay stop"));
    }

    #[test]
    fn tail_control_clause_has_priority_over_the_clause_before_it() {
        for text in ["search cats. Stop.", "chrome kholo. Ruko.", "open chrome, stop",
                     "open chrome. Never mind.", "yeah stop", "hmm stop", "theek hai band karo"] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, true);
            assert_eq!(sig, SteerSignal::Stop, "{text}: {d:?}");
            assert!(matches!(d, SteerDecision::Stop { .. }), "{text}: {d:?}");
            // Re-emitted stop never re-dispatches.
            assert_eq!(s.on_partial_adaptive(text, true).0, SteerDecision::None, "{text}");
        }
        // Reported speech and stop-as-object are not control clauses.
        for text in ["he said stop", "stop the music", "don't stop", "search cats, stop the music"] {
            let mut s = IncrementalWordSteerer::new(3);
            assert_ne!(s.on_partial_adaptive(text, true).1, SteerSignal::Stop, "{text}");
        }
        // Tail hold pauses once; the clause before it is preserved
        // in the hypothesis and steers with what follows.
        let mut s = IncrementalWordSteerer::new(3);
        let (d, sig) = s.on_partial_adaptive("open chrome. Wait.", true);
        assert_eq!(sig, SteerSignal::Hold, "{d:?}");
        assert!(matches!(d, SteerDecision::Hold { .. }), "{d:?}");
        let (d, _) = s.on_partial_adaptive("open chrome. Wait. Firefox kholo please ", true);
        assert!(
            matches!(&d, SteerDecision::EmitPartial { full, .. } if full.contains("chrome") && full.contains("Firefox")),
            "{d:?}"
        );
        assert_eq!(classify_speech_signal("hmm wait"), SteerSignal::Hold);
        assert_eq!(classify_speech_signal("acha ek minute"), SteerSignal::Hold);
        assert_eq!(classify_speech_signal("right, wait"), SteerSignal::Hold);
        assert_ne!(classify_speech_signal("right click"), SteerSignal::Hold);
    }

    #[test]
    fn natural_correction_openings_signal_hold_before_payload() {
        for text in ["sorry, use chrome", "sorry firefox wala kholo", "not chrome, firefox",
                     "instead of chrome, firefox", "rather firefox please",
                     "galat, chrome kholo", "what i meant was chrome",
                     "change that to firefox", "hmm actually use chrome",
                     "chrome nahi dusra wala kholo"] {
            let mut s = IncrementalWordSteerer::new(3);
            let (d, sig) = s.on_partial_adaptive(text, true);
            assert_eq!(sig, SteerSignal::Hold, "{text}: {d:?}");
            assert!(matches!(d, SteerDecision::Hold { .. }), "{text}: {d:?}");
            assert!(!s.has_started(), "{text}: payload must not steer yet");
        }
        // Bare apology / deferral is not a correction.
        for text in ["sorry", "not now"] {
            let mut s = IncrementalWordSteerer::new(3);
            assert_ne!(s.on_partial_adaptive(text, true).1, SteerSignal::Hold, "{text}");
        }
    }

}
