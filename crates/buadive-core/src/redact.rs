//! Secret redaction for every surface that persists or displays text the
//! user/model produced: run traces, the session log, and live-status
//! captions. One root implementation so a credential echoed in a goal, a
//! tool argument, or a summary cannot survive in one sink after being
//! scrubbed from another.
//!
//! What is scrubbed (the shapes credentials actually travel in):
//! - `key=value` / `key: value` assignments for credential-named keys
//!   (password, token, secret, api_key, authorization, cookie, ...),
//!   including URL query parameters of those names;
//! - URL userinfo (`https://user:pass@host/`);
//! - `Bearer <token>`;
//! - known provider key prefixes (nvapi-, sk-, ghp_, AKIA, AIza, ...)
//!   followed by a key-shaped run.
//!
//! Matching runs on a decoded view of the text (percent-escapes, JSON
//! string escapes, fullwidth forms, format/combining characters and
//! common look-alike letters folded away) with spans mapped back to
//! the original bytes, so an encoded or nested-escaped secret is
//! scrubbed in its original spelling without rewriting the prose
//! around it.
//!
//! Ordinary prose, model names, hosts and non-sensitive query parameters
//! (`?v=...`) pass through untouched: recall surfaces stay useful.

const REDACTED: &str = "[redacted]";

/// Credential-named assignment keys (matched case-insensitively, word
/// boundary before, optional quotes/spaces around the separator).
const ASSIGNMENT_KEYS: &[&str] = &[
    "password",
    "passphrase",
    "passwd",
    "pwd",
    "access_token",
    "access-token",
    "accesstoken",
    "refresh_token",
    "refresh-token",
    "refreshtoken",
    "id_token",
    "id-token",
    "idtoken",
    "auth_token",
    "auth-token",
    "authtoken",
    "session_token",
    "session-token",
    "sessiontoken",
    "session_id",
    "session-id",
    "sessionid",
    "client_secret",
    "client-secret",
    "clientsecret",
    "private_key",
    "private-key",
    "privatekey",
    "api_key",
    "api-key",
    "apikey",
    "secret_key",
    "secret-key",
    "secretkey",
    "access_key",
    "access-key",
    "accesskey",
    "signing_key",
    "signing-key",
    "signingkey",
    "encryption_key",
    "encryption-key",
    "encryptionkey",
    "authorization",
    "cookie",
    "credentials",
    "credential",
    "secret",
    "token",
];

/// Placeholders for escaped quotes/backslash in the decoded view:
/// an escaped quote inside a JSON string is value content, not a
/// delimiter, while the escaped quotes delimiting a nested JSON
/// string still delimit. Single control bytes keep the byte-wise
/// scan below exact; they do not occur in real trace text.
const ESCAPED_DQUOTE: u8 = 1;
const ESCAPED_SQUOTE: u8 = 2;

fn is_quote_byte(b: u8) -> bool {
    matches!(b, b'"' | b'\'' | ESCAPED_DQUOTE | ESCAPED_SQUOTE)
}

/// Known credential prefixes; the key-shaped run after the prefix is
/// scrubbed with it. A minimum run length keeps ordinary words that
/// merely start alike ("sk-8" a model nickname) intact.
const KEY_PREFIXES: &[&str] = &[
    "nvapi-",
    "sk-ant-",
    "sk-proj-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "rk_test_",
    "whsec_",
    "sk-",
    "github_pat_",
    "ghp_",
    "gho_",
    "ghu_",
    "ghs_",
    "ghr_",
    "glpat-",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "akia",
    "aiza",
    "hf_",
];

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+' | b'/' | b'=')
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// End of the value starting at `start` in `text`: a quoted value runs
/// to its closing quote, a bare value to whitespace or a structural
/// delimiter. `to_line_end` (cookies, authorization) keeps the rest
/// of the header inside the redaction: `Authorization: Basic <cred>`
/// carries the credential after the scheme word, and a cookie header
/// is `;`-separated pairs — stopping at the first space/`;` scrubbed
/// the label and leaked the secret.
fn value_end(text: &str, start: usize, to_line_end: bool) -> usize {
    let bytes = text.as_bytes();
    if start >= bytes.len() {
        return start;
    }
    if is_quote_byte(bytes[start]) {
        let quote = bytes[start];
        let mut i = start + 1;
        while i < bytes.len() && bytes[i] != quote && bytes[i] != b'\n' {
            i += 1;
        }
        return i;
    }
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' || b == b'\r' {
            break;
        }
        if to_line_end {
            if is_quote_byte(b) || matches!(b, b'&' | b',' | b'}' | b']' | b')' | b'<' | b'>') {
                break;
            }
        } else if b.is_ascii_whitespace()
            || is_quote_byte(b)
            || matches!(b, b',' | b';' | b'}' | b']' | b')' | b'<' | b'>' | b'&')
        {
            break;
        }
        i += 1;
    }
    // A header value captured to line end must not swallow trailing
    // prose punctuation into the span boundary check below.
    while i > start && matches!(bytes[i - 1], b' ' | b'\t' | b';') {
        i -= 1;
    }
    i
}

