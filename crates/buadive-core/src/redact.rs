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
    "encryption_key",
    "encryption-key",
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
    let mut out = String::with_capacity(text.len());
    let mut map: SpanMap = Vec::with_capacity(text.len());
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
    let orig_start = map
        .iter()
        .find(|(ds, de, _, _)| start >= *ds && start < *de)
        .map_or(start, |(_, _, os, _)| *os);
    let orig_end = map
        .iter()
        .rev()
        .find(|(ds, de, _, _)| end > *ds && end <= *de)
        .map_or(end, |(_, _, _, oe)| *oe);
    (orig_start, orig_end)
}

/// Redact credential shapes from free text. Returns the input unchanged
/// (no allocation beyond the result) when nothing matches.
pub fn redact_secrets(text: &str) -> String {
    // Matching runs on the decoded view when the text carries an
    // encoding marker; plain text scans as itself. Spans found in
    // the view map back to original bytes before applying.
    let needs_decoded = text.contains(['\\', '%'])
        || text.chars().any(|ch| {
            is_format_char(ch)
                || matches!(ch, '\u{0370}'..='\u{03ff}' | '\u{0400}'..='\u{04ff}' | '\u{3000}' | '\u{ff01}'..='\u{ff5e}')
        });
    let (scan, span_map) = if needs_decoded {
        let (scan, map) = decoded_view(text);
        (scan, Some(map))
    } else {
        (text.to_string(), None)
    };
    // Cheap trigger scan first: most goals/summaries carry no secret
    // shape at all and must not pay for the full pass.
    let lower = scan.to_ascii_lowercase();
    let triggered = lower.contains("://")
        || lower.contains("bearer")
        || ASSIGNMENT_KEYS.iter().any(|k| lower.contains(k))
        || KEY_PREFIXES.iter().any(|p| lower.contains(p));
    if !triggered {
        return text.to_string();
    }
    let bytes = scan.as_bytes();
    let mut spans: Vec<(usize, usize)> = Vec::new();

    // URL userinfo: scheme://userinfo@host — scrub the whole userinfo.
    let mut search = 0;
    while let Some(rel) = lower[search..].find("://") {
        let authority_start = search + rel + 3;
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
            // Word boundary before (so "monkey" never matches "key"
            // shapes and "tokenizer" never matches "token").
            if key_start > 0 && is_word_byte(bytes[key_start - 1]) {
                continue;
            }
            // Optional closing quote, spaces, then `=` or `:`.
            let mut i = after_key;
            if i < bytes.len() && is_quote_byte(bytes[i]) {
                i += 1;
            }
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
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
            while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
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
    let mut out = String::with_capacity(text.len());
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
}
