# Hybrid Wave 8 — Voice Parts Evaluation (31 Dec 2026)

Scope: Smart Turn endpointing pattern, keyword control lane,
AEC/self-echo, Kokoro TTS sentence-chunk interrupt. Rule: integrate
what fits existing dependencies without breaking the Windows build;
document rejected artifacts with license reasons. Code/weights/
dataset licenses are separate artifacts and were checked separately.
This repo is MIT; anything noncommercial, share-alike, GPL-linked or
proprietary-keyed is rejected for the shipped binary regardless of
quality. No new dependency was added in this wave; every integrated
part is platform-independent Rust, so the Windows build surface is
unchanged (Windows build itself remains UNPROVEN from Linux, as
before — Lenovo proof PENDING).

## 1. Smart Turn endpointing

| Artifact | License | Verdict |
|---|---|---|
| Pipecat Smart Turn v3 model (Whisper-tiny encoder + linear head, 8M params, 8 MB int8 / 32 MB fp32 ONNX, 16 kHz ≤8 s window, 23 languages) | BSD-2-Clause (code and weights) | **Pattern integrated; model deferred** (below) |
| LiveKit turn detector (Qwen2.5-0.5B fine-tune) | Non-standard LiveKit Model License | **Rejected**: not an OSI license; redistribution terms unclear for an MIT binary |
| Silero VAD (already shipped) | MIT | Kept as the VAD Smart Turn sits behind |

Smart Turn's architecture is: VAD reports silence → turn model
judges finished vs mid-thought pause → complete endpoints, not
complete keeps capturing, configured silence is the hard ceiling.
`crates/buadive-voice/src/turn.rs` implements that pattern judged
from the partial transcript already produced (no model, no audio
re-read): clearly complete (terminal punctuation, control phrase,
app command) endpoints at 9 quiet frames (288 ms vs 450 ms default,
gated on a decode that includes the speech tail, same gate as the
navigation short pause); clearly incomplete (dangling
conjunction/preposition/article, object-less lead-in, open quote,
trailing comma — English + Hindi roman/Devanagari) holds the VAD
endpoint up to +512 ms and at most 2× the configured silence;
anything else keeps the configured silence exactly (the
no-regression invariant, test-pinned). Confirmation answers are
never moved.

Model deferred, not rejected: `ort` (ONNX Runtime, load-dynamic) is
already a dependency, so inference fits — but the model needs a
Whisper mel-spectrogram frontend this crate does not have, plus a
new hashed artifact in the voice-pack installer, and a wrong mel
frontend fails silently (plausible probabilities, worse
endpointing). Next step when Lenovo verification is available:
implement mel frontend against the reference `inference.py`
fixtures, ship `smart-turn-v3.x-cpu.onnx` as an optional voice-pack
file, and let its probability replace/augment `assess_turn` behind
the same `required_quiet_frames` contract.

## 2. Keyword control lane

| Artifact | License | Verdict |
|---|---|---|
| openWakeWord code / feature models | Apache-2.0 | Code fine |
| openWakeWord pretrained phrase heads | CC-BY-NC-SA-4.0 | **Rejected**: noncommercial + share-alike weights cannot ship in this MIT binary; training our own head is a data project, not an integration |
| Picovoice Porcupine | Proprietary, access-key/commercial | **Rejected**: key-gated proprietary engine |
| sherpa-onnx keyword spotting (Zipformer KWS) | Apache-2.0 (code and published models) | **Deferred**: new native dependency + model pack to duplicate a lane that already exists — stop/hold fire tier-0 on ASR partials today; revisit only if always-on wake-word (mic gated by KWS instead of ASR) becomes a requirement |
| Existing ASR-partial lane (`steerer.rs`, `capture.rs`) | — | **Extended** (below) |

