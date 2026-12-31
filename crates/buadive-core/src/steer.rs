use crate::AppCommand;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, Notify};

/// Formal priority ordering so Stop and voice corrections NEVER wait behind screenshots or compaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum ControlPriority {
    EmergencyStop = 0,
    CorrectionOrHold = 1,
    DesktopExecution = 2,
    UiaUpdate = 3,
    VisualCapture = 4,
    BackgroundVerify = 5,
    MemoryCompaction = 6,
}

/// Adaptive speech/steering intent classification from DIVE2.md.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerSignal {
    #[default]
    Speech,
    Stop,
    Hold,
    PrepareSession,
    DirectLocal,
    AppendDependency,
    ParallelPrep,
    /// Explicit end-of-utterance notification emitted even when final text equals the last partial.
    UtteranceEnd,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerSource {
    VoicePartial,
    VoiceFinal,
    TextPartial,
    TextFinal,
    DomChange,
    SystemRecovery,
}

fn default_true_bool() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SteerEvent {
    pub source: SteerSource,
    #[serde(default)]
    pub session: Option<u64>,
    /// A mic session can contain several independent utterances.
    #[serde(default)]
    pub utterance: Option<u64>,
    /// Monotonic revision counter within an utterance (replaces only `provisional_tail`).
    #[serde(default)]
    pub revision: u64,
    /// Separate monotonic generation that advances ONLY when existing work becomes invalid
    /// (target replacement, cancellation, or reversal). Simple additive extensions retain it.
    #[serde(default)]
    pub intent_generation: u64,
    /// Queue boundary for Stop, independent of plan revisions within a task.
    #[serde(skip)]
    pub queued_epoch: Option<u64>,
    /// Whether this event's transcript text changed relative to the previous emitted event
    /// in the same utterance (false on unchanged final end-of-utterance confirmations).
    #[serde(default = "default_true_bool")]
    pub text_changed: bool,
    /// Full cumulative user utterance (for voice/text) or concise DOM diff summary
    pub text: String,
    /// Earlier finalized/committed clause prefix preserved intact across revisions.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stable_prefix: String,
    /// Active provisional tail that ASR revisions may update without duplicating clauses.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub provisional_tail: String,
    /// Original unnormalized ASR transcript before optional contextual speech correction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_transcript: Option<String>,
    /// Incremental words newly added since last steer (if any)
    pub delta: Option<String>,
    pub word_count: usize,
    pub is_final: bool,
    #[serde(default)]
    pub signal: SteerSignal,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speech_onset_ms: Option<u64>,
    /// Monotonic 16 kHz PCM sample offset from session start when this event was emitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_sample_offset: Option<u64>,
    /// Monotonic timestamp (ms since session start) of the last voiced audio frame in this utterance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_voiced_ms: Option<u64>,
    pub timestamp: DateTime<Utc>,
}

impl SteerEvent {
    pub fn voice_partial(full: impl Into<String>, delta: impl Into<String>, words: usize) -> Self {
        let text = full.into();
        let provisional_tail = text.clone();
        Self {
            session: None,
            utterance: None,
            revision: 1,
            intent_generation: 0,
            queued_epoch: None,
            text_changed: true,
            source: SteerSource::VoicePartial,
            text,
            stable_prefix: String::new(),
            provisional_tail,
            raw_transcript: None,
            delta: Some(delta.into()),
            word_count: words,
            is_final: false,
            signal: SteerSignal::Speech,
            speech_onset_ms: None,
            audio_sample_offset: None,
            last_voiced_ms: None,
            timestamp: Utc::now(),
        }
    }

    pub fn voice_final(full: impl Into<String>, words: usize) -> Self {
        let text = full.into();
        let stable_prefix = text.clone();
        Self {
            session: None,
            utterance: None,
            revision: 1,
            intent_generation: 0,
            queued_epoch: None,
            text_changed: true,
            source: SteerSource::VoiceFinal,
            text,
            stable_prefix,
            provisional_tail: String::new(),
            raw_transcript: None,
            delta: None,
            word_count: words,
            is_final: true,
            signal: SteerSignal::Speech,
            speech_onset_ms: None,
            audio_sample_offset: None,
            last_voiced_ms: None,
            timestamp: Utc::now(),
        }
    }

    /// Explicit end-of-utterance confirmation emitted even when final text equals the last partial.
    /// Marks `is_final = true` and `text_changed = false` so pending-speech states wake immediately
    /// without replaying or restarting already-running work.
    pub fn utterance_end(full: impl Into<String>, words: usize, revision: u64) -> Self {
        let text = full.into();
        let stable_prefix = text.clone();
        Self {
            session: None,
            utterance: None,
            revision,
            intent_generation: 0,
            queued_epoch: None,
            text_changed: false,
            source: SteerSource::VoiceFinal,
            text,
            stable_prefix,
            provisional_tail: String::new(),
            raw_transcript: None,
            delta: None,
            word_count: words,
            is_final: true,
            signal: SteerSignal::UtteranceEnd,
            speech_onset_ms: None,
            audio_sample_offset: None,
            last_voiced_ms: None,
            timestamp: Utc::now(),
        }
    }

