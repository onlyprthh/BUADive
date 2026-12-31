//! Spoken feedback: the app side of `SpeechFeedbackGuard`.
//!
//! The guard in `buadive-voice` (echo suppression, barge-in) had
//! no caller because no speech-out path existed at all: a
//! hand-set `voice.feedback_mode = "brief"` changed nothing.
//! This module is that path. It speaks the final reply of a
//! dispatched run through the platform TTS one sentence chunk at
//! a time (the Kokoro interrupt pattern; the model itself is
//! deferred on its GPL phonemizer — see
//! `docs/research/hybrid-wave8-voice.md`), arming the guard for a
//! chunk only once its TTS process has actually spawned — arming
//! it for speech that never happens would suppress the user's own
//! words as "echo" of silence. Default mode is Silent: offering a
//! reply then costs one mode check and spawns nothing, and the
//! worker thread starts lazily on the first spoken utterance.
//!
//! Text reaches the TTS on stdin, never interpolated into a
//! command line or script, so a reply containing quotes or shell
//! syntax is spoken, not executed. Barge-in (the voice worker
//! cancelling the guard, a newer reply superseding, or the user
//! switching feedback off) kills the TTS process from the worker
//! thread; the UI never blocks or polls for speech.

use buadive_core::VoiceFeedbackMode;
use buadive_voice::SpeechFeedbackGuard;
use parking_lot::{Condvar, Mutex};
use std::{
    io::Write,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct FeedbackSpeaker {
    inner: Arc<Inner>,
}

struct Inner {
    guard: SpeechFeedbackGuard,
    /// Latest reply waiting to be spoken, with the guard
    /// generation it was queued under. One slot, latest wins:
    /// queueing stale replies would speak answers to questions
    /// the user has already moved past, and the generation fences
    /// a reply superseded before the worker woke.
    pending: Mutex<Option<(String, u64)>>,
    pending_ready: Condvar,
    /// `output_updated_at` of the last reply offered, so one
    /// reply is spoken once even if offered again.
    last_offered: Mutex<Option<Instant>>,
    worker_started: AtomicBool,
}

impl FeedbackSpeaker {
    pub fn new(guard: SpeechFeedbackGuard) -> Self {
        Self {
            inner: Arc::new(Inner {
                guard,
                pending: Mutex::new(None),
                pending_ready: Condvar::new(),
                last_offered: Mutex::new(None),
                worker_started: AtomicBool::new(false),
            }),
        }
    }

    /// Offer a dispatched run's final reply. Returns whether it
    /// was queued for speech. `run_started` fences stale replies:
    /// a run that published nothing new (silent, cancelled) must
    /// not re-speak the previous run's answer.
    pub fn offer_final_reply(
        &self,
        text: &str,
        updated_at: Option<Instant>,
        run_started: Instant,
        running: bool,
    ) -> bool {
        // Check-and-mark under one lock hold: reading the last
        // offered stamp, dropping the lock, then marking let two
        // concurrent offers of the same reply both pass the dedupe
        // and speak it twice (and let an older offer overwrite a
        // newer pending one). Lock order last_offered -> pending
        // is the only order taken anywhere.
        let mut last = self.inner.last_offered.lock();
        if !should_speak(
            self.inner.guard.mode(),
            text,
            updated_at,
            run_started,
            running,
            *last,
        ) {
            return false;
        }
        *last = updated_at;
        self.queue(text);
        true
    }

    /// Offer a message with no reply timestamp (a dispatch error).
    /// Silent mode still speaks nothing.
    pub fn offer_message(&self, text: &str) -> bool {
        if self.inner.guard.mode() == VoiceFeedbackMode::Silent || text.trim().is_empty() {
            return false;
        }
        self.queue(text);
        true
    }

    fn queue(&self, text: &str) {
        // A newer reply supersedes speech in flight: interrupting
        // the guard fences the old reply's chunk loop (no next
        // sentence) and makes the worker kill the current TTS
        // process and move on to this one. The returned generation
        // is this reply's fence token.
        let generation = self.inner.guard.interrupt();
        *self.inner.pending.lock() = Some((text.to_string(), generation));
        self.ensure_worker();
        self.inner.pending_ready.notify_one();
    }

    fn ensure_worker(&self) {
        if self.inner.worker_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let inner = Arc::clone(&self.inner);
        let spawned = std::thread::Builder::new()
            .name("buadive-speech-feedback".into())
            .spawn(move || worker(&inner));
        if spawned.is_err() {
            self.inner.worker_started.store(false, Ordering::SeqCst);
            tracing::warn!("Could not start the spoken-feedback worker");
        }
    }
}

/// Whether a final reply should be spoken. Pure so the fences
/// are unit-tested without a TTS process.
fn should_speak(
    mode: VoiceFeedbackMode,
    text: &str,
    updated_at: Option<Instant>,
    run_started: Instant,
    running: bool,
    last_offered: Option<Instant>,
) -> bool {
    if mode == VoiceFeedbackMode::Silent || running {
        return false;
    }
    let trimmed = text.trim();
    // The user caused the stop and knows it happened; announcing
    // it back is noise (and its echo could only confuse).
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("Cancelled by user.")
        || trimmed.eq_ignore_ascii_case("Stopped by user.")
    {
        return false;
    }
    match updated_at {
        Some(at) => at >= run_started && last_offered != Some(at),
        None => false,
    }
}

/// Rough speech duration for the guard's echo window. The guard
/// clamps to its own bounds; the worker also calls
/// `finish_utterance` on natural TTS exit, so this only covers
/// the window while speech is still playing.
fn estimate_duration_ms(chunk: &str) -> u64 {
    // Per chunk, not per reply: the echo window tracks the
    // sentence actually playing (chunks are at most 160 chars).
    (chunk.chars().count() as u64 * 70).clamp(600, 12_000)
}

fn worker(inner: &Inner) {
    loop {
        let (text, generation) = {
            let mut pending = inner.pending.lock();
            while pending.is_none() {
                inner.pending_ready.wait(&mut pending);
            }
            pending.take().expect("checked non-empty")
        };
        speak_once(&inner.guard, &text, generation);
    }
}

fn speak_once(guard: &SpeechFeedbackGuard, text: &str, generation: u64) {
    // Queued while Brief, switched to Silent before the worker
    // woke: plan nothing, spawn nothing. (Mode-off also bumps the
    // generation, so the arm below would refuse anyway.)
    let chunks = guard.plan_chunks(text);
    let mut armed_any = false;
    for chunk in &chunks {
        // Spawn first, arm second: if no TTS exists on this machine
        // the guard must stay unarmed, or it would suppress the
        // user's speech as echo of an utterance nobody heard.
        let Some(mut child) = spawn_tts() else {
            tracing::warn!("Spoken feedback is on but no text-to-speech program could be started");
            if armed_any {
                guard.finish_utterance();
            }
            return;
        };
        if guard
            .arm_chunk(chunk, estimate_duration_ms(chunk), generation)
            .is_none()
        {
            // Barge-in, a superseding reply, or feedback switched
            // off since this reply was planned: speak no further
            // sentence. The interrupter already set the echo tail.
            let _ = child.kill();
            let _ = child.wait();
            return;
        }
        armed_any = true;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(chunk.as_bytes());
            // Dropping stdin ends the chunk input.
        }
        loop {
            match child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) => {
                    if !guard.is_speaking() {
                        // Barge-in, a superseding reply, or feedback
                        // switched off: stop the voice now. The
                        // guard already holds the echo tail for the
                        // room, and the generation fence stops any
                        // next chunk even if this kill fails.
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(40));
                }
                Err(_) => {
                    guard.finish_utterance();
                    return;
                }
            }
        }
        // Chunk finished naturally; speaking stays armed across
        // chunks so a superseding reply always fences the loop.
    }
    if armed_any {
        guard.finish_utterance();
    }
}

