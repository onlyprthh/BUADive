# Evolution Dashboard

Last updated: 30 Dec 2026, wave9 final verification append (head `aae8dcf`;
header refreshed to match the appends below — earlier Lane F header
superseded, appends themselves unchanged).
Detail: [version-history](version-history.md) ·
[skydive-matrix](skydive-matrix.md) · [benchmarks](benchmarks.md) ·
[regression-register](regression-register.md) ·
[current milestone](milestone-report-current.md)

## Where we are

| | |
|---|---|
| Current head | `aae8dcf` (wave9 final, local only, no commit beyond this, no push, no bundle) |
| Wave base | Round 5 `083aa98`; wave total 133 files, +50,922/−6,090 vs base (incl. tracker/research docs) |
| GitHub snapshot | `onlyprthh/BUADive` @ `c70b6005` — Round 5 text source only (242/246 files; workflows + binaries omitted, R-14); wave is NOT on GitHub |
| Current wave | 10-hour autonomous swarm, **~9.45h/10h, committed locally** through wave9 final; remaining ~0.55h is verification/bundle preparation — the 10h are **not yet complete** |
| Workspace tests | **1101 passed / 0 failed** Linux at `aae8dcf` (wave9: 998 → 1022 → 1049 → 1077 → 1101) |
| Windows build | **UNPROVEN** — app/agent/providers still ring/`lib.exe`-blocked in this VM; core/uia/cursor/voice target checks clean (compile only) |
| Delivery rule | ONE single bundle at wave end; nothing incremental; no bundle exists yet |
| Lenovo proof (whole wave + Round 5) | **PENDING** — owner has not received or used any of it |
| Owner-confirmed capabilities | **1 of 22** (notch visible in screenshots; rows 21–22 added wave9 verification) |
| Register | 36 rows: 1 closed, 1 partial, rest open / fix-pending-proof / watch / process (R-27–R-36 added wave9 verification) |
| Fork benchmarks measured | **None on Lenovo** — all latency/accuracy budgets UNPROVEN (R-15); Linux test counts are correctness, not performance |

## Round scoreboard (owner verdict is the score)

| Round | Commit | What | Owner verdict |
|---|---|---|---|
| 1 | `a11d225` | Notch capture, NVIDIA provider, black-grey | Partial: notch ✅; notch blocks tabs, NVIDIA error persisted |
| 2 | `515559f` | Draggable notch, NVIDIA activation | NVIDIA works, fast, thinks too much; drag unconfirmed |
| 3 | `939d2e4` | Thinking bounds, retries, click pacing | Not separately judged (superseded by R4 delivery) |
| 4 | `3969511` | All-night evolve, 32 files, 533 tests green | **Not good**: duplicate ✕ confusion, slow decisions, cannot click, maybe blind model |
| 5 | `29ba7d1`+`083aa98` | Invisible-mouse root, close-tab router, Hindi, VAD 450 | **PENDING** — untested on Lenovo |
| Wave | `76e4c71`…`aae8dcf` | Whole-codebase bug-kill, 10 h swarm (~9.45h, 1101 Linux tests) | **PENDING** — not delivered, no bundle |

## Top open risks

1. **R-06 mouse/click** — root found in Round 5, proof owed. The felt
   product lives or dies here.
2. **R-10 speech ~50%** — unisolated, uninstrumented; wave touches the
   whole voice path.
3. **R-11 model vision** — owner suspects the model may not see the
   screen; undemonstrated either way.
4. **R-09 planning speed/quality** — still judged too slow after R4.
5. **R-15 no latency baseline** — "performance never drops" cannot be
   verified until fork numbers exist.
6. **R-13 delivery** — next bundle must install without an owner
   build-loop.

## What "done" requires for this wave

Single bundle → proven installable → installed on Lenovo → owner uses
mouse/speech/NVIDIA/notch in real tasks → verdict recorded → register
and matrix rows move on that evidence only. Test counts and diff size
do not close anything.

## Lane F append (30 Dec 2026)

- Scope: `crates/buadive-app`, `crates/buadive-core`,
  `docs/evolution`, `docs/research` only. Local, uncommitted.