    pub fn text_partial(full: impl Into<String>, delta: impl Into<String>, words: usize) -> Self {
        let text = full.into();
        let provisional_tail = text.clone();
        Self {
            session: None,
            utterance: None,
            revision: 1,
            intent_generation: 0,
            queued_epoch: None,
            text_changed: true,
            source: SteerSource::TextPartial,
            text,
            stable_prefix: String::new(),
            provisional_tail,
            raw_transcript: None,
            delta: Some(delta.into()),
            word_count: words,
            is_final: false,
            signal: SteerSignal::Speech,
            speech_onset_ms: None,
            audio_sample_offset: None,
            last_voiced_ms: None,
            timestamp: Utc::now(),
        }
    }

    pub fn text_final(full: impl Into<String>, words: usize) -> Self {
        let text = full.into();
        let stable_prefix = text.clone();
        Self {
            session: None,
            utterance: None,
            revision: 1,
            intent_generation: 0,
            queued_epoch: None,
            text_changed: true,
            source: SteerSource::TextFinal,
            text,
            stable_prefix,
            provisional_tail: String::new(),
            raw_transcript: None,
            delta: None,
            word_count: words,
            is_final: true,
            signal: SteerSignal::Speech,
            speech_onset_ms: None,
            audio_sample_offset: None,
            last_voiced_ms: None,
            timestamp: Utc::now(),
        }
    }

    pub fn dom_change(diff: impl Into<String>) -> Self {
        let text = diff.into();
        let word_count = text.split_whitespace().count();
        Self {
            session: None,
            utterance: None,
            revision: 0,
            intent_generation: 0,
            queued_epoch: None,
            text_changed: true,
            source: SteerSource::DomChange,
            text,
            stable_prefix: String::new(),
            provisional_tail: String::new(),
            raw_transcript: None,
            delta: None,
            word_count,
            is_final: false,
            signal: SteerSignal::Speech,
            speech_onset_ms: None,
            audio_sample_offset: None,
            last_voiced_ms: None,
            timestamp: Utc::now(),
        }
    }

    pub fn prepare_session(raw: impl Into<String>) -> Self {
        let raw_s = raw.into();
        let wc = raw_s.split_whitespace().count();
        Self {
            session: None,
            utterance: None,
            revision: 0,
            intent_generation: 0,
            queued_epoch: None,
            text_changed: true,
            source: SteerSource::SystemRecovery,
            text: raw_s.clone(),
            stable_prefix: String::new(),
            provisional_tail: raw_s.clone(),
            raw_transcript: Some(raw_s),
            delta: None,
            word_count: wc,
            is_final: false,
            signal: SteerSignal::PrepareSession,
            speech_onset_ms: None,
            audio_sample_offset: None,
            last_voiced_ms: None,
            timestamp: Utc::now(),
        }
    }

    pub fn with_revision(mut self, revision: u64) -> Self {
        self.revision = revision;
        self
    }

    pub fn with_intent_generation(mut self, generation: u64) -> Self {
        self.intent_generation = generation;
        self
    }

    pub fn with_text_changed(mut self, changed: bool) -> Self {
        self.text_changed = changed;
        self
    }

    pub fn with_audio_sample_offset(mut self, offset: u64) -> Self {
        self.audio_sample_offset = Some(offset);
        self
    }

    pub fn with_last_voiced_ms(mut self, ms: u64) -> Self {
        self.last_voiced_ms = Some(ms);
        self
    }

    pub fn with_prefix_tail(
        mut self,
        stable_prefix: impl Into<String>,
        provisional_tail: impl Into<String>,
    ) -> Self {
        self.stable_prefix = stable_prefix.into();
        self.provisional_tail = provisional_tail.into();
        self
    }

    pub fn with_raw_transcript(mut self, raw: impl Into<String>) -> Self {
        self.raw_transcript = Some(raw.into());
        self
    }

    pub fn with_signal(mut self, signal: SteerSignal) -> Self {
        self.signal = signal;
        self
    }

    pub fn with_speech_onset_ms(mut self, onset_ms: u64) -> Self {
        self.speech_onset_ms = Some(onset_ms);
        self
    }

    /// Replaces only the provisional tail on an ASR correction while preserving any finalized prefix.
    pub fn apply_provisional_revision(&mut self, next_tail: &str, revision: u64, is_final: bool) {
        let tail = next_tail.trim();
        self.revision = revision.max(self.revision.saturating_add(1));
        self.is_final = is_final;
        if is_final {
            let merged = if self.stable_prefix.trim().is_empty() {
                tail.to_string()
            } else if tail.is_empty() {
                self.stable_prefix.trim().to_string()
            } else {
                format!("{} {}", self.stable_prefix.trim(), tail)
            };
            self.stable_prefix = merged.clone();
            self.provisional_tail.clear();
            self.text = merged;
        } else {
            self.provisional_tail = tail.to_string();
            self.text = if self.stable_prefix.trim().is_empty() {
                tail.to_string()
            } else if tail.is_empty() {
                self.stable_prefix.trim().to_string()
            } else {
                format!("{} {}", self.stable_prefix.trim(), tail)
            };
        }
        self.word_count = self.text.split_whitespace().count();
        self.timestamp = Utc::now();
    }

