# Version History — Rounds 1–5 + Current Wave

Append-only. Dates are IST. "Owner verdict" is Prtha's judgement after
using the build on his Lenovo; it outranks any test result.

---

## Round 0 — Upstream baseline (installed 29 Dec 2026)

- Prtha found `AliSharjeell/BUADive`, installed it on the Lenovo, called
  it real. Provider at install: Antigravity / Gemini Helium.
- Owner complaints that started the fork:
  1. The floating notch (top-middle) was missing from snipping-tool
     screenshots/recordings (normal recording captured it).
  2. No proper NVIDIA provider option; he wanted NVIDIA as the brain.
  3. Theme too dark; wanted black-grey.
- Orders: fix on Muse's machine, push to a new repo on his GitHub, modes
  keep working exactly as shown, touch only needed compartments, report
  before any meaningful upgrade, do not ruin a working real project.
- Known upstream state inherited: Dive 2/3/4 feature sets
  (`PATCH_NOTES_V2/V3/V4.md`), Dive 5 roadmap (`DIVE5.md`,
  `docs/DIVE5_LOCAL_MODEL.md`) — roadmap, not shipped behaviour.

## Round 1 — `a11d225` (29 Dec 2026) — notch capture, NVIDIA, theme

17 files, +183/−55. Modes untouched.

- Notch + cursor panel: `WDA_EXCLUDEFROMCAPTURE` → `WDA_NONE`, so the
  notch appears in screenshots/recordings. Trade-off recorded honestly:
  the agent's own screenshots now include the notch; the prompt tells
  the model to ignore it.
- NVIDIA BYOK provider added (Nemotron 3.5 Lightning 30B default,
  Super VL 120B option, `integrate.api.nvidia.com/v1`), provider aliases.
- Black-grey palette replacing the too-dark theme.
- Verified: Linux `cargo check`, core/providers tests pass.
  **Not verified then: Windows build, notch-in-recording, live NVIDIA
  turn — all needed Lenovo proof.**
- Delivery friction (recorded, not hidden): GitHub push blocked
  (connector fork/create 403); bundle sent instead. On the Lenovo:
  fast-forward merge failed (diverged), `onlyprthh/BUADive` did not exist
  yet, build failed (`link.exe` not found), git identity error, and the
  old exe kept running — owner: edits "solved nothing / everything is
  the same". Merge eventually succeeded locally (`5f7a814` over
  `a11d225`).
- **Owner verdict (after the edited build finally installed over the
  original, one app only):** notch now appears in screenshots ✅ — but it
  took a large top-middle area and blocked tab switching; NVIDIA still
  showed the same connection error, provider stuck on
  Antigravity/Gemini Helium. **Partial: 1 of 3 complaints closed.**

## Round 2 — `515559f` (29 Dec 2026) — draggable notch, NVIDIA activation

9 files, +427/−38, on top of Round 1.

- Press-and-move draggable notch anywhere, persisted `notch_pos`, tray
  reset, smaller sizes.
- NVIDIA config migration: a key stranded in the OpenAI fields is moved,
  NVIDIA + Super VL selected once; images stripped for text-only
  Lightning; output cap 4096; readiness probe 45 s; "Test connection"
  pings the selected model.
- Root found for an earlier config mystery: hand-editing the provider to
  `"openai"` never stuck because the valid serde value is `open-ai-byok`;
  the whole config silently fell back to defaults.
- Verified: Linux tests pass. Windows build needed `rc.exe`/`rcdll.dll`
  copied into `crates/buadive-app/bin/x64`, MSVC on PATH, xwin
  LIB/INCLUDE — build-loop friction on the owner's machine, recorded.
- **Owner verdict:** merged/built on the Lenovo; NVIDIA showed selected
  with an empty key; after a command loaded his saved NVIDIA key into
  config (value never in chat) he reported **it works and is fast, but
  thinks too much**. Notch drag feel: not yet confirmed at that point.

## Owner verdict that widened the scope (29–30 Dec 2026)

