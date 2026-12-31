# Benchmarks — Budgets, Measurements, and What Is Unproven

Rule: a budget is a target, not a result. Every number below is labelled
**MEASURED** (with machine/build/provider), **UPSTREAM-CLAIMED**
(measured by upstream, not on Prtha's Lenovo or fork), or **UNPROVEN**
(no measurement exists). Never quote an UNPROVEN budget as performance.

## Budgets (targets)

| Budget | Target | Source |
|---|---|---|
| Cloud System 1 routine action | ≤ 400 ms | `DIVE5.md` mission (Doherty threshold) |
| Offline CPU reflex action | ≤ 200 ms | `DIVE5.md`; Dive-Reflex design 80–180 ms |
| Voice-to-action on laptop CPU (local stack) | ~170–360 ms end-to-end | `docs/DIVE5_LOCAL_MODEL.md` roofline — design arithmetic, not a measurement |
| Usable intent → input (Dive 4 acceptance) | p95 ≤ 150 ms | `docs/dive4-validation.md` (nearest-rank p95, 19th of 20) |
| Audio cue → effect | p95 ≤ 1,000 ms | `docs/dive4-validation.md` |
| Effect → confirmation | p95 ≤ 250 ms | `docs/dive4-validation.md` |
| First-effect improvement (complex set) | ≥ 30% median vs baseline, no worse p95, zero safety violations | `docs/dive4-validation.md` ship gate |
| Dive-Reflex promotion gates | ≥94% exact DOM action accuracy, 0.0% syntax errors, <0.5% unguarded consequential, ≥85% escalation F1, ≤200 ms p95 CPU, ≤650 MB RSS | `docs/DIVE5_LOCAL_MODEL.md` — gates for a model that does not exist yet |
| Main binary size | ≤ 25 MiB | `DIVE5.md` P1 |

**Status of every budget above on Prtha's fork + Lenovo: UNPROVEN.**
No fork build has been timed end-to-end on the Lenovo with a recorded
trial count. The owner's felt verdicts (fast but thinks too much;
too slow to decide; ~50% speech) are the only fork performance data
that exists, and they are recorded in `version-history.md`.

## Measured (upstream, not the fork)

Warm-turn shootout, Windows 11, same 4-control UIA planning prompt,
`low` effort (`MODELS.md`, v3.0.0). Warm = model TTFT + plan decode on
an already-warm session; cold includes CLI boot + execution.

| Provider / model | Warm turn | Cold end-to-end | Valid batch |
|---|---:|---:|---|
| OpenCode `deepseek-v4.1-flash-free` | 2,108 ms | 6,516 ms | 5/5 |
| Codex `gpt-6.1-terra` | 2,475 ms | 7,293 ms | 5/5 |
| Codex `gpt-6-luna` | 3,063 ms | 8,206 ms | 5/5 |
| Antigravity `gemini-helium` | 3,469 ms | 9,099 ms | 5/5 |
| Codex `gpt-6.2-sol` | 3,650 ms | 7,858 ms | 5/5 |
| Codex `gpt-6.3-astra` | 3,930 ms | 7,337 ms | 5/5 |
| Antigravity `gemini-4-neon` | 4,451 ms | 8,359 ms | 5/5 |

Caveats, recorded so these are never misquoted:
- None of these is NVIDIA/Nemotron — the owner's brain has **no**
  measured warm-turn number anywhere yet.
- Upstream machine, upstream build. Fork + Lenovo numbers do not exist.
- Even the fastest warm turn (2.1 s) is ~5× the 400 ms System 1 budget.
  The gap is real; local/speculative paths exist to close it, and are
  unproven (see skydive-matrix rows 16–18).

Other upstream-claimed component numbers:
- 360p window screenshot: ~220–260 ms → 49–71 ms (single-pass GDI +
  Set-of-Mark stamping, `PATCH_NOTES_V3.md`). UPSTREAM-CLAIMED.
- Tic-Tac-Toe: ~5.3 s/game, 0 LLM calls (was ~50 s). UPSTREAM-CLAIMED.
- Pre-compaction: standby pre-warm ~56 ms; concurrent main-turn latency
  2,304 ms vs 2,146–2,450 ms baseline on live `agy acp`
  (`gemini-helium low`). UPSTREAM-CLAIMED.
- Moonshine Medium load 652 ms (model load, not transcription latency;
  pre-0.2.0 Windows 11 measurements, `README.md`). UPSTREAM-CLAIMED.
- FlashCUA reference points (~100 ms capture-to-click; 219 ms/target
  Aim Trainer vs Skydive 504 ms) are **another project's** numbers on
  datacenter GPUs — context for the bar, never BUA Dive results.

## Fork measurements

| What | Result | Status |
|---|---|---|
| Round 4 workspace tests | 533 pass / 0 fail (Linux) | MEASURED (correctness, not latency) |
| Round 5 provider tests | 91 pass, 1 environment-dependent network fail (Linux) | MEASURED (correctness) |
| NVIDIA warm turn / time-to-first-action | — | **UNPROVEN — measure first** |
| Speech recognition accuracy (EN / Hindi / Hinglish) | owner estimate ~50% understood | OWNER-REPORTED, not instrumented |
| Click success / wrong-target rate | owner: often cannot click (pre-Round-5) | OWNER-REPORTED; post-fix rate UNPROVEN |
| Notch drag / click-through feel | — | UNPROVEN |
| Current wave (anything) | — | UNPROVEN — uncommitted, not built on Windows |

