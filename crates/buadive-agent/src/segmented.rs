//! Wave 2: mixed chat + task utterances.
//!
//! A final utterance is first split by the segmenter LLM
//! (`buadive_core::segments`, fail-closed parse) and planned
//! (`plan_segments`): chat pieces reply via the chat brain on the
//! supervisor's chat lane, task pieces spawn in parallel (max 5,
//! excess queued by the supervisor) as isolated sub-harness runs,
//! steer/control pieces apply in utterance order to the tasks
//! spawned before them. Desktop actions inside a task sub-run take
//! the supervisor's single actuator lease per tool step
//! (`executor::tool_actuates`), so tasks plan/observe concurrently
//! but never drive mouse/keyboard simultaneously.
//!
//! Honest limits of this wiring:
//! - Segmenter unreachable/untrusted, steer/control against a
//!   *pending* (paused-agenda) task, screen-referring chat with no
//!   task, and steer/control-only utterances delegate to the
//!   existing single-run triple-brain path unchanged.
//! - Only a final utterance that *starts* a run is segmented;
//!   partials that already started work keep the live-steer path.
//! - Sub-runs share providers/traces/executor surfaces (UIA, cursor,
//!   memory) and the preparer snapshot cache (one foreground walk
//!   serves a multi-task plan) but get a fresh hub, live status,
//!   verifier and observer. The coordinator projects each sub-run's own
//!   caption into per-task notch chips (label, live caption,
//!   queued/waiting/paused/done state), refreshed on the collect
//!   tick. DOM-change steering is routed to exactly one task —
//!   the actuator holder, else a unique window-identity match,
//!   else the last actuator holder, else a sole unfinished task;
//!   ambiguous changes are dropped, never broadcast (every planner
//!   reacting to one screen change duplicates actions). Bursts
//!   coalesce to the latest diff per target. Only tools touching
//!   no shared desktop state skip the actuator lease; capture/
//!   inspect serialise (they rebind element ids and write the
//!   clipboard), and wait/watch poll observe-only, binding ids
//!   once under the lease at the end.
//! - A dependent task waits for its predecessor(s) outside the
//!   supervisor slots (`WaitingForDependency`, no slot, no FIFO
//!   place) and is skipped if a predecessor did not complete.
//!   Supervisor admission is bounded: work beyond the waiting
//!   bound is refused with a visible reason, never queued stale.
//! - A first segment referencing pending work queues as a
//!   dependency instead of racing it: at run start that delegates
//!   to the agenda-owning single-run path; mid-run it spawns
//!   dependent on the tasks still running. Task planner prompts
//!   carry chat context (same-
//!   utterance chat pieces, recent conversation, chat replies
//!   already given this run, predecessor and sibling segments) as
//!   labelled background, never folded into the goal text. The
//!   chat *reply* to a same-utterance chat piece is not known at
//!   spawn (chat and tasks run in parallel), so only what the user
//!   said is injected, not the answer.
//! - Multiple chat pieces are answered in one combined chat turn.
//! - A live *final* utterance while segmented tasks run is segmented
//!   again (async, tasks keep running): chat pieces reply on the chat
//!   lane immediately, new task pieces spawn in parallel, and a
//!   correction is targeted to the one unfinished task it names
//!   (content match / ordinal) — never fanned out, and never guessed
//!   at the most recent task when several could match: ambiguous
//!   corrections ask which task instead of steering the wrong one.
//!   Stop/Hold signals still apply to everything at once. Partials
//!   do not steer (the final segmented apply would duplicate them);
//!   backchannel never steers. Segmenter failure mid-run fails
//!   closed to chat, except a correction naming exactly one running
//!   task, which still reaches that task.

use crate::harness::{push_history_turn, strip_think_blocks, task_chips_summary, Activity, AgentHarness, AgentRunOutcome, LiveStatus, SessionTurn, TaskChip, TaskChipState};
use crate::observer::ObservationRing;
use crate::verify::VerificationTracker;
use anyhow::Result;
use buadive_core::segments::{plan_segments, segmenter_system_prompt, segmenter_user_prompt, try_parse_segments, SegmentAction, SegmentControlAction, SegmentPlan};
use buadive_core::supervisor::{TaskId, TaskOutcome, TaskState};
use buadive_core::{AppConfig, RunTrace, SteerEvent, SteerSignal, SteerSource, SteeringHub, TraceEvent, TraceEventKind};
use buadive_providers::{ChatImage, TurnDelta, TurnRequest};
use parking_lot::RwLock;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

/// Live-steer resume detection. In-utterance control segments carry
/// the segmenter's explicit `control_action` (the parser fails
/// closed without one), so no verb list decides those; this only
/// un-pauses tasks a Hold/pause segment parked before they started,
/// where the alternative is the coordinator waiting forever. A
/// missed resume phrase still reaches the task as steering text.
fn is_resume_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
        .collect();
    // A negated resume is the opposite instruction: "don't
    // continue" / "continue mat karo" / "resume nahi karna" must
    // never unpause the tasks they are telling to stay paused.
    // Any negation in the utterance vetoes the keyword lane; the
    // segmenter/control path still judges the full sentence.
    if words.iter().any(|w| {
        matches!(*w, "don't" | "dont" | "not" | "never" | "nahi" | "nahin" | "mat")
    }) {
        return false;
    }
    words
        .iter()
        .any(|w| matches!(*w, "resume" | "continue" | "unpause" | "chalu" | "chalao"))
}

/// Which unfinished task a mid-run correction/control segment is
/// aimed at. Fanning one correction into every parallel planner
/// duplicates actions; guessing the most recent task steers the
/// wrong planner whenever the user named an earlier one. So:
/// explicit ordinal wins, else unique content overlap with a task
/// segment, else — with several candidates — ambiguous, and the
/// coordinator asks instead of steering.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TargetDecision {
    One(usize),
    Ambiguous(Vec<usize>),
    None,
}

/// Words that carry no task identity: correction/control verbs,
/// pronouns, fillers, in English and Hinglish. What remains is the
/// named thing ("youtube", "spotify", "chrome", "mail").
fn identity_tokens(text: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "no", "not", "wait", "stop", "pause", "resume", "hold", "cancel", "continue",
        "instead", "rather", "actually", "sorry", "please", "the", "a", "an", "that",
        "this", "it", "one", "other", "wala", "wali", "wale", "karo", "kar", "do",
        "nahi", "nahin", "mat", "ruk", "ruko", "jao", "chalu", "chalao", "band",
        "kholo", "open", "close", "use", "using", "change", "switch", "make", "set",
        "go", "to", "on", "in", "for", "and", "aur", "phir", "then", "now", "ab",
        "ye", "yeh", "woh", "wo", "usko", "isko", "usme", "isme", "mein", "me",
        "galat", "sahi", "dusra", "dusri", "pehla", "pehli", "first", "second",
        "third", "last", "aakhri", "akhri", "task", "job", "work", "kaam",
    ];
    // Keep the Devanagari block whole (vowel signs are not
    // alphanumeric; splitting on them shreds Hindi task names so a
    // Devanagari correction could never name its task), and keep
    // short names ("ai", "tv", "x"): the stop list already removes
    // the function words a length floor was approximating.
    text.to_ascii_lowercase()
        .split(|c: char| {
            !c.is_alphanumeric()
                && !(matches!(c, '\u{0900}'..='\u{097F}')
                    && !matches!(c, '\u{0964}' | '\u{0965}'))
        })
        .filter(|w| !w.is_empty() && !STOP.contains(w))
        .map(str::to_string)
        .collect()
}

/// The task position a qualified ordinal names ("dusra wala",
/// "first task", "last one", trailing "the first"), if any. Bare
/// "dusra video" means *another* video, not the second task, so an
/// unqualified ordinal names nothing. Shared by targeting and by
/// generic-vs-targeted control detection so the two never drift.
fn qualified_ordinal(text: &str, candidate_count: usize) -> Option<usize> {
    let lower = text.to_ascii_lowercase();
    let words: Vec<&str> = lower.split(|c: char| !c.is_alphanumeric()).collect();
    let ordinal_of = |w: &str| match w {
        "first" | "pehla" | "pehli" | "1st" => Some(0),
        "second" | "dusra" | "dusri" | "2nd" => Some(1),
        "third" | "teesra" | "3rd" => Some(2),
        // With no candidates "last" still names a task (one that
        // does not exist); position 0 keeps it named, and the
        // caller's bounds check decides what that means.
        "last" | "aakhri" | "akhri" => Some(candidate_count.saturating_sub(1)),
        _ => None,
    };
    words.iter().enumerate().find_map(|(i, w)| {
        let pos = ordinal_of(w)?;
        let qualified = match words.get(i + 1) {
            None => true,
            Some(next) => matches!(*next, "wala" | "wali" | "wale" | "one" | "task" | "job" | "kaam"),
        };
        qualified.then_some(pos)
    })
}

/// `candidates` are `(component index, segment text)` of unfinished
/// tasks in spawn order.
fn target_task(text: &str, candidates: &[(usize, &str)]) -> TargetDecision {
    if candidates.is_empty() {
        return TargetDecision::None;
    }
    let ordinal = qualified_ordinal(text, candidates.len());
    if let Some(pos) = ordinal {
        // A qualified ordinal naming a task that does not exist
        // ("third wala" with two running) must ask, not fall
        // through to content matching and steer a task the user
        // did not name.
        return if pos < candidates.len() {
            TargetDecision::One(candidates[pos].0)
        } else {
            TargetDecision::Ambiguous(candidates.iter().map(|&(i, _)| i).collect())
        };
    }
    let wanted = identity_tokens(text);
    let scored: Vec<(usize, usize)> = candidates
        .iter()
        .map(|&(index, segment)| {
            let have = identity_tokens(segment);
            (index, wanted.intersection(&have).count())
        })
        .collect();
    let best = scored.iter().map(|&(_, score)| score).max().unwrap_or(0);
    if best == 0 {
        return if candidates.len() == 1 {
            TargetDecision::One(candidates[0].0)
        } else {
            TargetDecision::Ambiguous(candidates.iter().map(|&(i, _)| i).collect())
        };
    }
    let tied: Vec<usize> = scored.iter()
        .filter(|&&(_, score)| score == best)
        .map(|&(index, _)| index)
        .collect();
    if tied.len() == 1 {
        TargetDecision::One(tied[0])
    } else {
        TargetDecision::Ambiguous(tied)
    }
}

/// Whether a Pause control segment holds the coordinator (later
/// spawns start paused) rather than pausing only the task(s) it
/// names. A generic pause ("pause karo") is a standing instruction
/// about the run, like the Hold signal; a pause naming one task
/// must not hold future unrelated work.
fn pause_holds_coordinator(text: &str, candidates: &[(usize, &str)]) -> bool {
    // Genericness is a property of the words, not of how many
    // tasks happen to be running: deriving it from the targeting
    // tie made "pause karo" a standing hold with two tasks but a
    // one-task pause with a single candidate, so the next spawn
    // ran under a pause the user had already declared. The pause
    // is targeted only when it names a task — by qualified ordinal
    // or by content overlap with a candidate segment.
    if qualified_ordinal(text, candidates.len()).is_some() {
        return false;
    }
    let wanted = identity_tokens(text);
    candidates
        .iter()
        .all(|&(_, segment)| wanted.is_disjoint(&identity_tokens(segment)))
}

/// Segmenter unreachable/untrusted mid-run: fail closed to chat —
/// except a correction naming exactly one running task by content,
/// which is unambiguous enough to steer that task and no other.
/// A generic utterance with several tasks running becomes chat,
/// never a guessed steer.
fn midrun_fallback_kind(text: &str, candidates: &[(usize, &str)]) -> buadive_core::segments::SegmentKind {
    use buadive_core::segments::SegmentKind;
    let wanted = identity_tokens(text);
    let named: Vec<usize> = candidates.iter()
        .filter(|&&(_, segment)| !wanted.is_disjoint(&identity_tokens(segment)))
        .map(|&(index, _)| index)
        .collect();
    if named.len() == 1 {
        SegmentKind::Steer
    } else {
        SegmentKind::Chat
    }
}