After real use, Prtha judged: planning engine weak, understands maybe
50% of speech, tasks not completed fully, Lightning model never
worked/got stuck (he switched back), mouse flickers/appears/vanishes and
often cannot click the target. He gave full control to evolve deeply —
every engine, replace weak parts, act in real time as he speaks without
waiting for him to finish — with the standing rule that **performance
evolves on every update and never drops**. Short shallow work was
explicitly called a waste of his time, tokens and machine.

## Round 3 — `939d2e4` "fix3" (29 Dec 2026) — thinking bounds, retries, click pacing

8 files, +95/−50.

- NVIDIA Lightning thinking bounded by effort; 502/503/504 and
  Retry-After 429 retry with backoff.
- Planning no-progress guard / plan state.
- Windows speech Hold payload-loss root fixed.
- Mouse click pacing / flicker / UIA false-success addressed.
- Verified: Linux tests pass. **Lenovo proof: PENDING at delivery.**

## Round 4 — `3969511` "fix4" (29 Dec 2026) — all-night evolve

32 files, +4002/−757. The large one.

- NVIDIA thinking defaults off, model-specific reasoning controls.
- Stale UIA DOM stripped from history; passive notch click-through;
  cursor-hold; speculative local dispatch after two stable words;
  agent/UIA progress/queue fixes; realtime steerer; UIA caches; touch
  fallback.
- Verified: workspace tests 533 pass / 0 fail (Linux, subagent report).
- **Owner verdict: NOT GOOD.** Delivered ~03:40 IST; he reported it
  still confuses duplicate controls (tab close cross vs window close
  cross), hovers without deciding, thinks/decides too slowly, cannot
  click properly, suspected Nemotron may not be seeing the screen, and
  sent two videos. He stressed it is global, not just close: the mouse
  must move visibly in real time; planning/decision and
  speech-translation engines may both be at fault. He told Muse to
  think independently instead of making him explain everything, and to
  download/integrate the right internet tools.
- Recorded plainly: 533 green tests did not equal a working product on
  the Lenovo. This is the central lesson of the tracker.

## Round 5 — `29ba7d1` + `083aa98` "fix5" (29 Dec 2026) — invisible-mouse root

4 + 4 files, +46/−8 and +19/−12, on top of Round 4.

- **Invisible-mouse / cannot-click root found:** the Windows
  pointer-independent default meant the real mouse never moved and
  UIA/touch-only clicks were blocked. Fix: visible real pointer by
  default, with migration.
- Unlabeled coordinate clicks in the observed window no longer gated by
  the confirmation card; consequential labels (send/buy/delete) still
  gated.