/// One decoded character and where it came from:
/// (decoded_start, decoded_end, original_start, original_end).
type SpanMap = Vec<(usize, usize, usize, usize)>;

/// The decoded view matching runs on, plus the map back to original
/// byte spans. Folds the encodings secrets actually travel in —
/// percent-escapes of structural/letter bytes, JSON string escapes
/// (only when the text carries JSON-escape markers, so a Windows
/// path's backslashes stay literal), fullwidth forms, zero-width /
/// bidi / combining format characters, and common Cyrillic/Greek
/// look-alike letters inside key names. Percent-escapes of bytes
/// that would split a value (`%20`, `%26`, ...) are NOT decoded:
/// the encoded form is one value token and must redact whole.
fn decoded_view(text: &str) -> (String, SpanMap) {
    fn confusable(ch: char) -> Option<char> {
        Some(match ch {
            '\u{0430}' | '\u{03b1}' => 'a',
            '\u{0435}' | '\u{03b5}' => 'e',
            '\u{043e}' | '\u{03bf}' => 'o',
            '\u{0440}' | '\u{03c1}' => 'p',
            '\u{0441}' => 'c',
            '\u{0445}' | '\u{03c7}' => 'x',
            '\u{0443}' => 'y',
            '\u{043a}' | '\u{03ba}' => 'k',
            '\u{043c}' => 'm',
            '\u{043d}' => 'h',
            '\u{0442}' | '\u{03c4}' => 't',
            '\u{0432}' => 'b',
            '\u{0456}' | '\u{03b9}' => 'i',
            '\u{0458}' => 'j',
            '\u{0455}' => 's',
            '\u{04bb}' => 'h',
            '\u{03bd}' => 'v',
            '\u{0410}' => 'A',
            '\u{0412}' => 'B',
            '\u{0415}' => 'E',
            '\u{041a}' => 'K',
            '\u{041c}' => 'M',
            '\u{041d}' => 'H',
            '\u{041e}' => 'O',
            '\u{0420}' => 'P',
            '\u{0421}' => 'C',
            '\u{0422}' => 'T',
            '\u{0425}' => 'X',
            _ => return None,
        })
    }
    let json_escaped = text.contains("\\\"") || text.contains("\\u");
    let bytes = text.as_bytes();
    // No input-length preallocation: the span map is 32 bytes per
    // entry, so `with_capacity(text.len())` reserved ~32x the input
    // up front for a huge trace blob. A small seed plus amortized
    // growth keeps peak proportional to what is actually mapped.
    let mut out = String::with_capacity(text.len().min(8192));
    let mut map: SpanMap = Vec::with_capacity(text.len().min(8192));
    let push = |out: &mut String, map: &mut SpanMap, ch: char, orig: (usize, usize)| {
        let start = out.len();
        out.push(ch);
        map.push((start, out.len(), orig.0, orig.1));
    };
    let mut i = 0;
    while i < bytes.len() {
        let ch = text[i..].chars().next().unwrap();
        let rest = &text[i..];
        // Percent-escape of a letter/structural byte.
        if ch == '%' && i + 2 < bytes.len() {
            let hex = |b: u8| (b as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                let byte = (hi * 16 + lo) as u8;
                if byte.is_ascii_alphanumeric()
                    || matches!(byte, b'=' | b':' | b'_' | b'-' | b'.' | b'"' | b'\'' | b'/' | b'\\' | b'@')
                {
                    push(&mut out, &mut map, byte as char, (i, i + 3));
                    i += 3;
                    continue;
                }
            }
        }
        // JSON string escapes.
        if json_escaped && ch == '\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            let simple = match next {
                b'"' => Some(ESCAPED_DQUOTE as char),
                b'\'' => Some(ESCAPED_SQUOTE as char),
                b'\\' => Some('\\'),
                b'/' => Some('/'),
                b'n' => Some('\n'),
                b't' => Some('\t'),
                b'r' => Some('\r'),
                _ => None,
            };
            if let Some(decoded) = simple {
                push(&mut out, &mut map, decoded, (i, i + 2));
                i += 2;
                continue;
            }
            if next == b'u' && i + 5 < bytes.len() {
                let hex4 = |at: usize| -> Option<u32> {
                    text.get(at..at + 4)
                        .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
                        .and_then(|h| u32::from_str_radix(h, 16).ok())
                };
                if let Some(mut code) = hex4(i + 2) {
                    let mut consumed = 6;
                    // Surrogate pair.
                    if (0xD800..0xDC00).contains(&code)
                        && rest[6..].starts_with("\\u")
                        && let Some(low) = hex4(i + 8)
                        && (0xDC00..0xE000).contains(&low)
                    {
                        code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                        consumed = 12;
                    }
                    if let Some(decoded) = char::from_u32(code) {
                        let decoded = match decoded {
                            '"' => ESCAPED_DQUOTE as char,
                            '\'' => ESCAPED_SQUOTE as char,
                            other => confusable(other).unwrap_or(other),
                        };
                        if !is_format_char(decoded) {
                            push(&mut out, &mut map, decoded, (i, i + consumed));
                        }
                        i += consumed;
                        continue;
                    }
                }
            }
        }
        if is_format_char(ch) {
            i += ch.len_utf8();
            continue;
        }
        let folded = match ch {
            '\u{ff01}'..='\u{ff5e}' => {
                char::from_u32(ch as u32 - 0xfee0).unwrap_or(ch)
            }
            '\u{3000}' => ' ',
            other => confusable(other).unwrap_or(other),
        };
        push(&mut out, &mut map, folded, (i, i + ch.len_utf8()));
        i += ch.len_utf8();
    }
    (out, map)
}