/// Fixed TTS command lines. The reply text is never part of
/// these; it is written to the child's stdin.
#[cfg(windows)]
fn tts_candidates() -> Vec<(&'static str, Vec<&'static str>)> {
    vec![(
        "powershell.exe",
        vec![
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$t=[Console]::In.ReadToEnd(); \
             Add-Type -AssemblyName System.Speech; \
             $s=New-Object System.Speech.Synthesis.SpeechSynthesizer; \
             $s.Speak($t)",
        ],
    )]
}

#[cfg(target_os = "macos")]
fn tts_candidates() -> Vec<(&'static str, Vec<&'static str>)> {
    // `say` with no message reads the utterance from stdin.
    vec![("/usr/bin/say", Vec::new())]
}

#[cfg(target_os = "linux")]
fn tts_candidates() -> Vec<(&'static str, Vec<&'static str>)> {
    // espeak-ng/espeak read the utterance from stdin when no
    // text argument is given, and block until it is spoken.
    vec![("espeak-ng", Vec::new()), ("espeak", Vec::new())]
}

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn tts_candidates() -> Vec<(&'static str, Vec<&'static str>)> {
    Vec::new()
}

fn spawn_tts() -> Option<Child> {
    for (program, args) in tts_candidates() {
        let mut command = Command::new(program);
        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        match command.spawn() {
            Ok(child) => return Some(child),
            // Try the next candidate only when this one is absent;
            // a present-but-failing TTS must not fall through to a
            // second voice speaking over the first's partial audio.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn silent_mode_and_stale_or_running_replies_are_never_spoken() {
        let started = Instant::now();
        let fresh = Some(started + Duration::from_millis(10));
        assert!(!should_speak(
            VoiceFeedbackMode::Silent,
            "Done",
            fresh,
            started,
            false,
            None
        ));
        assert!(should_speak(
            VoiceFeedbackMode::Brief,
            "Opened YouTube",
            fresh,
            started,
            false,
            None
        ));
        // Previous run's reply, a reply still being produced, a
        // reply already offered, and stop notices never speak.
        assert!(!should_speak(
            VoiceFeedbackMode::Brief,
            "Old answer",
            Some(started - Duration::from_millis(10)),
            started,
            false,
            None
        ));
        assert!(!should_speak(
            VoiceFeedbackMode::Conversational,
            "Working on it",
            fresh,
            started,
            true,
            None
        ));
        assert!(!should_speak(
            VoiceFeedbackMode::Brief,
            "Opened YouTube",
            fresh,
            started,
            false,
            fresh
        ));
        assert!(!should_speak(
            VoiceFeedbackMode::Brief,
            "Stopped by user.",
            fresh,
            started,
            false,
            None
        ));
        assert!(!should_speak(
            VoiceFeedbackMode::Brief,
            "  ",
            fresh,
            started,
            false,
            None
        ));
        assert!(!should_speak(
            VoiceFeedbackMode::Brief,
            "Done",
            None,
            started,
            false,
            None
        ));
    }

    #[test]
    fn reply_text_never_enters_the_tts_command_line() {
        // The utterance travels on stdin; command lines are fixed
        // literals, so quotes/shell syntax in a reply cannot be
        // executed by the speech path.
        for (program, args) in tts_candidates() {
            assert!(!program.is_empty());
            for arg in args {
                assert!(!arg.contains("{}"), "{arg}");
            }
        }
        assert_eq!(estimate_duration_ms(""), 600);
        assert_eq!(
            estimate_duration_ms(&"x".repeat(160)),
            160 * 70,
            "estimate follows the chunk actually playing"
        );
    }

    #[test]
    fn concurrent_offers_of_one_reply_speak_it_exactly_once() {
        // The dedupe check-and-mark must be atomic: with the lock
        // dropped between them, racing offers of the same reply
        // all passed and queued it repeatedly.
        for _ in 0..20 {
            let guard = SpeechFeedbackGuard::new(VoiceFeedbackMode::Brief);
            let speaker = FeedbackSpeaker::new(guard);
            // Pre-start the worker slot so offers queue without
            // spawning a real TTS process in the test.
            speaker.inner.worker_started.store(true, Ordering::SeqCst);
            let started = Instant::now();
            let at = started + Duration::from_millis(1);
            let barrier = std::sync::Barrier::new(16);
            let accepted: usize = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..16)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            speaker.offer_final_reply("Done", Some(at), started, false)
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap() as usize)
                    .sum()
            });
            assert_eq!(accepted, 1, "exactly one offer wins the dedupe");
        }
    }

    #[test]
    fn silent_speaker_queues_nothing_and_starts_no_worker() {
        let speaker = FeedbackSpeaker::new(SpeechFeedbackGuard::default());
        let started = Instant::now();
        assert!(!speaker.offer_final_reply("Done", Some(started), started, false));
        assert!(!speaker.offer_message("Error"));
        assert!(speaker.inner.pending.lock().is_none());
        assert!(!speaker.inner.worker_started.load(Ordering::SeqCst));
    }
}