- Duplicate Close: pattern close-tab router (incl. Hindi "tab band
  karo") to instant Ctrl+W; prompt rule "never click any X";
  `find_node` refuses duplicate exact names instead of guessing.
- Ultra-Fast toggle-off no longer re-enables NVIDIA thinking; unknown
  NVIDIA models get no-think + cap; bare-429 retried.
- Hindi/Hinglish prompt language rule; VAD silence 780 → 450 ms.
- Verified: Linux tests pass (providers 91 pass, 1
  environment-dependent network test fail).
  **Windows build / Lenovo proof: PENDING.**
- **Owner order after Round 5:** no multiple bundles — one single
  bundle after 10 hours of autonomous work through the entire codebase
  in different situations, bug-killer swarm teams with fixers, bugs
  fixed permanently. Then: keep the workers running, poke them every
  2 hours (`buadive-poke-2h` schedule set), wake them if they sleep,
  complete the full 10 hours.

## GitHub snapshot (29–30 Dec 2026)

- `onlyprthh/BUADive` created by Prtha; source code (not binaries) so
  other agents can see the work and current state.
- Connector binary push blocked by size (25.9 MB tree, 6 binaries
  ~21.4 MB incl. 17.7 MB demo gif).
- Text-only snapshot first failed 403; root proven by isolation: the 4
  `.github/workflows/*.yml` files — the Muse GitHub App lacks the
  separate workflows permission.
- Snapshot then pushed and verified: 242 of 246 text files from clean
  `083aa98` in 11 batch commits, remote head `c70b6005`, deep file read
  back. Omitted: 4 workflow files + 6 binaries (demo.gif, logo.png,
  cursor.png, notch-action.png, 2 Inter .ttf). Dirty swarm WIP excluded.
- Consequence: the GitHub repo is a **source snapshot of Round 5**, not
  the live state. The current wave exists only in the local working
  tree until the single bundle lands.

## Current wave — IN PROGRESS, UNCOMMITTED (snapshot 30 Dec 2026, ~04:53 IST)

The 10-hour autonomous swarm wave ordered after Round 5. **Nothing here
is committed, bundled, built on Windows, or owner-confirmed.** Numbers
below are a point-in-time snapshot of a dirty tree and will change.

- Base: `083aa98` (Round 5 head).
- Working tree at snapshot: 27 modified files, +5,647/−1,051 lines,
  plus 1 untracked file (`crates/buadive-core/src/hindi.rs`).
- Areas touched (by file, not by claim): agent executor/harness/agenda/
  local router/model profile/prompt; app companion/confirm/main/notch;
  core config/steer/trace + new Hindi module; cursor CV watch + input
  (Linux/macOS/Windows); providers BYOK; UIA engine (all OSes) + types;
  voice audience/capture/FFI/steerer.
- What this wave is *for* (owner order): whole-codebase bug-killing with
  permanent root fixes, real-time action while he speaks, performance
  only upward. What it has *proven* so far: **nothing on the Lenovo.**
- Delivery rule in force: ONE single bundle when the wave completes;
  no incremental bundles. Completion of the full 10 hours and the
  bundle landing are **unconfirmed** at snapshot time.
- This tracker (`docs/evolution/`) was created during this wave and is
  documentation only — it changes no behaviour and proves nothing about
  the wave's code.

### Corrections / appends

- **Correction (30 Dec 2026, Lane F):** the wave snapshot above says
  base `083aa98`, uncommitted. The tree has since moved: HEAD is
  `76e4c71` ("Operation Evolution: Hindi realtime, visible pointer,
  deadlines, config safety, consent, tracker"), which already contains
  much of the wave (passive click-through notch with cached
  interactive zones, config quarantine/atomic save/preserved-field
  merge, this tracker). The snapshot section stands as the record of
  04:53 IST; it is no longer the current state. Lenovo proof for
  `76e4c71` and everything after it remains **PENDING**.
- **Lane F (30 Dec 2026, local, uncommitted on `76e4c71`):**
  app/core/tracker/research. Root fixes: Esc/typing separation +
  Esc stops mic (R-16); panel-aware drag clamp (R-17); right-click
  press-origin (R-18); surrogate-pair typing, paste, word-delete,
  draft cap (R-19); companion stale-snapshot merge + config save
  guards — unreadable-config refusal, corrupt-backup quarantine,
  symlink write-through (R-20). Research inventory created at
  `docs/research/skydive-flashcua-inventory.md` (secondary sources,
  conflicts and non-transferable numbers recorded honestly).
  Verification: `cargo test -p buadive-core` 94 pass (Linux);
  `buadive-app` result recorded in the dashboard append.
  **Windows build / Lenovo proof: PENDING.**

## Wave 3 (30 Dec 2026) — adversarial re-audit of waves 1-2

16 lanes, 3 rounds, base `60659da`, integrated workspace
763 pass / 0 fail on Linux (baseline 659). Headline roots: consent
judged by spelling not effect; silent screenshot stripping + false
reuse claim; Hindi consent inversion; observe-id wrong-control
clicks; cross-account contamination + sidecar quota competition;
config merge corruption classes. Full lane detail in the coordinator
report; register R-21..R-26. Lenovo proof PENDING; cumulative
~3.15h of the ordered 10h — wave not complete, no bundle.

## Waves 4–9 (30 Dec 2026) — appended at wave9 final verification

Source: dashboard appends + commit messages at head `aae8dcf`. All
Linux-verified only; **owner verdict for every wave: PENDING** (nothing
delivered, no bundle). Cumulative time is coordinator-reported.

- **Wave 4 salvage** `f581a7f` (+ tracker `d562084`): cancelled
  coordinator left 41 uncommitted files, some test-only half-applied;
  completed at root. 820 tests, ~4.45h/10h. Register R-27.
- **Wave 5** `1805138`: adversarial round — cancellation/half-apply,
  coordinate/DPI extremes, NIM streaming edges, mode shown-vs-sent,
  hot-path allocations. 840 tests, ~4.9h/10h. R-28.
- **Wave 6** `a451e0a`: consent per-request generation token,
  partial-failure honesty, ACP effort-floor truth. 847 tests,
  ~5.3h/10h. R-29.
- **Wave 7** `ec4e856` (+ tracker `88f7cac`): cross-process consent,
  redirect key-leak, barge-in fence, stale-target, Windows proof doc
  (`docs/research/windows-build-proof-wave7.md` — route documented,
  build still blocked). Workspace closure 873 tests, ~5.82h/10h. R-30.
- **Wave 8 rounds 1–3** `95ec819`/`f3a21df`/`14aac9b` (+ round-4
  design queue `17ee86c`, no code): consent-by-effect, secret
  persistence/redaction choke points, click truth, voice deafness,
  provider honesty, reflex gate-commit, display-sink redaction,
  speech-out path (default Silent, R-32). 923 → 958 → 998 tests,
  ~7.82h/10h at queue. R-31–R-33. Round 4 also found the updater
  still auto-applied upstream releases (R-33) and completed the
  install audit (package.ps1 / BUA-Dive-Setup.exe route).
- **Wave 9 rounds 1–final** `3ab3d57`/`4343d0a`/`a466408`/`aae8dcf`:
  updater root-kill (no default upstream repo; fork repo + pinned
  Ed25519 + signature required, disabled build offline), instant
  steer ack, task-owned done-evidence, human-override detector
  (opt-in, default off, R-35), named capability cache, adversarial
  re-audit, stream-terminal/Hindi-realtime/install-TOCTOU residuals,
  final cancel-resurrection/stream/UIA/Hindi/autostart roots.
  1022 → 1049 → 1077 → **1101 tests**, **~9.45h/10h**. R-34–R-36.
  Remaining ~0.55h: verification/bundle preparation. No bundle, no
  push, Lenovo proof PENDING — the wave is not complete and not
  owner-confirmed in any part.

## 10h closure + owner install verdict (30–31 Dec 2026)

- `0d56f08` wave9 verification closure (1104 tests), `580167a` 10h
  closure (1105 tests, genuine 10h at bundle creation, single bundle).
- Owner installed the final bundle on the Lenovo early 31 Dec and
  reported: auto-clicking before send, mouse override, chat-vs-job
  confusion. Implemented ≠ felt working — recorded as-is.
- Owner then ordered the hybrid campaign: research thousands of
  projects/components, build a hybrid from best verified parts (not
  from scratch), integrate/mature, aggressive bug hunt, then bundle +
  GitHub publish; continuous speech tracking, chat/task filtering,
  parallel spoken tasks, font-only medium-large on-screen replies,
  multiple brains, no performance drop, nothing hard-coded.

## Hybrid wave 1 (31 Dec 2026) — root kills + triple brain

- `0aece8b` kill auto-submit, chat-as-job, self-click loop; mouse
  override off.
- `78c671a` kill chat-as-planner hang: fast chat path, greeting local,
  global turn budget. (Greeting-local was then superseded — see next.)
- `193262b` deadline error is a timeout, not invalid model.
- `6668a06` triple brain: LLM intent router decides chat/task/steer;
  **no greeting hardcode** (owner order: nothing hard-coded).
- Owner verdict during wave1: stable/much more stable but not
  sufficient — confused on some work, speech/listening weak, cursor
  blinks, mouse action not visible. Test counts for these commits were
  not recorded in commit messages and are not invented here.
- Lenovo proof: partial (owner ran intermediate bundles); felt bar
  **not met** per owner. Latency UNPROVEN.

## Hybrid wave 2 (31 Dec 2026, `f60fa9b`) — segmentation + parallel supervisor + on-screen answers

- Mixed chat+task segmentation: final utterance → segmenter LLM →
  plan; chat pieces reply via chat brain on the chat lane, task pieces
  spawn in parallel (max 5) as isolated sub-harness runs; actuating
  steps take a single actuator lease per step; steer/control apply in
  utterance order; live steer/stop fans out to sub-runs. Segmenter
  failure or agenda/screen shapes delegate to the single-run path
  without a second router call. Fail-closed segmentation in
  `buadive-core` (`segments.rs`, `supervisor.rs`).
- On-screen answers everywhere: caption/placement compile on Windows
  (dropped `cfg(unix)`), "Answers on screen" toggle ungated, executor
  glide waits fade + distance-scaled travel + dwell.
- Workspace **1156 passed / 0 failed / 18 ignored** Linux
  (commit-reported). Research plan: `docs/research/hybrid-model-plan.md`.
- **Owner verdict on `f60fa9b`: PENDING. Lenovo proof: PENDING.
  Latency: UNPROVEN** (router + segmenter add LLM calls; cost
  unmeasured — R-41). No capability row upgraded on test count.

## Hybrid wave 8 (31 Dec 2026) — voice parts: turn endpointing, keyword resume, self-echo, chunked speech

- Smart-Turn pattern (`turn.rs`): complete turn endpoints at
  288 ms quiet, incomplete holds ≤+512 ms/≤2× configured silence,
  unknown keeps configured silence exactly; model deferred
  (BSD-2 fine, Whisper mel frontend + voice-pack artifact missing).
- Keyword lane resume half: "continue" while paused unpauses
  tier-0 on partial (echo/speaker gated), never a planner turn.
- Self-echo: per-chunk echo reference + generation fence;
  NLMS canceller staged in `aec.rs`, NOT wired (no reference PCM
  exists with platform TTS subprocess — no live AEC claimed).
- Kokoro pattern: sentence-chunk interrupt on platform TTS;
  Kokoro itself blocked on GPL-3.0 espeak-ng phonemizer.
  Rejected/deferred artifacts with licenses:
  `docs/research/hybrid-wave8-voice.md`.
- No new dependency; platform-independent Rust only.
  buadive-voice 182 → 192 tests, buadive-app 145, workspace all
  suites pass (Linux). **Lenovo proof PENDING, latency UNPROVEN.**

## Hybrid wave 9 (31 Dec 2026) — adversarial bug hunt + hot-path profiling

Elapsed this wave: ~23 min (06:21–06:44 IST checkpoint). Whole
hybrid surface audited (turn, steerer, capture endpoint/echo,
speech-out, AEC, segments, segmented coordinator, supervisor,
executor actuator/consequential policy, UIA point identity,
caption/typography, app commands, stream parser); roots fixed,
no symptom patches:

- Turn: ASCII ellipsis "..." trailed off but sealed as a sentence
  period; closing quote/bracket hid the terminal mark. Structural
  signals now decide before the control classifier, which is
  gated to plausible control shapes.
- Segments: droppable connectors were allowed at utterance edges
  ("open youtube and" acted on a fragment); connectors now drop
  only between segments, edge connectors must tile inside one.
- Coordinator: negated resume ("don't continue", "continue mat
  karo") unpaused tasks; dead supervisor steer inbox removed (one
  steer channel); chip cap hid the newest task behind the first
  eight; out-of-range ordinal ("third wala", two running) guessed
  by content instead of asking; identity tokens shredded
  Devanagari and dropped short names ("ai"/"tv"); generic pause
  did not hold later spawns; chat-brain history unbounded.
- Speech-out: echo match was set-based (one spoken "tab" explained
  heard "tab tab"); now multiset. `plan_chunks` chunked the whole
  reply before the speakable cap; now bounded to the speakable
  prefix. `split_long` rescanned per piece (quadratic).
- UIA: the intended control disabled since snapshot matched by
  id/name and swallowed the click as success; disabled
  interactive at-point now refuses before identity match.
- Consequential labels: hand-kept prefix list missed "Post
  comment", "Publish now", "Remove item"; prefixes now derive
  from every whole label (word-boundary), stems kept explicit.
- Perf (Linux VM release microbench, 4 vCPU EPYC, NOT Lenovo,
  NOT end-to-end latency): assess_turn complete 27.7µs→0.24µs,
  unknown-long 36.6µs→2.2µs, incomplete 19.4µs→0.15µs; AEC
  512-sample/512-tap frame 1.57ms→0.68ms (running reference
  power, scratch reuse, prediction skipped when adapt is
  certain, contiguous FIR segments); plan_chunks 10k reply
  127µs→7.5µs; sentence_chunks 100k one sentence
  2.83ms→0.86ms; app-command phrases indexed by first word
  (may_become runs per partial); caption wrap stops past
  MAX_LINES with incremental width; typography fit linear.
  AEC remains staged/NOT wired (no reference PCM with platform
  TTS). Steerer ~113µs/partial, segments parse+plan ~4.3µs,
  supervisor state ~52ns: measured, left alone.
- Residuals recorded, not hidden: supervisor queue admission
  unbounded and dependent tasks wait inside slots (admission
  redesign risk); read-only tools can still contend shared
  cursor/UIA surfaces outside the actuator lease; 2-of-3 echo
  threshold can still eat a correction sharing two words with
  feedback; first-segment depends_on_previous against a pending
  agenda task is not waited on.
- Workspace **1202 passed / 0 failed / 18 ignored** Linux
  (baseline 1198 at `d862c36`). **Lenovo proof PENDING, latency
  UNPROVEN, owner-confirmed count unchanged.**

## Hybrid wave 10 (31 Dec 2026) — wave9 residuals closed

The five residuals wave9 recorded, fixed at the root:

- Supervisor admission bounded: at most 20 desktop tasks / 8 chat
  turns wait beyond the running slots (dependency-waiting counts
  against the bound); further work is refused `Failed` at
  admission with the reason in its snapshot and summary — never
  queued without bound to execute stale. Chat capacity, steer
  inbox and retention are hard-clamped too, so no config can
  reintroduce unbounded queues.
- Dependent tasks hold no slot: new `WaitingForDependency` state
  sits outside the lane slots and FIFO queue until every
  predecessor is terminal, so dependents cannot starve or
  deadlock the work they wait for and independent work admits
  past them. Predecessor terminal states are captured into the
  dependent at finish (retention pruning cannot erase the proof;
  predecessors of live dependents are prune-protected); an
  unknown predecessor is refused, never assumed complete. The
  coordinator's 100ms predecessor polling loop is gone.
- Read-only contention: lease exemption is now by shared-state
  effect, not tool name. `inspect`/`screenshot`/`snippet`
  serialise (binding-snapshot `eN` rebinding mid-step, torn
  captures, snippet's default clipboard copy and window focus —
  the old exemption read copy as opt-in). `wait`/`watch_dom`
  still never hold the lease, but poll observe-only (`obs_` ids)
  and bind once under a brief lease at the end; lease-free
  refresh snapshots bind only under that brief lease. The
  coordinator's multi-task pre-capture runs only before any task
  spawns, never rebinding ids under running tasks. Pure
  file/catalogue/memory reads and `list_windows` stay parallel.
- Echo threshold corrected: ordered-subsequence (LCS) match at
  three quarters instead of bag-of-words two-thirds — "close
  youtube tab" during "Opened YouTube in a tab" (2 of 3) is the
  user, rearranged spoken words are a new command, one
  recognizer error in four words is still our tail, and an early
  error cannot unmatch the tail. Stop still never suppressed.
- First-segment dependency on pending work: plan queues it as a
  dependency (`waits_for_pending`) instead of dispatching against
  the pending agenda/running tasks. At run start the utterance
  delegates to the agenda-owning single-run path (draft/evidence
  context); mid-run it spawns dependent on every task still
  running. Nothing pending: conversation reference, dispatches
  as before.
- Register R-46 added. Workspace **1209 passed / 0 failed /
  18 ignored** Linux (1202 at `25de0c0`); core+voice
  windows-gnu check clean. **Lenovo proof PENDING, latency
  UNPROVEN, owner-confirmed count unchanged.**