    pub fn priority(&self) -> ControlPriority {
        match self.signal {
            SteerSignal::Stop => ControlPriority::EmergencyStop,
            SteerSignal::Hold => ControlPriority::CorrectionOrHold,
            _ => match self.source {
                SteerSource::DomChange => ControlPriority::UiaUpdate,
                SteerSource::SystemRecovery => ControlPriority::CorrectionOrHold,
                _ => ControlPriority::CorrectionOrHold,
            },
        }
    }

    pub fn in_session(mut self, session: u64) -> Self {
        self.session = Some(session);
        self.utterance = Some(session);
        self
    }

    pub fn in_utterance(mut self, id: u64) -> Self {
        self.utterance = Some(id);
        self
    }

    pub fn extends(&self, earlier: &Self) -> bool {
        if earlier.is_final
            || self.utterance.is_none()
            || self.utterance != earlier.utterance
            || self.session != earlier.session
        {
            return false;
        }
        // Compare the texts themselves, not the caller-supplied word_count
        // fields, and ignore edge punctuation/case ASR partials gain and lose
        // as they grow ("YouTube kholo," -> "youtube kholo aur …",
        // "यूट्यूब खोलो।" -> "यूट्यूब खोलो और …"): neither may turn an
        // extension into a correction that restarts the work.
        fn kept(c: char) -> bool {
            c.is_alphanumeric()
                || (matches!(c, '\u{0900}'..='\u{097F}')
                    && !matches!(c, '\u{0964}' | '\u{0965}'))
        }
        fn tokens(text: &str) -> Vec<&str> {
            text.split_whitespace()
                .filter(|word| word.chars().any(kept))
                .collect()
        }
        fn token_eq(a: &str, b: &str) -> bool {
            // Only edge punctuation is ASR noise ("kholo," -> "kholo").
            // Internal punctuation is meaning: stripping it everywhere
            // would call a correction an extension ("volume 3.5" ->
            // "volume 35 …", "don't" -> "dont …").
            let mut a = a
                .trim_matches(|c| !kept(c))
                .chars()
                .flat_map(char::to_lowercase);
            let mut b = b
                .trim_matches(|c| !kept(c))
                .chars()
                .flat_map(char::to_lowercase);
            loop {
                match (a.next(), b.next()) {
                    (None, None) => return true,
                    (Some(x), Some(y)) if x == y => {}
                    _ => return false,
                }
            }
        }
        let earlier_tokens = tokens(&earlier.text);
        let tokens = tokens(&self.text);
        // A punctuation-only partial has no tokens and would vacuously
        // prefix-match anything; it extends nothing.
        !earlier_tokens.is_empty()
            && tokens.len() > earlier_tokens.len()
            && earlier_tokens.iter().zip(&tokens).all(|(a, b)| token_eq(a, b))
    }

    pub fn intent(&self) -> Intent { classify_intent(&self.text) }
    pub fn is_user_intent(&self) -> bool {
        matches!(
            self.source,
            SteerSource::VoicePartial
                | SteerSource::VoiceFinal
                | SteerSource::TextPartial
                | SteerSource::TextFinal
        )
    }
}

/// Chat vs job: fail-closed. Only a positive imperative is a Job;
/// greetings, questions, mentions, fragments are Chat and must never act.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent { Chat, Job, Control }

pub fn classify_intent(text: &str) -> Intent {
    let lower = text.trim().to_ascii_lowercase();
    let clean: String = lower.chars().map(|c| if c.is_alphanumeric() || c=='\'' { c } else { ' ' }).collect();
    let words: Vec<&str> = clean.split_whitespace().collect();
    if words.is_empty() { return Intent::Chat; }
    if matches!(words.as_slice(), ["stop"]|["cancel"]|["pause"]|["resume"]|["wait"]|["hold","on"]|["ruk"]|["ruko"]|["band","karo"]) { return Intent::Control; }
    // Questions are chat, except polite imperative "can/could/will you <verb>".
    let polite = matches!(words.first(), Some(&"can"|&"could"|&"will"|&"would")) && words.get(1)==Some(&"you");
    if lower.contains('?') && !polite { return Intent::Chat; }
    if matches!(words.first(), Some(&"how"|&"what"|&"why"|&"when"|&"where"|&"who"|&"which"|&"is"|&"are"|&"do"|&"does"|&"did")) && !polite { return Intent::Chat; }
    if matches!(words.first(), Some(&"hey"|&"hi"|&"hello"|&"yo"|&"bro"|&"brh"|&"thanks"|&"thank"|&"ok"|&"okay"|&"yeah"|&"yes"|&"no"|&"lol"|&"haha")) {
        // Greeting lead only becomes job if an imperative follows it.
        let rest = &words[1..];
        return if rest.first().is_some_and(|w| is_imperative(w)) && rest.len()>=2 { Intent::Job } else { Intent::Chat };
    }
    // Reports / past tense / negation statements are chat.
    if matches!(words.first(), Some(&"i"|&"we"|&"he"|&"she"|&"they"|&"it"|&"this"|&"that")) { return Intent::Chat; }
    let start = if polite { 2 } else if matches!(words.first(), Some(&"please"|&"pls"|&"kindly")) { 1 } else { 0 };
    if words.get(start).is_some_and(|w| is_imperative(w)) && words.len() > start+1 { return Intent::Job; }
    // Hindi/Hinglish verb-final: "<target> kholo/band karo/click karo..."
    if words.last().is_some_and(|w| matches!(*w,"kholo"|"khol"|"chalao"|"bhejo"|"likho"|"dabao"|"karo"|"kar")) && words.len()>=2 { return Intent::Job; }
    Intent::Chat
}
/// Triple-brain routing. Brain 1 (intent): a fast LLM turn classifies the
/// utterance into exactly one lane and returns structured JSON. Brain 2
/// (chat): plain-text reply, no tools. Brain 3 (planner): desktop agent.
/// No greeting/keyword hardcode decides the lane; the heuristic
/// `classify_intent` is only the fail-safe when brain 1 is unreachable,
/// times out, or returns unparseable output, and it is fail-closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrainRoute { Chat, Task, Steer, Control, Unclear }

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct IntentVerdict {
    pub route: BrainRoute,
    pub needs_screen: bool,
    pub confidence: f32,
}