/// Which single task a DOM-change diff belongs to. The diff is a
/// foreground-window snapshot: the task holding the actuator lease
/// is the one driving that foreground, so it wins. Otherwise a
/// window-identity match (the `~ window changed: "Title" (proc)`
/// line only — node names like "Search"/"Play" match every
/// segment and would mis-target), then the last task to hold the
/// actuator (its action just changed the screen, lease released
/// between steps), then a sole unfinished task. Anything else is
/// ambiguous and dropped: broadcasting one screen change into
/// every planner makes each of them react to it.
fn dom_target(
    diff: &str,
    candidates: &[(usize, &str)],
    actuator: Option<usize>,
    last_actuator: Option<usize>,
) -> Option<usize> {
    if candidates.is_empty() {
        return None;
    }
    let unfinished = |index: Option<usize>| {
        index.filter(|i| candidates.iter().any(|&(c, _)| c == *i))
    };
    if let Some(index) = unfinished(actuator) {
        return Some(index);
    }
    let identity = diff.lines()
        .find(|line| line.starts_with("~ window changed:"))
        .unwrap_or("");
    if !identity.is_empty() {
        let wanted = identity_tokens(identity);
        let named: Vec<usize> = candidates.iter()
            .filter(|&&(_, segment)| !wanted.is_disjoint(&identity_tokens(segment)))
            .map(|&(index, _)| index)
            .collect();
        if named.len() == 1 {
            return Some(named[0]);
        }
    }
    if let Some(index) = unfinished(last_actuator) {
        return Some(index);
    }
    (candidates.len() == 1).then(|| candidates[0].0)
}

/// DOM diffs arrive in bursts (one action, many WinEvents, watcher
/// debounce notwithstanding). Coalesce to the latest diff per
/// target and flush after a short quiet window; the deadline is
/// anchored to the first pending diff so continuous churn (a video
/// page) cannot starve delivery forever. A target that finished
/// while its diff was pending gets nothing — a stale screen change
/// must not steer a completed or successor task.
#[derive(Default)]
struct DomRouter {
    pending: HashMap<usize, (SteerEvent, Instant)>,
    last_actuator: Option<usize>,
}

const DOM_COALESCE: Duration = Duration::from_millis(120);

impl DomRouter {
    fn note_actuator(&mut self, index: Option<usize>) {
        if index.is_some() {
            self.last_actuator = index;
        }
    }
    /// Route one diff; `Some(target)` when queued for that task,
    /// `None` when ambiguous/unowned and dropped.
    fn offer(
        &mut self,
        event: SteerEvent,
        candidates: &[(usize, &str)],
        actuator: Option<usize>,
        now: Instant,
    ) -> Option<usize> {
        self.note_actuator(actuator);
        let target = dom_target(&event.text, candidates, actuator, self.last_actuator)?;
        match self.pending.get_mut(&target) {
            // Latest diff wins, original deadline stands.
            Some((pending, _)) => *pending = event,
            None => {
                self.pending.insert(target, (event, now + DOM_COALESCE));
            }
        }
        Some(target)
    }
    fn next_deadline(&self) -> Option<Instant> {
        self.pending.values().map(|(_, deadline)| *deadline).min()
    }
    fn flush_ready(
        &mut self,
        now: Instant,
        unfinished: &HashSet<usize>,
    ) -> Vec<(usize, SteerEvent)> {
        let mut ready: Vec<(usize, SteerEvent)> = Vec::new();
        self.pending.retain(|index, (event, deadline)| {
            if !unfinished.contains(index) {
                return false; // finished while pending: drop
            }
            if *deadline <= now {
                ready.push((*index, event.clone()));
                false
            } else {
                true
            }
        });
        ready.sort_by_key(|&(index, _)| index);
        ready
    }
}

/// Cap a string to `max` chars (char-boundary safe) with an ellipsis.
fn cap_chars(text: &str, max: usize) -> String {
    let trimmed = text.trim();
    // Count only past the cap: summaries/thinking can be kilobytes
    // and this runs per chip publish and per prompt-context part.
    if trimmed.chars().take(max + 1).count() <= max {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// One task's chip caption from its sub-run status. Finished tasks
/// report their outcome; paused/queued/waiting say so plainly
/// (their stale tool caption would claim work that is not
/// happening); running tasks show their own latest tool caption,
/// else tool/thinking/status text.
fn chip_caption(
    sub: &LiveStatus,
    state: TaskChipState,
    outcome: Option<&std::result::Result<AgentRunOutcome, String>>,
) -> String {
    let raw = match state {
        TaskChipState::Done => outcome
            .and_then(|o| o.as_ref().ok())
            .map(|o| o.summary.lines().next().unwrap_or("Done").to_string())
            .unwrap_or_else(|| "Done".into()),
        TaskChipState::Failed => outcome
            .map(|o| match o {
                Ok(o) => o.summary.lines().next().unwrap_or("Failed").to_string(),
                Err(e) => e.lines().next().unwrap_or("Failed").to_string(),
            })
            .unwrap_or_else(|| "Failed".into()),
        TaskChipState::Paused => "Paused".into(),
        TaskChipState::Queued => "Queued".into(),
        TaskChipState::WaitingForActuator => "Waiting for mouse/keyboard".into(),
        TaskChipState::Running => {
            if !sub.running {
                // Supervisor slot held but run_single not claimed
                // yet (waiting on a predecessor): "Working" would
                // claim action that is not happening.
                "Waiting to start".into()
            } else if let Some((_, _, caption)) = &sub.tool_caption {
                caption.clone()
            } else if !sub.tool_text.trim().is_empty() {
                sub.tool_text.trim().trim_end_matches('…').to_string()
            } else if let Some(line) = sub.thinking_text.lines().map(str::trim).find(|l| !l.is_empty()) {
                line.to_string()
            } else if !sub.status_text.trim().is_empty()
                && !sub.status_text.starts_with("Starting:")
            {
                sub.status_text.clone()
            } else {
                match sub.activity {
                    Activity::Thinking => "Planning".into(),
                    Activity::Reading => "Reading the screen".into(),
                    Activity::Watching => "Watching".into(),
                    Activity::Verifying => "Checking the result".into(),
                    Activity::StartingCli => "Starting CLI".into(),
                    Activity::Acting | Activity::Idle => "Working".into(),
                }
            }
        }
    };
    cap_chars(&buadive_core::redact_secrets(&raw), 64)
}

/// At most this many chips render; beyond it, unfinished tasks win
/// over finished ones (a done chip is history, a running chip is
/// the live picture), spawn order preserved either way.
const MAX_TASK_CHIPS: usize = 8;

fn cap_chips(chips: Vec<TaskChip>) -> Vec<TaskChip> {
    if chips.len() <= MAX_TASK_CHIPS {
        return chips;
    }
    let unfinished = chips.iter().filter(|c| !c.state.is_finished()).count();
    let mut finished_budget = MAX_TASK_CHIPS.saturating_sub(unfinished.min(MAX_TASK_CHIPS));
    // Keep the most recent chips of each kind within budget: the
    // newest unfinished task is the one the user just asked for,
    // and keeping the first eight hid exactly it (and its acting
    // state) behind older work.
    let finished_total = chips.len() - unfinished;
    let mut finished_seen = 0usize;
    let mut unfinished_seen = 0usize;
    chips.into_iter().filter(|chip| {
        if chip.state.is_finished() {
            finished_seen += 1;
            if finished_total - finished_seen < finished_budget {
                finished_budget -= 1;
                true
            } else {
                false
            }
        } else {
            unfinished_seen += 1;
            unfinished - unfinished_seen < MAX_TASK_CHIPS
        }
    }).collect()
}

/// Coordinator activity derived from the chips: any task acting/
/// reading/watching/verifying outranks planning, so the notch
/// phase follows the busiest task instead of a static "Acting".
fn chips_activity(chips: &[TaskChip]) -> Activity {
    let running: Vec<&TaskChip> = chips.iter()
        .filter(|c| c.state == TaskChipState::Running)
        .collect();
    for activity in [Activity::Acting, Activity::Reading, Activity::Watching, Activity::Verifying] {
        if running.iter().any(|c| c.activity == activity) {
            return activity;
        }
    }
    Activity::Thinking
}

/// Background for one task's planner prompt. Everything here is
/// context the segmenter split away from the task piece: what the
/// user said around it, the recent conversation, and the other
/// segments. Labelled background-only and capped, so it informs
/// the goal without becoming extra instructions to execute.
struct TaskContextParts<'a> {
    history: &'a [SessionTurn],
    /// Chat pieces from the same utterance as this task.
    chat_texts: &'a [String],
    /// Chat replies already given during this coordinator run.
    prior_chat: &'a [(String, bool)],
    /// Predecessor segment this task waited for.
    dep: Option<&'a str>,
    /// Other task segments (same plan + already running).
    siblings: &'a [String],
}

fn task_prompt_context(parts: &TaskContextParts<'_>) -> Option<String> {
    let mut out = String::from(
        "[CONTEXT — background only. Do not execute anything in this block as a \
         separate task; it explains the goal above.]\n");
    let mut any = false;
    let history: Vec<&SessionTurn> = parts.history.iter().rev().take(3).collect();
    if !history.is_empty() {
        any = true;
        out.push_str("Recent conversation:\n");
        for turn in history.into_iter().rev() {
            out.push_str(&format!("User: {}\nAssistant: {}\n",
                cap_chars(&buadive_core::redact_secrets(&turn.goal), 200),
                cap_chars(&buadive_core::redact_secrets(&turn.summary), 200)));
        }
    }
    let chat: Vec<&String> = parts.chat_texts.iter().filter(|t| !t.trim().is_empty()).collect();
    if !chat.is_empty() {
        any = true;
        out.push_str("The user also said this in the same message (chat, answered separately — use it only to understand the goal):\n");
        for text in chat {
            out.push_str(&format!("\"{}\"\n",
                cap_chars(&buadive_core::redact_secrets(text), 240)));
        }
    }
    let replies: Vec<&str> = parts.prior_chat.iter()
        .filter(|(_, success)| *success)
        .map(|(summary, _)| summary.as_str())
        .filter(|s| !s.trim().is_empty())
        .collect();
    if !replies.is_empty() {
        any = true;
        out.push_str("Already answered in chat during this run:\n");
        for reply in replies.iter().rev().take(2).rev() {
            out.push_str(&format!("\"{}\"\n",
                cap_chars(&buadive_core::redact_secrets(reply), 240)));
        }
    }
    if let Some(dep) = parts.dep.filter(|d| !d.trim().is_empty()) {
        any = true;
        out.push_str(&format!(
            "This task waited for an earlier segment to complete first: \"{}\". \
             Build on its result; do not redo it.\n",
            cap_chars(&buadive_core::redact_secrets(dep), 240)));
    }
    let mut siblings: Vec<&str> = Vec::new();
    for sibling in parts.siblings {
        let sibling = sibling.trim();
        if !sibling.is_empty() && !siblings.contains(&sibling) {
            siblings.push(sibling);
        }
    }
    if !siblings.is_empty() {
        any = true;
        out.push_str("Other tasks are running in parallel (do not do their work):\n");
        for sibling in siblings.iter().take(5) {
            out.push_str(&format!("- {}\n",
                cap_chars(&buadive_core::redact_secrets(sibling), 120)));
        }
    }
    any.then(|| cap_chars(&out, 1600))
}

/// Idempotent component accounting for the collect loop. A component
/// can be observed twice — once from the channel and once via the
/// supervisor-terminal synthesis sweep racing it — and counting it
/// twice underflows `pending`, exits the loop while tasks still
/// actuate, and drops the run claim so the next utterance starts
/// concurrently with them. Every decrement goes through here and
/// only the first report of each component counts.
#[derive(Debug, Default)]
struct ComponentAccounting {
    pending: usize,
    chats_reported: HashSet<usize>,
    tasks_reported: HashSet<usize>,
}

impl ComponentAccounting {
    fn expect_chat(&mut self) {
        self.pending += 1;
    }
    fn expect_task(&mut self) {
        self.pending += 1;
    }
    /// True only for the first report of chat component `key`
    /// (initial chat and each mid-run chat are separate components).
    fn record_chat(&mut self, key: usize) -> bool {
        if !self.chats_reported.insert(key) {
            return false;
        }
        self.pending = self.pending.saturating_sub(1);
        true
    }
    /// True only for the first report of task `index`.
    fn record_task(&mut self, index: usize) -> bool {
        if !self.tasks_reported.insert(index) {
            return false;
        }
        self.pending = self.pending.saturating_sub(1);
        true
    }
    fn chat_reported(&self, key: usize) -> bool {
        self.chats_reported.contains(&key)
    }
    fn task_reported(&self, index: usize) -> bool {
        self.tasks_reported.contains(&index)
    }
    fn pending(&self) -> usize {
        self.pending
    }
}

/// Apply one component report exactly once (see ComponentAccounting).
fn apply_component(
    accounting: &mut ComponentAccounting,
    spawned: &[SpawnedTask],
    chat_results: &mut Vec<(String, bool)>,
    task_results: &mut HashMap<usize, std::result::Result<AgentRunOutcome, String>>,
    live_status: &RwLock<LiveStatus>,
    component: Component,
) {
    match component {
        Component::Chat { key, summary, success } => {
            if accounting.record_chat(key) {
                // Reply is visible immediately, while tasks keep running.
                let mut st = live_status.write();
                st.publish_reply(&summary);
                if !spawned.is_empty() {
                    st.status_text = format!("Running {} task(s)…", spawned.len());
                }
                chat_results.push((summary, success));
            }
        }
        Component::Task { index, outcome } => {
            if spawned.iter().any(|t| t.index == index) && accounting.record_task(index) {
                task_results.insert(index, outcome);
                let done = task_results.len();
                live_status.write().status_text =
                    format!("Done {done}/{} task(s)…", spawned.len());
            }
        }
    }
}

/// Supervisor entry gone (pruned) or terminal: no component is
/// coming from the work closure, so the collect loop may synthesize
/// one. Ids are registered before spawn returns, so `None` here can
/// only mean pruned-after-terminal, never not-yet-started.
fn supervisor_done(state: Option<TaskState>) -> bool {
    state.is_none_or(|s| s.is_terminal())
}

/// What a dependent task does about its predecessors' captured
/// terminal states. The supervisor only admits it once every
/// predecessor is terminal, so there is no waiting left to do
/// here: proceed only when every predecessor completed; a failed/
/// cancelled predecessor — or a missing capture, where completion
/// cannot be proven — skips, fail-closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DepDecision {
    Proceed,
    Skip,
}

