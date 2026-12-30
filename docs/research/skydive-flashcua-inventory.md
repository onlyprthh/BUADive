# Skydive / FlashCUA — Public Research Inventory

Compiled 30 Dec 2026 (Lane F). Purpose: an honest inventory of what is
publicly known about the two systems BUA Dive measures itself against,
what is merely claimed, where sources conflict, and what does or does
not transfer to a Windows laptop running an NVIDIA BYOK brain. This
file is research, not a claim that BUA Dive matches either system.
Tracker context: `docs/evolution/skydive-matrix.md`,
`docs/evolution/benchmarks.md`.

## Evidence grades used here

- **PRIMARY** — the maker's own announcement/docs/repo (read via
  secondary summaries where the primary page itself was not fetched;
  marked as such).
- **SELF-REPORTED** — numbers measured by the system's own authors on
  their own harness. Real data, not independent verification.
- **SECONDARY** — press/blog summaries. Several below are AI-generated
  content farms; they agree on the core facts and disagree on details,
  which is itself recorded.
- **UNVERIFIED** — appears in our repo or one source only.

## OpenAI Skydive

### What it is (PRIMARY via SECONDARY summaries)

- Real-time computer-use mode inside the ChatGPT desktop app, launched
  **14 Dec 2026 on macOS 26+**, Windows added **18 Dec 2026**
  (multiple secondary sources citing OpenAI's announcement
  "Meet Skydive" and Help Center article "Using Skydive on Mac and
  Windows"; the primary pages were not fetched in this lane, so treat
  exact wording as SECONDARY).
- Model: GPT-6.1 Terra (SECONDARY, consistent across sources).
- Perception: continuous live video feed of the desktop + voice as
  audio tokens, instead of screenshot-per-step turns. It can act while
  the user is still speaking, be steered mid-task by voice or typing,
  switch between voice/text in one session, and draw guidance overlays.
- Access at launch: ChatGPT Pro (outside EEA/UK/Switzerland) and
  Business Premium seats; weekly time quotas; a holiday trial for
  Plus/Business Standard was reported ending 2 Jan 2027. Pricing/quota
  details vary between secondary sources — **do not quote them**
  without checking OpenAI's pages directly.
- Name collision: an unrelated "Skydive by Anything" cloud agent
  platform exists and was reported winding down. Not the same product.

### Stop / takeover semantics (the part that matters for BUA Dive)

Per OpenAI's Help Center as summarised by several SECONDARY sources:

- **Stop button** ends the task (Skydive stays open; mic may keep
  listening until muted).
- **Esc twice within 1 second** stops — documented for Mac; Windows
  documentation reportedly names only the Stop buttons. If the text
  field has a blinking cursor, Esc clears the draft instead.
- **Takeover is not stopping**: moving the mouse or typing pauses
  Skydive, some actions may still continue, and it can resume when
  the user pauses. Stop is the only guaranteed halt.
- **Pause-before-consequential**: before actions like sending a
  message or permanently deleting files it pauses briefly for review.
  Secondary sources disagree on whether that pause requires an
  explicit yes or merely gives a window to stop — UNVERIFIED.
- Privacy (vendor claim): video/audio not retained or trained on;
  transcripts/summaries/action logs may be kept when safety checks
  flag a concern. Vendor claim, not independently audited in sources
  read here.

### Skydive numbers (all SELF-REPORTED or third-party harness)

- OpenAI claim: reaction time 17× (Default) / 26× (Fastest) vs its
  previous computer-use implementation; OSWorld 2.1 tasks ~2 min vs
  ~11 min at similar accuracy. No absolute per-step latency published
  by OpenAI in sources read.
- CUA-Speedrun OSWorld-50 table (via CMU's FlashCUA post, data
  attributed to cuaspeedrun.com): Skydive default 87.6% avg score,
  13.4 s median / 20.7 s mean task time; fastest 88.3%, 7.98 s /
  13.0 s. The lead FlashCUA author is also a CUA-Speedrun author —
  disclosed conflict, numbers still SELF-REPORTED-class.
- Aim Trainer (CMU side-by-side, 30 targets): Skydive 504 ms/target.

## FlashCUA (CMU)

### What it is (PRIMARY via SECONDARY summaries)

- Open-source (Apache-2.0) serving/interaction stack by Pranjal
  Aggarwal and Sean Welleck, CMU L3 Lab; repo `Pranjal2041/FlashCUA`
  created 18 Dec 2026, technical post 22 Dec 2026. Not a new model:
  off-the-shelf VLMs, **no training**, weights not included and keep
  their own licenses.
- Seven stacked systems techniques, per the authors: NVFP4/FP8
  quantization, custom GPU decode megakernels, speculative decoding
  (MTP / DFlash2 drafters), **RIL** (Real-Time Interaction Language —
  a click in <10 tokens vs ~50 for XML/JSON, actions dispatch while
  the model still decodes), changed-tile screen deltas (Linux) / HEVC
  stream (macOS) over persistent QUIC, frame pipelining (capture next
  frame during decode), idle-time context compaction.
- Clients: Linux CLI (Xvfb virtual desktop for the free quickstart)
  and a floating macOS panel. **No Windows client** in sources read.
- Live path launches a paid Modal GPU (B300/B200 class); the detached
  server can keep billing after the terminal closes. Authors advise
  an isolated desktop on a trusted network and **do not advise
  production use without specialised training**. Reported security
  caveats: rendezvous key over unencrypted TCP relay, QUIC server
  certificate not verified, server logs instructions/screenshots/
  prompts/reasoning by default (SECONDARY summary of repo docs).