/// System prompt for brain 1. Small label set, mutually exclusive,
/// examples per lane, structured output only (router pattern).
pub fn intent_brain_system_prompt() -> &'static str {
    "You are the intent router of a desktop assistant. Classify the user message into exactly one route. Reply with ONLY one JSON object, no prose: {\"route\":\"chat|task|steer|control|unclear\",\"needs_screen\":true|false,\"confidence\":0.0-1.0}\n\
chat: conversation, greeting, question, opinion, joke, report, or anything that only needs a reply and must not touch the computer. Examples: 'hi', 'hey brh kya haal hai', 'how can you open youtube?', 'youtube is not opening', 'ye screen pe kya hai?' (needs_screen true).\n\
task: the user wants an action performed on the computer now, in any language. Examples: 'open youtube', 'youtube kholo', 'close this tab', 'can you send that mail', 'compare these two offers on screen' (needs_screen true).\n\
steer: a correction, addition, or answer that modifies a task already in progress (only when context says a task is pending). Examples: 'no wait, the other tab', 'usme mera naam likh do', 'yes send it'.\n\
control: stop, pause, resume, or cancel the assistant itself. Examples: 'stop', 'ruk jao', 'resume'.\n\
unclear: fragment or ambiguous; acting would be a guess. Examples: 'hey beh whar', 'youtube', 'that one'.\n\
needs_screen is true only when answering or acting requires seeing the current screen. confidence is your honest probability. When unsure between chat and task, choose unclear with low confidence; never guess task."
}

pub fn intent_brain_user_prompt(text: &str, has_pending_task: bool, last_goal: Option<&str>) -> String {
    let mut p = format!("task_pending: {}\n", has_pending_task);
    if let Some(g) = last_goal.filter(|g| !g.trim().is_empty()) {
        p.push_str(&format!("last_goal: {}\n", g.trim()));
    }
    p.push_str(&format!("message: {}", text.trim()));
    p
}

/// Parse brain-1 output. Accepts the JSON object anywhere in the reply
/// (models sometimes wrap it); a bare route token is also accepted.
/// Anything else is None -> caller falls back fail-closed.
pub fn parse_intent_verdict(raw: &str) -> Option<IntentVerdict> {
    let route_of = |s: &str| match s.trim().to_ascii_lowercase().as_str() {
        "chat" => Some(BrainRoute::Chat),
        "task" | "job" => Some(BrainRoute::Task),
        "steer" => Some(BrainRoute::Steer),
        "control" => Some(BrainRoute::Control),
        "unclear" => Some(BrainRoute::Unclear),
        _ => None,
    };
    if let (Some(a), Some(b)) = (raw.find('{'), raw.rfind('}')) {
        if b > a {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw[a..=b]) {
                if let Some(route) = v.get("route").and_then(|r| r.as_str()).and_then(route_of) {
                    let confidence = v.get("confidence").and_then(|c| c.as_f64())
                        .map(|c| (c as f32).clamp(0.0, 1.0)).unwrap_or(0.5);
                    let needs_screen = v.get("needs_screen").and_then(|n| n.as_bool()).unwrap_or(false);
                    return Some(IntentVerdict { route, needs_screen, confidence });
                }
            }
        }
    }
    route_of(raw).map(|route| IntentVerdict { route, needs_screen: false, confidence: 0.5 })
}