fn dep_decision(states: &[Option<TaskState>]) -> DepDecision {
    if states
        .iter()
        .all(|state| *state == Some(TaskState::Completed))
    {
        DepDecision::Proceed
    } else {
        DepDecision::Skip
    }
}

/// Gate a sub-run start on cancel/pause applied before it started.
/// Control pieces are applied during the synchronous spawn walk,
/// before the sub-run's `run_single` claim — and that claim calls
/// `hub.reset_for_run()`, clearing both flags. Without this gate a
/// same-utterance "open youtube, stop" (or pause) raced the cancel
/// forwarder against the reset and the task ran anyway. Returns
/// false when cancelled (never start); waits while paused.
async fn wait_until_runnable(
    hub: &SteeringHub,
    cancel: &buadive_core::supervisor::CancelFlag,
) -> bool {
    loop {
        if cancel.is_cancelled() || hub.is_cancelled() {
            return false;
        }
        if !hub.is_paused() {
            return true;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return false,
            _ = hub.cancelled() => return false,
            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
        }
    }
}

/// Shapes the existing single-run path owns; segmenting them here
/// would lose agenda/screen semantics that path already handles.
fn should_delegate(plan: &SegmentPlan, has_pending: bool, full_text: &str) -> bool {
    let has_task = plan.items.iter().any(|i| matches!(i.action, SegmentAction::Dispatch | SegmentAction::Queue));
    let has_reply = plan.items.iter().any(|i| i.action == SegmentAction::Reply);
    let has_steer_control = plan.items.iter().any(|i| matches!(i.action, SegmentAction::ApplySteer | SegmentAction::ApplyControl));
    if has_pending && has_steer_control {
        return true; // steer/control against the paused agenda
    }
    if plan.items.iter().any(|i| i.waits_for_pending) {
        // First segment references the pending agenda ("send it,
        // and open spotify"): the agenda, its draft and its
        // evidence live in the single-run path. Spawning it as a
        // fresh parallel sub-run would race the work it references
        // with none of that context.
        return true;
    }
    if !has_task && !has_reply {
        return true; // steer/control only, nothing pending here
    }
    if !has_task && buadive_core::chat_needs_screen(full_text) {
        return true; // screen chat needs the perception path
    }
    false
}

/// Final spoken/notch summary: one component stands alone; several
/// are labelled per segment so parallel results stay attributable.
fn combined_summary(chat: Option<&str>, tasks: &[(String, bool, String)]) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(chat) = chat.filter(|c| !c.trim().is_empty()) {
        parts.push(chat.trim().to_string());
    }
    let labelled = parts.len() + tasks.len() > 1;
    for (segment, success, summary) in tasks {
        if labelled {
            let label: String = segment.chars().take(60).collect();
            parts.push(format!("{} {}: {}", if *success { "✓" } else { "✗" }, label, summary.trim()));
        } else {
            parts.push(summary.trim().to_string());
        }
    }
    parts.join("\n")
}

enum Component {
    Chat { key: usize, summary: String, success: bool },
    Task { index: usize, outcome: std::result::Result<AgentRunOutcome, String> },
}

struct SpawnedTask {
    index: usize,
    id: TaskId,
    hub: SteeringHub,
    segment: String,
    /// Chip label, redacted+capped once at spawn (the segment
    /// never changes; re-redacting it on every 150ms chip
    /// publish was pure waste).
    label: String,
    /// The sub-run's isolated status; the coordinator projects it
    /// into this task's notch chip.
    live_status: Arc<RwLock<LiveStatus>>,
}

struct ClaimGuard {
    hub: SteeringHub,
    live_status: Arc<RwLock<LiveStatus>>,
    /// The coordinator owns the DOM watcher flag for the whole
    /// segmented run: sub-runs get `None` so one finishing cannot
    /// unhook steering for the others, and the coordinator is the
    /// only place that can route a diff to its task.
    dom_watch_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.hub.set_task_active(false);
        if let Some(flag) = &self.dom_watch_flag {
            flag.store(false, std::sync::atomic::Ordering::SeqCst);
        }
        let mut st = self.live_status.write();
        st.running = false;
        st.draft_text.clear();
        st.activity = Activity::Idle;
        st.task_chips.clear();
    }
}

impl AgentHarness {
    /// Brain 2 (chat): one text-only turn, effort None, hard 15s
    /// bound, streamed draft to live status, error surfaced honestly.
    /// Shared by the single-run chat lane and segmented chat pieces.
    /// `announce` owns the notch activity/status rows. Segmented
    /// chat running beside tasks must not: it shares the
    /// coordinator's live status (so its draft streams to the
    /// caption), and stamping Thinking/Replying over the
    /// coordinator's Acting/Running rows misreports the run. The
    /// draft itself is still streamed either way.
    pub(crate) async fn chat_brain_reply(
        &self,
        cfg: &AppConfig,
        history: &[SessionTurn],
        text: &str,
        announce: bool,
        context: Option<&str>,
        images: Vec<ChatImage>,
    ) -> (String, bool) {
        if announce {
            let mut st = self.live_status.write();
            st.activity = Activity::Thinking;
            st.status_text = format!("Replying · {}", cfg.model);
        }
        let account = cfg.account_id(&cfg.provider);
        let providers = self.providers.for_account(account)
            .with_cli_isolation(cfg.cli_isolation_enabled());
        let mut prompt = String::new();
        // Bounded like the task-prompt context: a stored summary
        // can be a whole long reply, and four of them unbounded
        // made every chat turn pay for the longest past answer.
        for turn in history.iter().rev().take(4).rev() {
            prompt.push_str(&format!("User: {}\nAssistant: {}\n",
                cap_chars(&turn.goal, 400), cap_chars(&turn.summary, 400)));
        }
        if let Some(context) = context.filter(|c| !c.trim().is_empty()) {
            // Mid-run chat: what is running right now, so "kya kar
            // rahe ho / is it done" is answered from fact, and the
            // reply never claims a running task finished.
            prompt.push_str(&format!(
                "Context: these desktop tasks are still running in parallel; \
                 do not claim they are done: {context}\n"));
        }
        prompt.push_str(&format!("User: {text}"));
        let req = TurnRequest {
            system_prompt: "You are BUA Dive, a friendly desktop assistant. Reply in plain text, short and direct, in the user's language (Hindi/Hinglish/English as they used). No JSON, no tool calls, no planning narration.".into(),
            prompt,
            images,
            model: cfg.model.clone(),
            effort: buadive_core::ReasoningEffort::None,
            codex_fast: false,
            new_session: true,
        };
        let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<TurnDelta>();
        let live = Arc::clone(&self.live_status);
        let forwarder = tokio::spawn(async move {
            // Coalesce token deltas: redacting the whole draft
            // and taking the status write lock per token is
            // O(n^2) over a reply and starves chip publishes.
            // Drain what is already queued, publish at most
            // every ~33ms, and always publish the final draft
            // when the stream closes.
            let mut draft = String::new();
            let mut last_publish: Option<Instant> = None;
            while let Some(d) = delta_rx.recv().await {
                if let TurnDelta::Text(t) = d {
                    draft.push_str(&t);
                }
                while let Ok(d) = delta_rx.try_recv() {
                    if let TurnDelta::Text(t) = d {
                        draft.push_str(&t);
                    }
                }
                let due = last_publish
                    .is_none_or(|at| at.elapsed() >= Duration::from_millis(33));
                if due {
                    last_publish = Some(Instant::now());
                    live.write().draft_text = buadive_core::redact_secrets(&draft);
                }
            }
            if !draft.is_empty() {
                live.write().draft_text = buadive_core::redact_secrets(&draft);
            }
        });
        let turn = providers.send_turn(&cfg.provider, cfg.api(), &req, Some(delta_tx));
        let result = tokio::select! {
            biased;
            _ = self.hub.cancelled() => None,
            r = tokio::time::timeout(Duration::from_secs(15), turn) => Some(r),
        };
        // Display-only forwarder: abort, never await. A provider
        // background task can hold the delta sender past the turn
        // (timeout/cancel), and awaiting it hung the reply past its
        // hard bound while its writes kept resurrecting draft text
        // the coordinator had already cleared.
        forwarder.abort();
        let _ = forwarder.await;
        match result {
            None => ("Cancelled by user.".to_string(), false),
            Some(Err(_)) => (format!(
                "{} ne 15s me reply nahi diya. Model slow/overloaded hai — dobara try karo ya Settings me model check karo.",
                cfg.provider.short_name()), false),
            Some(Ok(Err(e))) => (format!("Reply nahi aaya: {}", buadive_core::redact_secrets(&format!("{e:#}"))), false),
            Some(Ok(Ok(resp))) => {
                let text = strip_think_blocks(&resp.raw_text);
                if text.trim().is_empty() {
                    (format!("{} ne khaali reply diya — dobara try karo.", cfg.provider.short_name()), false)
                } else {
                    (text.trim().to_string(), true)
                }
            }
        }
    }

    /// Isolated sub-harness for one task segment: fresh hub/status/
    /// verifier/observer so parallel runs cannot trip the
    /// single-run guard or each other's cancel/steer state; shared
    /// providers, traces, executor surfaces, confirm handler, lens
    /// and supervisor. Pre-routed to the planner, depth 1.
    fn segment_task_harness(&self, hub: SteeringHub, prompt_context: Option<String>) -> AgentHarness {
        let mut sub = self.clone();
        sub.hub = hub;
        sub.live_status = Arc::new(RwLock::new(LiveStatus::default()));
        // Coordinator owns the watcher flag (see ClaimGuard).
        sub.dom_watch_flag = None;
        sub.prompt_context = prompt_context;
        // Preparer stays shared: it is only a freshness-bounded
        // snapshot cache, and a fresh one per sub-run discarded
        // the activation capture and made every parallel task
        // queue its own serial UIA walk on the single worker
        // before its planner could start. The coordinator
        // pre-captures once for multi-task plans (below) and
        // each sub-run stores its initial capture for siblings.
        sub.verifier = VerificationTracker::new();
        sub.observer = ObservationRing::new();
        sub.segment_depth = 1;
        sub.pre_routed_route = Some(buadive_core::BrainRoute::Task);
        sub
    }

}

/// Mutable coordinator state shared by the initial plan apply and
/// every mid-run plan apply: spawned tasks, component accounting,
/// chat lane ids, and the component key counter (chat and task
/// components share one key space so reports never collide).
#[derive(Default)]
struct CoordinatorState {
    spawned: Vec<SpawnedTask>,
    accounting: ComponentAccounting,
    chat_ids: Vec<(usize, TaskId)>,
    next_component: usize,
    dom: DomRouter,
    /// A voice Hold paused everything: tasks spawned after it
    /// (mid-run segments) must start paused too, or the hold
    /// silently exempts exactly the newest work.
    held: bool,
}