### FlashCUA numbers (SELF-REPORTED, datacenter GPUs)

- ~100 ms end-to-end per short turn, Qwen4-35B-A3B on **1× NVIDIA
  B300** (breakdown ≈25 capture/upload + 16 vision + 20 prefill + 19
  decode + 20 return/execute). DeepSeek-V4.1-Flash ~114 ms on 4× B300.
- Aim Trainer, 30 targets: Qwen4 219 ms, DeepSeek 225 ms, Inkling
  Small 235 ms, Muse Glimmer 383 ms, Skydive 504 ms. **Conflict:**
  one secondary source lists DeepSeek at 352 ms; the majority and the
  README summary say 225 ms. Recorded, not resolved.
- OSWorld-50 (CUA-Speedrun): Qwen4 75.8% (37/50), 6.36 s median /
  16.1 s mean; DeepSeek 87.6%, 7.83 s / 18.2 s (4× B300); Muse
  Glimmer 71.6%, 6.50 s / 14.3 s. Faster medians than Skydive, lower
  or equal accuracy, worse mean than Skydive fastest.
- Known defect admitted by authors: Inkling click Y-offset ~40 px.
- One third-party RTX 5090 fork reported 73.6% OSWorld-50, 12.7 s
  median, 252 ms screenshot-to-click at 1080p (SECONDARY, single
  source) — the only consumer-GPU data point found, still far above
  a laptop iGPU.

## What transfers to BUA Dive, and what does not

Transfers (ideas, already partly in the fork):

- Compact action encoding + dispatch-while-decoding (RIL) → BUA's
  batched action grammar / speculative local dispatch. The win is
  real wherever decode time dominates; with a cloud API brain the
  syntax saving is smaller than on a local B300 but not zero.
- Changed-region perception instead of full frames → CV tile watch /
  UIA-first observation. Already the fork's direction.
- Pipelining capture with inference; idle-time context compaction.
- Stop/takeover separation: Skydive's documented semantics (takeover
  pauses, Stop halts, Esc-in-textfield belongs to the draft) are the
  interaction bar. BUA Dive currently: single Esc halts task+mic
  (faster than double-Esc, but fires in other apps too — a deliberate
  divergence to re-check with the owner), Esc while typing now
  belongs to the draft (Lane F fix), mouse takeover pause is **not**
  implemented in app/core scope — recorded as a gap, not claimed.

Does not transfer:

- The 100 ms figure. It needs a B300 serving a 35B VLM with custom
  kernels. BUA Dive's brain is a cloud API (NVIDIA BYOK) from a
  Windows laptop in India; network RTT alone can exceed FlashCUA's
  whole turn. Quoting 100 ms as a BUA target without that context is
  fabrication; `benchmarks.md` budgets stay UNPROVEN until measured
  on the Lenovo.
- OSWorld-50 percentages. Different harness, models, hardware, and
  task set from anything BUA Dive has run. No BUA score exists.
- Skydive's streaming-video perception: BUA has no omni-modal
  streaming model; partial-transcript steering + UIA/CV observation
  is the approximation, and its quality is owner-judged, not
  benchmark-proven.

## In-repo claims audit (UNVERIFIED until sourced)

- `crates/buadive-app/src/notch.rs` comments cite "Skydive
  ComposerStopFill (#ECECEE)" / "ComposerStopGlyph (#202022)" colour
  tokens. No public source for these token names/values was found in
  this lane; treat as internal naming, not Skydive fact.
- `DIVE5.md` / `docs/DIVE5_LOCAL_MODEL.md` budgets (≤400 ms cloud,
  ≤200 ms offline, Dive-Reflex gates) are design targets. They cite
  FlashCUA-class numbers as context; per `benchmarks.md` they remain
  UNPROVEN for the fork.
- Any "Skydive-class" wording in commits/docs means "measured against
  the bar above", never "equivalent to Skydive".

## Sources read for this inventory (30 Dec 2026)

Secondary summaries only; primary pages (OpenAI announcement/Help
Center, CMU L3 post, FlashCUA repo) were not fetched directly in this
lane and should be read before quoting exact terms, quotas, or
licence text.

- https://explainx.ai/blog/flashcua-cmu-open-source-real-time-computer-use-skydive-december-2026
- https://evermx.com/case/flashcua
- https://i10x.ai/news/openai-skydive-open-source-rivals-flashcua-terppilot-latency-benchmarks
- https://www.singularitymoments.com/content/cmus-flashcua-reports-100ms-steps-against-skydive-with-a-catch/
- https://intelligenz-welt.de/en/articles/flashcua-real-time-computer-use-100-milliseconds/
- https://chipdispatch.com/articles/100-ms-turns-put-carnegie-mellons-flashcua-ahead-of-openai-skydive
- https://ai.miho.win/en/articles/flashcua-accelerates-open-ai-agents-to-100-milliseconds/
- https://www.lexology.com/library/detail.aspx?g=73551bb3-fa4a-4dc8-9b90-75420595038b
- https://www.zeniteq.com/editorial/deep-dives/openai-skydive-how-chatgpt-s-live-computer-control-works-ecwl1j
- https://iforai.com/en/15234/
- https://thenoobstack.com/guides/how-to-use-chatgpt-skydive/
- https://www.aivanet.com/2026/12/how-to-use-chatgpt-skydive-on-mac/