Gap found: stop/hold fired tier-0 on partials, but "continue"
while paused fell through to the steerer and cost a planner turn —
in the one state where the word is unambiguous. Wave 8 adds the
resume half: whole-utterance resume phrases (English, Hindi
roman/Devanagari, Indonesian, Romanian) unpause tier-0 on the
partial, gated on `hub.is_paused()` so media meanings ("resume the
video") are never captured, and — unlike stop — gated on the echo
guard and speaker verification, so feedback saying "continuing"
cannot unpause its own task. Final-only decodes unpause through
the same verified path; the final never steers as a new task.

## 3. AEC / self-echo

| Artifact | License | Verdict |
|---|---|---|
| WebRTC AEC3 / webrtc-audio-processing | BSD-3-Clause + patent grant (abseil-cpp Apache-2.0) | **Rejected for now**: license is fine, build is not — a C++/abseil/meson native build inside the single-binary Windows build is exactly the breakage class this wave must not introduce |
| SpeexDSP echo canceller | BSD-style | **Deferred**: C library, needs a reference signal we do not have (below) and a native build step |
| RNNoise | BSD-3-Clause code; pretrained-weights licensing historically ambiguous | **Rejected**: noise suppression, not echo cancellation; does not solve self-echo |
| PJSIP AEC | GPL-2.0 / commercial | **Rejected**: copyleft or paid license |
| macOS VoiceProcessingIO | OS API | Already used (`echo.rs`) |
| Windows driver APO (non-raw mic) | OS/driver | Already the default path; raw-mic mode trades it away by documented user choice |

Root constraint: true AEC needs the reference PCM sent to the
speakers. Spoken feedback today is a platform TTS subprocess
(PowerShell `System.Speech` / `say` / espeak), so no reference
exists in-process; cancelling without one is just gating, which
deafens the user (the root an earlier wave removed). Integrated
instead, in order of what the current architecture supports:

1. **Per-chunk echo reference** (`speech_out.rs` + app worker):
   the guard's reference text is now the sentence chunk actually
   playing, not the whole capped reply — future sentences the user
   legitimately says are no longer suppressed as echo, and the
   echo window tracks real playback. Generation fencing makes
   barge-in/supersede/mode-off stop the next chunk even if killing
   the TTS process fails.
2. **NLMS canceller staged** (`aec.rs`): pure-Rust adaptive FIR
   with fixed reference delay and double-talk freeze, tested on
   synthetic delayed room echo (>20 dB reduction, near-end speech
   survives double-talk, NaN-safe). Deliberately **not wired into
   capture**: there is no reference signal to feed it until local
   synthesis (Kokoro path) plays audio in-process. Claiming live
   AEC before that would be fake.

## 4. Kokoro TTS sentence-chunk interrupt

| Artifact | License | Verdict |
|---|---|---|
| Kokoro-82M weights/voices | Apache-2.0 | Fine |
| kokoro-onnx runtime code | MIT | Fine |
| espeak-ng + phonemizer (standard G2P pipeline) | GPL-3.0 | **Rejected for the shipped binary**: linking/bundling GPL phonemization into the MIT app makes the combined work GPL; a separate-process GPL component with source offer, or a proven non-GPL G2P (e.g. misaki), is a prerequisite, not a detail |
| Model size | — | 82M params, ~86 MB quantized to ~330 MB fp32, plus voices — a voice-pack download decision for the owner, not a silent bundle |

Deps-wise Kokoro would fit (`ort` for inference, `cpal` already
present for playback, which is also where the AEC reference would
come from), but the GPL phonemizer blocks it today. The
**sentence-chunk interrupt pattern is integrated now** on the
platform TTS: replies are planned into sentence chunks
(`sentence_chunks`: sentence terminators incl. Devanagari danda,
clause/word fallback, decimals/abbreviations/domains spared, mode
cap applied at boundaries — never mid-word as the old 90/280-char
truncation did), spoken one chunk per TTS spawn, armed per chunk
in the echo guard, and fenced by generation so barge-in stops the
next sentence unconditionally. When a GPL-free G2P is proven,
Kokoro synthesis drops into the same chunk loop and its PCM
becomes the `aec.rs` reference.

## What is NOT claimed

- No live AEC, no Kokoro voice, no Smart Turn model, no wake word.
- Endpointing/resume/chunk behaviour is Linux-unit-tested only;
  felt latency and Lenovo proof are PENDING, as with every wave.
- The transcript-judged turn assessment is a pattern
  implementation, not a learned model: unknown text keeps the
  configured silence, so its failure mode is today's behaviour.