impl CoordinatorState {
    fn next_key(&mut self) -> usize {
        let key = self.next_component;
        self.next_component += 1;
        key
    }
    /// `(component index, segment text)` of tasks not yet reported,
    /// in spawn order — the targeting candidate set.
    fn unfinished(&self) -> Vec<(usize, &str)> {
        self.spawned.iter()
            .filter(|t| !self.accounting.task_reported(t.index))
            .map(|t| (t.index, t.segment.as_str()))
            .collect()
    }
    /// Unpause the task(s) a resume utterance names (generic or
    /// ambiguous resume unpauses all candidates — stranding a
    /// paused task is worse than resuming its sibling). Clears
    /// the global hold once no unfinished task remains paused.
    fn resume_tasks(&mut self, text: &str) {
        let candidates = self.unfinished();
        let targets: Vec<usize> = match target_task(text, &candidates) {
            TargetDecision::One(i) => vec![i],
            TargetDecision::Ambiguous(v) => v,
            TargetDecision::None => Vec::new(),
        };
        for task in self.spawned.iter().filter(|t| targets.contains(&t.index)) {
            task.hub.set_paused(false);
        }
        if !self.spawned.iter()
            .filter(|t| !self.accounting.task_reported(t.index))
            .any(|t| t.hub.is_paused())
        {
            self.held = false;
        }
    }
    fn any_paused(&self) -> bool {
        self.spawned.iter()
            .filter(|t| !self.accounting.task_reported(t.index))
            .any(|t| t.hub.is_paused())
    }
    fn running_context(&self) -> Option<String> {
        let running: Vec<&str> = self.unfinished().into_iter().map(|(_, s)| s).collect();
        (!running.is_empty()).then(|| running.join("; "))
    }
    /// Component index of the task currently holding the actuator
    /// lease, if it is one of this coordinator's tasks.
    fn actuator_index(&self, supervisor: &buadive_core::supervisor::Supervisor) -> Option<usize> {
        let holder = supervisor.actuator_holder()?;
        self.spawned.iter().find(|t| t.id == holder).map(|t| t.index)
    }
    /// Project every spawned task into a notch chip and publish
    /// the set (plus a one-line summary as the tool row) on the
    /// coordinator status. Called on spawn, on each component
    /// report and on the collect tick, so captions stay live
    /// without sub-runs writing the shared status themselves.
    fn publish_chips(
        &self,
        supervisor: &buadive_core::supervisor::Supervisor,
        task_results: &HashMap<usize, std::result::Result<AgentRunOutcome, String>>,
        live_status: &RwLock<LiveStatus>,
    ) {
        if self.spawned.is_empty() {
            return;
        }
        let chips: Vec<TaskChip> = self.spawned.iter().map(|task| {
            let outcome = task_results.get(&task.index);
            let state = if self.accounting.task_reported(task.index) {
                match outcome {
                    Some(Ok(o)) if o.success => TaskChipState::Done,
                    _ => TaskChipState::Failed,
                }
            } else if task.hub.is_paused() {
                TaskChipState::Paused
            } else {
                match supervisor.state(task.id) {
                    Some(TaskState::Queued | TaskState::WaitingForDependency) => {
                        TaskChipState::Queued
                    }
                    Some(TaskState::WaitingForActuator) => TaskChipState::WaitingForActuator,
                    Some(TaskState::Completed) => TaskChipState::Done,
                    Some(TaskState::Failed | TaskState::Cancelled) => TaskChipState::Failed,
                    _ => TaskChipState::Running,
                }
            };
            // Borrow the sub-status: cloning it per task per
            // publish copied thinking/tool-history/output strings
            // at ~7Hz for a 64-char caption.
            let sub = task.live_status.read();
            TaskChip {
                label: task.label.clone(),
                caption: chip_caption(&sub, state, outcome),
                state,
                activity: sub.activity,
            }
        }).collect();
        let chips = cap_chips(chips);
        let mut st = live_status.write();
        // Unchanged chips: no write churn for the notch to
        // re-render (activity/tool row derive from the chips).
        if st.task_chips == chips {
            return;
        }
        st.activity = chips_activity(&chips);
        st.tool_text = task_chips_summary(&chips);
        st.task_chips = chips;
    }
}

enum SegmentOutcome {
    Segments(Vec<buadive_core::segments::Segment>),
    Untrusted,
    Cancelled,
}

/// One mid-run final utterance after async segmentation. Tasks kept
/// running while this was in flight; applying it must not block on
/// anything except spawning.
struct MidRunUtterance {
    event: SteerEvent,
    segments: Option<Vec<buadive_core::segments::Segment>>,
}

/// Exactly-once mid-run report. The collect loop waits on
/// `midrun_pending`, and the coordinator itself holds a sender,
/// so a segmenter task that panics (provider fault) without
/// sending would hang the run forever with the claim held —
/// tasks done, notch spinning, next utterance blocked. The
/// guard reports the fail-closed fallback on drop; the normal
/// path disarms it by sending the real result.
struct MidRunGuard {
    tx: mpsc::UnboundedSender<MidRunUtterance>,
    event: Option<SteerEvent>,
}

impl MidRunGuard {
    fn send(mut self, segments: Option<Vec<buadive_core::segments::Segment>>) {
        if let Some(event) = self.event.take() {
            let _ = self.tx.send(MidRunUtterance { event, segments });
        }
    }
}

impl Drop for MidRunGuard {
    fn drop(&mut self) {
        if let Some(event) = self.event.take() {
            let _ = self.tx.send(MidRunUtterance { event, segments: None });
        }
    }
}

impl AgentHarness {
    /// Segmenter LLM: one fast structured turn, 6s bound, fail-closed
    /// parse. Shared by the initial utterance and mid-run utterances.
    async fn segment_utterance(
        &self,
        cfg: &AppConfig,
        text: &str,
        has_pending: bool,
        context: Option<&str>,
    ) -> SegmentOutcome {
        let account = cfg.account_id(&cfg.provider);
        let providers = self.providers.for_account(account)
            .with_cli_isolation(cfg.cli_isolation_enabled());
        let req = TurnRequest {
            system_prompt: segmenter_system_prompt().into(),
            prompt: segmenter_user_prompt(text, has_pending, context),
            images: Vec::new(),
            model: cfg.model.clone(),
            effort: buadive_core::ReasoningEffort::None,
            codex_fast: false,
            new_session: true,
        };
        let turn = providers.send_turn(&cfg.provider, cfg.api(), &req, None);
        let result = tokio::select! {
            biased;
            _ = self.hub.cancelled() => None,
            r = tokio::time::timeout(Duration::from_secs(6), turn) => Some(r),
        };
        match result {
            None => SegmentOutcome::Cancelled,
            Some(Ok(Ok(resp))) => {
                match try_parse_segments(&strip_think_blocks(&resp.raw_text), text) {
                    Some(segments) => SegmentOutcome::Segments(segments),
                    None => SegmentOutcome::Untrusted,
                }
            }
            _ => SegmentOutcome::Untrusted,
        }
    }

    /// Spawn one chat-lane reply component. Chat never waits behind
    /// tasks or the actuator; the reply publishes while tasks run.
    #[allow(clippy::too_many_arguments)]
    fn spawn_chat_component(
        &self,
        state: &mut CoordinatorState,
        comp_tx: &mpsc::UnboundedSender<Component>,
        cfg: &AppConfig,
        history: &[SessionTurn],
        text: String,
        context: Option<String>,
        announce: bool,
    ) {
        let key = state.next_key();
        let chat_harness = {
            let mut h = self.clone();
            h.segment_depth = 1;
            h
        };
        let chat_cfg = cfg.clone();
        let history: Vec<SessionTurn> = history.to_vec();
        let tx = comp_tx.clone();
        state.accounting.expect_chat();
        let id = self.supervisor.spawn_chat("chat segment", move |_ctx| async move {
            let (summary, success) = chat_harness
                .chat_brain_reply(&chat_cfg, &history, &text, announce, context.as_deref(), Vec::new())
                .await;
            let _ = tx.send(Component::Chat { key, summary: summary.clone(), success });
            if success { TaskOutcome::Completed } else { TaskOutcome::Failed(summary) }
        });
        state.chat_ids.push((key, id));
    }

    /// Canned chat-lane reply (ambiguous-correction clarification):
    /// published through the same component path as a brain reply so
    /// accounting/summary treat it identically, without an LLM turn
    /// inventing an answer to a question only the user can settle.
    fn spawn_canned_chat(
        &self,
        state: &mut CoordinatorState,
        comp_tx: &mpsc::UnboundedSender<Component>,
        summary: String,
    ) {
        let key = state.next_key();
        let tx = comp_tx.clone();
        state.accounting.expect_chat();
        let id = self.supervisor.spawn_chat("chat clarification", move |_ctx| async move {
            let _ = tx.send(Component::Chat { key, summary, success: true });
            TaskOutcome::Completed
        });
        state.chat_ids.push((key, id));
    }