/// Format characters that carry no word boundary and are used to
/// split key names past a substring scan: zero-width/bidi marks,
/// soft hyphen, word joiner, BOM, and combining diacriticals.
fn is_format_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{00ad}'
            | '\u{0300}'..='\u{036f}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200d}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// Map a decoded-view span back to original bytes. Removed format
/// characters between mapped characters fall inside the span.
fn original_span(map: &SpanMap, start: usize, end: usize) -> (usize, usize) {
    // Entries are pushed in decoded order with contiguous decoded
    // spans, so both lookups binary-search instead of scanning the
    // whole map per redaction span (quadratic on a huge blob with
    // many secrets: spans x chars).
    let orig_start = map
        .get(map.partition_point(|(ds, _, _, _)| *ds <= start).saturating_sub(1))
        .filter(|(ds, de, _, _)| start >= *ds && start < *de)
        .map_or(start, |(_, _, os, _)| *os);
    let orig_end = map
        .get(map.partition_point(|(ds, _, _, _)| *ds < end).saturating_sub(1))
        .filter(|(ds, de, _, _)| end > *ds && end <= *de)
        .map_or(end, |(_, _, _, oe)| *oe);
    (orig_start, orig_end)
}

/// Single-pass trigger gate: does the (decoded) text carry any
/// secret shape at all? One scan with first-byte dispatch, instead
/// of a `contains` pass per assignment key / key prefix (~67 full
/// scans of a huge blob, plus a lowercased copy) before the real
/// matcher even starts. Needles mirror `ASSIGNMENT_KEYS`,
/// `KEY_PREFIXES`, `bearer` and `://`; the unit test iterates those
/// constants against this gate so the two cannot drift apart.
fn has_redact_trigger(bytes: &[u8]) -> bool {
    fn candidates(first: u8) -> &'static [&'static str] {
        match first {
            b':' => &["://"],
            b'/' => &["//"],
            b'-' => &["-----begin"],
            b'a' => &[
                "access_token", "access-token", "accesstoken",
                "auth_token", "auth-token", "authtoken",
                "api_key", "api-key", "apikey",
                "access_key", "access-key", "accesskey",
                "authorization", "akia", "aiza",
            ],
            b'b' => &["bearer"],
            b'c' => &[
                "client_secret", "client-secret", "clientsecret",
                "cookie", "credentials", "credential",
            ],
            b'e' => &["encryption_key", "encryption-key", "encryptionkey"],
            b'g' => &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "glpat-"],
            b'h' => &["hf_"],
            b'i' => &["id_token", "id-token", "idtoken"],
            b'n' => &["nvapi-"],
            b'p' => &[
                "password", "passphrase", "passwd", "pwd",
                "private_key", "private-key", "privatekey", "private key",
            ],
            b'r' => &["refresh_token", "refresh-token", "refreshtoken", "rk_live_", "rk_test_"],
            b's' => &[
                "session_token", "session-token", "sessiontoken",
                "session_id", "session-id", "sessionid",
                "secret_key", "secret-key", "secretkey",
                "signing_key", "signing-key", "signingkey",
                "secret", "sk-ant-", "sk-proj-", "sk_live_", "sk_test_", "sk-",
            ],
            b't' => &["token"],
            b'w' => &["whsec_"],
            b'x' => &["xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-"],
            _ => &[],
        }
    }
    bytes.iter().enumerate().any(|(i, b)| {
        candidates(b.to_ascii_lowercase()).iter().any(|needle| {
            bytes.len() - i >= needle.len()
                && bytes[i..i + needle.len()].eq_ignore_ascii_case(needle.as_bytes())
        })
    })
}

/// Spaces/tabs plus at most one line break: the whitespace an
/// assignment separator may carry in pretty-printed JSON/YAML.
/// One break only — a blank line means the label had no value and
/// the next paragraph is prose, not a credential.
fn skip_assignment_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'\r' {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'\n' {
        i += 1;
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
    }
    i
}

