# BUA Dive — Permanent Evolution Tracker

This directory is the permanent, append-only record of how Prtha's fork of
BUA Dive (upstream: `AliSharjeell/BUADive`) evolves. It exists so that no
round, regression, owner verdict, or unproven claim is ever lost, softened,
or quietly rewritten.

## The rules (non-negotiable)

1. **Never erase.** Entries are corrected by appending a dated correction,
   never by deleting or rewriting history. A failed round stays failed in
   the record even after a later round fixes it.
2. **Never fabricate.** No invented benchmarks, test counts, timings, or
   owner confirmations. If a number was not measured, it is marked
   **UNPROVEN** or **PENDING**, with what would prove it.
3. **Implemented ≠ verified ≠ owner-confirmed.** These are three separate
   states and are recorded separately:
   - *Implemented* — code exists in a commit or the working tree.
   - *Verified* — tests/builds passed on a named machine (Linux CI-style
     runs do **not** prove Windows behaviour).
   - *Owner-confirmed* — Prtha used it on his Lenovo and said it works.
     Only this closes a user-facing claim.
4. **Lenovo proof is the bar.** BUA Dive runs on Prtha's Windows Lenovo.
   Anything not yet run there is **Lenovo proof: PENDING**, however green
   the Linux tests are.
5. **Performance never drops.** Owner's standing rule (29 Dec 2026):
   every update must evolve performance upward ("bullish candle"), never
   regress it. A regression is recorded in the register the day it is
   found, not when it is fixed.
6. **One bundle.** Owner's order after Round 5: no multiple bundles —
   one single bundle after the long autonomous wave completes. This
   tracker records the wave; it does not ship it.

## Files

| File | Purpose |
|---|---|
| [dashboard.md](dashboard.md) | One-glance current state. Updated every round/wave. |
| [version-history.md](version-history.md) | Round-by-round history (Rounds 1–5 + current wave), commits, owner verdicts. |
| [skydive-matrix.md](skydive-matrix.md) | Capability matrix vs the Skydive/FlashCUA-class real-time bar. |
| [benchmarks.md](benchmarks.md) | Latency/accuracy budgets, measured numbers, and what is still unproven. |
| [regression-register.md](regression-register.md) | Every known bug/regression, root cause, status. Append-only. |
| [milestone-report-template.md](milestone-report-template.md) | Template every future milestone report must follow. |
| [milestone-report-current.md](milestone-report-current.md) | Current milestone report (the 10-hour autonomous wave). |

## How to update

- New round lands → add a section to `version-history.md`, refresh
  `dashboard.md`, move affected rows in `skydive-matrix.md` and
  `regression-register.md`, and file a milestone report from the template.
- Owner verdict arrives (good or bad) → record it verbatim in substance,
  dated, in `version-history.md` and the relevant register rows.
- A benchmark is measured → add it to `benchmarks.md` with machine, build,
  provider/model, trial count. A budget without a measurement stays
  **UNPROVEN**.
- Never edit an old entry to make it look better. Append a correction.

## Baseline identity

- Upstream: `AliSharjeell/BUADive` (Rust computer-use agent; Windows,
  macOS, Linux). Prtha installed it on his Lenovo on 29 Dec 2026 and
  called it real.
- Fork repo: `onlyprthh/BUADive` (source snapshot; see version history
  for what the snapshot does and does not contain).
- Owner's brain choice: NVIDIA (Nemotron family) via BYOK, key loaded
  from his own saved file on the Lenovo — key values never enter this
  repo, chat, or this tracker.
- Modes must keep working exactly as upstream shows them; touch only the
  compartments that need fixing (owner order, 29 Dec 2026), unless a
  later owner order widens the scope — Round 4/5 and the current wave
  were explicitly widened by the owner ("full control to evolve").