    /// Apply one plan (initial or mid-run) in utterance order: chat
    /// pieces reply on the chat lane, task pieces spawn in parallel,
    /// steer/control pieces target the unfinished task they name.
    async fn apply_segment_plan(
        &self,
        plan: &SegmentPlan,
        event: &SteerEvent,
        cfg: &AppConfig,
        history: &[SessionTurn],
        prior_chat: &[(String, bool)],
        comp_tx: &mpsc::UnboundedSender<Component>,
        state: &mut CoordinatorState,
    ) {
        let plan_has_tasks = plan.items.iter().any(|i| {
            matches!(i.action, SegmentAction::Dispatch | SegmentAction::Queue)
        });
        let chat_texts: Vec<String> = plan.replies().iter()
            .map(|i| i.segment.text.clone()).collect();
        // Siblings for prompt context: tasks already running from
        // earlier plans plus this plan's other task pieces.
        let running_before: Vec<String> = state.unfinished().into_iter()
            .map(|(_, segment)| segment.to_string()).collect();
        let plan_tasks: Vec<(usize, String)> = plan.items.iter()
            .filter(|i| matches!(i.action, SegmentAction::Dispatch | SegmentAction::Queue))
            .map(|i| (i.index, i.segment.text.clone()))
            .collect();
        if !chat_texts.is_empty() {
            let context = state.running_context();
            let announce = !plan_has_tasks && context.is_none();
            self.spawn_chat_component(
                state, comp_tx, cfg, history,
                chat_texts.join("\n"), context, announce,
            );
        }
        // Multi-task plan: one foreground walk here (chat already
        // replying in parallel) instead of every sub-run queueing
        // its own serial snapshot on the single UIA worker before
        // planning. Sub-runs reuse it via the shared preparer
        // cache; a single task captures in its own run as before,
        // so no latency is added to the common path.
        // Never let the walk delay a steer/control piece in the
        // same utterance ("open x, open y, stop" must cancel
        // immediately), and a held plan's snapshot would be stale
        // by resume anyway.
        let plan_has_steer_control = plan.items.iter().any(|i| {
            matches!(i.action, SegmentAction::ApplySteer | SegmentAction::ApplyControl)
        });
        // Mid-run, a coordinator binding snapshot would rebind
        // `eN` ids under tasks already running; only the initial
        // plan (nothing spawned yet) pre-captures.
        if plan_tasks.len() >= 2
            && !plan_has_steer_control
            && !state.held
            && state.unfinished().is_empty()
            && !self.preparer.has_fresh_snapshot(Duration::from_millis(350))
        {
            let capture = self.executor.uia.snapshot_foreground(90);
            let snap = tokio::select! {
                biased;
                _ = self.hub.cancelled() => None,
                snap = capture => snap.ok(),
            };
            if let Some(snap) = snap {
                self.preparer.store_snapshot(snap);
            }
        }

        // Tasks still running from earlier plans: the predecessors
        // a first-segment dependency (`waits_for_pending`, mid-run)
        // must wait for. Captured before this plan spawns anything,
        // so it can never depend on its own plan-mates by accident.
        let pending_deps: Vec<TaskId> = state
            .spawned
            .iter()
            .filter(|t| !state.accounting.task_reported(t.index))
            .map(|t| t.id)
            .collect();
        let pending_dep_text: Option<String> = {
            let texts: Vec<&str> = state
                .spawned
                .iter()
                .filter(|t| !state.accounting.task_reported(t.index))
                .map(|t| t.segment.as_str())
                .collect();
            (!texts.is_empty()).then(|| texts.join("; "))
        };
        let mut id_by_plan_index: HashMap<usize, TaskId> = HashMap::new();
        let mut text_by_plan_index: HashMap<usize, String> = HashMap::new();
        for item in &plan.items {
            match item.action {
                SegmentAction::Reply => {}
                SegmentAction::Dispatch | SegmentAction::Queue => {
                    let hub = SteeringHub::new();
                    if state.held {
                        hub.set_paused(true);
                    }
                    let mut events = hub.subscribe();
                    let segment_text = item.segment.text.clone();
                    let dep_ids: Vec<TaskId> = if let Some(dep) = item.wait_for {
                        id_by_plan_index.get(&dep).copied().into_iter().collect()
                    } else if item.waits_for_pending {
                        pending_deps.clone()
                    } else {
                        Vec::new()
                    };
                    let dep_text = item
                        .wait_for
                        .and_then(|dep| text_by_plan_index.get(&dep).cloned())
                        .or_else(|| {
                            item.waits_for_pending
                                .then(|| pending_dep_text.clone())
                                .flatten()
                        });
                    // Goal stays the pure segment: chat/history/
                    // predecessor/siblings ride as labelled prompt
                    // context, so routing, local reflex and captions
                    // never execute background as instruction.
                    let siblings: Vec<String> = running_before.iter().cloned()
                        .chain(plan_tasks.iter()
                            .filter(|(plan_index, _)| *plan_index != item.index)
                            .map(|(_, text)| text.clone()))
                        .collect();
                    let prompt_context = task_prompt_context(&TaskContextParts {
                        history,
                        chat_texts: &chat_texts,
                        prior_chat,
                        dep: dep_text.as_deref(),
                        siblings: &siblings,
                    });
                    let sub = self.segment_task_harness(hub.clone(), prompt_context);
                    let sub_live_status = Arc::clone(&sub.live_status);
                    let supervisor = self.supervisor.clone();
                    let task_cfg = cfg.clone();
                    let tx = comp_tx.clone();
                    let index = state.next_key();
                    let mut task_event = SteerEvent::text_final(
                        &segment_text, segment_text.split_whitespace().count());
                    task_event.session = event.session;
                    task_event.utterance = event.utterance;
                    task_event.revision = event.revision;
                    let title: String = segment_text.chars().take(80).collect();
                    let work_hub = hub.clone();
                    let id = self.supervisor.spawn_task_after(title, &dep_ids, move |ctx| async move {
                        // Supervisor cancel must reach the sub-run's hub.
                        {
                            let cancel = ctx.cancel.clone();
                            let hub = work_hub.clone();
                            tokio::spawn(async move {
                                cancel.cancelled().await;
                                hub.request_cancel();
                            });
                        }
                        // The supervisor admitted this task only
                        // after every predecessor finished, without
                        // it holding a slot while waiting; the
                        // captured states decide proceed vs skip.
                        if dep_decision(ctx.dependency_states()) == DepDecision::Skip {
                            let msg = "Skipped: the earlier segment it depends on did not complete.".to_string();
                            let _ = tx.send(Component::Task { index, outcome: Err(msg.clone()) });
                            return TaskOutcome::Failed(msg);
                        }
                        // Cancel/pause applied during the spawn walk
                        // (or while queued/dependent-waiting) must
                        // survive the sub-run claim's reset_for_run.
                        if !wait_until_runnable(&work_hub, &ctx.cancel).await {
                            let _ = tx.send(Component::Task {
                                index,
                                outcome: Err("Cancelled by user.".into()),
                            });
                            return TaskOutcome::Cancelled;
                        }
                        let mut sub = sub;
                        sub.executor = sub.executor.clone().with_actuator(
                            supervisor.actuator(), ctx.id, ctx.cancel.clone());
                        // Boxed to break the recursive future type
                        // (run_with_events -> run_segmented -> spawn).
                        let run: std::pin::Pin<Box<dyn std::future::Future<Output = Result<AgentRunOutcome>> + Send + '_>> =
                            Box::pin(sub.run_single(task_event, task_cfg, None, None, &mut events, Instant::now()));
                        let outcome = run.await.map_err(|e| format!("{e:#}"));
                        let result = match &outcome {
                            Ok(o) if o.success => TaskOutcome::Completed,
                            Ok(o) => TaskOutcome::Failed(o.summary.clone()),
                            Err(e) => TaskOutcome::Failed(e.clone()),
                        };
                        let _ = tx.send(Component::Task { index, outcome });
                        result
                    });
                    id_by_plan_index.insert(item.index, id);
                    text_by_plan_index.insert(item.index, segment_text.clone());
                    let label = cap_chars(&buadive_core::redact_secrets(&segment_text), 28);
                    state.spawned.push(SpawnedTask {
                        index, id, hub, segment: segment_text, label,
                        live_status: sub_live_status,
                    });
                    state.accounting.expect_task();
                }
                SegmentAction::ApplySteer => {
                    let candidates = state.unfinished();
                    match target_task(&item.segment.text, &candidates) {
                        TargetDecision::One(index) => {
                            if let Some(task) = state.spawned.iter().find(|t| t.index == index) {
                                // One steer channel: the sub-run reads
                                // its hub broadcast. Also writing the
                                // supervisor inbox (which no sub-run
                                // drains) only filled it to InboxFull
                                // and reported phantom deliveries.
                                let mut steer = SteerEvent::text_final(
                                    &item.segment.text, item.segment.text.split_whitespace().count());
                                steer.session = event.session;
                                steer.utterance = event.utterance;
                                task.hub.send(steer);
                            }
                        }
                        TargetDecision::Ambiguous(indices) => {
                            // Never guess: steering the wrong planner
                            // duplicates or corrupts its work. Ask,
                            // naming the candidates, tasks untouched.
                            let names: Vec<String> = indices.iter()
                                .filter_map(|i| state.spawned.iter().find(|t| t.index == *i))
                                .map(|t| format!("\"{}\"", t.segment.chars().take(60).collect::<String>()))
                                .collect();
                            self.spawn_canned_chat(state, comp_tx, format!(
                                "Kaunsa wala task? {} — naam bol do, galat task ko nahi chhedunga.",
                                names.join(" ya ")));
                        }
                        TargetDecision::None => {
                            // Nothing left to steer (tasks finished
                            // while segmenting): answer as chat.
                            self.spawn_chat_component(
                                state, comp_tx, cfg, history,
                                item.segment.text.clone(),
                                Some("all earlier tasks have finished".into()), false,
                            );
                        }
                    }
                }
                // The segmenter stated the action; the parser failed
                // closed without one. Cancel is only the defence for
                // a segment that bypassed the parser. Targeting:
                // a named task gets it alone; ambiguous tied tasks
                // share it (generic "stop" ties everything); no
                // candidate, nothing to apply to.
                SegmentAction::ApplyControl => {
                    let action = item.segment.control_action
                        .unwrap_or(SegmentControlAction::Cancel);
                    let candidates = state.unfinished();
                    let decision = target_task(&item.segment.text, &candidates);
                    // A generic pause ("pause karo", naming no
                    // task) holds the coordinator like the
                    // Hold signal does: tasks spawned later in the
                    // run start paused instead of running under a
                    // pause the user already declared. A targeted
                    // pause of one named task does not hold future
                    // unrelated work.
                    if action == SegmentControlAction::Pause
                        && pause_holds_coordinator(&item.segment.text, &candidates)
                    {
                        state.held = true;
                    }
                    let targets: Vec<usize> = match decision {
                        TargetDecision::One(index) => vec![index],
                        TargetDecision::Ambiguous(indices) => indices,
                        TargetDecision::None => Vec::new(),
                    };
                    for task in state.spawned.iter().filter(|t| targets.contains(&t.index)) {
                        match action {
                            SegmentControlAction::Cancel => {
                                self.supervisor.cancel(task.id);
                                task.hub.request_cancel();
                            }
                            SegmentControlAction::Pause => task.hub.set_paused(true),
                            SegmentControlAction::Resume => task.hub.set_paused(false),
                        }
                    }
                    if action == SegmentControlAction::Resume && !state.any_paused() {
                        state.held = false;
                    }
                }
            }
        }
    }

