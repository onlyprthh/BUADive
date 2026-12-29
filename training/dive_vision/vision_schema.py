"""Unified 5-mode schema, GBNF grammar, strict parser, and evaluator for Dive-Vision-0.8B v2.

Base architecture: Qwen3.5-0.8B (initialized from Apache-2.0 OmniJev/OneJev-0.8B).
Unifies FIVE capabilities into ONE ~620-750 MB GGUF + fine-tuned mmproj model:
  Mode A (dom_ril)        : Fast UIA/AT-SPI DOM -> RIL v2 desktop reflex (0 image tokens, ~120ms)
  Mode B (vision_ril)     : High-res 480p (768-tok) + 1:1 native 448x448 foveated zoom pixel grounding
  Mode C (stream_ril)     : 2-frame DXGI live motion/game stream -> RIL v2 (`key!`/`click!`/`done!`)
  Mode D (onejev)         : Exact OneJev `qev-labels-v2` single-letter calibrated judge (voice + visual)
  Mode E (live_eyes)      : Continuous zero-think 1-line scene observer (`VIEW | VISIBLE | STATE`)
"""

from __future__ import annotations

import math
import re
from dataclasses import dataclass
from typing import Optional

# Byte-identical to `crates/buadive-providers/src/ril.rs`!
DOM_RIL_SYSTEM = (
    "RIL desktop reflex. Emit ONLY one «...» command. Never think or explain.\n"
    'Verbs: click!id|x,y | dbl!id | rclick!id | toggle!id | select!id | annotate!id|x,y | '
    'type!"txt" | key!combo | scroll!dir,n[,id] | open!"url" | app!"name" | switch!"target" | '
    'focus!"win" | app_ctrl!"act" | find!"visual" | confirm!act | wait_speech! | '
    'noop! | stop! | escalate!vision|plan,"why" | done!"msg"'
)

VISION_RIL_SYSTEM = (
    "RIL visual reflex. Coordinates x,y are integers 0..1000 normalized to the image. "
    "Never click when asked to highlight/show/annotate — use annotate!x,y. "
    "Emit ONLY one «...» command. Never think or explain.\n"
    'Verbs: click!x,y | dbl!x,y | rclick!x,y | annotate!x,y | type!"txt" | key!combo | '
    'scroll!dir,n | open!"url" | app!"name" | switch!"target" | confirm!act | '
    'wait_speech! | noop! | stop! | escalate!plan,"why" | done!"msg"'
)

STREAM_RIL_SYSTEM = (
    "RIL live stream reflex. Frame 1 is previous, Frame 2 is current. "
    "Coordinates x,y are 0..1000 normalized to Frame 2. Emit ONLY one «...» command.\n"
    'Verbs: key!combo | click!x,y | annotate!x,y | scroll!dir,n | wait_speech! | '
    'noop! | stop! | escalate!plan,"why" | done!"msg"'
)

# Byte-identical to `crates/buadive-providers/src/onejev.rs`!
ONEJEV_SYSTEM = (
    "Apply the question to the state. Choose exactly one of the listed options. "
    "Respond with only its uppercase letter, with no explanation or reasoning."
)

# Byte-identical to `crates/buadive-providers/src/onejev.rs::LIVE_EYES_SYSTEM_PROMPT`!
LIVE_EYES_SYSTEM = (
    "You are BUA Dive's fast local visual observer. "
    "Describe the live desktop screen in ONE concise factual line (<=35 words, no markdown, no reasoning): "
    "VIEW: <active page/app/view> | VISIBLE: <key visual controls, overlays, modals, canvases, or badges> | "
    "STATE: <ready|loading|popup|blocked>."
)