/// Policy over brain-1 output (separate from classification): confidence
/// threshold, unclear -> clarification via chat lane, steer/control only
/// mean something against a pending task. Acting lanes (Task/Steer)
/// require confidence; everything doubtful degrades to Chat, never to
/// the planner. None (brain unreachable) -> heuristic fallback, also
/// fail-closed: only a positive imperative becomes Task.
pub fn decide_route(verdict: Option<IntentVerdict>, fallback: Intent, has_pending_task: bool) -> BrainRoute {
    const ACT_MIN_CONFIDENCE: f32 = 0.6;
    match verdict {
        None => match fallback {
            Intent::Job => BrainRoute::Task,
            Intent::Control if has_pending_task => BrainRoute::Control,
            _ => BrainRoute::Chat,
        },
        Some(v) => match v.route {
            BrainRoute::Chat | BrainRoute::Unclear => BrainRoute::Chat,
            BrainRoute::Task if v.confidence >= ACT_MIN_CONFIDENCE => BrainRoute::Task,
            BrainRoute::Task => BrainRoute::Chat,
            BrainRoute::Steer if has_pending_task && v.confidence >= ACT_MIN_CONFIDENCE => BrainRoute::Steer,
            BrainRoute::Steer if !has_pending_task && v.confidence >= 0.85 => BrainRoute::Task,
            BrainRoute::Steer => BrainRoute::Chat,
            BrainRoute::Control if has_pending_task => BrainRoute::Control,
            BrainRoute::Control => BrainRoute::Chat,
        },
    }
}

/// Chat that refers to the screen still needs perception; everything else
/// takes the fast text-only reply path (no snapshot/DOM/tools/thinking).
pub fn chat_needs_screen(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    ["screen","screenshot","dekho","dikh","ye kya","yeh kya","is page","this page","on my screen","window me","tab me","upar wala","neeche wala"]
        .iter().any(|k| lower.contains(k))
}

fn is_imperative(w: &str) -> bool {
    matches!(w,"open"|"launch"|"start"|"close"|"click"|"tap"|"press"|"type"|"write"|"send"|"search"|"find"|"go"|"scroll"|"play"|"pause"|"stop"|"switch"|"show"|"download"|"install"|"delete"|"remove"|"create"|"make"|"set"|"change"|"move"|"drag"|"select"|"copy"|"paste"|"save"|"check"|"tell"|"explain"|"read"|"summarize"|"translate"|"book"|"buy"|"order"|"call"|"message"|"reply"|"fill"|"submit"|"upload"|"refresh"|"reload"|"zoom"|"mute"|"unmute"|"lock"|"unlock"|"restart"|"shutdown"|"kholo"|"chalao"|"compare"|"analyse"|"analyze"|"review"|"calculate"|"convert"|"draft"|"prepare"|"plan"|"organise"|"organize"|"sort"|"filter"|"extract"|"fetch"|"get"|"add"|"edit"|"update"|"rename"|"merge"|"print"|"scan"|"record"|"capture"|"summarise"|"fix"|"solve"|"list"|"count"|"measure"|"test"|"verify"|"validate"|"format"|"clean"|"arrange"|"schedule"|"remind"|"note")
}

/// Coordinates real-time mid-flight steers and instant emergency abort across UI, Voice, UIA, and Agent.
#[derive(Clone)]
pub struct SteeringHub {
    tx: broadcast::Sender<SteerEvent>,
    app_tx: broadcast::Sender<AppCommand>,
    cancel_flag: Arc<AtomicBool>,
    cancel_epoch: Arc<AtomicU64>,
    intent_generation: Arc<AtomicU64>,
    cancel_notify: Arc<Notify>,
    paused_flag: Arc<AtomicBool>,
    task_active: Arc<AtomicBool>,
    short_pause: Option<fn(&str) -> bool>,
    early_navigation: Option<fn(&str) -> bool>,
}

impl Default for SteeringHub {
    fn default() -> Self {
        Self::new()
    }
}