    /// Segmented entry. `None` delegates to the single-run path,
    /// with `fallback_route` set so the intent brain is not paid
    /// twice: the segmenter call already was the router call, and
    /// its failure fallback is the same fail-closed heuristic the
    /// intent brain uses when unreachable.
    pub(crate) async fn run_segmented(
        &self,
        input: &SteerEvent,
        cfg: &AppConfig,
        resume: Option<AgentRunOutcome>,
        steer_rx: &mut tokio::sync::broadcast::Receiver<SteerEvent>,
        fallback_route: &mut Option<buadive_core::BrainRoute>,
    ) -> Option<Result<AgentRunOutcome>> {
        let started = Instant::now();
        // Claim the run exactly like the single-run path.
        let guard = {
            let mut status = self.live_status.write();
            if status.running {
                return Some(Err(anyhow::anyhow!("Another task is already active")));
            }
            if input.queued_epoch.is_some_and(|epoch| epoch != self.hub.cancel_epoch()) {
                return Some(Err(anyhow::anyhow!("Cancelled by user.")));
            }
            self.hub.reset_for_run();
            self.hub.set_task_active(true);
            status.running = true;
            status.activity = Activity::Reading;
            status.output_text.clear();
            status.draft_text.clear();
            status.output_clock.clear();
            status.tool_caption = None;
            status.action_flash = None;
            status.output_updated_at = None;
            status.step = 0;
            status.set_goal(&input.text);
            status.status_text = format!("Starting: {}", status.goal);
            status.thinking_text.clear();
            status.tool_text.clear();
            status.task_chips.clear();
            // DOM steering for the whole segmented run is the
            // coordinator's: enable the watcher here (sub-runs
            // cannot), the guard unhooks it on every exit —
            // including delegation, where the single-run path
            // re-enables it under its own guard.
            if let Some(flag) = &self.dom_watch_flag {
                flag.store(cfg.dom_event_steering, std::sync::atomic::Ordering::SeqCst);
            }
            ClaimGuard {
                hub: self.hub.clone(),
                live_status: Arc::clone(&self.live_status),
                dom_watch_flag: self.dom_watch_flag.clone(),
            }
        };

        let has_pending = resume.as_ref().is_some_and(|p| !p.pending_tasks.is_empty());
        let last_goal = resume.as_ref().and_then(|p| p.history.last()).map(|t| t.goal.as_str());
        let history: Vec<SessionTurn> = resume.as_ref().map(|p| p.history.clone()).unwrap_or_default();

        let segments = match self.segment_utterance(cfg, &input.text, has_pending, last_goal).await {
            SegmentOutcome::Cancelled => {
                // Cancelled while segmenting: a real outcome, not
                // a delegate (the single-run path would reset the
                // cancel flag and run anyway).
                let summary = "Cancelled by user.".to_string();
                return Some(Ok(self.segmented_outcome(input, cfg, resume.as_ref(), summary, false, 0, 1, started)));
            }
            SegmentOutcome::Segments(segments) => segments,
            // Segmenter down/slow/untrusted: delegate; the intent
            // brain + fail-closed heuristic own the fallback.
            SegmentOutcome::Untrusted => {
                *fallback_route = Some(buadive_core::decide_route(None, input.intent(), has_pending));
                drop(guard);
                return None;
            }
        };
        let plan = plan_segments(&segments, has_pending);
        if should_delegate(&plan, has_pending, &input.text) {
            *fallback_route = Some(
                if plan.items.iter().any(|i| i.action == SegmentAction::ApplySteer) {
                    buadive_core::BrainRoute::Steer
                } else if plan.items.iter().any(|i| i.action == SegmentAction::ApplyControl) {
                    buadive_core::BrainRoute::Control
                } else if plan.items.iter().any(|i| i.waits_for_pending) {
                    buadive_core::BrainRoute::Task
                } else {
                    buadive_core::BrainRoute::Chat
                },
            );
            drop(guard);
            return None;
        }

        let run_id = self.traces.start_run(RunTrace::new(
            &input.text, cfg.provider.id(), &cfg.model, cfg.reasoning_effort.as_str(),
        ));
        self.live_status.write().last_run_id = Some(run_id.clone());
        self.traces.push_event(&run_id, TraceEvent::new(0,
            TraceEventKind::LocalDecision, "Segmenter",
            format!("plan={plan:?}")));

        let (comp_tx, mut comp_rx) = mpsc::unbounded_channel::<Component>();
        let (mid_tx, mut mid_rx) = mpsc::unbounded_channel::<MidRunUtterance>();
        let mut state = CoordinatorState::default();
        let mut chat_results: Vec<(String, bool)> = Vec::new();
        let mut task_results: HashMap<usize, std::result::Result<AgentRunOutcome, String>> = HashMap::new();
        self.apply_segment_plan(&plan, input, cfg, &history, &chat_results, &comp_tx, &mut state).await;

        {
            let mut st = self.live_status.write();
            st.activity = if state.spawned.is_empty() { Activity::Thinking } else { Activity::Acting };
            st.status_text = if state.spawned.is_empty() {
                format!("Replying · {}", cfg.model)
            } else {
                format!("Running {} task(s)…", state.spawned.len())
            };
        }
        state.publish_chips(&self.supervisor, &task_results, &self.live_status);

        // Collect components; forward live steer/stop meanwhile.
        // Mid-run final utterances segment async (tasks keep
        // running) and apply through the same plan path.
        let mut steer_open = true;
        let mut cancel_forwarded = false;
        let mut midrun_pending = 0usize;
        let mut midrun_segmenter_turns = 0usize;
        let mut seen_midrun: HashSet<(Option<u64>, String)> = HashSet::new();
        let mut last_chip_publish = Instant::now();
        while state.accounting.pending() > 0 || midrun_pending > 0 {
            // Per-iteration maintenance: remember who last held the
            // actuator (DOM targeting), flush coalesced DOM diffs
            // to their one task, and keep notch chips live.
            state.dom.note_actuator(state.actuator_index(&self.supervisor));
            {
                let unfinished: HashSet<usize> =
                    state.unfinished().into_iter().map(|(index, _)| index).collect();
                for (index, event) in state.dom.flush_ready(Instant::now(), &unfinished) {
                    if let Some(task) = state.spawned.iter().find(|t| t.index == index) {
                        task.hub.send(event);
                    }
                }
            }
            if last_chip_publish.elapsed() >= Duration::from_millis(150) {
                last_chip_publish = Instant::now();
                state.publish_chips(&self.supervisor, &task_results, &self.live_status);
            }
            let dom_deadline = state.dom.next_deadline()
                .map(tokio::time::Instant::from_std);
            tokio::select! {
                biased;
                _ = self.hub.cancelled(), if !cancel_forwarded => {
                    cancel_forwarded = true;
                    for task in &state.spawned {
                        self.supervisor.cancel(task.id);
                        task.hub.request_cancel();
                    }
                    for (_, id) in &state.chat_ids { self.supervisor.cancel(*id); }
                }
                event = steer_rx.recv(), if steer_open => {
                    match event {
                        Ok(event) if event.signal == SteerSignal::Stop => {
                            // Emergency stop: tasks, chat, and the
                            // coordinator hub (which the chat brain
                            // and segmenter watch) all stop.
                            for task in &state.spawned {
                                self.supervisor.cancel(task.id);
                                task.hub.request_cancel();
                            }
                            for (_, id) in &state.chat_ids { self.supervisor.cancel(*id); }
                            self.hub.request_cancel();
                        }
                        Ok(event) if event.signal == SteerSignal::Hold => {
                            state.held = true;
                            for task in &state.spawned { task.hub.set_paused(true); }
                        }
                        Ok(event) if event.source == SteerSource::DomChange => {
                            // Targeted DOM steering: exactly one
                            // task (see dom_target), coalesced in
                            // the router, flushed at loop top.
                            // Ambiguous diffs are dropped, never
                            // broadcast to every planner.
                            if cfg.dom_event_steering && !self.hub.is_cancelled() {
                                let owned: Vec<(usize, String)> = state.spawned.iter()
                                    .filter(|t| !state.accounting.task_reported(t.index))
                                    .filter(|t| matches!(self.supervisor.state(t.id),
                                        Some(TaskState::Admitted | TaskState::Running
                                            | TaskState::WaitingForActuator)))
                                    .map(|t| (t.index, t.segment.clone())).collect();
                                let candidates: Vec<(usize, &str)> = owned.iter()
                                    .map(|(i, seg)| (*i, seg.as_str())).collect();
                                let actuator = state.actuator_index(&self.supervisor);
                                let first_line = event.text.lines().next()
                                    .unwrap_or("").to_string();
                                match state.dom.offer(event, &candidates, actuator, Instant::now()) {
                                    Some(target) => {
                                        let label = state.spawned.iter()
                                            .find(|t| t.index == target)
                                            .map(|t| cap_chars(&t.segment, 40))
                                            .unwrap_or_default();
                                        self.traces.push_event(&run_id, TraceEvent::new(0,
                                            TraceEventKind::DomChangeSteer,
                                            format!("DOM change → task: {label}"),
                                            first_line));
                                    }
                                    None => {
                                        self.traces.push_event(&run_id, TraceEvent::new(0,
                                            TraceEventKind::DomChangeSteer,
                                            "DOM change dropped (no single owning task)",
                                            first_line));
                                    }
                                }
                            }
                        }
                        Ok(event) if event.is_user_intent() && event.is_final
                            && !event.text.trim().is_empty()
                            && !buadive_core::supervisor::is_ignorable_backchannel(&event.text, false) => {
                            // Dedupe the unchanged final confirmation
                            // of a voice utterance already segmented.
                            // Typed repeats (no utterance id) are new
                            // utterances and always process.
                            if event.utterance.is_none()
                                || seen_midrun.insert((event.utterance, event.text.clone())) {
                                midrun_pending += 1;
                                midrun_segmenter_turns += 1;
                                let harness = {
                                    let mut h = self.clone();
                                    h.segment_depth = 1;
                                    h
                                };
                                let seg_cfg = cfg.clone();
                                let context = state.running_context();
                                let has_running = context.is_some();
                                let tx = mid_tx.clone();
                                tokio::spawn(async move {
                                    let guard = MidRunGuard { tx, event: Some(event.clone()) };
                                    let segments = match harness
                                        .segment_utterance(&seg_cfg, &event.text, has_running, context.as_deref())
                                        .await
                                    {
                                        SegmentOutcome::Segments(segments) => Some(segments),
                                        _ => None,
                                    };
                                    guard.send(segments);
                                });
                            }
                        }
                        // Partials and backchannel never steer here:
                        // the final utterance segments and applies
                        // once, so a partial steer would duplicate
                        // the correction (and chat partials are not
                        // questions yet). Hold/Stop above stay instant.
                        Ok(_) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => steer_open = false,
                    }
                }
                mid = mid_rx.recv(), if midrun_pending > 0 => {
                    if let Some(mid) = mid {
                        midrun_pending = midrun_pending.saturating_sub(1);
                        if !self.hub.is_cancelled() {
                            let candidates = state.unfinished();
                            match mid.segments {
                                Some(segments) => {
                                    let plan = plan_segments(&segments, !candidates.is_empty());
                                    // "resume karo" classified as
                                    // chat (or a new task) while
                                    // tasks sit paused must still
                                    // unpause them: the paused
                                    // context makes the intent
                                    // unambiguous, and a chat reply
                                    // alone strands the hold
                                    // forever. A plan carrying its
                                    // own control segment already
                                    // handles it in apply order.
                                    if state.any_paused()
                                        && is_resume_text(&mid.event.text)
                                        && !plan.items.iter().any(|i| {
                                            i.action == SegmentAction::ApplyControl
                                        })
                                    {
                                        state.resume_tasks(&mid.event.text);
                                    }
                                    self.traces.push_event(&run_id, TraceEvent::new(0,
                                        TraceEventKind::LocalDecision, "Mid-run segmenter",
                                        format!("plan={plan:?}")));
                                    self.apply_segment_plan(
                                        &plan, &mid.event, cfg, &history, &chat_results,
                                        &comp_tx, &mut state).await;
                                }
                                None if is_resume_text(&mid.event.text) => {
                                    // Segmenter down must not strand
                                    // paused tasks: resume targeted,
                                    // or all when generic/ambiguous.
                                    state.resume_tasks(&mid.event.text);
                                }
                                None => {
                                    // Fail closed: chat, except a
                                    // correction naming exactly one
                                    // running task.
                                    let kind = midrun_fallback_kind(&mid.event.text, &candidates);
                                    let segment = buadive_core::segments::Segment::new(
                                        mid.event.text.clone(), kind, 0.95);
                                    let plan = plan_segments(&[segment], !candidates.is_empty());
                                    self.apply_segment_plan(
                                        &plan, &mid.event, cfg, &history, &chat_results,
                                        &comp_tx, &mut state).await;
                                }
                            }
                            last_chip_publish = Instant::now();
                            state.publish_chips(&self.supervisor, &task_results, &self.live_status);
                            let running = state.unfinished().len();
                            if running > 0 {
                                self.live_status.write().status_text =
                                    format!("Running {running} task(s)…");
                            }
                        }
                    }
                }
                component = comp_rx.recv() => {
                    if let Some(component) = component {
                        apply_component(
                            &mut state.accounting, &state.spawned, &mut chat_results,
                            &mut task_results, &self.live_status, component,
                        );
                        last_chip_publish = Instant::now();
                        state.publish_chips(&self.supervisor, &task_results, &self.live_status);
                    }
                }
                _ = tokio::time::sleep_until(dom_deadline.unwrap_or_else(tokio::time::Instant::now)),
                    if dom_deadline.is_some() => {
                    // Coalesce window elapsed; loop top flushes.
                }
                _ = tokio::time::sleep(Duration::from_millis(200)) => {
                    // A task/chat cancelled while queued never invokes
                    // its work closure, so no component arrives:
                    // synthesize from the supervisor's terminal state.
                    // Drain the channel first — a real component that
                    // raced the finish must win, and accounting makes
                    // any double report harmless.
                    while let Ok(component) = comp_rx.try_recv() {
                        apply_component(
                            &mut state.accounting, &state.spawned, &mut chat_results,
                            &mut task_results, &self.live_status, component,
                        );
                    }
                    // A refused admission (queue full) is terminal
                    // Failed with its reason in the snapshot: the
                    // user hears why, not a phantom cancellation.
                    let synth_reason = |id: TaskId| -> String {
                        match self.supervisor.snapshot(id) {
                            Some(snap) if snap.state == TaskState::Failed => snap
                                .failure
                                .unwrap_or_else(|| "Task failed.".into()),
                            _ => "Cancelled by user.".into(),
                        }
                    };
                    let synth_chats: Vec<(usize, TaskId)> = state.chat_ids.iter()
                        .filter(|(key, id)| !state.accounting.chat_reported(*key)
                            && supervisor_done(self.supervisor.state(*id)))
                        .map(|(key, id)| (*key, *id))
                        .collect();
                    for (key, id) in synth_chats {
                        if state.accounting.record_chat(key) {
                            chat_results.push((synth_reason(id), false));
                        }
                    }
                    let synth: Vec<(usize, TaskId)> = state.spawned.iter()
                        .filter(|t| !state.accounting.task_reported(t.index))
                        .filter(|t| supervisor_done(self.supervisor.state(t.id)))
                        .map(|t| (t.index, t.id))
                        .collect();
                    for (index, id) in synth {
                        if state.accounting.record_task(index) {
                            task_results.insert(index, Err(synth_reason(id)));
                        }
                    }
                }
            }
        }
        drop(comp_tx);
        drop(mid_tx);

        // Aggregate in spawn order (initial segments, then mid-run).
        let spawned = &state.spawned;
        let mut task_parts: Vec<(String, bool, String)> = Vec::new();
        let mut steps_taken = 0usize;
        let mut provider_turns = 1 + midrun_segmenter_turns; // segmenter(s)
        let mut pending_tasks = resume.as_ref().map(|p| p.pending_tasks.clone()).unwrap_or_default();
        let mut evidence = resume.as_ref().map(|p| p.evidence.clone()).unwrap_or_default();
        let mut consequential_marks = resume.as_ref().map(|p| p.consequential_marks.clone()).unwrap_or_default();
        let mut task_record = resume.as_ref().and_then(|p| p.task_record.clone());
        let mut all_success = true;
        for task in spawned {
            match task_results.remove(&task.index) {
                Some(Ok(outcome)) => {
                    all_success &= outcome.success;
                    steps_taken += outcome.steps_taken;
                    provider_turns += outcome.provider_turns_in_session;
                    pending_tasks.extend(outcome.pending_tasks.clone());
                    evidence = outcome.evidence.clone();
                    consequential_marks = outcome.consequential_marks.clone();
                    task_record = outcome.task_record.clone().or(task_record);
                    task_parts.push((task.segment.clone(), outcome.success, outcome.summary.clone()));
                }
                Some(Err(e)) => {
                    all_success = false;
                    task_parts.push((task.segment.clone(), false, e));
                }
                None => {
                    all_success = false;
                    task_parts.push((task.segment.clone(), false, "Task did not report a result.".into()));
                }
            }
        }
        provider_turns += chat_results.len();
        for (_, chat_success) in &chat_results {
            all_success &= *chat_success;
        }
        let chat_summary = chat_results.iter()
            .map(|(s, _)| s.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let summary = combined_summary(
            (!chat_summary.trim().is_empty()).then_some(chat_summary.as_str()),
            &task_parts);
        let total_ms = started.elapsed().as_millis() as u64;
        self.traces.finish_run(&run_id, all_success, &summary);
        self.traces.push_event(&run_id, TraceEvent::new(0,
            TraceEventKind::StatusUpdate, "Ready", "").with_duration(total_ms));
        {
            let mut st = self.live_status.write();
            st.running = false;
            st.activity = Activity::Idle;
            st.draft_text.clear();
            st.thinking_text.clear();
            st.task_chips.clear();
            st.publish_reply(&summary);
            st.status_text = if all_success {
                format!("Done ({}ms): {}", total_ms, buadive_core::redact_secrets(&summary))
            } else {
                buadive_core::redact_secrets(&summary)
            };
        }
        if all_success {
            self.executor.memory.append_session_turn(&input.text, &summary);
        }
        let mut history = history;
        let mut total_history_turns = resume.as_ref().map_or(0, |p| p.total_history_turns);
        if all_success {
            push_history_turn(&mut history, SessionTurn { goal: input.text.clone(), summary: summary.clone() });
            total_history_turns += 1;
        }
        let outcome = AgentRunOutcome {
            latest_input: input.clone(),
            run_id,
            used_provider: true,
            provider_turns_in_session: provider_turns,
            model_signature: format!("{}:{}:{}:{:?}", cfg.provider.id(), cfg.model,
                cfg.reasoning_effort.as_str(), cfg.account_id(&cfg.provider)),
            model_label: cfg.model_pill_label(),
            history,
            total_history_turns,
            compacted: resume.as_ref().and_then(|p| p.compacted.clone()),
            recent_actions: Vec::new(),
            success: all_success,
            summary,
            steps_taken,
            pending_tasks,
            evidence,
            consequential_marks,
            task_record,
            total_ms,
            cancel_epoch: self.hub.cancel_epoch(),
        };
        drop(guard);
        Some(Ok(outcome))
    }

    fn segmented_outcome(
        &self,
        input: &SteerEvent,
        cfg: &AppConfig,
        resume: Option<&AgentRunOutcome>,
        summary: String,
        success: bool,
        steps_taken: usize,
        provider_turns: usize,
        started: Instant,
    ) -> AgentRunOutcome {
        AgentRunOutcome {
            latest_input: input.clone(),
            run_id: String::new(),
            used_provider: provider_turns > 0,
            provider_turns_in_session: provider_turns,
            model_signature: format!("{}:{}:{}:{:?}", cfg.provider.id(), cfg.model,
                cfg.reasoning_effort.as_str(), cfg.account_id(&cfg.provider)),
            model_label: cfg.model_pill_label(),
            history: resume.map(|p| p.history.clone()).unwrap_or_default(),
            total_history_turns: resume.map_or(0, |p| p.total_history_turns),
            compacted: resume.and_then(|p| p.compacted.clone()),
            recent_actions: Vec::new(),
            success,
            summary,
            steps_taken,
            pending_tasks: resume.map(|p| p.pending_tasks.clone()).unwrap_or_default(),
            evidence: resume.map(|p| p.evidence.clone()).unwrap_or_default(),
            consequential_marks: resume.map(|p| p.consequential_marks.clone()).unwrap_or_default(),
            task_record: resume.and_then(|p| p.task_record.clone()),
            total_ms: started.elapsed().as_millis() as u64,
            cancel_epoch: self.hub.cancel_epoch(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buadive_core::segments::{Segment, SegmentKind};

    #[test]
    fn resume_text_detection_for_live_unpause() {
        assert!(is_resume_text("resume"));
        assert!(is_resume_text("chalu karo"));
        assert!(is_resume_text("continue scrolling"));
        assert!(!is_resume_text("stop"));
        assert!(!is_resume_text("open youtube"));
        // Negated resume is the opposite instruction, in either
        // language: it must never unpause what it tells to stay.
        for text in [
            "don't continue",
            "do not resume",
            "continue mat karo",
            "resume nahi karna",
            "chalu mat karo",
            "never continue that",
        ] {
            assert!(!is_resume_text(text), "{text}");
        }
        // The urging particle is not a negation.
        assert!(is_resume_text("resume karo na"));
    }

    #[test]
    fn component_accounting_counts_each_report_once() {
        // Channel report + terminal-synthesis race for the same
        // component must not underflow pending and exit the collect
        // loop while other tasks still actuate.
        let mut accounting = ComponentAccounting::default();
        accounting.expect_chat();
        accounting.expect_chat(); // mid-run chat is its own component
        accounting.expect_task();
        accounting.expect_task();
        assert_eq!(accounting.pending(), 4);
        assert!(accounting.record_chat(0));
        assert!(!accounting.record_chat(0), "synthesized duplicate");
        assert!(accounting.record_chat(7), "mid-run chat counts separately");
        assert!(accounting.record_task(1));
        assert!(!accounting.record_task(1), "raced duplicate");
        assert_eq!(accounting.pending(), 1);
        assert!(accounting.record_task(2));
        assert_eq!(accounting.pending(), 0);
        assert!(!accounting.record_task(2));
        assert_eq!(accounting.pending(), 0, "never underflows");
    }

    #[test]
    fn correction_targets_the_named_task_not_the_most_recent() {
        let candidates = [(1, "youtube kholo"), (3, "spotify band karo"), (5, "mail bhejo")];
        // Named earlier task wins over most-recent.
        assert_eq!(target_task("no wait, youtube wala dusra video", &candidates),
            TargetDecision::One(1));
        assert_eq!(target_task("spotify nahi, chrome use karo", &candidates),
            TargetDecision::One(3));
        // Ordinals.
        assert_eq!(target_task("pehla wala rok do", &candidates), TargetDecision::One(1));
        assert_eq!(target_task("last one, other tab", &candidates), TargetDecision::One(5));
        assert_eq!(target_task("second wala pause karo", &candidates), TargetDecision::One(3));
        // Generic correction with several running: ambiguous, ask.
        assert_eq!(target_task("no wait, other tab", &candidates),
            TargetDecision::Ambiguous(vec![1, 3, 5]));
        // Tie on content: ambiguous between the tied only.
        let tied = [(1, "youtube kholo"), (3, "youtube pe lofi search karo")];
        assert_eq!(target_task("youtube wala change karo", &tied),
            TargetDecision::Ambiguous(vec![1, 3]));
        // Single candidate is the only possible target; none is none.
        assert_eq!(target_task("other tab", &[(9, "youtube kholo")]), TargetDecision::One(9));
        assert_eq!(target_task("other tab", &[]), TargetDecision::None);
        // Generic stop ties everything (control applies to all).
        assert_eq!(target_task("stop", &candidates),
            TargetDecision::Ambiguous(vec![1, 3, 5]));
        assert_eq!(target_task("spotify pause karo", &candidates), TargetDecision::One(3));
    }

    #[test]
    fn generic_pause_holds_coordinator_regardless_of_task_count() {
        // "pause karo" is a standing hold, not a pause of whichever
        // task happens to be the sole candidate: with one task
        // running it must still hold, or the next task spawned
        // (same utterance or mid-run) runs under a declared pause
        // while the identical words with two tasks running hold it.
        let one = [(1, "youtube kholo")];
        assert!(pause_holds_coordinator("pause karo", &one));
        assert!(pause_holds_coordinator("ruk jao", &one));
        assert!(pause_holds_coordinator("pause karo", &[]));
        // A pause naming its task (content or ordinal) is targeted:
        // future unrelated work is not held by it.
        assert!(!pause_holds_coordinator("youtube pause karo", &one));
        assert!(!pause_holds_coordinator("pehla wala pause karo", &one));
        let two = [(1, "youtube kholo"), (3, "spotify band karo")];
        assert!(pause_holds_coordinator("pause karo", &two));
        assert!(!pause_holds_coordinator("youtube wala pause karo", &two));
        assert!(!pause_holds_coordinator("dusra wala pause karo", &two));
    }

    #[test]
    fn midrun_segmenter_failure_fails_closed_except_named_correction() {
        use buadive_core::segments::SegmentKind;
        let candidates = [(1, "youtube kholo"), (3, "spotify band karo")];
        // Chat question: chat lane, tasks untouched.
        assert_eq!(midrun_fallback_kind("kya haal hai brh", &candidates), SegmentKind::Chat);
        // Generic correction, several tasks: chat, never a guessed steer.
        assert_eq!(midrun_fallback_kind("no wait other tab", &candidates), SegmentKind::Chat);
        // Correction naming exactly one running task still steers it.
        assert_eq!(midrun_fallback_kind("youtube wala dusra video", &candidates),
            SegmentKind::Steer);
        // Naming both: ambiguous, chat.
        assert_eq!(midrun_fallback_kind("youtube aur spotify dono", &candidates),
            SegmentKind::Chat);
    }

    #[test]
    fn dependent_task_skips_when_predecessor_state_is_gone() {
        assert_eq!(dep_decision(&[]), DepDecision::Proceed);
        assert_eq!(
            dep_decision(&[Some(TaskState::Completed)]),
            DepDecision::Proceed
        );
        assert_eq!(
            dep_decision(&[Some(TaskState::Completed), Some(TaskState::Completed)]),
            DepDecision::Proceed
        );
        assert_eq!(
            dep_decision(&[Some(TaskState::Cancelled)]),
            DepDecision::Skip
        );
        assert_eq!(
            dep_decision(&[Some(TaskState::Completed), Some(TaskState::Failed)]),
            DepDecision::Skip
        );
        // Missing capture: completion unprovable, never proceed.
        assert_eq!(dep_decision(&[None]), DepDecision::Skip);
        assert!(supervisor_done(None));
        assert!(supervisor_done(Some(TaskState::Cancelled)));
        assert!(!supervisor_done(Some(TaskState::Running)));
    }

    #[tokio::test]
    async fn pre_start_cancel_and_pause_survive_the_claim_reset() {
        use buadive_core::supervisor::CancelFlag;
        // Cancel applied before the sub-run starts: never runnable,
        // even though run_single's reset_for_run would clear the hub.
        let hub = SteeringHub::new();
        hub.request_cancel();
        assert!(!wait_until_runnable(&hub, &CancelFlag::new()).await);
        let hub = SteeringHub::new();
        let cancel = CancelFlag::new();
        cancel.cancel();
        assert!(!wait_until_runnable(&hub, &cancel).await);
        // Paused before start: waits, then runs on resume.
        let hub = SteeringHub::new();
        hub.set_paused(true);
        let waiter = {
            let hub = hub.clone();
            tokio::spawn(async move { wait_until_runnable(&hub, &CancelFlag::new()).await })
        };
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!waiter.is_finished(), "paused task must not start");
        hub.set_paused(false);
        assert!(waiter.await.unwrap());
        // Paused then cancelled: never runs.
        let hub = SteeringHub::new();
        hub.set_paused(true);
        let cancel = CancelFlag::new();
        let waiter = {
            let hub = hub.clone();
            let cancel = cancel.clone();
            tokio::spawn(async move { wait_until_runnable(&hub, &cancel).await })
        };
        tokio::time::sleep(Duration::from_millis(30)).await;
        cancel.cancel();
        assert!(!waiter.await.unwrap());
    }

    #[test]
    fn delegate_shapes_keep_single_run_semantics() {
        let seg = |t: &str, k: SegmentKind| Segment::new(t, k, 0.95);
        // Mixed chat+task: segmented.
        let plan = plan_segments(&[seg("hey brh", SegmentKind::Chat), seg("youtube kholo", SegmentKind::Task)], false);
        assert!(!should_delegate(&plan, false, "hey brh youtube kholo"));
        // Steer against pending agenda: delegate.
        let plan = plan_segments(&[seg("no wait other tab", SegmentKind::Steer)], true);
        assert!(should_delegate(&plan, true, "no wait other tab"));
        // First segment referencing the pending agenda: delegate —
        // a fresh sub-run would race the draft it sends.
        let plan = plan_segments(
            &[seg("send it", SegmentKind::Task), seg("open spotify", SegmentKind::Task)],
            true,
        );
        assert!(plan.items[0].waits_for_pending);
        assert!(should_delegate(&plan, true, "send it, open spotify"));
        // Same words, nothing pending: segmented dispatch.
        let plan = plan_segments(&[seg("send it", SegmentKind::Task)], false);
        assert!(!should_delegate(&plan, false, "send it"));
        // Screen chat only: delegate to perception path.
        let plan = plan_segments(&[seg("ye screen pe kya hai", SegmentKind::Chat)], false);
        assert!(should_delegate(&plan, false, "ye screen pe kya hai"));
        // Plain chat: segmented chat lane.
        let plan = plan_segments(&[seg("thanks bro", SegmentKind::Chat)], false);
        assert!(!should_delegate(&plan, false, "thanks bro"));
    }

    #[test]
    fn combined_summary_labels_parallel_parts() {
        assert_eq!(combined_summary(Some("hi!"), &[]), "hi!");
        assert_eq!(
            combined_summary(Some("hi!"), &[("youtube kholo".into(), true, "Opened YouTube.".into())]),
            "hi!\n✓ youtube kholo: Opened YouTube."
        );
        assert_eq!(
            combined_summary(None, &[("open x".into(), false, "Failed.".into())]),
            "Failed."
        );
    }

    #[test]
    fn dom_change_targets_one_task_never_broadcasts() {
        let candidates = [(1, "youtube kholo"), (3, "spotify band karo")];
        let window = "~ window changed: \"Spotify Premium\" (spotify.exe)\n+ 4 Button \"Play\"";
        // Actuator holder drives the foreground: it wins even when
        // the window title names the other task.
        assert_eq!(dom_target(window, &candidates, Some(1), None), Some(1));
        // No actuator: unique window identity wins.
        assert_eq!(dom_target(window, &candidates, None, None), Some(3));
        // Node names alone never identity-match ("Search" is in
        // every app): ambiguous with several tasks -> dropped.
        let nodes = "+ 4 Button \"Search\"\n+ 5 Button \"Play\"";
        assert_eq!(dom_target(nodes, &candidates, None, None), None);
        // Last actuator holder gets its own screen change.
        assert_eq!(dom_target(nodes, &candidates, None, Some(3)), Some(3));
        // A finished actuator holder is not a candidate anymore.
        assert_eq!(dom_target(nodes, &candidates, Some(9), Some(9)), None);
        // Sole unfinished task is the only possible owner.
        assert_eq!(dom_target(nodes, &[(7, "mail bhejo")], None, None), Some(7));
        assert_eq!(dom_target(nodes, &[], Some(1), Some(1)), None);
        // Window naming both tasks is ambiguous, not a coin flip.
        let both = "~ window changed: \"youtube spotify\" (chrome.exe)";
        assert_eq!(dom_target(both, &candidates, None, None), None);
    }

    #[test]
    fn dom_router_coalesces_latest_and_drops_finished_targets() {
        let candidates = [(1, "youtube kholo"), (3, "spotify band karo")];
        let mut router = DomRouter::default();
        let t0 = Instant::now();
        assert_eq!(router.offer(
            SteerEvent::dom_change("first"), &candidates, Some(1), t0), Some(1));
        // Burst for the same target: latest diff, original deadline.
        assert_eq!(router.offer(
            SteerEvent::dom_change("latest"), &candidates, Some(1),
            t0 + Duration::from_millis(100)), Some(1));
        assert!(router.flush_ready(t0 + Duration::from_millis(119),
            &HashSet::from([1, 3])).is_empty());
        let ready = router.flush_ready(
            t0 + Duration::from_millis(120), &HashSet::from([1, 3]));
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, 1);
        assert_eq!(ready[0].1.text, "latest");
        // Node-only diff goes to the remembered last actuator...
        assert_eq!(router.offer(
            SteerEvent::dom_change("+ 4 Button \"Search\""), &candidates,
            None, t0), Some(1));
        // ...and with no owner at all it is dropped, never queued.
        let mut fresh = DomRouter::default();
        assert_eq!(fresh.offer(
            SteerEvent::dom_change("+ 4 Button \"Search\""), &candidates,
            None, t0), None);
        assert!(fresh.next_deadline().is_none());
        // Target finishes while its diff is pending: dropped.
        let mut router = DomRouter::default();
        assert_eq!(router.offer(
            SteerEvent::dom_change("change"), &candidates, Some(3), t0), Some(3));
        assert!(router.flush_ready(
            t0 + Duration::from_secs(1), &HashSet::from([1])).is_empty());
        assert!(router.next_deadline().is_none());
    }

    #[test]
    fn chip_caption_is_each_tasks_own_status() {
        let mut sub = LiveStatus {
            running: true,
            activity: Activity::Acting,
            tool_caption: Some((Activity::Acting, Instant::now(), "Clicking Search".into())),
            ..Default::default()
        };
        assert_eq!(chip_caption(&sub, TaskChipState::Running, None), "Clicking Search");
        // Paused/queued/waiting override the stale tool caption.
        assert_eq!(chip_caption(&sub, TaskChipState::Paused, None), "Paused");
        assert_eq!(chip_caption(&sub, TaskChipState::Queued, None), "Queued");
        assert_eq!(chip_caption(&sub, TaskChipState::WaitingForActuator, None),
            "Waiting for mouse/keyboard");
        sub.running = false;
        assert_eq!(chip_caption(&sub, TaskChipState::Running, None),
            "Waiting to start");
        sub.running = true;
        sub.tool_caption = None;
        sub.thinking_text = "Find the lofi playlist\nthen play".into();
        assert_eq!(chip_caption(&sub, TaskChipState::Running, None),
            "Find the lofi playlist");
        let failed: std::result::Result<AgentRunOutcome, String> =
            Err("Spotify did not open.\ndetail".into());
        assert_eq!(chip_caption(&sub, TaskChipState::Failed, Some(&failed)),
            "Spotify did not open.");
        // Chips summary: every parallel task on one line.
        let chips = vec![
            TaskChip { label: "youtube kholo".into(), caption: "Clicking Search".into(),
                state: TaskChipState::Running, activity: Activity::Acting },
            TaskChip { label: "spotify".into(), caption: "Done".into(),
                state: TaskChipState::Done, activity: Activity::Idle },
        ];
        assert_eq!(task_chips_summary(&chips),
            "● youtube kholo: Clicking Search · ✓ spotify: Done");
        assert_eq!(chips_activity(&chips), Activity::Acting);
    }

    #[test]
    fn chip_cap_keeps_unfinished_and_recent_finished() {
        let chip = |n: usize, state: TaskChipState| TaskChip {
            label: format!("task{n}"), caption: String::new(),
            state, activity: Activity::Idle,
        };
        let mut chips: Vec<TaskChip> = (0..6)
            .map(|n| chip(n, TaskChipState::Done)).collect();
        chips.extend((6..10).map(|n| chip(n, TaskChipState::Running)));
        let capped = cap_chips(chips);
        assert_eq!(capped.len(), MAX_TASK_CHIPS);
        let labels: Vec<&str> = capped.iter().map(|c| c.label.as_str()).collect();
        // All 4 running + the 4 most recent finished, spawn order.
        assert_eq!(labels, ["task2", "task3", "task4", "task5",
            "task6", "task7", "task8", "task9"]);
        // More unfinished than the cap: the newest survive, not the
        // first eight (the just-asked task must be visible).
        let chips: Vec<TaskChip> = (0..11)
            .map(|n| chip(n, TaskChipState::Running)).collect();
        let labels: Vec<String> = cap_chips(chips).iter()
            .map(|c| c.label.clone()).collect();
        assert_eq!(labels, (3..11).map(|n| format!("task{n}"))
            .collect::<Vec<_>>());
    }

    #[test]
    fn ordinal_past_the_last_task_asks_and_short_names_target() {
        let candidates = [(1, "youtube kholo"), (3, "spotify band karo")];
        // "third wala" with two running: ask, never content-guess.
        assert_eq!(target_task("third wala rok do", &candidates),
            TargetDecision::Ambiguous(vec![1, 3]));
        // Short app names are identity, not filler.
        let candidates = [(1, "ai kholo"), (3, "youtube kholo")];
        assert_eq!(target_task("ai wala dusra video", &candidates),
            TargetDecision::One(1));
        // Devanagari task names survive tokenisation whole.
        let candidates = [(1, "यूट्यूब खोलो"), (3, "स्पॉटिफ़ाई बंद करो")];
        assert_eq!(target_task("यूट्यूब वाला नहीं", &candidates),
            TargetDecision::One(1));
    }

    #[test]
    fn task_prompt_context_carries_chat_history_and_siblings() {
        let history = vec![
            SessionTurn { goal: "mera naam Prtha hai".into(),
                summary: "Noted, Prtha.".into() },
        ];
        let chat_texts = vec!["brh lofi mood hai aaj".to_string()];
        let prior_chat = vec![("Lofi is chill.".to_string(), true),
            ("failed reply".to_string(), false)];
        let siblings = vec!["spotify band karo".to_string(),
            "spotify band karo".to_string(), "  ".to_string()];
        let context = task_prompt_context(&TaskContextParts {
            history: &history,
            chat_texts: &chat_texts,
            prior_chat: &prior_chat,
            dep: Some("chrome kholo"),
            siblings: &siblings,
        }).expect("context present");
        assert!(context.contains("background only"), "{context}");
        assert!(context.contains("mera naam Prtha hai"), "{context}");
        assert!(context.contains("brh lofi mood hai aaj"), "{context}");
        assert!(context.contains("Lofi is chill."), "{context}");
        assert!(!context.contains("failed reply"), "{context}");
        assert!(context.contains("chrome kholo"), "{context}");
        assert_eq!(context.matches("spotify band karo").count(), 1, "{context}");
        assert!(context.contains("do not do their work"), "{context}");
        // Nothing to carry: no block at all (single plain task).
        assert!(task_prompt_context(&TaskContextParts {
            history: &[], chat_texts: &[], prior_chat: &[],
            dep: None, siblings: &[],
        }).is_none());
        // Secrets in chat never ride into the planner prompt raw,
        // and the block is capped.
        let secret_chat = vec![format!("token=supersecretvalue {}", "x".repeat(5000))];
        let context = task_prompt_context(&TaskContextParts {
            history: &[], chat_texts: &secret_chat, prior_chat: &[],
            dep: None, siblings: &[],
        }).unwrap();
        assert!(!context.contains("supersecretvalue"), "{context}");
        assert!(context.chars().count() <= 1600);
    }

    #[test]
    fn midrun_guard_reports_fallback_on_drop_exactly_once() {
        // Segmenter task panic/abandonment: the collect loop must
        // still get its one report or it hangs with the claim held.
        let (tx, mut rx) = mpsc::unbounded_channel::<MidRunUtterance>();
        drop(MidRunGuard {
            tx: tx.clone(),
            event: Some(SteerEvent::text_final("resume karo", 2)),
        });
        let report = rx.try_recv().expect("fallback report");
        assert!(report.segments.is_none());
        assert_eq!(report.event.text, "resume karo");
        // Normal send disarms the drop report.
        MidRunGuard {
            tx,
            event: Some(SteerEvent::text_final("hey", 1)),
        }.send(Some(Vec::new()));
        let report = rx.try_recv().expect("real report");
        assert!(report.segments.is_some());
        assert!(rx.try_recv().is_err(), "exactly once");
    }

    #[test]
    fn hold_pauses_later_spawns_and_resume_clears_it() {
        // Coordinator state machine for Hold -> new task -> resume:
        // held spawns start paused (applied in apply_segment_plan
        // from state.held), targeted resume keeps the hold while
        // a sibling stays paused, generic resume clears it.
        let mut state = CoordinatorState { held: true, ..Default::default() };
        let mk = |state: &mut CoordinatorState, index: usize, segment: &str| {
            let hub = SteeringHub::new();
            if state.held {
                hub.set_paused(true);
            }
            state.accounting.expect_task();
            state.spawned.push(SpawnedTask {
                index,
                id: TaskId(index as u64),
                hub,
                segment: segment.into(),
                label: segment.into(),
                live_status: Arc::new(RwLock::new(LiveStatus::default())),
            });
        };
        mk(&mut state, 1, "youtube kholo");
        mk(&mut state, 2, "spotify band karo");
        assert!(state.spawned.iter().all(|t| t.hub.is_paused()));
        state.resume_tasks("youtube wala resume karo");
        assert!(!state.spawned[0].hub.is_paused());
        assert!(state.spawned[1].hub.is_paused());
        assert!(state.held, "sibling still paused: hold stands");
        state.resume_tasks("resume karo");
        assert!(state.spawned.iter().all(|t| !t.hub.is_paused()));
        assert!(!state.held);
        assert_eq!(cap_chars(&"x".repeat(5000), 64).chars().count(), 64);
        assert_eq!(cap_chars(" short ", 64), "short");
    }

    #[test]
    fn actuator_lease_covers_actions_and_desktop_observation() {
        use crate::executor::tool_actuates;
        for tool in ["click", "type_text", "hotkey", "open_app", "scroll", "drag", "unknown_tool"] {
            assert!(tool_actuates(tool), "{tool} must take the lease");
        }
        // Only tools touching no shared desktop state stay
        // lease-free; wait/watch poll observe-only and bind ids
        // once under the lease at the end.
        for tool in ["wait", "watch_dom", "list_apps", "list_files", "read_file", "list_windows", "memory_read", "memory_search"] {
            assert!(!tool_actuates(tool), "{tool} must not take the lease");
        }
        // Desktop observation serialises: inspect/capture rebind
        // the shared `eN` ids a sibling is about to click,
        // screenshot captures torn frames, snippet copies to the
        // clipboard by default and focuses its window target.
        for tool in ["screenshot", "snippet", "inspect"] {
            assert!(tool_actuates(tool), "{tool} must take the lease");
        }
        // Clipboard is a shared actuator surface: reading it must
        // serialise with another task's write/paste sequence.
        assert!(tool_actuates("clipboard_read"));
        // No argument form exempts capture: plain snippet already
        // copies to the clipboard (its default), plain screenshot
        // already writes badges/bindings.
        use crate::executor::tool_actuates_args;
        let plain = serde_json::json!({});
        assert!(tool_actuates_args("screenshot", &plain));
        assert!(tool_actuates_args("snippet", &plain));
        assert!(tool_actuates_args(
            "snippet",
            &serde_json::json!({"copy_to_clipboard": false})
        ));
        assert!(!tool_actuates_args("wait", &plain));
        assert!(!tool_actuates_args("watch_dom", &plain));
    }
}