/// Redact credential shapes from free text. Returns the input unchanged
/// (no allocation beyond the result) when nothing matches.
pub fn redact_secrets(text: &str) -> String {
    // Matching runs on the decoded view when the text carries an
    // encoding marker; plain text scans as itself. Spans found in
    // the view map back to original bytes before applying.
    // One pass decides whether a decoded view is needed at all.
    let needs_decoded = text.chars().any(|ch| {
        matches!(ch, '\\' | '%')
            || is_format_char(ch)
            || matches!(ch, '\u{0370}'..='\u{03ff}' | '\u{0400}'..='\u{04ff}' | '\u{3000}' | '\u{ff01}'..='\u{ff5e}')
    });
    // Plain text scans borrowed: copying a huge blob just to look
    // for a trigger (then copying it again lowercased) was the
    // common-case cost. The lowercased copy is only built once the
    // single-pass trigger says the full matcher will run.
    let (scan, span_map): (std::borrow::Cow<'_, str>, Option<SpanMap>) = if needs_decoded {
        let (scan, map) = decoded_view(text);
        (std::borrow::Cow::Owned(scan), Some(map))
    } else {
        (std::borrow::Cow::Borrowed(text), None)
    };
    if !has_redact_trigger(scan.as_bytes()) {
        return text.to_string();
    }
    let lower = scan.to_ascii_lowercase();
    let bytes = scan.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();

    // URL userinfo: scheme://userinfo@host — scrub the whole
    // userinfo. A protocol-relative //userinfo@host carries the
    // same credential; it counts only where an authority can start
    // (after whitespace/quote/'='/':' etc.), never mid-path, where
    // a //segment@ is path text, not an authority.
    let mut search = 0;
    while let Some(rel) = lower[search..].find("//") {
        let slashes = search + rel;
        let authority_start = slashes + 2;
        let starts_authority = slashes == 0
            || matches!(
                bytes[slashes - 1],
                b':' | b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'(' | b'<' | b'='
                    | b'[' | b'{' | b'`'
            );
        if !starts_authority {
            search = authority_start;
            continue;
        }
        let authority_end = lower[authority_start..]
            .find(['/', '?', '#', ' ', '\t', '\n', '"', '\'', '<', '>'])
            .map_or(lower.len(), |i| authority_start + i);
        if let Some(at) = lower[authority_start..authority_end].rfind('@') {
            if at > 0 {
                spans.push((authority_start, authority_start + at));
            }
        }
        search = authority_end.max(authority_start);
        if search >= lower.len() {
            break;
        }
    }

    // PEM private-key blocks: the base64 body IS the credential,
    // and no assignment label names it ("PRIVATE KEY" with a space
    // matched no assignment key). Span the whole block; a truncated
    // block spans its contiguous base64 lines.
    let mut search = 0;
    while let Some(rel) = lower[search..].find("-----begin ") {
        let start = search + rel;
        let line_end = lower[start..]
            .find('\n')
            .map_or(lower.len(), |i| start + i);
        if !lower[start..line_end].contains("private key") {
            search = line_end.max(start + 1);
            continue;
        }
        let end = match lower[line_end..].find("-----end ") {
            Some(end_rel) => {
                let end_start = line_end + end_rel;
                let end_line = lower[end_start..]
                    .find('\n')
                    .map_or(lower.len(), |i| end_start + i);
                // Any END line closes the block: a mismatched
                // label does not make the body between safe.
                end_line
            }
            None => {
                // Truncated: consume contiguous base64-looking lines.
                // Walk split_inclusive chunks so CRLF terminators
                // count their real bytes: `lines()` strips the
                // `\r`, and advancing `1 + line.len()` per line
                // under-counted the span by one byte per CRLF line,
                // leaking the body's final bytes past the span.
                let mut end = line_end;
                // First body line starts just past the header's
                // newline (the skipped first chunk).
                let mut cursor = line_end + 1;
                for chunk in lower[line_end..].split_inclusive('\n').skip(1) {
                    let content = chunk.trim_end_matches(['\r', '\n']);
                    let t = content.trim();
                    if t.len() >= 8
                        && t.bytes().all(|b| b.is_ascii_alphanumeric()
                            || matches!(b, b'+' | b'/' | b'='))
                    {
                        end = cursor + content.len();
                        cursor += chunk.len();
                    } else {
                        break;
                    }
                }
                end
            }
        };
        spans.push((start, end.max(line_end)));
        search = end.max(line_end).max(start + 1);
        if search >= lower.len() {
            break;
        }
    }

    // Bearer tokens.
    let mut search = 0;
    while let Some(rel) = lower[search..].find("bearer") {
        let word_start = search + rel;
        let mut start = word_start + "bearer".len();
        // Whole word, then a whitespace run (space or tab): a glued
        // "bearerx" or prose "bearer of" carries no credential here.
        if (word_start > 0 && is_word_byte(bytes[word_start - 1]))
            || start >= bytes.len()
            || !matches!(bytes[start], b' ' | b'\t')
        {
            search = word_start + "bearer".len();
            continue;
        }
        while start < bytes.len() && matches!(bytes[start], b' ' | b'\t') {
            start += 1;
        }
        let mut end = start;
        while end < bytes.len() && is_key_char(bytes[end]) {
            end += 1;
        }
        if end - start >= 4 {
            spans.push((start, end));
        }
        search = end.max(word_start + 7);
        if search >= lower.len() {
            break;
        }
    }

    // Credential assignments, including URL query parameters.
    for key in ASSIGNMENT_KEYS {
        let mut search = 0;
        while let Some(rel) = lower[search..].find(key) {
            let key_start = search + rel;
            let after_key = key_start + key.len();
            search = after_key;
            // Boundary before: a letter/digit glued to the name is
            // another word ("xtoken"), but `_`/`-` make a compound
            // credential name (my_token, db_password,
            // aws_secret_access_key) — treating `_` as a word byte
            // leaked every compound spelling. The separator must
            // still follow the name itself, so token_count and
            // password_hint stay readable.
            if key_start > 0 && bytes[key_start - 1].is_ascii_alphanumeric() {
                continue;
            }
            // Optional closing quote, spaces (pretty-printed JSON
            // may break the line here), then `=` or `:`.
            let mut i = after_key;
            if i < bytes.len() && is_quote_byte(bytes[i]) {
                i += 1;
            }
            i = skip_assignment_ws(bytes, i);
            if i >= bytes.len() || !matches!(bytes[i], b'=' | b':') {
                continue;
            }
            // `:=` and `=>` are the same assignment in other syntaxes.
            if i + 1 < bytes.len()
                && ((bytes[i] == b':' && bytes[i + 1] == b'=')
                    || (bytes[i] == b'=' && bytes[i + 1] == b'>'))
            {
                i += 1;
            }
            i += 1;
            // Pretty JSON / YAML put the value on the next line
            // after the separator; stopping at the newline read as
            // an empty value and leaked it whole.
            i = skip_assignment_ws(bytes, i);
            if i >= bytes.len() {
                continue;
            }
            // A quoted value redacts inside its quotes; keep the quotes.
            let quoted = is_quote_byte(bytes[i]);
            let value_start = if quoted { i + 1 } else { i };
            let end = value_end(&scan, i, matches!(*key, "cookie" | "authorization"));
            let value_end = if quoted { end } else { end };
            if value_end > value_start {
                // `Authorization: Bearer x` — the bearer pass already
                // covers the token; redacting the word Bearer too is
                // harmless but keep the span minimal and readable.
                let value = &lower[value_start..value_end];
                if value != "bearer" {
                    spans.push((value_start, value_end));
                }
            }
            search = end.max(after_key);
            if search >= lower.len() {
                break;
            }
        }
    }

    // Known key prefixes with a key-shaped run after them.
    for prefix in KEY_PREFIXES {
        let mut search = 0;
        while let Some(rel) = lower[search..].find(prefix) {
            let start = search + rel;
            let mut end = start + prefix.len();
            while end < bytes.len() && is_key_char(bytes[end]) {
                end += 1;
            }
            // AKIA/AIza are uppercase shapes in the wild; the lowercase
            // scan would also catch prose like "aiza..." — require the
            // original to carry the canonical case for those two.
            let canonical = match *prefix {
                "akia" => scan[start..].starts_with("AKIA"),
                "aiza" => scan[start..].starts_with("AIza"),
                _ => true,
            };
            if canonical && end - (start + prefix.len()) >= 8 {
                spans.push((start, end));
            }
            search = end.max(start + prefix.len());
            if search >= lower.len() {
                break;
            }
        }
    }

    if spans.is_empty() {
        return text.to_string();
    }
    if let Some(map) = &span_map {
        spans = spans
            .into_iter()
            .map(|(start, end)| original_span(map, start, end))
            .collect();
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len().min(8192));
    let mut cursor = 0;
    for (start, end) in spans {
        if end <= cursor {
            continue;
        }
        let start = start.max(cursor);
        out.push_str(&text[cursor..start]);
        out.push_str(REDACTED);
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Tool-argument keys whose values are typed/clipboard payloads or
/// credentials: the trace/caption keeps the shape, never the payload.
const PAYLOAD_KEYS: &[&str] = &[
    "text",
    "content",
    "message",
    "clipboard",
    "input",
    "typed",
    "password",
    "passphrase",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "access_token",
    "refresh_token",
    "id_token",
    "auth_token",
    "session_token",
    "session_id",
    "client_secret",
    "private_key",
    "secret_key",
    "access_key",
    "signing_key",
    "encryption_key",
    "authorization",
    "cookie",
    "credential",
    "credentials",
    "data",
    "base64",
    "image",
    "screenshot",
];

/// `accessToken` / `APIKey` / `client-secret` all name the same field
/// as `access_token` / `api_key` / `client_secret`: fold camelCase
/// humps and separators before comparing, or the camelCase spelling
/// walks its bare secret value straight past the payload list.
fn normalized_key(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    let mut out = String::with_capacity(key.len() + 4);
    for (i, ch) in chars.iter().enumerate() {
        if matches!(ch, '-' | ' ' | '.') {
            out.push('_');
            continue;
        }
        if ch.is_ascii_uppercase() && i > 0 {
            let prev = chars[i - 1];
            let next_lower = chars.get(i + 1).is_some_and(|n| n.is_ascii_lowercase());
            if prev.is_ascii_lowercase() || prev.is_ascii_digit() || (prev.is_ascii_uppercase() && next_lower) {
                out.push('_');
            }
        }
        out.extend(ch.to_lowercase());
    }
    out
}

fn is_payload_key(key: &str) -> bool {
    let normalized = normalized_key(key);
    PAYLOAD_KEYS.contains(&normalized.as_str())
        || ["_token", "_secret", "_password", "_passphrase"]
            .iter()
            .any(|suffix| normalized.ends_with(suffix))
}

/// Redact a tool-arguments value for traces/status: payload and
/// credential fields keep only their length (a non-string payload —
/// an array of password fragments, a numeric token — is redacted
/// whole, never walked into), every other string goes through
/// [`redact_secrets`] (URL userinfo/query secrets included), and
/// object keys themselves are scrubbed (a key can BE the credential).
/// Structure, numbers and booleans outside payload fields are kept.
pub fn redact_tool_args(args: &serde_json::Value) -> serde_json::Value {
    fn walk(value: &serde_json::Value, depth: usize) -> serde_json::Value {
        if depth > 8 {
            return serde_json::Value::String(REDACTED.to_string());
        }
        match value {
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.iter()
                    .map(|(key, value)| {
                        let redacted = if is_payload_key(key) {
                            match value {
                                serde_json::Value::String(s) => serde_json::Value::String(
                                    format!("[redacted {} chars]", s.chars().count()),
                                ),
                                _ => serde_json::Value::String(REDACTED.to_string()),
                            }
                        } else {
                            walk(value, depth + 1)
                        };
                        (redact_secrets(key), redacted)
                    })
                    .collect(),
            ),
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.iter().map(|v| walk(v, depth + 1)).collect())
            }
            serde_json::Value::String(s) => serde_json::Value::String(redact_secrets(s)),
            other => other.clone(),
        }
    }
    walk(args, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assignments_urls_bearer_and_key_prefixes_are_scrubbed() {
        for (raw, secret) in [
            ("open https://user:hunter2pw@example.com/x?token=abc123secret&v=keep", "hunter2pw"),
            ("open https://user:hunter2pw@example.com/x?token=abc123secret&v=keep", "abc123secret"),
            ("my password is password=hunter2pw ok", "hunter2pw"),
            ("api_key: \"sk-live-1234567890\"", "sk-live-1234567890"),
            ("Authorization: Bearer abcdef123456", "abcdef123456"),
            ("use nvapi-XXXXXXXX12345678 please", "nvapi-XXXXXXXX12345678"),
            ("key ghp_XXXXXXXX12345678 end", "ghp_XXXXXXXX12345678"),
            ("aws AKIAIOSFODNN7EXAMPLE here", "AKIAIOSFODNN7EXAMPLE"),
            ("cookie: session=abc123; theme=dark", "abc123"),
            ("{\"token\":\"abc123secret\"}", "abc123secret"),
        ] {
            let clean = redact_secrets(raw);
            assert!(!clean.contains(secret), "{raw} -> {clean}");
            assert!(clean.contains(REDACTED), "{raw} -> {clean}");
        }
        // Non-sensitive recall signal survives.
        let clean = redact_secrets("open https://youtube.com/watch?v=abc123&list=PL9");
        assert_eq!(clean, "open https://youtube.com/watch?v=abc123&list=PL9");
        assert_eq!(redact_secrets("open notepad and type hello"), "open notepad and type hello");
        // Word-boundary: prose about tokenizers is not a credential.
        assert_eq!(redact_secrets("the tokenizer: fast"), "the tokenizer: fast");
    }

    #[test]
    fn encoded_nested_and_unicode_secrets_are_scrubbed() {
        // Round-3 adversarial re-audit: a secret does not stop being a
        // secret because it travelled encoded, nested-escaped, or with
        // look-alike/format characters inside the key name. Each raw
        // form below leaked verbatim before the decoded-view scan.
        for (raw, secret) in [
            // Nested JSON inside a JSON string (escaped quotes).
            (r#"{"note":"{\"token\":\"nested-secret-1\"}"}"#, "nested-secret-1"),
            // Percent-encoded assignment and key.
            ("open https://x.example/cb?api%5Fkey=pct-secret-2&v=keep", "pct-secret-2"),
            ("api_key%3Dpct-secret-3", "pct-secret-3"),
            // JSON \u escape inside the key name.
            (r#"{"api\u005fkey":"uni-secret-4"}"#, "uni-secret-4"),
            // Zero-width + combining mark inside the key name.
            ("pass\u{200b}word=zw-secret-5", "zw-secret-5"),
            ("passwo\u{0301}rd=comb-secret-6", "comb-secret-6"),
            // Fullwidth key/separator (IME output).
            ("ｐａｓｓｗｏｒｄ＝fw-secret-7", "fw-secret-7"),
            // Cyrillic look-alike inside the key name.
            ("t\u{043e}ken=cyr-secret-8", "cyr-secret-8"),
            // Auth schemes other than Bearer: the credential is the
            // word AFTER the scheme, not the scheme itself.
            ("Authorization: Basic dXNlcjpwYXNzLXNlY3JldA==", "dXNlcjpwYXNzLXNlY3JldA=="),
            ("Authorization: Token tok-secret-9", "tok-secret-9"),
            // Bearer separated by a tab.
            ("Authorization: Bearer\tbearer-secret-10", "bearer-secret-10"),
            // camelCase / hyphenated credential names.
            ("accessToken=camel-secret-11", "camel-secret-11"),
            ("client-secret: hyphen-secret-12", "hyphen-secret-12"),
            ("private-key: pk-secret-13", "pk-secret-13"),
            // Escaped quote inside a quoted password value.
            (r#"{"password":"a\"tail-secret-14"}"#, "tail-secret-14"),
        ] {
            let clean = redact_secrets(raw);
            assert!(!clean.contains(secret), "{raw} -> {clean}");
            assert!(clean.contains(REDACTED), "{raw} -> {clean}");
        }
        // The non-sensitive neighbour of an encoded secret survives.
        let clean = redact_secrets("open https://x.example/cb?api%5Fkey=pct-secret-2&v=keep");
        assert!(clean.contains("v=keep"), "{clean}");
    }

    #[test]
    fn tool_args_camel_case_and_non_string_payloads_are_scrubbed() {
        let args = serde_json::json!({
            "accessToken": "camel-arg-secret",
            "clientSecret": "client-arg-secret",
            "password": ["array-arg-secret"],
            "token": 987654321,
            "nested": {"refreshToken": "refresh-arg-secret"},
            "nvapi-EXAMPLE0000000": "key-name-secret",
            "label": "Login"
        });
        let rendered = redact_tool_args(&args).to_string();
        for secret in [
            "camel-arg-secret",
            "client-arg-secret",
            "array-arg-secret",
            "987654321",
            "refresh-arg-secret",
            "nvapi-EXAMPLE0000000",
        ] {
            assert!(!rendered.contains(secret), "{secret} in {rendered}");
        }
        assert!(rendered.contains("Login"), "{rendered}");
    }

    #[test]
    fn tool_args_keep_shape_never_payload() {
        let args = serde_json::json!({
            "url": "https://user:pw-secret@example.com/private?token=tok-secret&v=1",
            "text": "my private typed message",
            "x": 42,
            "nested": {"password": "hunter2pw", "name": "Login"},
            "items": [{"label": "token=abc123secret"}]
        });
        let clean = redact_tool_args(&args);
        let rendered = clean.to_string();
        for secret in ["pw-secret", "tok-secret", "private typed", "hunter2pw", "abc123secret"] {
            assert!(!rendered.contains(secret), "{secret} in {rendered}");
        }
        assert_eq!(clean["x"], 42);
        assert_eq!(clean["nested"]["name"], "Login");
        assert!(clean["text"].as_str().unwrap().contains("chars"));
        assert!(clean["url"].as_str().unwrap().contains("example.com"));
    }

    #[test]
    fn single_pass_trigger_matches_every_needle_shape() {
        // The trigger gate decides whether the full matcher runs at
        // all: a needle it misses is a secret it leaks, and a needle
        // it invents only costs time. Every assignment key, key
        // prefix, bearer and URL shape must trip it, case aside,
        // including at the very end of the input.
        for key in ASSIGNMENT_KEYS {
            assert!(has_redact_trigger(format!("x {key}=v").as_bytes()), "{key}");
            assert!(
                has_redact_trigger(format!("x {}=v", key.to_ascii_uppercase()).as_bytes()),
                "{key} uppercase"
            );
        }
        for prefix in KEY_PREFIXES {
            assert!(has_redact_trigger(format!("x {prefix}12345678").as_bytes()), "{prefix}");
        }
        assert!(has_redact_trigger(b"Authorization: Bearer abcdef"));
        assert!(has_redact_trigger(b"open https://example.com/x"));
        // Near misses and plain prose stay on the cheap path.
        for plain in [
            &b"open notepad and type hello world"[..],
            b"the tokenizer is fast and the monkey sees",
            b"a bearer of news, pass the word along",
            b"access_toke refresh_tok api_ke sk",
            b"",
            b"a",
        ] {
            // "bearer"/"token" substrings DO trip the gate (the full
            // matcher then clears them); only truly needle-free text
            // must not.
            let lower = String::from_utf8_lossy(plain).to_ascii_lowercase();
            let naive = lower.contains("//")
                || lower.contains("-----begin")
                || lower.contains("private key")
                || lower.contains("bearer")
                || ASSIGNMENT_KEYS.iter().any(|k| lower.contains(k))
                || KEY_PREFIXES.iter().any(|p| lower.contains(p));
            assert_eq!(has_redact_trigger(plain), naive, "{plain:?}");
        }
    }

    #[test]
    fn span_map_lookup_is_exact_at_boundaries() {
        // Decoded chars with original spans, including a removed
        // format char (original gap) and a 3-byte percent escape.
        let map: SpanMap = vec![
            (0, 1, 0, 1),
            (1, 2, 4, 5),   // gap: original bytes 1..4 removed
            (2, 3, 5, 8),   // percent escape
            (3, 6, 8, 11),  // multi-byte decoded char
            (6, 7, 11, 12),
        ];
        assert_eq!(original_span(&map, 0, 1), (0, 1));
        assert_eq!(original_span(&map, 0, 7), (0, 12));
        assert_eq!(original_span(&map, 1, 3), (4, 8));
        assert_eq!(original_span(&map, 2, 6), (5, 11));
        assert_eq!(original_span(&map, 6, 7), (11, 12));
        assert_eq!(original_span(&map, 3, 4), (8, 11));
    }

    #[test]
    fn huge_inputs_redact_the_tail_without_touching_the_body() {
        // A secret at the end of a huge trace/log blob: the trigger,
        // decoded view and span map must stay linear-ish and exact,
        // not quadratic in the blob or the span count.
        let filler = "lorem ipsum dolor sit amet ".repeat(40_000); // ~1MB
        let plain = format!("{filler} password=tail-secret-plain done");
        let clean = redact_secrets(&plain);
        assert!(!clean.contains("tail-secret-plain"), "tail secret leaked");
        assert!(clean.starts_with(&filler[..4096]), "body rewritten");
        assert!(clean.ends_with(" done"), "{clean:.80}");

        // Encoded secret at the tail forces the decoded view + span
        // map over the whole blob.
        let encoded = format!("{filler} api%5Fkey=tail-secret-encoded&v=keep");
        let clean = redact_secrets(&encoded);
        assert!(!clean.contains("tail-secret-encoded"), "encoded tail secret leaked");
        assert!(clean.contains("v=keep"), "neighbour lost");

        // Many secrets spread through the blob: every span maps back.
        let mut many = String::new();
        for i in 0..2_000 {
            many.push_str(&format!("step {i} token=secret-{i} ok; "));
        }
        let clean = redact_secrets(&many);
        assert!(!clean.contains("secret-1999"), "last of many leaked");
        assert!(!clean.contains("secret-0 "), "first of many leaked");
        assert!(clean.contains("step 1999"), "prose lost");

        // Needle-free huge text passes through byte-identical.
        assert_eq!(redact_secrets(&filler), filler);
    }

    #[test]
    fn compound_names_pretty_json_and_bare_authority_are_scrubbed() {
        // Wave9 round2 adversarial: the word-boundary rule treated
        // `_` as a word byte, so compound credential names
        // (my_token, db_password, aws_secret_access_key) leaked;
        // pretty-printed JSON puts the value on the next line after
        // the separator; a protocol-relative URL carries the same
        // userinfo as a schemed one; and a PEM block's base64 body
        // is the credential itself.
        for (raw, secret) in [
            ("my_token=compound-secret-1 ok", "compound-secret-1"),
            ("db_password: compound-secret-2 ok", "compound-secret-2"),
            ("aws_secret_access_key=compound-secret-3 ok", "compound-secret-3"),
            ("{\n  \"token\":\n    \"pretty-secret-4\"\n}", "pretty-secret-4"),
            ("password:\n  yaml-secret-5\nnext: line", "yaml-secret-5"),
            ("open //user:proto-secret-6@example.com/x", "proto-secret-6"),
            (
                "-----BEGIN PRIVATE KEY-----\nMIIBpem-secret-7-body\n-----END PRIVATE KEY-----",
                "pem-secret-7",
            ),
        ] {
            let clean = redact_secrets(raw);
            assert!(!clean.contains(secret), "{raw} -> {clean}");
            assert!(clean.contains(REDACTED), "{raw} -> {clean}");
        }
        // Compound non-credentials and prose stay readable: the
        // separator must still follow the credential name itself.
        assert_eq!(redact_secrets("token_count=5 and password_hint=blue"),
            "token_count=5 and password_hint=blue");
        assert_eq!(redact_secrets("the tokenizer: fast"), "the tokenizer: fast");
        assert_eq!(redact_secrets("open //cdn.example.com/lib.js"),
            "open //cdn.example.com/lib.js");
    }

    #[test]
    fn truncated_pem_with_crlf_lines_is_fully_scrubbed() {
        // Windows line endings: the truncated-block span must
        // cover every base64 line whole, or the tail of the last
        // line survives outside the span.
        // Each CRLF line the span under-counts by one byte, so a
        // multi-line body leaks its final bytes outside the span.
        let mut raw = String::from("-----BEGIN PRIVATE KEY-----\r\n");
        for _ in 0..7 {
            raw.push_str("MIIBpemcrlfsecretlineone\r\n");
        }
        raw.push_str("MIIpemcrlfsecretTAILMARK\r\n");
        let clean = redact_secrets(&raw);
        assert!(!clean.contains("pemcrlfsecret"), "{clean}");
        assert_eq!(clean.trim(), REDACTED, "body tail leaked: {clean:?}");
    }

    #[test]
    fn camel_case_key_names_and_underscore_key_prefixes_are_scrubbed() {
        // Wave9 final: the trigger gate knew `encryptionkey` /
        // `signingkey` but the assignment list did not, so the
        // camelCase spellings (`encryptionKey=`, `signingKey=`)
        // leaked whole; Stripe-shaped keys spell the prefix with an
        // underscore (`sk_live_`), which `sk-` never matched.
        for (raw, secret) in [
            ("encryptionKey=enc-secret-1 ok", "enc-secret-1"),
            ("signingKey: sign-secret-2 ok", "sign-secret-2"),
            ("use sk_live_51Hstripe-secret-3 please", "sk_live_51Hstripe-secret-3"),
            ("use rk_live_51Hstripe-secret-4 please", "rk_live_51Hstripe-secret-4"),
            ("use whsec_webhook-secret-5 please", "whsec_webhook-secret-5"),
        ] {
            let clean = redact_secrets(raw);
            assert!(!clean.contains(secret), "{raw} -> {clean}");
            assert!(clean.contains(REDACTED), "{raw} -> {clean}");
        }
    }
}
