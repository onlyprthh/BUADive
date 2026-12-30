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