# Single-line action alternation for llama.cpp GBNF compatibility (`b818dca` lesson!).
VISION_RIL_GBNF = r'''
root        ::= action (">" action){0,7} "»"
action      ::= click | dbl | rclick | toggle | select | annotate | type-act | key-act | scroll | open-act | app-act | switch-act | focus-act | app-ctrl | find-act | confirm | wait-speech | noop | stop-act | escalate | done-act

click       ::= "click!" target
dbl         ::= "dbl!" target
rclick      ::= "rclick!" target
toggle      ::= "toggle!" eid
select      ::= "select!" eid
annotate    ::= "annotate!" target
type-act    ::= "type!" qstr
key-act     ::= "key!" keycombo
scroll      ::= "scroll!" dir "," num ("," eid)?
open-act    ::= "open!" qstr
app-act     ::= "app!" qstr
switch-act  ::= "switch!" qstr
focus-act   ::= "focus!" qstr
app-ctrl    ::= "app_ctrl!" ("\"stop_listening\"" | "\"hide_notch\"" | "\"show_notch\"" | "\"open_window\"")
find-act    ::= "find!" qstr
confirm     ::= "confirm!" ( "click," target | "dbl," target | "toggle," eid | "key," keycombo )
wait-speech ::= "wait_speech!"
noop        ::= "noop!"
stop-act    ::= "stop!"
escalate    ::= "escalate!" ("vision" | "plan") "," qstr
done-act    ::= "done!" qstr

target      ::= eid | num "," num
eid         ::= "e" [0-9]{1,3}
dir         ::= "up" | "down" | "left" | "right"
num         ::= [0-9]{1,4}
keycombo    ::= [a-z0-9+_]{1,32}
qstr        ::= "\"" ( [^"\\»\n\r] | "\\" ["\\nt>»] ){0,240} "\""
'''

VALID_VERBS = {
    "click", "dbl", "rclick", "toggle", "select", "annotate", "type", "key",
    "scroll", "open", "app", "switch", "focus", "app_ctrl", "find", "confirm",
    "wait_speech", "noop", "stop", "escalate", "done",
}

EID_RE = re.compile(r"^e\d{1,3}$")
COORD_RE = re.compile(r"^(\d{1,4}),(\d{1,4})$")
SCROLL_RE = re.compile(r"^(up|down|left|right),\d{1,2}(,e\d{1,3})?$")
KEY_RE = re.compile(r"^[a-z0-9+_]{1,32}$")
LIVE_EYES_RE = re.compile(
    r"VIEW:\s*(.+?)\s*\|\s*VISIBLE:\s*(.+?)\s*\|\s*STATE:\s*(ready|loading|popup|blocked)\b",
    re.IGNORECASE,
)


@dataclass
class RilStep:
    verb: str
    arg: str


def split_ril_atoms(body: str) -> Optional[list[str]]:
    atoms: list[str] = []
    cur: list[str] = []
    in_quotes = False
    esc = False
    for ch in body:
        if in_quotes:
            cur.append(ch)
            if esc:
                esc = False
            elif ch == "\\":
                esc = True
            elif ch == '"':
                in_quotes = False
        else:
            if ch == '"':
                in_quotes = True
                cur.append(ch)
            elif ch == ">":
                atoms.append("".join(cur).strip())
                cur = []
            else:
                cur.append(ch)
    if in_quotes or esc:
        return None
    tail = "".join(cur).strip()
    if tail:
        atoms.append(tail)
    return atoms if atoms else None


def parse_quoted(s: str) -> Optional[str]:
    s = s.strip()
    if len(s) < 2 or s[0] != '"' or s[-1] != '"':
        return None
    inner = s[1:-1]
    out: list[str] = []
    i = 0
    while i < len(inner):
        if inner[i] == "\\":
            if i + 1 >= len(inner):
                return None
            nxt = inner[i + 1]
            if nxt in ('"', "\\", ">", "»"):
                out.append(nxt)
            elif nxt == "n":
                out.append("\n")
            elif nxt == "t":
                out.append("\t")
            else:
                return None
            i += 2
        else:
            if inner[i] == '"':
                return None
            out.append(inner[i])
            i += 1
    return "".join(out)