impl SteeringHub {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        let (app_tx, _) = broadcast::channel(16);
        Self {
            tx,
            app_tx,
            cancel_flag: Arc::new(AtomicBool::new(false)),
            cancel_epoch: Arc::new(AtomicU64::new(0)),
            intent_generation: Arc::new(AtomicU64::new(0)),
            cancel_notify: Arc::new(Notify::new()),
            paused_flag: Arc::new(AtomicBool::new(false)),
            task_active: Arc::new(AtomicBool::new(false)),
            short_pause: None,
            early_navigation: None,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SteerEvent> {
        self.tx.subscribe()
    }

    pub fn send(&self, event: SteerEvent) {
        let event = {
            let mut event = event;
            event.queued_epoch.get_or_insert_with(|| self.cancel_epoch());
            event
        };
        let _ = self.tx.send(event);
    }

    /// Commands for BUA Dive itself. They never start, steer or cancel a task.
    pub fn subscribe_app_commands(&self) -> broadcast::Receiver<AppCommand> {
        self.app_tx.subscribe()
    }

    /// Returns false when nothing is listening, as in a command-line run without the app window.
    pub fn send_app_commands(&self, commands: &[AppCommand]) -> bool {
        commands.iter().all(|command| self.app_tx.send(*command).is_ok())
    }

    pub fn set_task_active(&self, active: bool) {
        self.task_active.store(active, Ordering::Release);
    }

    pub fn task_active(&self) -> bool {
        self.task_active.load(Ordering::Acquire) && !self.is_cancelled()
    }

    /// Let the voice worker consult the same parser as the desktop controller,
    /// without depending on the agent crate or executing an action.
    pub fn with_short_pause(mut self, eligible: fn(&str) -> bool) -> Self {
        self.short_pause = Some(eligible);
        self
    }

    pub fn accepts_short_pause(&self, text: &str) -> bool {
        self.short_pause.is_some_and(|eligible| eligible(text))
    }

    /// A short pause still finalizes speech. Acting before a pause requires a
    /// stricter allowlist, shared with the agent's deterministic parser.
    pub fn with_early_navigation(mut self, eligible: fn(&str) -> bool) -> Self {
        self.early_navigation = Some(eligible);
        self
    }

    pub fn accepts_early_navigation(&self, text: &str) -> bool {
        self.early_navigation.is_some_and(|eligible| eligible(text))
    }

    pub fn reset_for_run(&self) {
        self.cancel_flag.store(false, Ordering::SeqCst);
        self.paused_flag.store(false, Ordering::SeqCst);
    }

    pub fn cancel_epoch(&self) -> u64 {
        self.cancel_epoch.load(Ordering::SeqCst)
    }

    /// Monotonic intent generation that advances whenever existing planned work becomes
    /// obsolete (Stop, target replacement, explicit reversal). Publish BEFORE awaiting provider cancel!
    pub fn intent_generation(&self) -> u64 {
        self.intent_generation.load(Ordering::SeqCst)
    }

    pub fn bump_intent_generation(&self) -> u64 {
        self.intent_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn request_cancel(&self) {
        self.cancel_epoch.fetch_add(1, Ordering::SeqCst);
        self.intent_generation.fetch_add(1, Ordering::SeqCst);
        self.cancel_flag.store(true, Ordering::SeqCst);
        // ALWAYS wake all async waiters and broadcast receivers — even on repeated Stop clicks!
        self.cancel_notify.notify_waiters();
        let mut wake = SteerEvent::dom_change("");
        wake.source = SteerSource::SystemRecovery;
        wake.signal = SteerSignal::Stop;
        self.send(wake);
    }

    /// Idempotent cancel for level-triggered sources (held Esc, quit watcher):
    /// only the first call bumps epochs and broadcasts; repeats are no-ops, so a
    /// held key cannot spam Stop events or invalidate newer speech epochs.
    /// Returns true when this call performed the cancel.
    pub fn request_cancel_once(&self) -> bool {
        if self.cancel_flag.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.cancel_epoch.fetch_add(1, Ordering::SeqCst);
        self.intent_generation.fetch_add(1, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
        let mut wake = SteerEvent::dom_change("");
        wake.source = SteerSource::SystemRecovery;
        wake.signal = SteerSignal::Stop;
        self.send(wake);
        true
    }

    /// Resolves immediately if already cancelled, or the instant `request_cancel()` is called.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.cancel_notify.notified();
            tokio::pin!(notified);
            // Register before re-checking: an unregistered waiter
            // misses a cancel landing between the check and its
            // first poll, and then hangs until the next Stop.
            let _ = notified.as_mut().enable();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_flag.load(Ordering::SeqCst)
    }

    pub fn set_paused(&self, paused: bool) {
        self.paused_flag.store(paused, Ordering::SeqCst);
    }

    pub fn is_paused(&self) -> bool {
        self.paused_flag.load(Ordering::SeqCst)
    }

    pub fn cancel_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel_flag)
    }
}

#[test]
fn app_commands_do_not_reach_the_agent_or_cancel_a_task() {
    let hub = SteeringHub::new();
    assert!(!hub.send_app_commands(&[AppCommand::HideNotch]), "no app to carry it out");
    let mut agent = hub.subscribe();
    let mut app = hub.subscribe_app_commands();
    assert!(hub.send_app_commands(&[AppCommand::StopListening, AppCommand::HideNotch]));
    assert_eq!(app.try_recv().unwrap(), AppCommand::StopListening);
    assert_eq!(app.try_recv().unwrap(), AppCommand::HideNotch);
    assert!(agent.try_recv().is_err());
    assert!(!hub.is_cancelled());
}

#[test]
fn stop_wakes_waiters_and_invalidates_older_speech() {
    let hub = SteeringHub::new();
    let mut rx = hub.subscribe();
    let before = hub.cancel_epoch();
    hub.request_cancel();
    assert!(!rx.try_recv().unwrap().is_user_intent());
    hub.reset_for_run();
    assert!(!hub.is_cancelled());
    assert_ne!(before, hub.cancel_epoch());
}


#[test]
fn cancel_once_is_idempotent_until_reset() {
    let hub = SteeringHub::new();
    let mut rx = hub.subscribe();
    assert!(hub.request_cancel_once());
    let epoch = hub.cancel_epoch();
    assert!(!hub.request_cancel_once(), "held Esc / quit watcher repeats must not re-cancel");
    assert_eq!(hub.cancel_epoch(), epoch);
    assert_eq!(rx.try_recv().unwrap().signal, SteerSignal::Stop);
    assert!(rx.try_recv().is_err(), "exactly one Stop broadcast");
    hub.reset_for_run();
    assert!(hub.request_cancel_once(), "a new run can be cancelled again");
}

