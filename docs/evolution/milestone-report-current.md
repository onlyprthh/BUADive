# Milestone: 10-Hour Autonomous Evolution Wave (in progress, 30 Dec 2026)

Snapshot taken 30 Dec 2026, ~04:53 IST, mid-wave. This report will be
appended to as the wave completes; it will not be rewritten.

## 1. What was ordered
Owner order after Round 5 (29–30 Dec 2026): no multiple bundles — one
single bundle after 10 hours of autonomous work through the entire
codebase in different situations, bug-killer swarm teams with fixers,
bugs fixed permanently. Keep workers running; poke every 2 hours
(`buadive-poke-2h`), wake if sleeping; complete the full 10 hours.
Standing rules in force: performance evolves every update and never
drops; act in real time as he speaks; think independently, integrate
the right tools; modes keep working.

## 2. What changed
- Base commit: `083aa98` (Round 5 head). GitHub snapshot of that base:
  `onlyprthh/BUADive` at `c70b6005` (text source only; see R-14).
- Working tree at snapshot: **27 modified files, +5,647/−1,051 lines,
  1 untracked file** (`crates/buadive-core/src/hindi.rs`). Uncommitted.
- Areas touched: agent (executor, harness, agenda, local router, model
  profile, prompt), app (companion, confirm, main, notch), core
  (config, steer, trace, new Hindi module), cursor (CV watch, input for
  Linux/macOS/Windows), providers (BYOK), UIA (engine all OSes, types),
  voice (audience, capture, FFI, steerer).
- This tracker (`docs/evolution/`, 8 files) created during the wave —
  documentation only, no behaviour change.
- Delivered to owner so far this wave: **nothing** (by design — one
  bundle at the end). Installed on Lenovo: **nothing**.

## 3. Root causes killed
**None claimed yet.** The wave's changes are uncommitted and unproven;
claiming root-kills now would repeat the Round 4 mistake (533 green
tests, owner verdict: not good). Each claimed fix must name its root
mechanism and register ID when the bundle is filed.

## 4. Verification actually performed
- This tracker: file creation only; no code executed for it.
- Wave code verification state at snapshot: **not recorded here** —
  workers' test results belong in this section with machine/suite/count
  before the bundle ships. Linux results, when they exist, still do
  not prove Windows/Lenovo behaviour.
- Not verified: Windows build, Lenovo install, live NVIDIA turn,
  visible-mouse feel, speech accuracy, click success. All PENDING.

## 5. Benchmarks
None measured this wave yet. All budgets in `benchmarks.md` remain
UNPROVEN on the fork. First measurements owed: NVIDIA warm turn /
time-to-first-action, speech accuracy (EN/Hindi/Hinglish), click
success and wrong-target rate — on the Lenovo, with trial counts.

## 6. Owner verdict
**Lenovo proof: PENDING.** The owner has not received or used this
wave. His last verdicts on record: Round 4 not good (duplicate
controls, slow decisions, cannot click, possible blind model); Round 5
fixes untested by him. When the single bundle lands he needs to try,
at minimum: visible mouse movement + clicking (R-06), close-tab vs
close-window (R-07), speaking Hindi/Hinglish commands (R-10), NVIDIA
thinking behaviour (R-08), notch drag (R-05), and whether the model
sees the screen (R-11).

## 7. Register & matrix movement
No rows moved by this wave yet. Register: 1 owner-confirmed-closed
(R-01), 1 partial (R-02), rest open / fix-pending-proof / watch /
process. Skydive matrix: 1 of 20 rows owner-confirmed.

## 8. Known defects carried forward
R-02 (partial), R-03–R-15 as listed in `regression-register.md`.
Wave-specific risk: a 27-file uncommitted change set across every
engine is exactly the shape that regresses silently; the bundle must
carry its own verification evidence, and performance must be compared
against a baseline that does not exist yet (R-15).

## 9. Delivery state
No bundle yet. Rule: ONE single bundle when the wave completes,
proven installable before it reaches the owner (R-13). Rollback path:
Round 5 base `083aa98` / snapshot `c70b6005`; the edited build already
on the Lenovo remains until the owner installs the new bundle.

## 10. Next milestone
Complete the 10-hour wave, file the bundle with sections 3–5 filled
with real evidence, install on Lenovo, record the owner verdict, then
move register/matrix rows only on that evidence. Stop condition: any
safety-gating regression (R-12) or performance drop (R-15) blocks
calling the wave done, however much code changed.

### Appends
- *(append dated updates here)*

## Wave 3 checkpoint (30 Dec 2026)

Implemented + Linux-verified only; owner-confirmed: nothing new.
Cumulative ~3.15h/10h. Next resume points: (1) harness
early-navigation flow de-cfg decision before enabling Windows
allowlists (app with_short_pause/early_navigation still Linux-gated
deliberately); (2) Windows build proof (lib.exe blocker in this VM);
(3) residuals: ctrl+v terminal paste ungated (clipboard invisible to
consent), Progress proven-effect spurious DOM reset, ACP compaction
no mid-run yield, macOS voice compile (CoreAudio SDK missing),
notch-in-model-screenshots suspend decision (owner), duplicate-id
second account unknown fields, voice.ui_state double clone/frame.

## Wave 4 salvage checkpoint (30 Dec 2026)
Commit `f581a7f`, 820 tests green Linux, tree clean. Half-applied
cancelled-wave4 edits completed at root (see dashboard append).
Cumulative ~4.45h/10h at checkpoint. Wave5 adversarial round in
progress (cancellation, coordinate extremes, NIM streaming edges,
long-session growth, theme audit, known residuals). No bundle, no
Lenovo proof; implemented+Linux-verified only.