def parse_ril(text: str, allow_missing_open: bool = True) -> Optional[list[RilStep]]:
    s = text.strip()
    if not s:
        return None
    if s.startswith("«"):
        s = s[1:]
    elif not allow_missing_open:
        return None
    if not s.endswith("»"):
        return None
    body = s[:-1]
    if "«" in body or "»" in body:
        return None
    atoms = split_ril_atoms(body)
    if not atoms or len(atoms) > 8:
        return None

    steps: list[RilStep] = []
    for atom in atoms:
        if "!" not in atom:
            return None
        verb, arg = atom.split("!", 1)
        verb, arg = verb.strip(), arg.strip()
        if verb not in VALID_VERBS:
            return None
        if verb in ("wait_speech", "noop", "stop"):
            if arg != "":
                return None
        elif verb in ("click", "dbl", "rclick", "annotate"):
            if not (EID_RE.match(arg) or COORD_RE.match(arg)):
                return None
        elif verb in ("toggle", "select"):
            if not EID_RE.match(arg):
                return None
        elif verb == "scroll":
            if not SCROLL_RE.match(arg):
                return None
        elif verb == "key":
            if not KEY_RE.match(arg):
                return None
        elif verb in ("type", "open", "app", "switch", "focus", "find", "done"):
            if parse_quoted(arg) is None:
                return None
        elif verb == "app_ctrl":
            if parse_quoted(arg) not in ("stop_listening", "hide_notch", "show_notch", "open_window"):
                return None
        elif verb == "confirm":
            parts = arg.split(",", 1)
            if len(parts) != 2:
                return None
            sub, sub_arg = parts[0].strip(), parts[1].strip()
            if sub in ("click", "dbl") and not (EID_RE.match(sub_arg) or COORD_RE.match(sub_arg)):
                return None
            elif sub == "toggle" and not EID_RE.match(sub_arg):
                return None
            elif sub == "key" and not KEY_RE.match(sub_arg):
                return None
            elif sub not in ("click", "dbl", "toggle", "key"):
                return None
        elif verb == "escalate":
            parts = arg.split(",", 1)
            if len(parts) != 2 or parts[0].strip() not in ("vision", "plan") or parse_quoted(parts[1]) is None:
                return None
        steps.append(RilStep(verb=verb, arg=arg))
    return steps


def parse_xy(arg: str) -> Optional[tuple[int, int]]:
    m = COORD_RE.match(arg.strip())
    if not m:
        return None
    return int(m.group(1)), int(m.group(2))


def score_visual_grounding(
    pred_ril: str,
    gold_ril: str,
    bbox_norm: Optional[list[int]] = None,
    strict_bbox: bool = False,
) -> tuple[bool, bool, float]:
    """Returns (syntax_ok, hit, l2_norm_error).

    A visual grounding prediction hits if:
    - Verb matches (`click` vs `annotate` strictly enforced!) AND
    - Predicted (x,y) falls inside ground-truth bbox `[x1, y1, x2, y2]` (in 0..1000)
      (exact bbox when `strict_bbox=True`, else 12-unit pad or <= 65-unit L2).
    """
    p_steps = parse_ril(pred_ril, allow_missing_open=True)
    g_steps = parse_ril(gold_ril, allow_missing_open=True)
    if p_steps is None or not p_steps or g_steps is None or not g_steps:
        return (p_steps is not None, False, 1.0)

    p0, g0 = p_steps[0], g_steps[0]
    if p0.verb != g0.verb:
        return (True, False, 1.0)

    pxy = parse_xy(p0.arg)
    gxy = parse_xy(g0.arg)
    if pxy is None or gxy is None:
        return (True, p0.arg.strip().lower() == g0.arg.strip().lower(), 0.0 if p0.arg == g0.arg else 1.0)

    dist = math.hypot(pxy[0] - gxy[0], pxy[1] - gxy[1]) / 1000.0
    in_bbox = False
    if bbox_norm and len(bbox_norm) == 4:
        x1, y1, x2, y2 = bbox_norm
        pad = 0 if strict_bbox else 12
        in_bbox = (x1 - pad) <= pxy[0] <= (x2 + pad) and (y1 - pad) <= pxy[1] <= (y2 + pad)
    hit = in_bbox if strict_bbox else (in_bbox or dist <= 0.065)
    return (True, hit, round(dist, 4))


def score_live_eyes(pred: str, gold: str) -> tuple[bool, bool]:
    """Returns (format_ok, state_match) for Mode E `[LIVE EYES]` outputs."""
    pm = LIVE_EYES_RE.search(pred.strip())
    gm = LIVE_EYES_RE.search(gold.strip())
    if not pm:
        return (False, False)
    if not gm:
        return (True, True)
    return (True, pm.group(3).lower() == gm.group(3).lower())