#[test]
fn continuations_exclude_corrections_and_fresh_utterances() {
    let first = SteerEvent::voice_partial("Open YouTube and", "Open YouTube and", 3)
        .in_session(1).in_utterance(2);
    let more = SteerEvent::voice_final("open youtube and search", 4).in_session(1).in_utterance(2);
    assert!(more.extends(&first));
    assert!(!more.in_utterance(3).extends(&first));
    assert!(!SteerEvent::voice_final("Open Spotify and search", 4)
        .in_session(1).in_utterance(2).extends(&first));
}

#[test]
fn continuations_ignore_punctuation_and_stale_word_counts() {
    // ASR partials gain/lose punctuation as they grow, and the word_count
    // field is caller-supplied: neither may turn an extension into a
    // correction that restarts the work.
    let first = SteerEvent::voice_partial("YouTube kholo,", "YouTube kholo,", 99)
        .in_session(1).in_utterance(2);
    let more = SteerEvent::voice_final("youtube kholo aur search karo", 1)
        .in_session(1).in_utterance(2);
    assert!(more.extends(&first));
    assert!(!SteerEvent::voice_final("youtube band karo aur", 4)
        .in_session(1).in_utterance(2).extends(&first));
    let first = SteerEvent::voice_partial("यूट्यूब खोलो।", "यूट्यूब खोलो।", 2)
        .in_session(1).in_utterance(3);
    let more = SteerEvent::voice_final("यूट्यूब खोलो और गाना चलाओ", 5)
        .in_session(1).in_utterance(3);
    assert!(more.extends(&first));
    // Internal punctuation is meaning, not ASR noise: a corrected
    // number/word is a correction, not a continuation.
    let first = SteerEvent::voice_partial("volume 3.5", "volume 3.5", 2)
        .in_session(1).in_utterance(4);
    assert!(!SteerEvent::voice_final("volume 35 karo", 3)
        .in_session(1).in_utterance(4).extends(&first));
    assert!(SteerEvent::voice_final("volume 3.5 karo", 3)
        .in_session(1).in_utterance(4).extends(&first));
}

#[test]
fn punctuation_only_partial_is_not_a_prefix_of_everything() {
    // A partial with no kept tokens ("...", ",") vacuously prefix-matches
    // any later text; calling that an extension would let a correction
    // ride the continuation path instead of restarting the work.
    let first = SteerEvent::voice_partial("...", "...", 1).in_session(1).in_utterance(2);
    assert!(!SteerEvent::voice_final("delete everything now", 3)
        .in_session(1).in_utterance(2).extends(&first));
    let first = SteerEvent::voice_partial("open ...", "open ...", 2).in_session(1).in_utterance(3);
    assert!(SteerEvent::voice_final("open youtube and search", 4)
        .in_session(1).in_utterance(3).extends(&first));
}

#[test]
fn provisional_revision_replaces_tail_without_erasing_stable_prefix() {
    let mut ev = SteerEvent::voice_partial("Open YouTube", "Open YouTube", 2)
        .in_session(1)
        .in_utterance(4)
        .with_prefix_tail("Open YouTube.", "find Niko");
    ev.apply_provisional_revision("find Niko Omilana", 2, false);
    assert_eq!(ev.revision, 2);
    assert_eq!(ev.stable_prefix, "Open YouTube.");
    assert_eq!(ev.provisional_tail, "find Niko Omilana");
    assert_eq!(ev.text, "Open YouTube. find Niko Omilana");
    assert!(!ev.is_final);

    ev.apply_provisional_revision("find Niko Omilana's most popular video", 3, true);
    assert!(ev.is_final);
    assert!(ev.provisional_tail.is_empty());
    assert_eq!(ev.text, "Open YouTube. find Niko Omilana's most popular video");
    assert!(ControlPriority::EmergencyStop < ControlPriority::CorrectionOrHold);
    assert!(ControlPriority::DesktopExecution < ControlPriority::VisualCapture);
}

#[test]
fn intent_generation_advances_on_cancel_and_utterance_end_preserves_unchanged_flag() {
    let hub = SteeringHub::new();
    let g0 = hub.intent_generation();
    let g1 = hub.bump_intent_generation();
    assert_eq!(g1, g0 + 1);
    hub.request_cancel();
    assert!(hub.intent_generation() > g1);

    let end = SteerEvent::utterance_end("Scroll down.", 2, 3)
        .in_session(7)
        .in_utterance(11)
        .with_audio_sample_offset(24_000)
        .with_last_voiced_ms(1450);
    assert!(end.is_final);
    assert!(!end.text_changed);
    assert_eq!(end.signal, SteerSignal::UtteranceEnd);
    assert_eq!(end.revision, 3);
    assert_eq!(end.audio_sample_offset, Some(24_000));
    assert_eq!(end.last_voiced_ms, Some(1450));
}

#[test]
fn stop_invalidates_queued_commands_even_after_reset() {
    let hub = SteeringHub::new();
    let mut rx = hub.subscribe();
    hub.send(SteerEvent::voice_final("open files", 2));
    hub.request_cancel();
    hub.reset_for_run();
    assert_ne!(rx.try_recv().unwrap().queued_epoch, Some(hub.cancel_epoch()));
    assert_eq!(rx.try_recv().unwrap().signal, SteerSignal::Stop);
    hub.send(SteerEvent::text_final("new command", 2));
    assert_eq!(rx.try_recv().unwrap().queued_epoch, Some(hub.cancel_epoch()));
}

