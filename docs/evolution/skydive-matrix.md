# Skydive-Class Capability Matrix

The bar (owner's words, 29–30 Dec 2026): act in real time as he speaks,
without waiting for him to finish; mouse moves visibly in real time;
planning/decision and speech engines both fast and right; performance
evolves every update, never drops. `DIVE5.md` frames the same bar as
Skydive/FlashCUA-class: routine actions ≤400 ms on cloud System 1,
≤200 ms offline on CPU, continuous perception + reasoning + action.

Research inventory: `docs/research/skydive-flashcua-inventory.md`.

Status key: **OWNER-CONFIRMED** (works on Lenovo, Prtha said so) ·
**IMPLEMENTED-UNPROVEN** (code exists, no Lenovo proof) ·
**PARTIAL** (works with recorded defects) · **MISSING** ·
**ROADMAP** (designed in DIVE5 docs, not built) · **UNPROVEN** (not yet demonstrated either way).
Linux test passes never upgrade a row by themselves.

| # | Capability | Status | Evidence / defect on record |
|---|---|---|---|
| 1 | Acts while owner is still speaking (partial-transcript steering, ~3-word cadence) | PARTIAL | Upstream steerer + Round 4 speculative local dispatch after two stable words. Owner still judged decision speed too slow after Round 4. Current wave touches steerer/capture — unproven. Wave9: instant steer ack at receipt (before cancel await), PrepareSession ack once per utterance. Still PARTIAL — felt decision speed unproven on Lenovo. |
| 2 | Mid-task interruption & correction ("actually, make it…", scratch that, resume) | IMPLEMENTED-UNPROVEN | Upstream agenda/intent-generation fencing (Dive 4). No owner confirmation on the fork; agenda.rs in current wave. Wave9: task-owned done-evidence (run-scoped counters), zero-retry pre-consent check, cancel-resurrection roots. No owner confirmation. |
| 3 | Visible real mouse moving in real time | PARTIAL → fix IMPLEMENTED-UNPROVEN | Round 5 root: pointer-independent default meant the real mouse never moved. Visible-pointer default + migration implemented; **Lenovo proof pending**. Owner's Round 4 verdict: flickers/vanishes, cannot click. Wave9: human-override detector wired via `glide_to_mode` (opt-in, default off, R-35). Visible-mouse feel still Lenovo-PENDING. |
| 4 | Clicks land on the intended target (no duplicate-control confusion) | PARTIAL → fix IMPLEMENTED-UNPROVEN | Round 4 failure: tab close ✕ vs window close ✕, hover-without-deciding. Round 5: close-tab router (Ctrl+W), never-click-X prompt rule, `find_node` refuses duplicate names. Global duplicate handling beyond close: unproven. |
| 5 | Speech understanding (English) | PARTIAL | Owner estimate after real use: ~50% understood. Cohere Transcribe 2 Nano is upstream default. Current wave touches capture/FFI/audience — unproven. |
| 6 | Hindi / Hinglish speech & commands | IMPLEMENTED-UNPROVEN | Round 5 Hindi/Hinglish prompt rule + "tab band karo" router; current wave adds `hindi.rs`. No Lenovo proof. Owner is native Bengali, speaks Hindi/English — this row matters. Waves 3–9: Hindi consent inversion fixed (R-23), Devanagari steerer, Hindi realtime/identity gates, nahi variants. No mic/ASR proof (R-10 OPEN). |
| 7 | Fast planning / decision (no "thinks too much") | PARTIAL | NVIDIA worked and was fast (Round 2) but thought too much; Rounds 3–5 bounded/defaulted-off thinking, caps, retries. Owner after Round 4: still thinks/decides too slowly. |
| 8 | NVIDIA as brain (BYOK, model choice, connection test) | PARTIAL | Round 1 provider, Round 2 activation/migration; owner confirmed works+fast once key loaded. Lightning got stuck in real use (owner switched back); Super VL path and current-wave BYOK changes unproven. Waves 5–9: NIM streaming edges, SSE [DONE] terminal, named capability cache, stream-terminal roots, no-think defaults. Live NVIDIA turn on Lenovo still PENDING. |
| 9 | Screen actually seen by the model (vision path) | UNPROVEN | Owner suspected after Round 4 that Nemotron may not be seeing the screen. Text-only Lightning gets images stripped (Round 2, by design); whether the active model receives and uses screenshots on the Lenovo is not yet demonstrated. Wave3 R-22: vision gate biases to send, omitted-frame note truthful. Still UNPROVEN — must be demonstrated with the active model on Lenovo (R-11 OPEN). |
| 10 | Notch visible in screenshots/recordings | OWNER-CONFIRMED | Round 1 `WDA_NONE`; owner confirmed notch appears in screenshots. Trade-off: agent screenshots include notch; prompt says ignore it. |
| 11 | Notch draggable, compact, doesn't block tabs | IMPLEMENTED-UNPROVEN | Round 1 defect: large, blocked tab switching. Round 2: draggable anywhere, persisted, smaller; Round 4: passive click-through. Drag feel never owner-confirmed. Lane F: drag anchor clamp unified with paint clamp (R-17), right-click toggle needs matching press (R-18) — still unproven. |
| 12 | Black-grey theme (not too dark) | IMPLEMENTED-UNPROVEN | Round 1 palette. No explicit owner verdict recorded. |
| 13 | Modes work exactly as upstream shows | IMPLEMENTED-UNPROVEN | Round 1–2 untouched by design; Rounds 4–5 + current wave touch wide areas under owner's widened order. Needs a mode-by-mode Lenovo pass. |
| 14 | Confirmation safety (consequential actions gated, routine clicks not blocked) | PARTIAL | Round 5: unlabeled clicks in observed window ungated; send/buy/delete labels still gated. Balance unproven on Lenovo; safety must never regress for speed. Waves 6–8: consent generation token, consent-by-effect (R-31), reflex gate-commit, cross-process consent (R-30). Balance unproven on Lenovo. |
| 15 | Stop / Esc instantly halts everything | IMPLEMENTED-UNPROVEN | Upstream always-on Stop; no fork-specific owner test recorded. Lane F: Esc no longer cancels while typing (draft owns it, as in Skydive) and now also stops a listening mic; single-Esc vs Skydive double-Esc divergence recorded in `docs/research/skydive-flashcua-inventory.md`. Mouse-takeover pause (Skydive semantics) not implemented in app/core scope. Wave9: human-override/mouse-takeover detector implemented-unproven, **opt-in default off** (R-35) — supersedes earlier 'not implemented'. Esc semantics as before; single-vs-double-Esc divergence stands. |
| 16 | Local reflex layer (Dive-Vision ~0.8B, offline routine actions) | ROADMAP / UNTRIED | Owner wants to try the ~620 MB Dive-Vision himself; told it is a reflex layer beside the cloud brain, not a replacement. Dive-Reflex-0.6B etc. are DIVE5 designs, not shipped. |
| 17 | Continuous perception (UIA + pixel delta ring, 0 ms observation wait) | PARTIAL | Upstream 48-tile CV watch + UIA watcher; D5.3 observation ring is roadmap. Current wave touches cv_watch/UIA — unproven. Waves 8–9: UIA binding identity, disabled-twin/dedup, watcher generation fences. D5.3 ring still roadmap; perception feel unproven. |
| 18 | Speculative pre-glide / pre-verify during model thinking | ROADMAP | D5.1 thought-stream speculation designed, not demonstrated. Round 4 speculative local dispatch is narrower (stable-words local commands). |
| 19 | Public benchmark proof (Realtime-Bench v1.5, OSWorld-50) | MISSING | D5.4/D5.5 explicitly deferred until local model + D5.0–D5.3 validated. No adapter wired, no score exists. |
| 20 | One-bundle delivery, no owner build-loop | PARTIAL | Rounds 1–2 cost the owner merge/build loops (recorded in version history). Single-bundle rule now in force; current wave must land as one bundle that installs without a command loop. Wave8 install audit (package.ps1 route + blockers R-36); wave9 updater root-kill (R-33) + install TOCTOU fixes. Bundle still does not exist; install unproven. |
| 21 | Spoken feedback (TTS briefings) | IMPLEMENTED-UNPROVEN (default OFF) | New wave8 capability (R-32): speech-out path, guard wired, default Silent, modes unchanged. Owner has not heard or approved it. |
| 22 | Fork update safety (never self-overwrite with upstream) | IMPLEMENTED-UNPROVEN | R-33: updater root-killed wave9 (no default upstream repo, pinned Ed25519 + signature, disabled build offline). Install proof PENDING. |

| 23 | Chat vs task vs steer routing (no hard-coded greetings) | IMPLEMENTED-UNPROVEN | Hybrid wave1: fast chat path + turn budget (`78c671a`), then triple-brain LLM intent router, greeting hardcode removed (`6668a06`). Owner pre-fix: chat-as-job confusion; post-fix: stable but confused on some work. Router accuracy/latency unmeasured (R-38, R-41). Waves 3–10 hardened routing/steer/echo/resume in code (R-42–R-46); still no Lenovo measurement. |
| 24 | Mixed chat+task utterance, parallel spoken tasks | IMPLEMENTED-UNPROVEN | Hybrid wave2 `f60fa9b`: fail-closed segmenter, chat lane + max-5 parallel isolated sub-runs, single actuator lease per actuating step, steer/stop fan-out, single-run delegation on segmenter failure. Waves 4–10: live chat mid-run, per-task chips, DOM routing to one task, drag/fallback point validation, bounded admission (20 waiting/8 chat), slot-free dependents, lease by shared-state effect (R-43–R-46, head `28d982d`, 1209 Linux tests). No Lenovo run; mis-split rate and lease wait UNPROVEN (R-41). |
| 25 | On-screen answers (medium-large transparent caption text, Windows too) | IMPLEMENTED-UNPROVEN | Hybrid wave2 `f60fa9b`: caption/placement compile on Windows, toggle ungated from `cfg(unix)`, glide waits fade+travel+dwell. Waves 5–6: per-task status chips in notch, caption perf (cached labels, unchanged publish skipped, draft coalesced). Owner has not confirmed readability/visibility; cursor blink + invisible mouse action still owner-reported (R-40). |

## Reading this matrix honestly

- Exactly **one** of 25 rows is owner-confirmed today (#10; rows 23–25 added hybrid wave1–2, 31 Dec 2026; evidence refreshed through hybrid wave10 head `28d982d`, 1209 Linux tests, **no status upgraded** — owner verdict on the hybrid build PENDING, latency UNPROVEN). Wave9 verification refreshed evidence on rows 1–3, 6, 8, 9, 14, 15, 17, 20 and added rows 21–22 — **no status was upgraded**, because no Lenovo evidence exists. That is the true
  state, and this matrix will not pretend otherwise.
- Rows move up only on Lenovo evidence or a recorded owner verdict —
  never on test counts, diff size, or effort spent.
- The current wave touches most rows; until its single bundle is
  installed and used, every touched row stays at its pre-wave status.