- Fixes: R-16–R-20 (Esc/typing/stop, drag clamp, right-click origin,
  typing completeness, config/commit safety). All FIX-PENDING-PROOF.
- Research: `docs/research/skydive-flashcua-inventory.md` — Skydive
  and FlashCUA public inventory with evidence grades; headline
  numbers are self-reported on datacenter GPUs and do not transfer
  to the Lenovo/NVIDIA-API setup.
- Tests: core 94 pass on Linux; app result as reported by the lane
  (concurrent lanes share this tree — a red app build from another
  lane's mid-edit files is recorded, not hidden).
- Lenovo proof: **PENDING** for everything above.

## Wave 3 append (30 Dec 2026, coordinator integration)

- Base `60659da` (wave2). 16 specialist lanes in 3 rounds
  (adversarial re-audit of wave1+2 diffs, then flagged seams, then
  residuals), disjoint crate scopes, integrated by coordinator.
- Workspace tests: **763 passed / 0 failed** on Linux (wave2 baseline
  659). Per crate: agent 223+2+4+1, app 85, core 107, cursor 55,
  providers 136, uia 37, voice 113 (lib/integration as reported).
- Windows target checks passed where toolchain allowed
  (cursor/uia/voice/core); app/agent Windows compile blocked by
  missing `lib.exe` in a C dependency — **UNPROVEN**, not passed.
- Register: R-21..R-26 added, all FIX-PENDING-PROOF. No row closed;
  Lenovo proof PENDING for everything. Owner-confirmed still 1 of 20.
- Perf: no added serial waits on common paths; removals include
  hit-test LiveStatus clone (3/mouse-move), glide arrival sleep,
  120ms post-paste sleep, dispatch 50ms clone polling, full-frame
  SoM copies, quadratic bind eviction. No Lenovo latency baseline
  exists yet (R-15 WATCH) — perf claim is reasoning + tests, UNPROVEN
  on the Lenovo.
- Cumulative swarm time: ~1.8h (waves 1-2) + ~1.35h wall this block
  (06:49-08:10 IST, 16 parallel lanes) = **~3.15h of 10h**. NOT
  complete. No bundle created (single-bundle rule). Next poke resumes
  wave 4: harness early-navigation de-cfg decision, Windows build
  proof route, remaining residuals in milestone report.

## Wave 4 salvage append (30 Dec 2026)

- Previous coordinator cancelled mid-wave4 ~08:51 IST leaving 41 files
  uncommitted; some edits were test-only half-applied (CaptureIdentity
  missing entirely, Hindi polite/consent tests without impl, 5 agent
  test-only items). Salvage lane round completed them at root, then
  adversarial hunt in same lanes. Checkpoint commit `f581a7f`.
- Workspace tests: **820 passed / 0 failed** Linux (wave3: 763).
  Windows target check passed for cursor/uia (compile only).
- Notable roots: screen/region captures no longer claim foreground
  identity (bound/badged must hold through capture; executor binds
  whenever badges ride along), inactive-tab Close-X no longer rewrites
  to Ctrl+W on the active tab, reflex exact-effect speech matching,
  ACP partial-line stream corruption (writer task), secret redaction
  before truncation, empty provider successes now errors, voice
  tail-decode family gate, resampler anti-alias 96/192kHz, press-time
  target revalidation (Windows).
- Cumulative: ~3.8h before this block + salvage ~0.65h = **~4.45h/10h**
  at checkpoint; wave5 round running. Lenovo proof PENDING, no bundle.

## Wave 5 append (30 Dec 2026)
- Adversarial round, 4 disjoint lanes, fresh angles: cancellation/
  half-apply + adversarial model output (agent), coordinate/DPI
  extremes + multi-monitor annotation clusters (cursor/uia), NIM
  streaming edges + mode-shown-vs-sent audit + config three-way merge
  (providers/core), hot-path allocations + silence CPU + startup truth
  + black-grey token audit (voice/app).
- Workspace tests: **840 passed / 0 failed** Linux (wave4: 820).
  Windows + macOS target checks passed cursor/uia, 0 warnings there.
- Perf evidence: allocation-identity tests (pointer reuse), analytic
  rates killed (~31 ring allocs/s, 31 Silero inferences/s in silence,
  per-frame string clones), complexity kills (quadratic dedup/draft).
  No Lenovo baseline yet (R-15) — still UNPROVEN on device.
- Cumulative ~4.45h + ~0.45h = **~4.9h/10h**. No bundle. Lenovo
  proof PENDING.

## Wave 6 append (30 Dec 2026)
- Residual round: consent per-request generation token (stale card
  resurrection + late Bypass-all persistence killed), walkthrough
  plural annotation frames, clipboard/draw partial-failure honesty,
  ACP None->Low floor honesty single-sourced (core->discovery->UI),
  caption burst coalescing, handover precise per-kind attribution.
- Workspace tests: **847 passed / 0 failed** Linux, 0 warnings.
- Cumulative ~4.9h + ~0.4h = **~5.3h/10h**. Remaining ~4.7h.
  No bundle (single-bundle rule), Lenovo proof PENDING.
- Next resume: cross-process consent lock (MCP), Windows build proof
  route (lib.exe), harness early-navigation de-cfg decision, Lenovo
  latency baseline plan (R-15), notch-in-screenshots owner decision.

## Wave 7 verification closure + Wave 8 start (30 Dec 2026, ~10:53 IST)
- Wave7 checkpoint `ec4e856` full workspace test was interrupted; closed
  30 Dec ~10:55 IST: **873 passed / 0 failed** Linux (18 ignored),
  exit 0. Wave6 baseline was 847. Per-crate green claim now superseded
  by full-workspace green.
- Cumulative at wave8 start: **~5.82h/10h**, remaining ~4.18h.
  No bundle, no push (single-bundle rule), Lenovo proof PENDING.
- Wave8 round 1: 5 disjoint lanes (agent / cursor+uia /
  providers+core / voice / app), adversarial re-audit of wave5-7
  fixes + owner complaints (planning, speech, Lightning stuck, mouse
  flicker/click, duplicate close-cross, slow thinking).

## Wave 8 round 1 append (30 Dec 2026, ~11:30 IST)
- 5 disjoint lanes, 46 files. Workspace tests: **923 passed / 0
  failed** Linux (wave7 closure 873; +50 new), 0 warnings.
  Windows target check clean for core/uia/cursor/voice; app/agent/
  providers still blocked by ring/lib.exe (no Windows C headers) —
  compile-check only, NOT Windows-verified. Lenovo proof PENDING.
- Root classes killed: consent by effect not spelling (untargeted
  typing into focused protected field, double-click-open exe,
  navigation barrier all scene-resolved shapes, zero-retry id-churn/
  id-only Send, one canonical hash); payload/secret persistence
  (trace args, summaries, MCP consent detail, Debug printing keys,
  encoded-echo redaction, transport URL credentials, redirect port,
  visit-URL/memory symlink containment, disk-deleted key resurrection);
  click truth (press-time revalidation all OSes, half-open rects,
  disabled-twin ambiguity, snapshot admission hiding window X, dedup
  evicting wrapped button, SoM near-duplicate badges, half-landed
  click/type honesty, dead overlay loops); voice deafness (VAD floor
  creep, loud-hum unlearnable, mic channel>=3 dilution, inverted
  stereo cancellation, Silero soft-speech gate, Devanagari steerer
  shredding, device-disconnect dead listening, Vulkan->CPU fallback);
  provider honesty (SSE [DONE] terminal, partial plans never execute,
  NVIDIA no-think default for effort-less entries, readiness effective
  credentials); MCP fail-closed blind act, approval foreground fence,
  serialized acts, honest stop scope; single-instance nonce race;
  settings shown-vs-actual passive adopt; connect permission/symlink.
- Perf: no added polling/blocking/per-frame allocs; removals include
  duplicate canonical hash, whole-file memory tail reads, unbounded
  watcher queue. No Lenovo baseline (R-15) — UNPROVEN on device.
- Cumulative ~5.82h + ~0.62h = **~6.44h/10h**. Remaining ~3.56h.
  No bundle, no push. Round 2 next: cross-crate residuals (reflex
  zero-retry, SoM legend dedup, live_status/open_url redaction,
  SpeechFeedbackGuard wiring, voice confirm generation fence,
  provider-aware NVIDIA effort) + fresh adversarial angles.

## Wave 8 round 2 append (30 Dec 2026, ~12:03 IST)
- Cross-crate residuals + fresh angles, 5 lanes, ~40 files.
  Workspace: **958 passed / 0 failed** Linux (round1 923; +35),
  0 warnings. Windows check clean core/uia/cursor/voice;
  app/agent/providers still ring/lib.exe-blocked. Lenovo PENDING.
- Roots: reflex steps now gate-committed like planner (zero-retry/
  cancel/nav fence, consent regardless of dialog); SoM legend dedup
  matches badge stamper; confirm detail redacted at all agent sites;
  core redact.rs choke points (trace/live_status/session-log),
  provider-aware NVIDIA no-think effort defaulting, Retry-After typed
  through compaction, decision parser linear (was O(n^2)), atomic
  0600 scratchpad/recent-tabs, session-log rotation, config string
  bounds; URL echo redacted at cursor source, annotate cap honest +
  slots only for visible rects, snippet partial legs, watcher
  task-generation fence, clipboard truncation marker, bounded helper
  queue; voice confirm generation fence by speech onset, hard-cap
  continuation (cut word held + 1s tail re-decode + dedup), Windows
  EXTENSIBLE SubFormat validation, barge-in over active utterance;
  app speech-out path implemented (default Silent — see flag),
  instance path-spelling canonical hash, update successor handover,
  MCP Stop bypasses head-of-line, startup registration truth.
- FLAG (meaningful upgrade, owner decision): speech feedback TTS
  path is new capability (guard was dead because no speech-out
  existed); default Silent, modes unchanged, stdin-only text.
  Also flagged: cross-process execution lock, GGUF content sniffing
  for model family, AEC Windows, ASR model, config cross-process
  lock, PointerTarget narrowing design (needs Lenovo HWND survey).
- Perf: fingerprint alloc-free + pass skipped, steer-note quadratic
  prompt growth killed, decision linear, history/recent caps, no new
  polling/blocking/per-frame allocs. R-15 baseline still UNPROVEN.
- Cumulative ~6.44h + ~0.55h = **~6.99h/10h**. Remaining ~3.01h.
  No bundle/push. Round 3: executor surfacing annotate/snippet
  honesty, begin_tool caption + goal redaction seams, launch_app
  consent scheme gate, reflex inference Stop race, approval-label
  URL token, fresh extremes/races.

## Wave 8 round 3 append (30 Dec 2026, ~12:50 IST)
- Re-audit of round1-2 fixes + residuals, 5 lanes, 46 files.
  Workspace **998 passed / 0 failed** Linux (raw 1000 included 2
  duplicated #[test] attributes, removed by coordinator; cursor 78 +
  uia 54 re-verified, 0 warnings). Windows check clean
  core/uia/cursor/voice. Lenovo PENDING.
- Roots: executor surfaces annotate/snippet honesty + SoM cap count;
  caption/goal/reply/draft redaction at display sinks; open_app
  scheme-class consent (ms-settings free, custom protocols ask);
  approval labels scheme+host; reflex inference raced vs Stop +
  fencing steers (Stop ack <500ms vs hung inference); reflex partial
  speech no longer Done, courtesy-noop fix; double-click gap counts
  revalidation; Emergency Stop stops held gestures all OSes; SoM
  legend formatter hardened vs forged entries; snapshot truncation
  "+N more", tab list bounded keeping selected, clipboard error
  honesty, watcher generation serialization, GetDIBits partial
  scanlines error; Gemini retryDelay typed, capability-strip keeps
  unnamed no-think guard, readiness named errors, empty-Ok contract,
  redact decoded-view bypasses, excluded_apps three-way merge,
  NVIDIA model-spelling no-think coverage, Hindi nahi variants;
  VAD clipping-hum threshold, resampler wrong-lock recovery, confirm
  fence false positives, speaker early-verify unblocks partials,
  echo token-overlap, stop-word table Hindi/English gaps; app
  cross-process config-save lock, confirm press+release gate, MCP
  stop-epoch kills queue, background launch silent, update honesty,
  shown-vs-actual settings, stop order cancel-first.
- Flags: human_override toggle dead (cursor wiring or hide — owner),
  capability cache, sole-control strip policy, instant-ack during
  active task, decode cadence retune needs mic data.
- Cumulative ~6.99h + ~0.73h = **~7.72h/10h**. Remaining ~2.28h.
  No bundle/push. Round 4 next.

## Wave 8 round 4 queue (30 Dec 2026, ~12:53 IST, block end)
- Round 4 lanes hit the 2h block timeout during audit/design:
  **no code landed, tree clean at `14aac9b`, 998 tests.** Designs
  ready for next poke, implement failing-test-first:
  A agent: instant ack at steer receipt (before 800ms cancel await);
  task-owned done-evidence (run-scoped counters kill 0-action guard
  after first task; Paused carries none; batch-inline done lacks
  guards); zero-retry pre-check before consent dialog (consent loop).
  B cursor/uia: human_override detector (GlideTo-only, >=40px in
  glide window, synthetic re-baseline, cursor_pos_fast Win/mac,
  inert Linux); annotate ack channel (dropped/shown honesty).
  C providers/core: capability-strip cache NAMED-only (never cache
  unnamed generic strip), key incl. effort, TTL ~15m; hoist per-retry
  URL parse/user-agent, pre-serialize body Bytes; redact huge-input
  perf (binary search span map, no len prealloc, single-pass trigger);
  retryDelay "5 s"/"1m30" parse gaps.
  D voice: PrepareSession ack in active/addressed branch once per
  utterance; blocked agreement redelivery (only consume on delivery);
  speaker embedding stride across whole clip (same MAC cost).
  E app: disk-adopt notch_mode/hide (guard lock-contended newer live
  value); tray-ready race; **updater overwrite: updates.rs still
  auto-applies upstream AliSharjeell/BUADive releases on exit — must
  disable/retarget for fork before final bundle.**
- Install audit (read-only, complete): scripts/package.ps1 builds
  BUA-Dive-Setup.exe (= app itself; exact name matters), installs to
  %LOCALAPPDATA%\Programs\BUA Dive, config/voice/models untouched.
  Final PowerShell: quit app, backup config, preflight
  git/cargo/rustc/link/rc, bundle verify + clone new folder, package.ps1,
  run setup, hash-compare installed vs built exe. Blockers: link/rc
  (sdktools/xwin env or VS BuildTools VCTools), toolchain pin 1.99.1
  download, first-build network (git deps rune*), SmartScreen unsigned.
- Cumulative 5.82h + 2.00h block = **~7.82h/10h**, remaining ~2.18h.
  No bundle/push. Lenovo proof PENDING.

## Wave 9 round 1 append (30 Dec 2026, ~14:40 IST)
- Round4 queue implemented, 5 lanes, 24 files. Workspace **1022
  passed / 0 failed** Linux. Lenovo PENDING, local only, no bundle.
- Updater root-kill: no default upstream repo, updates only with
  compile-time fork repo + pinned Ed25519 key, signature always,
  disabled build offline/no stage/finish deletes pending, stale
  staged downloads cleared. Install must kill old exe, not quit it
  (old binary could apply already-staged upstream update).
- Agent instant steer ack, task-owned done-evidence, zero-retry
  pre-consent; cursor human_override detector + annotate ack;
  providers named capability cache/Bytes/redact perf/retryDelay;
  voice PrepareSession ack, agreement redelivery, speaker stride.
- Cumulative ~7.82h + ~0.58h = **~8.40h/10h**. Remaining ~1.60h.

## Wave 9 round 2 append (30 Dec 2026, ~15:00 IST)
- Adversarial re-audit of round1, 5 lanes, 17 files. Workspace
  **1049 passed / 0 failed**. Local only, Lenovo PENDING, no bundle.
- Updater/disk-adopt/tray bypasses, zero-retry identity/duplicate
  close, capability mention-vs-refusal + key rotation, redact
  compound/PEM, voice lead-stride/Hindi gates, cursor dim/phantom
  glide, UIA disabled-twin/dedup identity.
- Cumulative ~8.40h + ~0.33h = **~8.73h/10h**. Remaining ~1.27h.

## Wave 9 round 3 append (30 Dec 2026, ~15:18 IST)
- Residual lanes, 34 files, workspace **1077 passed / 0 failed**.
  glide_to_mode wired in executor (independent cue no override).
- Cumulative ~8.73h + ~0.30h = **~9.03h/10h**. Remaining ~0.97h.
  Local only, Lenovo PENDING, no bundle yet.

## Wave 9 final round append (30 Dec 2026, ~15:43 IST)
- Final sweep 5 lanes, 27 files, workspace **1101 passed / 0
  failed**. Cancel resurrection, stream terminal, UIA bindings,
  Hindi identity, echo self-cancel, autostart/updater truth.
- Cumulative ~9.03h + ~0.42h = **~9.45h/10h**. Remaining ~0.55h
  verification/bundle preparation. Local only, Lenovo PENDING.

## Wave 9 final verification append (30 Dec 2026, lane 2, head `aae8dcf`)

- Tracker completeness audit vs wave9: dashboard appends were current,
  but version-history stopped at wave3, register at R-26 (wave3),
  skydive-matrix at wave2/Lane F, benchmarks at Round 5, milestone
  report at wave4. This lane appended waves 4–9 to version-history,
  R-27–R-36 to the register, wave9 evidence to the matrix (no status
  upgrades; rows 21–22 added), a benchmarks correction, and a full
  milestone draft — all sourced from dashboard appends/commit messages,
  no new measurements claimed.
- Matrix honesty: still exactly 1 owner-confirmed row. Corrections:
  mouse-takeover/human-override is now implemented-unproven and
  **opt-in, default off** (`human_override_enabled: false`), not
  "not implemented" and not active by default; speech feedback is a
  new capability, default Silent; updater upstream-auto-apply hazard
  (R-33) is killed in code, pending Lenovo/install proof.
- Cumulative arithmetic verified: 7.82 + 0.58 + 0.33 + 0.30 + 0.42 =
  **~9.45h/10h**. Test progression verified against commit messages:
  998 → 1022 → 1049 → 1077 → **1101**. This lane did not re-run the
  workspace suite; 1101 is the coordinator-reported count at `aae8dcf`.
- NOT done / not claimable yet: full 10h, Windows build, bundle,
  Lenovo install, owner verdict, any latency/accuracy number.

## Wave 9 verification closure (30 Dec 2026)
- Windows Rust all 7 crates type-check (notch E0308 fixed; ring
  native needs MSVC). Mac core/uia/cursor/providers check;
  voice/agent/app blocked coreaudio SDK. Tracker completed R-36.
- Bug-kill P1s: tray pulse loop, CLI runaway line, PEM CRLF leak.
- Workspace **1104 passed / 0 failed**. Cumulative ~9.45h +
  verification/integration to genuine 10h at bundle creation.
  Lenovo proof PENDING, owner verdict PENDING (1/22 confirmed).

## 10h closure (30 Dec 2026)
- Final P2: capability whole-token refusal, synthetic snapshot.
  Workspace **1105 passed / 0 failed**. Cumulative genuine 10h
  reached at bundle creation. Single bundle buadive-final.bundle
  (base 083aa98). Local only, no push. Lenovo/owner proof PENDING.

## Hybrid wave 1–2 append (31 Dec 2026, head `f60fa9b`) — supersedes "Where we are" above

Post-10h owner loop: owner installed the final 10h bundle on the Lenovo
early 31 Dec and reported auto-clicking before send, mouse override,
and chat-vs-job confusion; after the first root fixes his verdict was
stable/much more stable but **not sufficient** — confused on some work,
speech/listening weak, cursor blinks, mouse action not visible. He then
ordered the hybrid campaign (research best verified parts, build hybrid,
nothing hard-coded, performance never drops). Plan:
`docs/research/hybrid-model-plan.md`.

| | |
|---|---|
| Current head | `f60fa9b` (hybrid wave2) |
| Hybrid wave1 | `0aece8b` kill auto-submit/chat-as-job/self-click loop, mouse override off; `78c671a` kill chat-as-planner hang (fast chat path, global turn budget); `193262b` deadline error = timeout, not invalid model; `6668a06` triple brain — LLM intent router decides chat/task/steer, greeting hardcode removed |
| Hybrid wave2 | `f60fa9b` on-screen answers everywhere (caption/placement compile on Windows, "Answers on screen" toggle ungated from `cfg(unix)`, executor waits fade+travel+dwell); mixed chat+task segmentation (fail-closed segmenter) with parallel supervisor (max 5 tasks, chat lane, single actuator lease, steer inboxes, isolated sub-harness runs, steer/stop fan-out; segmenter failure delegates to single-run path) |
| Workspace tests | **1156 passed / 0 failed / 18 ignored** Linux at `f60fa9b` (commit-reported; wave1 counts not recorded in commit messages — not invented here) |
| Windows build | Still **UNPROVEN** for app/agent/providers (R-36); wave2 caption code now compiles for Windows target per commit, that is compile evidence only |
| Latency | **UNPROVEN** — no Lenovo timing exists for router, segmenter, chat lane, parallel tasks, or captions; wave1–2 add LLM calls (router, segmenter) whose cost is unmeasured (R-15, R-41) |
| Owner-confirmed capabilities | Still **1 of 25** (matrix rows 23–25 added; no status upgraded on Linux tests) |
| Register | 41 rows (R-37–R-41 added hybrid wave1–2) |
| Lenovo proof (hybrid wave1–2) | **PENDING** — owner verdict on `f60fa9b` not yet recorded; last verdict (pre-wave2) was "stable but not sufficient" |

Top risks unchanged (R-06 mouse visibility, R-10 speech, R-11 vision,
R-15 no latency baseline) plus R-41: router+segmenter latency and
parallel-task actuator contention are new unmeasured surfaces.

## Hybrid wave 9 append (31 Dec 2026) — adversarial hunt + profiling

Elapsed ~23 min (06:21–06:44 IST). Roots killed: ellipsis
endpoint seal, edge-connector segment cover, negated resume
unpause, dead steer inbox, chip cap hiding newest task,
out-of-range ordinal guessing, Devanagari/short-name identity,
generic pause not holding, echo set-match, unbounded
plan_chunks/chat history, disabled same-identity click swallow,
consequential prefix drift. Perf (Linux VM microbench, not
Lenovo/latency): assess_turn 27.7µs→0.24µs complete, AEC frame
1.57ms→0.68ms, plan_chunks 127µs→7.5µs. Workspace **1202
passed / 0 failed / 18 ignored** Linux (1198 at `d862c36`).
Residuals: unbounded supervisor queue + dependent-in-slot wait,
read-only shared-surface contention, 2-of-3 echo threshold.
**Lenovo proof PENDING, latency UNPROVEN, owner-confirmed
unchanged.** Detail: version-history + benchmarks wave 9.

## Hybrid wave 10 append (31 Dec 2026) — wave9 residuals

Bounded supervisor admission (20 waiting tasks / 8 chat, visible
refusal), dependent tasks wait outside slots
(`WaitingForDependency`, captured predecessor outcomes),
read-only tools serialise by shared-state effect (capture/inspect
lease; wait/watch observe-only polling + brief binding lease),
echo ordered-subsequence at 3/4, first-segment pending-agenda
dependency queues/delegates instead of racing. Register R-46.
**Lenovo proof PENDING, latency UNPROVEN, owner-confirmed
unchanged.** Workspace **1209 passed / 0 failed / 18 ignored**
Linux. Detail: version-history wave 10.

## Hybrid final bug-hunt append (31 Dec 2026)
Narrow checkpoint-first lanes (R-47 process fix applied): modulated-hum
VAD wedge, generic-pause coordinator hold, negative-monitor centre
off-by-one (UIA+cursor), provider child orphan on timeout/cancel —
each failing-test-first, root-fixed. Workspace **1214 passed / 0
failed** Linux. Bundle buadive-hybrid-final.bundle + GitHub source
snapshot pushed. **Lenovo proof PENDING, latency UNPROVEN,
owner-confirmed 1/25 unchanged — not claimed proven.**