#[test]
fn hub_signals_have_safe_defaults_and_are_shared_across_clones() {
    // Safe defaults on every platform: no task, no allowlist, no epoch.
    let hub = SteeringHub::new();
    assert!(!hub.task_active());
    assert!(!hub.accepts_short_pause("scroll down"));
    assert!(!hub.accepts_early_navigation("open youtube"));
    assert_eq!(SteerEvent::voice_final("open files", 2).queued_epoch, None);

    // The app wires allowlists on the voice clone while the agent sets
    // task activity on its own clone; both must see the same signals.
    let voice = hub
        .clone()
        .with_short_pause(|text| text == "scroll down")
        .with_early_navigation(|text| text == "open youtube");
    assert!(voice.accepts_short_pause("scroll down"));
    assert!(!voice.accepts_short_pause("type hello"));
    assert!(voice.accepts_early_navigation("open youtube"));
    assert!(!voice.accepts_early_navigation("open example.com"));

    hub.set_task_active(true);
    assert!(voice.task_active(), "agent-side set must reach the voice clone");
    hub.request_cancel();
    assert!(!voice.task_active(), "a cancelled run no longer counts as active");
    hub.set_task_active(false);
    hub.reset_for_run();
    assert!(!voice.task_active());

    // send() stamps the current epoch only when the producer left it
    // unset; a producer-stamped epoch (speech onset) is preserved so a
    // Stop queued behind it can still invalidate the event.
    let mut rx = hub.subscribe();
    let mut stamped = SteerEvent::voice_final("open files", 2);
    stamped.queued_epoch = Some(999);
    hub.send(stamped);
    assert_eq!(rx.try_recv().unwrap().queued_epoch, Some(999));
    hub.send(SteerEvent::voice_final("open mail", 2));
    assert_eq!(rx.try_recv().unwrap().queued_epoch, Some(hub.cancel_epoch()));
}

#[test]
fn chat_never_classifies_as_job() {
    for t in ["hey beh whar","hey","hi","what are you doing","how can you open youtube?","youtube is not opening","I told him to open YouTube","bro this is funny","YouTube.","what is your name","hey what is"] {
        assert_eq!(classify_intent(t), Intent::Chat, "{t}");
    }
    for t in ["compare the two offers","analyse this data","fix this error","open youtube","can you open youtube","youtube kholo","click Issues","scroll down","close the tab","hey open youtube","please send it"] {
        assert_eq!(classify_intent(t), Intent::Job, "{t}");
    }
    assert_eq!(classify_intent("stop"), Intent::Control);
    // Brain-1 verdict parsing + policy: no hardcode lane decision.
    let v = parse_intent_verdict(r#"{"route":"task","needs_screen":false,"confidence":0.92}"#).unwrap();
    assert_eq!(decide_route(Some(v), Intent::Chat, false), BrainRoute::Task);
    let v = parse_intent_verdict("blah {\"route\":\"chat\",\"needs_screen\":true,\"confidence\":0.9}").unwrap();
    assert!(v.needs_screen);
    assert_eq!(decide_route(Some(v), Intent::Job, false), BrainRoute::Chat);
    // Low-confidence task and unclear never act.
    let v = parse_intent_verdict(r#"{"route":"task","confidence":0.4}"#).unwrap();
    assert_eq!(decide_route(Some(v), Intent::Job, false), BrainRoute::Chat);
    let v = parse_intent_verdict(r#"{"route":"unclear","confidence":0.3}"#).unwrap();
    assert_eq!(decide_route(Some(v), Intent::Job, false), BrainRoute::Chat);
    // Steer/control need a pending task.
    let v = parse_intent_verdict(r#"{"route":"steer","confidence":0.9}"#).unwrap();
    assert_eq!(decide_route(Some(v), Intent::Chat, true), BrainRoute::Steer);
    assert_eq!(decide_route(Some(v), Intent::Chat, false), BrainRoute::Task);
    let v = parse_intent_verdict(r#"{"route":"control","confidence":0.95}"#).unwrap();
    assert_eq!(decide_route(Some(v), Intent::Chat, false), BrainRoute::Chat);
    assert_eq!(decide_route(Some(v), Intent::Chat, true), BrainRoute::Control);
    // Brain unreachable: fail-closed heuristic fallback.
    assert_eq!(decide_route(None, Intent::Chat, false), BrainRoute::Chat);
    assert_eq!(decide_route(None, Intent::Job, false), BrainRoute::Task);
    assert_eq!(decide_route(None, Intent::Control, false), BrainRoute::Chat);
    assert!(parse_intent_verdict("I think this is a task maybe").is_none());
    assert_eq!(parse_intent_verdict("CHAT").unwrap().route, BrainRoute::Chat);
    assert!(chat_needs_screen("screen pe kya hai?"));
    assert!(!chat_needs_screen("what is your name"));
}