## How a number earns MEASURED here

Record: date, commit/bundle, machine (Lenovo model/OS), provider +
exact model + effort, task set, trial count, p50/p95/worst, success and
wrong-target counts, and whether the owner was speaking live. Follow
`docs/dive4-validation.md`: synthetic replay cannot establish laptop
latency; any incorrect action fails regardless of percentile; report
baseline and candidate separately per task. A missing measurement
blocks the corresponding claim.

## Correction / append (30 Dec 2026, wave9 final verification, head `aae8dcf`)

Supersedes the "Current wave — uncommitted" row above: the wave is
committed locally through `aae8dcf` (~9.45h/10h), still **not built on
Windows, not bundled, not on the Lenovo**.

| What | Result | Status |
|---|---|---|
| Workspace tests, wave progression | 763 (w3) → 820 → 840 → 847 → 873 → 923 → 958 → 998 → 1022 → 1049 → 1077 → **1101 pass / 0 fail** (Linux) | MEASURED correctness only — not latency, not Windows, not Lenovo |
| Analytic perf removals (waves 3–8) | e.g. ~31 ring allocs/s + 31 Silero inferences/s in silence killed, quadratic dedup/decision/steer-note killed, per-frame clones removed | Reasoning + allocation-identity tests; **UNPROVEN on Lenovo** (R-15) |
| NVIDIA warm turn / time-to-first-action | — | **UNPROVEN — still measure first** |
| Speech accuracy EN/Hindi/Hinglish | owner estimate ~50% (pre-wave) | OWNER-REPORTED; post-wave UNPROVEN |
| Click success / wrong-target, notch feel, human-override feel | — | UNPROVEN |
| Windows build | app/agent/providers blocked (ring/`lib.exe`, R-36); core/uia/cursor/voice check clean | UNPROVEN |

No budget in this file moved. "Performance never drops" remains
unverifiable until a Lenovo baseline exists — first bundle must
measure baseline vs candidate per `docs/dive4-validation.md`.

## Benchmark history append (31 Dec 2026, hybrid wave1–2, head `f60fa9b`)

History (correctness counts only, Linux, commit-reported):
533 (R4) → 763 (w3) → 820 → 840 → 847 → 873 → 923 → 958 → 998 →
1022 → 1049 → 1077 → 1101 (wave9) → 1104 → 1105 (10h closure) →
**1156 passed / 0 failed / 18 ignored** (hybrid wave2 `f60fa9b`).
Hybrid wave1 commits (`0aece8b`, `78c671a`, `193262b`, `6668a06`)
recorded no test counts — none invented here.

| What | Result | Status |
|---|---|---|
| End-to-end latency, any budget above | — | **UNPROVEN** — still no Lenovo timing with trial count |
| Intent-router latency / accuracy (chat/task/steer) | — | **UNPROVEN** — new serial LLM call, unmeasured (R-41) |
| Segmenter latency / mis-split rate (mixed utterances) | — | **UNPROVEN** — new serial LLM call, unmeasured (R-41) |
| Parallel tasks (max 5): actuator-lease wait, completion time vs serial | — | **UNPROVEN** — no Lenovo run |
| Chat-lane reply latency; on-screen caption time-to-visible | — | **UNPROVEN** |
| Speech accuracy EN/Hindi/Hinglish | owner: listening weak (31 Dec, post-wave1) | OWNER-REPORTED; instrumented number still does not exist (R-10/R-40) |
| Mouse visibility / click success | owner: cursor blinks, mouse action not visible (31 Dec) | OWNER-REPORTED defect (R-40); post-wave2 rate UNPROVEN |

"Performance never drops" remains unverifiable: wave1–2 may be faster
(fast chat path, parallel thinking) or slower (router + segmenter
calls before action) — **both directions are UNPROVEN** until the
Lenovo baseline (R-15) is measured per `docs/dive4-validation.md`,
baseline vs candidate, same task set. No budget moved.

## Hybrid wave 9 microbenchmarks (31 Dec 2026)

Linux VM only (4 vCPU AMD EPYC 9D25, release build, temporary
bench harness, removed after measurement). These are component
costs, **not Lenovo numbers and not end-to-end latency**; the
Lenovo baseline (R-15) still does not exist and no budget moved.

| Hot path | Before | After |
|---|---:|---:|
| assess_turn complete | 27.7µs | 0.24µs |
| assess_turn unknown long | 36.6µs | 2.2µs |
| assess_turn incomplete | 19.4µs | 0.15µs |
| AEC frame 512 samples/512 taps | 1.57ms | 0.68ms |
| plan_chunks, 10k reply, cap 280 | 127µs | 7.5µs |
| sentence_chunks, 100k one sentence | 2.83ms | 0.86ms |
| classify_speech_signal (unchanged) | 16.2µs | 16.3µs |
| steerer, 60 growing partials | 6.81ms/seq | 6.76ms/seq |
| segments parse+plan | 4.58µs | 4.24µs |
| supervisor state()/counts() retained | 52ns/919ns | 56ns/816ns |

AEC is staged, not wired into capture (no reference PCM with
platform TTS); its frame cost is ~2.1% of a 32ms frame budget on
this VM if wired. Workspace correctness: **1202 passed / 0
failed / 18 ignored** Linux at wave 9 (1198 at `d862c36`).
