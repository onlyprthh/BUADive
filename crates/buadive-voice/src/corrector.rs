use parking_lot::RwLock;
use std::sync::Arc;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CorrectionContext {
    pub active_window_title: String,
    pub visible_labels: Vec<String>,
    pub installed_apps: Vec<String>,
    pub custom_vocabulary: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorrectionOutcome {
    pub raw_transcript: String,
    pub corrected: String,
    pub applied_replacements: Vec<(String, String)>,
}

impl CorrectionOutcome {
    pub fn was_modified(&self) -> bool {
        !self.applied_replacements.is_empty() && self.corrected != self.raw_transcript
    }
}

/// Pure-Rust context-aware speech normalizer (DIVE2.md §Voice / QwenDive).
///
/// Normalizes technical app/site/channel names using approved vocabulary and live UIA/window
/// context while ALWAYS preserving `raw_transcript` and NEVER rewriting quoted text, dictated
/// messages, recipients, or credentials.
#[derive(Clone, Default)]
pub struct ContextSpeechCorrector {
    state: Arc<RwLock<CorrectorState>>,
}

/// Context plus everything derived from it, rebuilt only when the
/// context changes -- never per partial. The old path rebuilt the
/// capped vocabulary (with an O(n^2) dedupe), re-lowercased every
/// candidate, and rescanned every app/label for Dia/Paint on every
/// partial decode.
#[derive(Default)]
struct CorrectorState {
    ctx: CorrectionContext,
    /// Single-word fuzzy candidates: (display, lowercase).
    single_vocab: Vec<(String, String)>,
    has_dia: bool,
    has_paint: bool,
    #[cfg(test)]
    refreshes: usize,
}

impl CorrectorState {
    fn refresh(&mut self) {
        #[cfg(test)]
        {
            self.refreshes += 1;
        }
        let vocab = build_context_vocabulary(&self.ctx);
        self.single_vocab = vocab
            .into_iter()
            .filter(|v| !v.contains(char::is_whitespace) && v.len() >= 6)
            .map(|v| {
                let low = v.to_ascii_lowercase();
                (v, low)
            })
            .collect();
        // Whole-word only: "Media Player" contains "dia" as a substring
        // and must not turn "open dr" into Dia; "Paintball" is not Paint.
        let names = |word: &str| {
            self.ctx
                .installed_apps
                .iter()
                .chain(self.ctx.visible_labels.iter())
                .any(|s| names_word(s, word))
                || names_word(&self.ctx.active_window_title, word)
        };
        let has_dia = names("dia");
        let has_paint = names("paint");
        self.has_dia = has_dia;
        self.has_paint = has_paint;
    }
}

/// Word/phrase-boundary containment: "footpath" contains "otp" and
/// "secretary" contains "secret", but neither is a credential marker.
fn contains_word_phrase(low: &str, phrase: &str) -> bool {
    let mut offset = 0usize;
    while let Some(rel) = low[offset..].find(phrase) {
        let start = offset + rel;
        let end = start + phrase.len();
        let left_ok = start == 0
            || !low[..start].chars().next_back().is_some_and(|c| c.is_alphanumeric());
        let right_ok = end >= low.len()
            || !low[end..].chars().next().is_some_and(|c| c.is_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        offset = start + phrase.len();
    }
    false
}

fn names_word(s: &str, word: &str) -> bool {
    s.split(|c: char| !c.is_alphanumeric())
        .any(|w| w.eq_ignore_ascii_case(word))
}

const BUILTIN_HOMOPHONES: &[(&str, &str)] = &[
    ("x cali draw", "Excalidraw"),
    ("ex cali draw", "Excalidraw"),
    ("xcalidraw", "Excalidraw"),
    ("xkly draw", "Excalidraw"),
    ("x-carry draw", "Excalidraw"),
    ("x carry draw", "Excalidraw"),
    ("x-carry drawn", "Excalidraw"),
    ("x carry drawn", "Excalidraw"),
    ("excaliber draw", "Excalidraw"),
    ("excalibur draw", "Excalidraw"),
    ("d3 code", "T3 Code"),
    ("d3 chord", "T3 Code"),
    ("t3 chord", "T3 Code"),
    ("t 3 code", "T3 Code"),
    ("open my link then", "open my LinkedIn"),
    ("open link then", "open LinkedIn"),
    ("open a i", "OpenAI"),
    ("an tropic", "Anthropic"),
    ("and tropic", "Anthropic"),
    ("niko om lhew", "Niko Omilana"),
    ("nico om lhew", "Niko Omilana"),
    ("nico omilana", "Niko Omilana"),
    ("mister beast", "MrBeast"),
    ("mr beast", "MrBeast"),
    ("get hub", "GitHub"),
    ("git hub", "GitHub"),
    ("code x", "Codex"),
    ("whats app", "WhatsApp"),
    ("you tube", "YouTube"),
    ("crillion", "Krillion"),
    ("krillian", "Krillion"),
    ("grillian", "Krillion"),
    ("chat gpt", "ChatGPT"),
    ("linked in", "LinkedIn"),
    ("blender five point three", "Blender 5.3"),
    ("bua dive", "BUA Dive"),
];

impl ContextSpeechCorrector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update_context(&self, ctx: CorrectionContext) {
        let mut guard = self.state.write();
        if guard.ctx == ctx {
            return;
        }
        guard.ctx = ctx;
        guard.refresh();
    }

    pub fn set_visible_labels(&self, window_title: impl Into<String>, labels: Vec<String>) {
        // Context sync fires on every observer refresh, usually with
        // the same title/labels: rebuilding the derived vocabulary
        // then would tax the write lock (blocking partial correction)
        // for no change.
        let window_title = window_title.into();
        let mut guard = self.state.write();
        if guard.ctx.active_window_title == window_title && guard.ctx.visible_labels == labels {
            return;
        }
        guard.ctx.active_window_title = window_title;
        guard.ctx.visible_labels = labels;
        guard.refresh();
    }

    pub fn set_installed_apps(&self, apps: Vec<String>) {
        let mut guard = self.state.write();
        if guard.ctx.installed_apps == apps {
            return;
        }
        guard.ctx.installed_apps = apps;
        guard.refresh();
    }

    pub fn correct(&self, raw: &str) -> CorrectionOutcome {
        self.correct_with(raw, true)
    }

    /// `fuzzy_names: false` keeps the fixed brand spellings but skips guessing at similar app names.
    pub fn correct_with(&self, raw: &str, fuzzy_names: bool) -> CorrectionOutcome {
        let original = raw.trim().to_string();
        if original.is_empty() {
            return CorrectionOutcome {
                raw_transcript: original.clone(),
                corrected: original,
                applied_replacements: Vec::new(),
            };
        }

        // Never touch anything containing credential markers.
        let low_full = original.to_ascii_lowercase();
        if ["password", "passcode", "api key", "secret", "otp", "pin code", "verification code", "kata sandi", "kode verifikasi", "gupt code", "gupt password"]
            .iter()
            .any(|kw| contains_word_phrase(&low_full, kw))
            || (original.chars().any(|c| !c.is_ascii())
                && ["пароль", "пин-код", "код подтверждения", "секретный код", "पासवर्ड", "गुप्त कोड", "ओटीपी", "पिन कोड"]
                    .iter()
                    .any(|kw| original.to_lowercase().contains(kw)))
            || (original.chars().any(|c| matches!(c, '\u{0600}'..='\u{06FF}'))
                && ["كلمة السر", "كلمه السر", "كلمة المرور", "كلمه المرور", "رمز التحقق", "الرقم السري"]
                    .iter()
                    .any(|kw| buadive_core::arabic::normalize(&original).contains(kw)))
        {
            return CorrectionOutcome {
                raw_transcript: original.clone(),
                corrected: original,
                applied_replacements: Vec::new(),
            };
        }

        // Hindi is verb-final: dictation payload precedes its verb
        // ("get hub likho" = "type get hub"), so a trailing Hindi
        // dictation verb protects the whole utterance -- the payload
        // cannot be separated from a command prefix by a single
        // split point, and verbatim is the safe side.
        if ends_with_hindi_dictation_verb(&low_full) {
            return CorrectionOutcome {
                raw_transcript: original.clone(),
                corrected: original,
                applied_replacements: Vec::new(),
            };
        }

        // Repair missing space where ASR glues a command verb onto a Capitalized brand
        // (e.g. "sayOpenAI" -> "say OpenAI") without altering quoted literals.
        let spaced = split_stuck_verb_brand(&original);

        // Split into editable command prefix and protected dictated/quoted tail!
        let protected_start = protected_payload_start(&spaced);
        let (editable_part, protected_part) = spaced.split_at(protected_start);

        let mut working = editable_part.to_string();
        let mut applied = Vec::new();
        if spaced != original {
            applied.push(("stuck_space".into(), "split_verb_brand".into()));
        }

        // 1. Approved technical/brand homophone normalization on word boundaries.
        // One lowercase pass gates the table: absent needles (almost all,
        // on almost every partial) cost a substring scan, not a fresh
        // lowercase allocation each.
        let mut working_low = working.to_ascii_lowercase();
        for &(from, to) in BUILTIN_HOMOPHONES {
            if !working_low.contains(from) {
                continue;
            }
            if let Some(updated) = replace_phrase_ci(&working, from, to) {
                applied.push((from.to_string(), to.to_string()));
                working = updated;
                working_low = working.to_ascii_lowercase();
            }
        }

        // 2. Context-aware fuzzy matching against visible UIA labels / active window / custom vocab
        // Borrow the context under its read lock instead of cloning every
        // label/app string on every partial.
        let ctx_snapshot = self.state.read();
        // Contextual phonetic repairs for common Cohere ASR mishears against installed/open apps:
        // e.g. "open dr" -> "open Dia" when Dia is installed/open, "close pen" -> "close Paint".
        // Presence is precomputed on context change; the trigger phrase
        // gates even the replacement scan on ordinary partials.
        if ctx_snapshot.has_dia
            && (working_low.contains("open dr") || working_low.contains("launch dr"))
        {
            for &(from, to) in &[("open dr", "open Dia"), ("launch dr", "launch Dia")] {
                if let Some(updated) = replace_phrase_ci(&working, from, to) {
                    applied.push((from.to_string(), to.to_string()));
                    working = updated;
                }
            }
        }
        if ctx_snapshot.has_paint
            && (working_low.contains("close pen") || working_low.contains("open pen"))
        {
            for &(from, to) in &[("close pen", "close Paint"), ("open pen", "open Paint")] {
                if let Some(updated) = replace_phrase_ci(&working, from, to) {
                    applied.push((from.to_string(), to.to_string()));
                    working = updated;
                }
            }
        }
        if fuzzy_names && !ctx_snapshot.single_vocab.is_empty() {
            working = apply_context_vocab(&working, &ctx_snapshot.single_vocab, &mut applied);
        }

        // 3. Surgical unquoted ASR phonetic repairs in diagram/label tails (never inside quotes!)
        let mut tail = protected_part.to_string();
        if !protected_part.is_empty() && !has_quote_before(&spaced, protected_start) {
            for &(from, to) in &[
                ("say and draw a pic", "say Anthropic"),
                ("say an tropic", "say Anthropic"),
                ("say and tropic", "say Anthropic"),
                ("write and draw a pic", "write Anthropic"),
                ("label and draw a pic", "label Anthropic"),
                ("xcalidraw", "Excalidraw"),
                ("xkly draw", "Excalidraw"),
            ] {
                if let Some(updated) = replace_phrase_ci(&tail, from, to) {
                    applied.push((from.to_string(), to.to_string()));
                    tail = updated;
                }
            }
            let win_low = ctx_snapshot.ctx.active_window_title.to_ascii_lowercase();
            let is_canvas = ["excalidraw", "paint", "figma", "miro", "whiteboard", "tldraw"]
                .iter()
                .any(|w| win_low.contains(w))
                || low_full.contains("boxes")
                || low_full.contains("circle")
                || low_full.contains("rectangle");
            if is_canvas {
                for &(from, to) in &[
                    ("joined with a nine", "joined with a line"),
                    ("connected with a nine", "connected with a line"),
                    ("connect them with a nine", "connect them with a line"),
                    ("draw a nine", "draw a line"),
                ] {
                    if let Some(updated) = replace_phrase_ci(&tail, from, to) {
                        applied.push((from.to_string(), to.to_string()));
                        tail = updated;
                    }
                }
            }
        }

        let corrected = format!("{}{}", working, tail);
        CorrectionOutcome {
            raw_transcript: original,
            corrected,
            applied_replacements: applied,
        }
    }
}

/// True when the utterance ends with a Hindi/Hinglish dictation
/// verb (either script), so its payload sits before the verb.
fn ends_with_hindi_dictation_verb(low: &str) -> bool {
    let text = low.trim_end_matches(['.', '!', '?', ',', ';', ':', '।', '॥', '…', '"', '”']);
    [
        "likho", "likh do", "likhiye", "bolo", "bol do", "boliye", "kaho", "keh do",
        "bhejo", "bhej do", "bhejiye", "type karo", "type kar do", "comment karo",
        "message karo", "लिखो", "लिख दो", "लिखिए", "बोलो", "बोल दो", "कहो", "भेजो",
        "भेज दो", "टाइप करो", "मैसेज करो", "कमेंट करो",
    ]
    .iter()
    .any(|verb| {
        text == *verb
            || text
                .strip_suffix(verb)
                .is_some_and(|before| before.ends_with(char::is_whitespace))
    })
}

fn has_quote_before(s: &str, idx: usize) -> bool {
    let prefix = &s[..idx.min(s.len())];
    prefix.contains('"') || prefix.contains('“') || prefix.contains('‘') || {
        // Check for standalone single quote (not contraction apostrophe)
        prefix.char_indices().any(|(i, c)| {
            if c != '\'' {
                return false;
            }
            let before = prefix[..i].chars().next_back().is_some_and(char::is_alphanumeric);
            let after = s[i + 1..].chars().next().is_some_and(char::is_alphanumeric);
            !(before && after)
        })
    }
}

/// Inserts a missing space when ASR glues a lowercase command verb directly onto a Capitalized
/// proper noun (e.g. `"sayOpenAI"` -> `"say OpenAI"`), skipping quoted regions.
fn split_stuck_verb_brand(s: &str) -> String {
    let mut in_quote = false;
    let mut out = Vec::new();
    for tok in s.split_whitespace() {
        // Quote state is evaluated for the whole token before it can
        // toggle: the closing token of a quote ("sayOpenAI\"") is still
        // quoted text, and toggling first rewrote inside the quote.
        let quoted = in_quote || tok.starts_with(['"', '\'', '“', '‘']);
        if tok.matches('"').count() % 2 == 1 {
            in_quote = !in_quote;
        }
        if tok.contains('“') {
            in_quote = true;
        }
        if tok.contains('”') {
            in_quote = false;
        }
        if !quoted {
            if let Some(split) = ["say", "write", "type", "open", "draw"].iter().find_map(|v| {
                tok.strip_prefix(v).and_then(|rest| {
                    rest.chars()
                        .next()
                        .filter(|c| c.is_ascii_uppercase())
                        .map(|_| format!("{v} {rest}"))
                })
            }) {
                out.push(split);
                continue;
            }
        }
        out.push(tok.to_string());
    }
    out.join(" ")
}

/// Finds the byte offset where quoted text or a dictated message payload begins so that
/// message bodies, comments, and quoted literals are NEVER rewritten!
fn protected_payload_start(s: &str) -> usize {
    let mut earliest = s.len();

    // Protect from the first quote onward. Every quote is scanned: the
    // old first-occurrence search stopped at a contraction apostrophe
    // ("don't open 'get hub'") and left the quoted text editable.
    for (pos, q) in s.char_indices() {
        match q {
            '"' | '“' | '‘' => earliest = earliest.min(pos),
            '\'' => {
                // Skip apostrophes inside contractions like "don't"
                let before_alnum =
                    s[..pos].chars().next_back().is_some_and(|c| c.is_alphanumeric());
                let after_alnum =
                    s[pos + 1..].chars().next().is_some_and(|c| c.is_alphanumeric());
                if !(before_alnum && after_alnum) {
                    earliest = earliest.min(pos);
                }
            }
            _ => {}
        }
    }

    // Protect dictated message payloads after verbs like "type ", "comment ", "say ", "write "
    let low = s.to_ascii_lowercase();
    for marker in [
        "comment ",
        "type ",
        "write ",
        "say ",
        "reply ",
        "text them ",
        "message him ",
        "message her ",
        "tell him ",
        "tell her ",
        "tell them ",
        // `low` only folds ASCII, so list both cases.
        "Напиши ",
        "напиши ",
        "Напечатай ",
        "напечатай ",
        "Введи ",
        "введи ",
        "Ответь ",
        "ответь ",
        "Скажи ",
        "скажи ",
        "اكتب ",
        "أكتب ",
        "قل ",
        "ارسل ",
        "أرسل ",
        "علق ",
        "رد ",
        "ketik ",
        "tulis ",
        "balas ",
        "katakan ",
        // Hindi/Hinglish dictation: the payload after these is the
        // message itself, never a command to normalize.
        "likho ",
        "likh do ",
        "bhejo ",
        "bhej do ",
        "bolo ",
        "kaho ",
        "message karo ",
        "comment karo ",
        "type karo ",
        "type kar do ",
        "लिखो ",
        "लिख दो ",
        "भेजो ",
        "भेज दो ",
        "बोलो ",
        "कहो ",
        "टाइप करो ",
        "मैसेज करो ",
    ] {
        if let Some(pos) = find_word_boundary_marker(&low, marker) {
            earliest = earliest.min(pos + marker.len());
        }
    }

    // Ensure valid UTF-8 char boundary
    while earliest > 0 && !s.is_char_boundary(earliest) {
        earliest -= 1;
    }
    earliest
}

fn find_word_boundary_marker(low: &str, marker: &str) -> Option<usize> {
    let mut offset = 0usize;
    while let Some(rel) = low[offset..].find(marker) {
        let pos = offset + rel;
        let boundary_ok = pos == 0
            || !low[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
        if boundary_ok {
            return Some(pos);
        }
        offset = pos + marker.len();
    }
    None
}

fn replace_phrase_ci(text: &str, needle_low: &str, replacement: &str) -> Option<String> {
    let low = text.to_ascii_lowercase();
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;
    let mut changed = false;

    while let Some(rel) = low[cursor..].find(needle_low) {
        let start = cursor + rel;
        let end = start + needle_low.len();
        let left_ok = start == 0
            || !low[..start]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
        let right_ok = end >= low.len()
            || !low[end..]
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric());

        if left_ok && right_ok && text.is_char_boundary(start) && text.is_char_boundary(end) {
            result.push_str(&text[cursor..start]);
            if &text[start..end] != replacement {
                changed = true;
            }
            result.push_str(replacement);
            cursor = end;
        } else {
            result.push_str(&text[cursor..end]);
            cursor = end;
        }
    }
    if !changed {
        return None;
    }
    result.push_str(&text[cursor..]);
    Some(result)
}

fn build_context_vocabulary(ctx: &CorrectionContext) -> Vec<String> {
    // Custom vocabulary first, then visible labels (what is on screen
    // now), then installed apps; capped so a huge UIA label tree or
    // app list cannot make every partial scan thousands of names, and
    // a long app list cannot starve the labels out of the cap.
    let mut vocab: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for src in ctx
        .custom_vocabulary
        .iter()
        .chain(ctx.visible_labels.iter())
        .chain(ctx.installed_apps.iter())
    {
        if vocab.len() >= 512 {
            break;
        }
        let clean = src.trim();
        if clean.len() >= 5 && clean.len() <= 32 && clean.split_whitespace().count() <= 2 {
            if seen.insert(clean.to_ascii_lowercase()) {
                vocab.push(clean.to_string());
            }
        }
    }
    vocab
}

fn apply_context_vocab(
    text: &str,
    single_vocab: &[(String, String)],
    applied: &mut Vec<(String, String)>,
) -> String {
    // Only consider single-word fuzzy replacements for tokens >= 6 chars with edit distance == 1
    // (tight precision so normal English verbs/nouns are never corrupted!).
    // Candidates arrive precomputed from the context-change refresh.
    if single_vocab.is_empty() {
        return text.to_string();
    }

    let mut tokens: Vec<String> = text.split_whitespace().map(str::to_string).collect();
    for tok in &mut tokens {
        let trimmed = tok.trim_matches(|c: char| !c.is_alphanumeric());
        // One edit apart is often just another Russian word form ("окна" / "окно").
        if trimmed.len() < 6 || !trimmed.is_ascii() {
            continue;
        }
        let low = trimmed.to_ascii_lowercase();
        if is_common_english_word(&low) {
            continue;
        }
        let mut best: Option<(&str, usize)> = None;
        let mut ambiguous = false;
        for (cand, clow) in single_vocab {
            if *clow == low {
                best = None;
                break;
            }
            if clow.as_bytes().first() != low.as_bytes().first()
                || clow.len().abs_diff(low.len()) > 1
            {
                continue;
            }
            if within_one_edit(&low, clow) {
                if best.is_some() {
                    ambiguous = true;
                } else {
                    best = Some((cand.as_str(), 1));
                }
            }
        }
        if !ambiguous {
            if let Some((cand, _)) = best {
                applied.push((trimmed.to_string(), cand.to_string()));
                *tok = tok.replacen(trimmed, cand, 1);
            }
        }
    }
    let mut joined = tokens.join(" ");
    // Dictated text follows directly. Without this space "type hello" becomes "typehello".
    if text.ends_with(char::is_whitespace) {
        joined.push(' ');
    }
    joined
}

fn is_common_english_word(w: &str) -> bool {
    matches!(
        w,
        "search" | "popular" | "videos" | "channel" | "window" | "browser" | "button" | "scroll"
            | "please" | "second" | "minute" | "folder" | "before" | "change" | "switch" | "return"
            | "delete" | "remove" | "cancel" | "finish" | "upload" | "create" | "making" | "trying"
    )
}

/// Edit distance exactly 1, allocation-free for ASCII (the token side
/// always is; a non-ASCII candidate falls back to the full DP).
fn within_one_edit(a: &str, b: &str) -> bool {
    if !b.is_ascii() {
        return levenshtein(a, b) == 1;
    }
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len() == b.len() {
        return a.iter().zip(b).filter(|(x, y)| x != y).count() == 1;
    }
    let (short, long) = if a.len() < b.len() { (a, b) } else { (b, a) };
    if long.len() - short.len() != 1 {
        return false;
    }
    let mut i = 0;
    while i < short.len() && short[i] == long[i] {
        i += 1;
    }
    short[i..] == long[i + 1..]
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0usize; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_technical_names_and_preserves_raw_transcript() {
        let corr = ContextSpeechCorrector::new();
        let out = corr.correct("Open X Cali draw and find Niko om lhew");
        assert_eq!(out.raw_transcript, "Open X Cali draw and find Niko om lhew");
        assert_eq!(out.corrected, "Open Excalidraw and find Niko Omilana");
        assert!(out.was_modified());
        assert_eq!(out.applied_replacements.len(), 2);
    }

    #[test]
    fn never_rewrites_quoted_text_dictated_messages_or_credentials() {
        let corr = ContextSpeechCorrector::new();

        // Dictated comment payload stays 100% verbatim!
        let c1 = corr.correct("Open You Tube and comment 'x cali draw is awesome'");
        assert_eq!(c1.corrected, "Open YouTube and comment 'x cali draw is awesome'");

        // Message after "type " stays 100% verbatim!
        let c2 = corr.correct("Go to Whats App and type get hub code x");
        assert_eq!(c2.corrected, "Go to WhatsApp and type get hub code x");

        // Credential context is never touched
        let c3 = corr.correct("Enter my password x cali draw");
        assert!(!c3.was_modified());
        assert_eq!(c3.corrected, c3.raw_transcript);
    }

    #[test]
    fn arabic_word_forms_and_dictation_stay_verbatim() {
        let corr = ContextSpeechCorrector::new();
        for text in [
            "اكتب x cali draw",
            "أكتب مرحباً بك",
            "أدخل كلمة السر x cali draw",
            "رمز التحقق x cali draw",
        ] {
            assert_eq!(corr.correct(text).corrected, text);
        }
        assert_eq!(corr.correct("افتح x cali draw").corrected, "افتح Excalidraw");
    }

    #[test]
    fn indonesian_words_and_dictation_stay_verbatim() {
        let c = ContextSpeechCorrector::new();
        c.set_installed_apps(vec!["Kalendar".into()]);
        // "kalender" is the Indonesian word, one letter away from the app name.
        assert_eq!(c.correct("Buka kalender").corrected, "Buka Kalendar");
        assert_eq!(c.correct_with("Buka kalender", false).corrected, "Buka kalender");
        assert_eq!(c.correct_with("Buka you tube", false).corrected, "Buka YouTube");
        for text in ["Ketik saya suka you tube", "Balas git hub sudah siap", "Kata sandi saya git hub"] {
            assert_eq!(c.correct_with(text, false).corrected, text);
        }
    }

    #[test]
    fn russian_word_forms_and_dictation_stay_verbatim() {
        let corr = ContextSpeechCorrector::new();
        corr.set_installed_apps(vec!["Проводник".into()]);
        for text in ["Открой проводники", "Перенапиши это письмо", "Напиши x cali draw", "Введи мой пароль x cali draw"] {
            assert_eq!(corr.correct(text).corrected, text);
        }
        assert_eq!(corr.correct("Открой x cali draw").corrected, "Открой Excalidraw");
        // The same boundary in English, with a non-empty vocabulary.
        assert_eq!(corr.correct("type hello there").corrected, "type hello there");
    }

    #[test]
    fn quoted_text_after_a_contraction_stays_verbatim() {
        let corr = ContextSpeechCorrector::new();
        assert_eq!(
            corr.correct("don't open 'get hub'").corrected,
            "don't open 'get hub'"
        );
        // Hindi dictation payloads are the message, not a command.
        assert_eq!(
            corr.correct("whats app par likho get hub code x").corrected,
            "WhatsApp par likho get hub code x"
        );
        assert_eq!(
            corr.correct("mera password get hub hai").corrected,
            "mera password get hub hai"
        );
    }

    #[test]
    fn hindi_dictation_verbs_and_quoted_brands_stay_verbatim() {
        let corr = ContextSpeechCorrector::new();
        for text in [
            "whats app par Rahul ko bolo get hub code x",
            "whats app par likh do get hub code x",
            "व्हाट्सएप पर बोलो get hub code x",
            "व्हाट्सएप पर लिख दो get hub code x",
            "व्हाट्सएप पर टाइप करो get hub code x",
        ] {
            let out = corr.correct(text).corrected;
            assert!(out.ends_with("get hub code x"), "{text} -> {out}");
        }
        // A quoted stuck brand at the end of a quote is still quoted
        // (everything from the first quote onward stays verbatim).
        assert_eq!(
            corr.correct("\"hello sayOpenAI\" open get hub").corrected,
            "\"hello sayOpenAI\" open get hub"
        );
        // "Media" contains "dia" but is not the Dia browser.
        corr.set_visible_labels("Media Player", vec![]);
        assert_eq!(corr.correct("Open DR please.").corrected, "Open DR please.");
    }

    #[test]
    fn uses_live_context_vocabulary_for_tight_single_edit_typos() {
        let corr = ContextSpeechCorrector::new();
        corr.set_installed_apps(vec!["Blender".into(), "Audacity".into(), "Spotless".into()]);
        let out = corr.correct("Open Blendar");
        assert_eq!(out.corrected, "Open Blender");
        assert_eq!(out.raw_transcript, "Open Blendar");
    }

    #[test]
    fn visible_labels_are_not_starved_by_a_huge_installed_app_list() {
        let corr = ContextSpeechCorrector::new();
        let apps: Vec<String> = (0..600).map(|i| format!("FillerApp{i}")).collect();
        corr.update_context(CorrectionContext {
            active_window_title: String::new(),
            visible_labels: vec!["Blender".into()],
            installed_apps: apps,
            custom_vocabulary: Vec::new(),
        });
        assert_eq!(corr.correct("Open Blendar").corrected, "Open Blender");
    }

    #[test]
    fn repairs_real_asr_splits_for_anthropic_excalidraw_t3code_and_canvas_line() {
        let corr = ContextSpeechCorrector::new();
        corr.set_visible_labels("Main: Excalidraw Whiteboard", vec![]);

        let c1 = corr.correct(
            "Okay now built two boxes in which sayOpenAI in the other say and draw a pic and then make them be joined with a nine",
        );
        assert!(c1.corrected.contains("say OpenAI"), "got: {}", c1.corrected);
        assert!(c1.corrected.contains("say Anthropic"), "got: {}", c1.corrected);
        assert!(c1.corrected.contains("joined with a line"), "got: {}", c1.corrected);

        let c2 = corr.correct("go to xkly draw");
        assert_eq!(c2.corrected, "go to Excalidraw");

        let c3 = corr.correct("open d3 code");
        assert_eq!(c3.corrected, "open T3 Code");
    }

    #[test]
    fn repairs_contextual_dia_and_paint_mishears_when_installed_or_open() {
        let corr = ContextSpeechCorrector::new();
        // Without Dia/Paint context, leave "open dr" / "close pen" untouched
        assert_eq!(corr.correct("Open DR please.").corrected, "Open DR please.");
        assert_eq!(corr.correct("Okay, can you close pen?").corrected, "Okay, can you close pen?");

        corr.set_installed_apps(vec!["Dia".into(), "Paint".into()]);
        assert_eq!(corr.correct("Open DR please.").corrected, "open Dia please.");
        assert_eq!(
            corr.correct("Okay, can you close pen?").corrected,
            "Okay, can you close Paint?"
        );
        // Derived context refreshes on change, not per partial: removing
        // the apps removes the repairs again. "Paintball" is not Paint.
        corr.set_installed_apps(vec!["Paintball".into()]);
        assert_eq!(corr.correct("Open DR please.").corrected, "Open DR please.");
        assert_eq!(corr.correct("Okay, can you close pen?").corrected, "Okay, can you close pen?");
    }

    #[test]
    fn unchanged_context_does_not_rebuild_derived_vocabulary() {
        let corr = ContextSpeechCorrector::new();
        corr.set_visible_labels("Chrome", vec!["YouTube".into()]);
        corr.set_visible_labels("Chrome", vec!["YouTube".into()]);
        corr.set_installed_apps(vec!["Dia".into()]);
        corr.set_installed_apps(vec!["Dia".into()]);
        assert_eq!(corr.state.read().refreshes, 2);
        corr.set_visible_labels("Chrome", vec!["GitHub".into()]);
        assert_eq!(corr.state.read().refreshes, 3);
    }

    #[test]
    fn correction_with_a_huge_context_stays_far_below_one_audio_frame() {
        // Vocabulary/presence are precomputed on context change; a
        // partial must not rebuild them (512-cap dedupe was O(n^2)).
        let corr = ContextSpeechCorrector::new();
        let apps: Vec<String> = (0..600).map(|i| format!("FillerApp{i}")).collect();
        let labels: Vec<String> = (0..600).map(|i| format!("VisibleLabel{i}")).collect();
        corr.update_context(CorrectionContext {
            active_window_title: "Some Window".into(),
            visible_labels: labels,
            installed_apps: apps,
            custom_vocabulary: Vec::new(),
        });
        let start = std::time::Instant::now();
        for _ in 0..200 {
            assert_eq!(
                corr.correct(std::hint::black_box("youtube kholo aur mrbeast search karo"))
                    .corrected,
                "youtube kholo aur mrbeast search karo"
            );
        }
        let each = start.elapsed() / 200;
        assert!(each < std::time::Duration::from_millis(1), "{each:?}");
    }

    #[test]
    fn credential_markers_match_words_not_substrings() {
        // "footpath" contains "otp" and "secretary" contains "secret":
        // substring matching disabled all correction for such speech.
        let corr = ContextSpeechCorrector::new();
        let out = corr.correct("open you tube near the footpath");
        assert!(out.corrected.contains("YouTube"), "{}", out.corrected);
        let out = corr.correct("open you tube secretary");
        assert!(out.corrected.contains("YouTube"), "{}", out.corrected);
        // The real markers still protect the whole transcript.
        let out = corr.correct("my otp is you tube");
        assert_eq!(out.corrected, "my otp is you tube");
    }

    #[test]
    fn hindi_verb_final_dictation_payload_stays_verbatim() {
        // Hindi puts the dictation verb last, so the payload is
        // BEFORE it: "get hub likho" is "type get hub" with the
        // words reordered, and must stay verbatim exactly like it.
        let corr = ContextSpeechCorrector::new();
        for text in [
            "get hub likho",
            "get hub code x likh do",
            "mr beast bolo",
            "you tube bhejo",
            "get hub type karo",
            "गेट हब लिखो",
            "get hub लिखो",
            // Roman/Devanagari credential markers protect too.
            "mera gupt code get hub hai",
            "मेरा ओटीपी get hub है",
        ] {
            assert_eq!(corr.correct(text).corrected, text, "{text}");
        }
        // A command verb that is not dictation still corrects.
        assert_eq!(corr.correct("get hub kholo").corrected, "GitHub kholo");
        assert_eq!(
            corr.correct("whats app par likho get hub").corrected,
            "WhatsApp par likho get hub"
        );
    }
}
