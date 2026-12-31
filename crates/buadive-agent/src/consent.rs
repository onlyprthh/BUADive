//! Which actions need the user's approval, judged by the control they will really hit.
//!
//! The planner prefers short IDs (`{"id":"e5"}`) and may also send coordinates or a badge number,
//! so its arguments often say nothing about the button behind them. This looks the target up the
//! same way `ToolExecutor` does and checks the label on screen instead.

use crate::executor::{close_click_guard, close_x_is_active_tab, extract_hotkey_string, CloseRewrite};
use crate::harness::is_canvas_app_snap;
use buadive_cursor::SomCandidate;
use buadive_providers::{is_consequential_label, is_message_field};
use buadive_uia::{UiNode, UiSnapshot};
use serde_json::Value;

/// Shown when the control has no readable label, so nobody can tell what the click does.
const UNLABELED: &str = "unlabeled control";

/// The label to show in the approval dialog, or `None` when the action may run without asking.
/// `number` is the badge that `args["number"]` points to, if it is still active.
pub(crate) fn approval_label(
    tool: &str,
    args: &Value,
    snap: Option<&UiSnapshot>,
    number: Option<&SomCandidate>,
) -> Option<String> {
    // Every label lands on the consent card (and in the caption via
    // `shown["name"]`): redact secret shapes at this single exit so
    // no branch — control names included — can put one on screen.
    // Path/URL branches additionally redact *before* truncating
    // (see `label_target`), so a capped secret leaks no prefix.
    approval_label_inner(tool, args, snap, number)
        .map(|label| buadive_core::redact_secrets(&label))
}

fn approval_label_inner(
    tool: &str,
    args: &Value,
    snap: Option<&UiSnapshot>,
    number: Option<&SomCandidate>,
) -> Option<String> {
    match tool {
        // An expired badge is an error in the executor, so there is nothing to approve.
        "click_number" => number.and_then(|c| {
            close_rewrite_label(
                &c.name,
                buadive_uia::Rect { left: c.rect.0, top: c.rect.1, right: c.rect.2, bottom: c.rect.3 },
                snap,
                snap.and_then(|s| s.nodes.iter().find(|n| n.id == c.element_id))
                    .is_some_and(|n| n.layer.is_some() || n.dialog_title.is_some()),
            )
            .or_else(|| risk(&c.role, &[&c.name], false))
        }),
        // The last three fall back to a plain click when the control lacks the pattern.
        "click" | "select" | "toggle" | "expand" => click_label(tool, args, snap, number),
        "type_text" => {
            // Typing into a protected (password) field always asks.
            let target = snap.and_then(|s| s.find_node(args["id"].as_str(), args["name"].as_str()));
            // Untargeted typing lands in the focused field: judge that
            // field, not the absent argument. A named-but-missing
            // target errors in the executor and types nothing.
            let focused_protected = target.is_none()
                && args["id"].as_str().is_none()
                && args["name"].as_str().is_none()
                && snap.is_some_and(|s| s.nodes.iter().any(|n| n.has_focus && n.is_protected));
            if target.is_some_and(|n| n.is_protected) || focused_protected {
                return Some("type into a protected field".into());
            }
            // A line break is typed as Enter: it sends a message, and in a
            // terminal it executes whatever was typed.
            let enters = args["press_enter"] == true || args["text"].as_str().is_some_and(|t| t.contains(['\n', '\r']));
            if !enters {
                None
            } else if is_terminal_window(snap) {
                Some("run a terminal command".into())
            } else {
                message_field(args, snap)
            }
        }
        "hotkey" | "press" | "press_key" | "keypress" | "key" | "hold_key" => {
            let keys = extract_hotkey_string(args).to_ascii_lowercase();
            let mut parts: Vec<&str> = keys.split('+').map(str::trim).filter(|k| !k.is_empty()).collect();
            let main = parts.pop()?;
            let held = |names: &[&str]| parts.iter().any(|p| names.contains(p));
            let cmd = held(&["cmd", "command", "win", "super", "meta", "lwin"]);
            let alt = held(&["alt", "option", "opt"]);
            let ctrl = held(&["ctrl", "control"]);
            // Modifier order is planner spelling, not effect: judge the
            // key set, so "f4+alt" asks exactly like "alt+f4".
            let has = |k: &str| parts.contains(&k) || main == k;
            let any_of = |names: &[&str]| names.iter().any(|n| has(n));
            if has("f4") && any_of(&["alt", "option", "opt"]) {
                return Some("close window".into());
            }
            if has("w")
                && (any_of(&["ctrl", "control"])
                    || any_of(&["cmd", "command", "win", "super", "meta", "lwin"]))
                && has("shift")
                && !is_terminal_window(snap)
            {
                return Some("close window".into());
            }
            if has("q") && any_of(&["cmd", "command", "win", "super", "meta", "lwin"]) {
                return Some("quit app".into());
            }
            if (has("delete") || has("del")) && has("shift") {
                return Some(keys.clone());
            }
            if (has("enter") || has("return"))
                && (any_of(&["ctrl", "control"])
                    || any_of(&["cmd", "command", "win", "super", "meta", "lwin"]))
            {
                return Some(keys.clone());
            }
            // Holding Delete/Backspace deletes for as long as it is held,
            // in a chord (ctrl+backspace) and any spelling order too.
            if tool == "hold_key"
                && let Some(key) = parts
                    .iter()
                    .copied()
                    .chain([main])
                    .find(|k| matches!(*k, "delete" | "del" | "backspace" | "bksp"))
            {
                return Some(format!("hold {key}"));
            }
            // Pasting into a terminal executes whatever lines the
            // clipboard holds, and consent cannot see the clipboard:
            // every paste chord asks there, exactly like typing a
            // multi-line command. Pasting into a document only inserts.
            let paste_chord = (has("v")
                && (any_of(&["ctrl", "control"])
                    || any_of(&["cmd", "command", "win", "super", "meta", "lwin"])))
                || ((has("insert") || has("ins")) && has("shift"));
            if paste_chord && is_terminal_window(snap) {
                return Some("paste clipboard into terminal".into());
            }
            match main {
                "enter" | "return" if cmd || ctrl => Some(keys.clone()),
                "enter" | "return" if parts.is_empty() => {
                    if is_terminal_window(snap) {
                        Some("run a terminal command".into())
                    } else {
                        message_field(args, snap).or_else(|| focused_button(snap))
                    }
                }
                "space" if parts.is_empty() => focused_button(snap),
                "delete" | "del" if held(&["shift"]) => Some(keys.clone()),
                // On a Mac both names mean the same key.
                "delete" | "del" | "backspace" | "bksp" if cmd && alt => Some(keys.clone()),
                // Ctrl/Cmd+Shift+W closes the whole browser window: ask,
                // like Alt+F4. Plain Ctrl/Cmd+W closes one tab and is
                // instantly reversible (Ctrl+Shift+T); gating it put a
                // consent dialog on the owner's instant "tab band karo"
                // path whenever the planner, not the local router, emitted
                // it. Clicking a tab/window Close X still asks: that is
                // where duplicate crosses get confused.
                "w" if (ctrl || cmd) && held(&["shift"]) && !is_terminal_window(snap) => {
                    Some("close window".into())
                }
                "f4" if alt => Some("close window".into()),
                "q" if cmd => Some("quit app".into()),
                _ => None,
            }
        }
        // Safe explicit allowlist (#62): read-only observation, navigation, canvas, and non-exfiltrating tools.
        "wait" | "watch_dom" | "inspect" | "list_windows" | "list_apps" | "list_files"
        | "scroll" | "relative_move" | "draw_strokes" | "annotate_screen" | "highlight"
        | "clear_annotations" | "show_numbers" | "hide_numbers" | "memory_search"
        | "memory_read" | "memory_save" | "app_control" | "done" | "escape" => None,
        // switch_tab can fall back to opening a URL/app: that fallback is
        // judged by the same rules as open_url/open_app, not waved through.
        "switch_tab" => {
            let fallback_url = args["fallback_url"].as_str().or_else(|| args["url"].as_str());
            let fallback_app = args["fallback_app"].as_str().or_else(|| args["app"].as_str());
            // Judge every fallback the step carries: a safe URL must not
            // wave through a shell app riding in the same step.
            fallback_url
                .filter(|u| !u.trim().is_empty())
                .and_then(|url| approval_label("open_url", &serde_json::json!({"url": url}), snap, None))
                .or_else(|| {
                    fallback_app
                        .filter(|a| !a.trim().is_empty())
                        .and_then(|app| {
                            approval_label("open_app", &serde_json::json!({"app": app}), snap, None)
                        })
                })
        }
        // Capturing is safe; writing the capture over an arbitrary path is not.
        "screenshot" | "snippet" => args["save_path"]
            .as_str()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .and_then(|p| {
                (is_sensitive_path(p) || is_executable_path(p) || is_outside_user_folders(p))
                    .then(|| format!("save capture to '{}'", label_target(p)))
            }),
        // Pasting text with a line break into a terminal runs it.
        "clipboard_write" => {
            let pastes = args["paste"] == true;
            let multiline = args["text"].as_str().is_some_and(|t| t.contains(['\n', '\r']));
            (pastes && multiline && is_terminal_window(snap))
                .then(|| "run a terminal command".into())
        }
        // Hardened high-risk tools (#62): gate dangerous URI schemes, executable paths, shell
        // interpreters, sensitive files (config.json/.ssh/.env/keys), and clipboard exfiltration!
        "open_url" => {
            let url = args["url"].as_str().unwrap_or("").trim().to_ascii_lowercase();
            // Bare hosts ("youtube.com/watch") are web navigation. Anything
            // with a scheme other than http(s), a protocol-relative or UNC
            // target, or embedded whitespace/control characters (scheme
            // smuggling like "java\tscript:") asks first.
            let safe_http = (url.starts_with("https://") || url.starts_with("http://"))
                && !url.chars().any(|c| c.is_whitespace() || c.is_control())
                || (!url.contains(':')
                    && !url.starts_with("//")
                    && !url.starts_with("\\\\")
                    && !url.chars().any(|c| c.is_whitespace() || c.is_control() || c == '\\'));
            (!safe_http).then(|| format!("open non-web URL '{}'", url_label_target(&url)))
        }
        "open_path" => {
            let raw = args["path"].as_str().unwrap_or("").trim();
            if is_executable_path(raw) || is_sensitive_path(raw) {
                Some(format!("open '{}'", label_target(raw)))
            } else {
                None
            }
        }
        "open_app" => {
            let app = args["app"].as_str().unwrap_or("").trim();
            let app_args = args["args"].as_str().unwrap_or("").trim();
            // A URI target reaches ShellExecute exactly like open_url,
            // so it is judged by scheme class the same way: web and
            // the built-in Settings scheme stay free; every other
            // scheme (search-ms:, shell:, custom protocols, file:,
            // javascript:, UNC/protocol-relative) asks first, however
            // spelled. Whitespace/control smuggling asks too.
            let scheme = uri_scheme(app);
            let uri_asks = app.starts_with("\\\\")
                || app.starts_with("//")
                || match scheme.as_deref() {
                    None => false,
                    Some("http" | "https" | "ms-settings") => {
                        app.chars().any(|c| c.is_whitespace() || c.is_control())
                    }
                    Some(_) => true,
                };
            // A full path to a binary, a script, a shell/LOLBin, or any
            // launch carrying arguments is code execution with parameters
            // the user never saw; a bare known app name is not.
            if uri_asks
                || is_shell_or_script_app(app)
                || is_executable_path(app) && app.contains(['\\', '/'])
                || is_sensitive_path(app)
                || !app_args.is_empty()
                    && (is_executable_path(app)
                        || app.contains(['\\', '/'])
                        || app_args.contains(['&', '|', ';', '`', '$', '>', '<', '\n'])
                        // Flag-like arguments change what the app does
                        // (remote-debugging ports, profile dirs, eval
                        // switches) and a sensitive path in args opens
                        // that file: both ask even for a bare app name.
                        || app_args.split_whitespace().any(|a| {
                            a.starts_with("--")
                                || (a.len() > 1 && a.starts_with('-') && a[1..].chars().all(|c| c.is_ascii_alphanumeric()))
                                || (a.len() > 1 && a.starts_with('/') && a[1..].chars().all(|c| c.is_ascii_alphanumeric()))
                        })
                        || is_sensitive_path(app_args)
                        || app_args.split_whitespace().any(is_sensitive_path)
                        // `explorer search-ms:…` is the same URI
                        // launch riding in the arguments.
                        || app_args.split_whitespace().any(arg_carries_uri))
            {
                Some(format!(
                    "launch '{}'",
                    if scheme.is_some() || app.starts_with("\\\\") || app.starts_with("//") {
                        url_label_target(app)
                    } else {
                        label_target(app)
                    }
                ))
            } else {
                None
            }
        }
        "read_file" => {
            let raw = args["path"].as_str().unwrap_or("").trim();
            if is_sensitive_path(raw) || is_outside_user_folders(raw) {
                Some(format!("read '{}'", label_target(raw)))
            } else {
                None
            }
        }
        "clipboard_read" => Some("read clipboard".into()),
        "clipboard_copy_files" => {
            let paths = || {
                args["paths"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|v| v.as_str())
                    .chain(args["path"].as_str())
            };
            // Pasting file paths into a terminal types them; a path
            // carrying a line break executes what follows it.
            if args["paste"] == true
                && is_terminal_window(snap)
                && paths().any(|p| p.contains(['\n', '\r']))
            {
                return Some("run a terminal command".into());
            }
            let sensitive = paths().find(|p| is_sensitive_path(p));
            sensitive.map(|p| format!("copy '{}'", label_target(p)))
        }
        // Dragging onto Trash/Recycle Bin deletes; other drops move items
        // visibly and reversibly.
        "drag" | "drag_drop" => {
            // A middle-button press in a terminal pastes the primary
            // selection — clipboard content consent cannot see, exactly
            // like a ctrl+v chord there.
            let middle = ["button", "mouse_button"]
                .iter()
                .filter_map(|k| args[*k].as_str())
                .any(|b| matches!(
                    b.trim().to_ascii_lowercase().as_str(),
                    "middle" | "mid" | "mmb" | "wheel" | "center"
                ));
            if middle && is_terminal_window(snap) {
                return Some("paste clipboard into terminal".into());
            }
            let dest = ["to_name", "to_window"]
                .iter()
                .filter_map(|k| args[*k].as_str())
                .chain(
                    snap.and_then(|s| {
                        s.find_node(args["to_id"].as_str(), args["to_name"].as_str())
                    })
                    .map(|n| n.name.as_str()),
                )
                .find(|d| is_trash_label(d));
            // Coordinates onto the Trash/Recycle Bin icon delete just
            // the same as naming it. A relative drag lands at
            // from+delta, mirroring the executor's own resolution.
            let dest = dest.or_else(|| {
                let (x, y) = match (
                    args["to_x"].as_i64().or_else(|| args["end_x"].as_i64()),
                    args["to_y"].as_i64().or_else(|| args["end_y"].as_i64()),
                ) {
                    (Some(x), Some(y)) => (x, y),
                    _ if tool == "drag" => {
                        let fx = args["from_x"]
                            .as_i64()
                            .or_else(|| args["start_x"].as_i64())
                            .or_else(|| args["x"].as_i64())?;
                        let fy = args["from_y"]
                            .as_i64()
                            .or_else(|| args["start_y"].as_i64())
                            .or_else(|| args["y"].as_i64())?;
                        (
                            fx.saturating_add(args["dx"].as_i64().unwrap_or(0)),
                            fy.saturating_add(args["dy"].as_i64().unwrap_or(0)),
                        )
                    }
                    _ => return None,
                };
                snap?.nodes
                    .iter()
                    .find(|n| n.rect.contains_point(clamp_coord(x), clamp_coord(y)) && is_trash_label(&n.name))
                    .map(|n| n.name.as_str())
            });
            dest.map(|d| format!("move to '{d}'"))
        }
        // Closing a window asks, however it is requested; focusing,
        // minimizing, maximizing and restoring do not.
        "window_control" => {
            let action = args["action"].as_str().unwrap_or("focus").trim().to_ascii_lowercase();
            (action == "close").then(|| "close window".into())
        }
        "focus_window" => None,
        // Default-deny any unrecognized/future tool (#62).
        other => Some(format!("run tool '{other}'")),
    }
}

/// A shell prompt is focused: Enter there executes, it does not submit a form.
fn is_terminal_window(snap: Option<&UiSnapshot>) -> bool {
    let Some(snap) = snap else { return false };
    let proc = snap.window.process_name.to_ascii_lowercase();
    let title = snap.window.title.to_ascii_lowercase();
    [
        "windowsterminal", "powershell", "pwsh", "cmd.exe", "conhost", "bash", "zsh",
        "fish", "alacritty", "kitty", "wezterm", "gnome-terminal", "konsole", "xterm",
        "iterm", "terminal",
    ]
    .iter()
    .any(|k| proc.contains(k))
        || title.contains("powershell")
        || title.starts_with("cmd")
        // Embedded terminals (VS Code/JetBrains): the process is the
        // editor, but the focused control is the shell. The panel
        // names itself ("Terminal", "Terminal 1, powershell"); a
        // focused tab for a file like terminal.rs is not a shell.
        || snap.nodes.iter().any(|n| {
            if !n.has_focus {
                return false;
            }
            let name = n.name.trim().to_ascii_lowercase();
            name == "terminal" || name.starts_with("terminal ") || name.starts_with("terminal:")
        })
}

/// A path/name for an approval label: redact first, then cap, so a
/// secret straddling the cap cannot leak its prefix on the card.
fn label_target(raw: &str) -> String {
    buadive_core::redact_secrets(raw.trim())
        .chars()
        .take(48)
        .collect()
}

/// A URL/URI for an approval label: scheme+host identity only. The
/// path/query/fragment — where tokens live — never reach the card.
/// Hostless URIs (`file:///…/setup.exe`, `javascript:…`) keep a
/// redacted final segment so the target stays identifiable.
fn url_label_target(raw: &str) -> String {
    let raw = raw.trim();
    if let Some(rest) = raw.strip_prefix("\\\\").or_else(|| raw.strip_prefix("//")) {
        let host = rest.split(['\\', '/', '?', '#']).next().unwrap_or("");
        let host = host.rsplit('@').next().unwrap_or("");
        return format!("//{}", label_target(host));
    }
    let Some((scheme, rest)) = raw.split_once(':') else {
        return label_target(raw);
    };
    let scheme: String = scheme
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect::<String>()
        .to_ascii_lowercase();
    if let Some(authority) = rest.strip_prefix("//") {
        // `file:///C:/…` has an empty host; `myapp://host/…` names one.
        let host = authority.split(['/', '?', '#']).next().unwrap_or("");
        let host = host.rsplit('@').next().unwrap_or("");
        if !host.is_empty() {
            return format!("{scheme}://{}", label_target(host));
        }
        let tail = authority
            .split(['?', '#'])
            .next()
            .unwrap_or("")
            .rsplit('/')
            .next()
            .unwrap_or("");
        return if tail.is_empty() {
            format!("{scheme}://…")
        } else {
            format!("{scheme}://…/{}", label_target(tail))
        };
    }
    // Opaque URI (`shell:Downloads`, `search-ms:query=…`): the scheme
    // is the identity; a simple tail may name the target, a query
    // string never reaches the card.
    let tail = rest.split(['?', '#', '&']).next().unwrap_or("");
    let tail = tail.rsplit(['/', '\\']).next().unwrap_or("");
    if tail.is_empty() || tail.contains('=') {
        format!("{scheme}:…")
    } else {
        format!("{scheme}:{}", label_target(tail))
    }
}

/// The URI scheme a launch target carries, if any. Whitespace/control
/// smuggling (`java\tscript:`) is judged by the compacted spelling,
/// exactly as the shell resolves it. A drive path (`C:\\…`) is a
/// path, not a scheme.
fn uri_scheme(raw: &str) -> Option<String> {
    let compact: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .collect();
    let (scheme, rest) = compact.split_once(':')?;
    if scheme.len() == 1 && rest.starts_with(['\\', '/']) {
        return None;
    }
    let mut chars = scheme.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        || !chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    Some(scheme.to_ascii_lowercase())
}

/// A launch-argument token carrying a non-web URI scheme (the
/// `explorer search-ms:…` shape). `file.rs:10:5` line references and
/// drive paths are not URIs.
fn arg_carries_uri(token: &str) -> bool {
    let Some(scheme) = uri_scheme(token) else { return false };
    if matches!(scheme.as_str(), "http" | "https" | "ms-settings") {
        return false;
    }
    let rest = token.split_once(':').map_or("", |(_, r)| r);
    !(rest.chars().all(|c| c.is_ascii_digit() || c == ':') && !rest.is_empty())
}

fn is_executable_path(raw: &str) -> bool {
    let low = raw.trim().trim_matches('"').to_ascii_lowercase();
    [
        ".exe", ".bat", ".cmd", ".com", ".msi", ".ps1", ".vbs", ".vbe", ".js", ".jse",
        ".wsf", ".wsh", ".scr", ".lnk", ".pif", ".reg", ".sh", ".command", ".appimage",
        ".hta", ".url", ".jar", ".msc", ".cpl", ".inf", ".scf", ".gadget", ".application",
        ".appref-ms", ".xbap", ".msp", ".mst", ".vxd", ".cpl", ".ocx", ".dll", ".sys",
    ]
    .iter()
    .any(|ext| low.ends_with(ext))
}

fn is_shell_or_script_app(app: &str) -> bool {
    let stem = app
        .trim()
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let stem = stem.strip_suffix(".exe").unwrap_or(&stem);
    matches!(
        stem,
        "cmd" | "powershell" | "pwsh" | "wscript" | "cscript" | "mshta" | "regedit"
            | "bash" | "sh" | "zsh" | "fish" | "wsl" | "rundll32" | "certutil"
            | "regsvr32" | "msbuild" | "installutil" | "wmic" | "forfiles" | "pcalua"
            | "mmc" | "control" | "regasm" | "regsvcs" | "msiexec" | "bitsadmin"
            | "curl" | "wget" | "python" | "python3" | "node" | "perl" | "ruby"
    )
}

fn is_sensitive_path(raw: &str) -> bool {
    // Environment-variable spellings resolve to the same folders:
    // "%APPDATA%\x" and "$HOME/.ssh/id" must not slip past a check that
    // only knows the expanded form.
    let norm = raw
        .trim()
        .trim_matches('"')
        .replace('\\', "/")
        .to_ascii_lowercase()
        .replace("%appdata%", "/appdata")
        .replace("%localappdata%", "/appdata/local")
        .replace("%userprofile%", "~")
        .replace("$home", "~");
    // Whole path components, so ".ssh" alone and "x/.ssh" both count
    // while "ssh-notes.txt" does not.
    let component_hit = norm.split('/').any(|c| {
        matches!(
            c,
            ".ssh" | ".aws" | ".gnupg" | ".t3" | ".gemini" | ".codex" | ".claude"
                | "appdata" | ".npmrc" | ".pypirc" | "keychain" | "credentials"
        ) || c == ".env"
            || c.starts_with(".env.")
    });
    component_hit
        || [
            "buadive-computer/config.json",
            "credentials",
            "id_rsa",
            "id_ed25519",
            "id_ecdsa",
            "id_dsa",
            "secret",
            "token.json",
            ".pem",
            ".key",
            ".pfx",
            ".p12",
        ]
        .iter()
        .any(|pat| norm.contains(pat))
}

/// Lexically resolves `.`/`..` without touching the filesystem, so
/// "~/../../etc/passwd" and "Documents/../../x" are judged by where
/// they land, not by the friendly prefix they start with.
fn normalize_lexical(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_outside_user_folders(raw: &str) -> bool {
    let trimmed = raw.trim().trim_matches('"');
    let Some(home) = buadive_core::paths::home_dir() else {
        return true;
    };
    // Relative known-folder paths ("Documents/notes.txt") resolve under
    // home; any other relative path resolves against an unknown cwd.
    let first = trimmed
        .split(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let resolved = if matches!(
        first.as_str(),
        "desktop" | "downloads" | "documents" | "docs" | "pictures" | "photos" | "videos" | "music"
    ) && !trimmed.starts_with(['/', '\\'])
        && !trimmed.contains(':')
    {
        home.join(trimmed.replace('\\', "/"))
    } else {
        buadive_cursor::AppCatalog::resolve_known_path(trimmed)
    };
    if !resolved.is_absolute() {
        return true;
    }
    !normalize_lexical(&resolved).starts_with(normalize_lexical(&home))
}

fn clamp_coord(v: i64) -> i32 {
    v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

pub(crate) fn is_trash_label(label: &str) -> bool {
    let d = label.trim().to_ascii_lowercase();
    d.contains("recycle bin") || d == "trash" || d.contains("trash can")
}

/// A click the executor will rewrite into closing the tab/window needs
/// consent for that escalation, not just for the "Close" label it hit.
/// In-page Close controls are outside the guard's scope and ask nothing.
fn close_rewrite_label(
    name: &str,
    rect: buadive_uia::Rect,
    snap: Option<&UiSnapshot>,
    in_overlay: bool,
) -> Option<String> {
    let snap = snap?;
    match close_click_guard(
        name,
        rect,
        Some(snap.window.rect),
        buadive_uia::is_browser_process(&snap.window.process_name),
        in_overlay,
        close_x_is_active_tab(Some(snap), name, rect),
    ) {
        Some(CloseRewrite::CloseTab) => Some("close tab".into()),
        Some(CloseRewrite::CloseWindow) => Some("close window".into()),
        _ => None,
    }
}

fn node_close_label(node: &UiNode, snap: Option<&UiSnapshot>) -> Option<String> {
    close_rewrite_label(
        &node.name,
        node.rect,
        snap,
        node.layer.is_some() || node.dialog_title.is_some(),
    )
}

/// Labels consent minted for closing a tab/window/app. The gate
/// marks these dispatches so a second close in the same plan
/// holds, however spelled (click-X then ctrl+w). Close stays out
/// of zero-retry below: closing another window after a re-plan
/// from fresh state is legitimate.
pub(crate) fn is_close_label(label: &str) -> bool {
    matches!(label, "close tab" | "close window" | "quit app")
}

/// Labels whose dispatch must never auto-retry: a second identical
/// dispatch would send/post/delete/execute again. Close/quit,
/// unlabeled, launch and read labels are excluded — repeating those
/// is a legitimate workflow (close another window, relaunch, re-read)
/// and the executor re-verifies the target each time.
pub(crate) fn is_zero_retry_label(label: &str) -> bool {
    is_consequential_label(label)
        || is_message_field(label)
        || matches!(
            label,
            "type into a protected field"
                | "run a terminal command"
                | "paste clipboard into terminal"
        )
        || label.starts_with("hold ")
        // Key-chord labels minted above for send/delete chords
        // (ctrl+enter, shift+delete, cmd+option+backspace, ...).
        || (label.contains('+') && !label.contains([' ', '\'']))
}

/// A double click opens/runs the item where a single click only
/// selects it: opening an executable asks exactly like open_path.
fn double_open_label(tool: &str, args: &Value, label: &str) -> Option<String> {
    (tool == "click" && args["double"] == true && is_executable_path(label))
        .then(|| format!("open '{}'", label_target(label)))
}

fn click_label(tool: &str, args: &Value, snap: Option<&UiSnapshot>, number: Option<&SomCandidate>) -> Option<String> {
    let id = args["id"].as_str();
    let name = args["name"].as_str();
    let find = |id, name| snap.and_then(|s| s.find_node(id, name));
    let node = find(id, name).or_else(|| find(Some(&number?.element_id), None));
    let freeform = snap.is_some_and(is_freeform);
    if let Some(node) = node {
        // A text box called "Send a message" only takes focus.
        if is_text_box(node) {
            return None;
        }
        // The ID wins over a name that doesn't match it, so either one is reason enough to ask.
        return node_close_label(node, snap)
            .or_else(|| double_open_label(tool, args, &node.name))
            .or_else(|| node_risk(node, freeform))
            .or_else(|| consequential(name))
            .or_else(|| name.and_then(|n| double_open_label(tool, args, n)));
    }
    let (Some(x), Some(y)) = (args["x"].as_i64(), args["y"].as_i64()) else {
        if let Some(badge) = number {
            return close_rewrite_label(
                &badge.name,
                buadive_uia::Rect {
                    left: badge.rect.0,
                    top: badge.rect.1,
                    right: badge.rect.2,
                    bottom: badge.rect.3,
                },
                snap,
                snap.and_then(|s| s.nodes.iter().find(|n| n.id == badge.element_id))
                    .is_some_and(|n| n.layer.is_some() || n.dialog_title.is_some()),
            )
            .or_else(|| risk(&badge.role, &[&badge.name], freeform));
        }
        // An ID the observed window does not contain is stale or invented:
        // nobody can say what it hits now, so it asks like an unlabeled
        // control instead of passing on the planner's word.
        if snap.is_some() && id.is_some_and(|i| !i.trim().is_empty()) {
            return Some(UNLABELED.into());
        }
        // Without a control or a point the executor refuses to click.
        return consequential(name).or_else(|| name.and_then(|n| double_open_label(tool, args, n)));
    };
    // A point outside the observed window lands on an unobserved app,
    // the taskbar or another monitor: ask. Unknown window bounds (empty
    // rect) cannot judge, and in-window canvas points stay free.
    if let Some(s) = snap {
        let win = s.window.rect;
        if !win.is_empty() && !win.contains_point(clamp_coord(x), clamp_coord(y)) && args["right"] != true {
            return Some(UNLABELED.into());
        }
    }
    let under: Vec<&UiNode> = snap
        .map(|s| s.nodes.as_slice())
        .unwrap_or_default()
        .iter()
        .filter(|n| (n.is_interactive() || n.role == "text") && n.rect.contains_point(clamp_coord(x), clamp_coord(y)))
        .collect();
    let named = under
        .iter()
        .filter(|n| !is_text_box(n))
        .find_map(|n| {
            node_close_label(n, snap)
                .or_else(|| double_open_label(tool, args, &n.name))
                .or_else(|| node_risk(n, true))
        })
        .or_else(|| consequential(name));
    // A right click only opens a menu, and drawing is made of clicks on blank canvas.
    if named.is_some() || freeform || args["right"] == true {
        return named;
    }
    match under.iter().min_by_key(|n| i64::from(n.rect.width()) * i64::from(n.rect.height())) {
        Some(node) => node_risk(node, false),
        // Unlabeled point in the observed window: consequential labels
        // already gated above; gating every canvas/coordinate click was
        // the invisible permission block stalling runs.
        None => None,
    }
}

fn node_risk(node: &UiNode, allow_unlabeled: bool) -> Option<String> {
    risk(&node.role, &[&node.name, node.help.as_deref().unwrap_or("")], allow_unlabeled)
}

/// Asks for a label that sends, buys or deletes, and for a button that has no label at all.
fn risk(role: &str, labels: &[&str], allow_unlabeled: bool) -> Option<String> {
    if let Some(label) = labels.iter().find(|l| is_consequential_label(l)) {
        return Some(label.trim().to_string());
    }
    // Icon fonts put their glyphs in the private use area.
    let readable = |c: char| !c.is_whitespace() && !('\u{e000}'..='\u{f8ff}').contains(&c);
    let unlabeled = !labels.iter().any(|l| l.chars().any(readable));
    let button_like = matches!(role, "btn" | "link" | "menu" | "img" | "group" | "custom");
    (unlabeled && button_like && !allow_unlabeled).then(|| UNLABELED.into())
}

fn consequential(name: Option<&str>) -> Option<String> {
    name.filter(|n| is_consequential_label(n)).map(str::to_string)
}

/// The message or comment box that Enter would send. Without a target, focus may have moved since
/// the snapshot, so any such box in the window counts.
fn message_field(args: &Value, snap: Option<&UiSnapshot>) -> Option<String> {
    let label = |n: &UiNode| is_message_field(&n.name).then(|| n.name.trim().to_string());
    let (id, name) = (args["id"].as_str(), args["name"].as_str());
    if id.is_some() || name.is_some() {
        return match snap.and_then(|s| s.find_node(id, name)) {
            Some(node) => label(node),
            None => name.filter(|n| is_message_field(n)).map(str::to_string),
        };
    }
    snap?.nodes.iter().filter(|n| is_text_box(n) || n.has_focus).find_map(label)
}

/// Enter and Space press the button that has keyboard focus.
fn focused_button(snap: Option<&UiSnapshot>) -> Option<String> {
    snap?.nodes.iter().filter(|n| n.has_focus && !is_text_box(n)).find_map(|n| node_risk(n, true))
}

fn is_text_box(node: &UiNode) -> bool {
    matches!(node.role.as_str(), "edit" | "combo")
}

/// Apps where clicking a spot that has no control is normal: drawing, board games, Google Docs.
fn is_freeform(snap: &UiSnapshot) -> bool {
    is_canvas_app_snap(snap)
        || snap.nodes.iter().any(|n| {
            n.role == "doc" && n.value.as_deref().is_some_and(|url| url.starts_with("https://docs.google.com/"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use buadive_uia::{Rect, WindowInfo};
    use serde_json::json;

    fn node(id: &str, role: &str, name: &str, left: i32) -> UiNode {
        UiNode {
            id: id.into(),
            role: role.into(),
            name: name.into(),
            rect: Rect { left, top: 0, right: left + 90, bottom: 40 },
            is_enabled: true,
            ..Default::default()
        }
    }

    fn snap(title: &str, nodes: Vec<UiNode>) -> UiSnapshot {
        UiSnapshot {
            window: WindowInfo { title: title.into(), ..Default::default() },
            nodes,
            ..Default::default()
        }
    }

    fn ask(tool: &str, args: Value, snap: &UiSnapshot) -> Option<String> {
        approval_label(tool, &args, Some(snap), None)
    }

    #[test]
    fn a_click_is_judged_by_the_control_it_hits() {
        for name in ["Send", "Delete…", "Buy now", "Wyślij", "USUŃ", "Kup teraz", "Zamawiam i płacę",
            "Trimite", "ȘTERGE", "Sterge", "Plătește acum", "Cumpără"] {
            let s = snap("Shop", vec![node("e1", "btn", "Cancel", 0), node("e2", "btn", name, 100)]);
            for args in [json!({"id": "e2"}), json!({"x": 140, "y": 20}), json!({"id": "e2", "name": "OK"})] {
                assert_eq!(ask("click", args.clone(), &s).as_deref(), Some(name), "{args}");
            }
            // These click the control when it doesn't support the pattern.
            for tool in ["select", "toggle", "expand"] {
                assert_eq!(ask(tool, json!({"id": "e2"}), &s).as_deref(), Some(name), "{tool}");
            }
            assert_eq!(ask("click", json!({"id": "e1"}), &s), None);
            assert_eq!(ask("click", json!({"x": 40, "y": 20}), &s), None);
        }
    }

    #[test]
    fn close_rewrites_need_consent_but_in_page_close_does_not() {
        let mut close_tab = node("e1", "btn", "Close tab", 420);
        close_tab.rect = Rect { left: 420, top: 8, right: 436, bottom: 24 };
        let mut window_x = node("e2", "btn", "Close", 1552);
        window_x.rect = Rect { left: 1552, top: 0, right: 1600, bottom: 32 };
        let mut page_close = node("e3", "btn", "Close window", 700);
        page_close.rect = Rect { left: 700, top: 500, right: 820, bottom: 536 };
        // The tab X belongs to the selected tab, so the ctrl+w rewrite
        // is proven to close that tab (an unproven X is rejected by
        // the executor instead of asking consent for a wrong close).
        let mut active_tab = node("e0", "tab", "YouTube", 300);
        active_tab.rect = Rect { left: 300, top: 0, right: 460, bottom: 40 };
        active_tab.state = Some("selected".into());
        let mut s = snap("Browser", vec![active_tab, close_tab, window_x, page_close]);
        s.window.process_name = "chrome.exe".into();
        s.window.rect = Rect { left: 0, top: 0, right: 1600, bottom: 900 };
        assert_eq!(ask("click", json!({"id": "e1"}), &s).as_deref(), Some("close tab"));
        assert_eq!(ask("click", json!({"id": "e2"}), &s).as_deref(), Some("close window"));
        assert_eq!(ask("click", json!({"x": 1576, "y": 16}), &s).as_deref(), Some("close window"));
        assert_eq!(ask("click", json!({"id": "e3"}), &s), None, "in-page close is a normal click");
    }

    #[test]
    fn a_numbered_badge_is_judged_by_its_label() {
        let badge = |name: &str| SomCandidate {
            index: 3, element_id: "e9".into(), name: name.into(), role: "btn".into(), rect: (0, 0, 90, 40),
        };
        let args = json!({"number": 3});
        let s = snap("Shop", vec![]);
        for tool in ["click", "click_number"] {
            assert_eq!(approval_label(tool, &args, Some(&s), Some(&badge("Usuń"))).as_deref(), Some("Usuń"));
            assert_eq!(approval_label(tool, &args, Some(&s), Some(&badge("Cancel"))), None);
        }
        // Coordinates win over the badge in the executor.
        let s = snap("Shop", vec![node("e1", "btn", "Buy now", 500)]);
        let args = json!({"number": 3, "x": 540, "y": 20});
        assert_eq!(approval_label("click", &args, Some(&s), Some(&badge("Cancel"))).as_deref(), Some("Buy now"));
    }

    #[test]
    fn a_target_nobody_can_name_needs_approval() {
        let mut help = node("e3", "btn", "", 200);
        help.help = Some("Bold".into());
        let s = snap("Shop", vec![
            node("e1", "btn", "", 0), node("e2", "btn", "\u{e74d}", 100), help, node("e4", "item", "", 300),
        ]);
        for args in [json!({"id": "e1"}), json!({"id": "e2"}), json!({"x": 40, "y": 20})] {
            assert_eq!(ask("click", args.clone(), &s).as_deref(), Some(UNLABELED), "{args}");
        }
        assert_eq!(approval_label("click", &json!({"x": 1, "y": 1}), None, None), None);
        // A tooltip names the control, a list row only gets selected and a right click opens a menu.
        for args in [json!({"id": "e3"}), json!({"id": "e4"}), json!({"x": 900, "y": 900}), json!({"x": 900, "y": 900, "right": true})] {
            assert_eq!(ask("click", args.clone(), &s), None, "{args}");
        }
    }

    #[test]
    fn drawing_does_not_ask_for_every_click() {
        let s = snap("Untitled - Paint", vec![node("e1", "btn", "", 0), node("e2", "btn", "Delete", 100)]);
        assert_eq!(ask("click", json!({"x": 900, "y": 900}), &s), None);
        assert_eq!(ask("click", json!({"id": "e1"}), &s), None);
        assert_eq!(ask("click", json!({"x": 140, "y": 20}), &s).as_deref(), Some("Delete"));
        let shapes = snap("Excalidraw", vec![node("e1", "btn", "Send to back", 0)]);
        assert_eq!(ask("click", json!({"id": "e1"}), &shapes), None);
    }

    #[test]
    fn enter_asks_only_when_it_can_send_a_message() {
        let chat = snap("Chat", vec![
            node("e1", "edit", "Search messages", 0), node("e2", "edit", "Napisz wiadomość", 100),
        ]);
        for (tool, args) in [
            ("type_text", json!({"id": "e2", "text": "hej", "press_enter": true})),
            ("type_text", json!({"id": "e2", "text": "hej\n"})),
            ("type_text", json!({"text": "hej", "press_enter": true})),
            ("hotkey", json!({"keys": "enter"})),
            ("hotkey", json!({"keys": "Return"})),
            ("hold_key", json!({"key": "enter"})),
        ] {
            assert_eq!(ask(tool, args.clone(), &chat).as_deref(), Some("Napisz wiadomość"), "{tool} {args}");
        }
        for (tool, args) in [
            ("click", json!({"id": "e2"})),
            ("type_text", json!({"id": "e2", "text": "hej"})),
            ("type_text", json!({"id": "e1", "text": "hej", "press_enter": true})),
            ("hotkey", json!({"keys": "shift+enter"})),
        ] {
            assert_eq!(ask(tool, args.clone(), &chat), None, "{tool} {args}");
        }
        let calculator = snap("Calculator", vec![node("e1", "edit", "Display", 0)]);
        assert_eq!(ask("hotkey", json!({"keys": "enter"}), &calculator), None);
    }

    #[test]
    fn enter_and_space_press_the_focused_button() {
        let mut button = node("e1", "btn", "Delete", 0);
        let resting = snap("Files", vec![button.clone()]);
        button.has_focus = true;
        let focused = snap("Files", vec![button]);
        for keys in ["enter", "space"] {
            assert_eq!(ask("hotkey", json!({"keys": keys}), &focused).as_deref(), Some("Delete"));
            assert_eq!(ask("hotkey", json!({"keys": keys}), &resting), None);
        }
    }

    #[test]
    fn shortcuts_are_recognized_however_they_are_written() {
        let s = snap("Mail", vec![]);
        for args in [
            json!({"keys": "Ctrl + Enter"}), json!({"combo": "command+return"}), json!({"keys": ["cmd", "enter"]}),
            json!({"keys": "shift+del"}), json!({"keys": "option+cmd+backspace"}),
        ] {
            assert!(ask("hotkey", args.clone(), &s).is_some(), "{args}");
        }
        for keys in ["cmd+c", "delete", "cmd+backspace", "+"] {
            assert_eq!(ask("hotkey", json!({"keys": keys}), &s), None, "{keys}");
        }
    }

    #[test]
    fn consent_gate_is_default_deny_and_gates_high_risk_exfiltration_and_execution_tools() {
        let s = snap("Browser", vec![]);
        // Safe allowlisted tools
        for (tool, args) in [
            ("inspect", json!({})),
            ("wait", json!({"ms": 500})),
            ("list_windows", json!({})),
            ("open_url", json!({"url": "https://github.com/AliSharjeell/BUADive"})),
            ("open_app", json!({"app": "calc"})),
            ("open_path", json!({"path": "Downloads"})),
            ("read_file", json!({"path": "Documents/notes.txt"})),
        ] {
            assert_eq!(ask(tool, args.clone(), &s), None, "expected safe: {tool} {args}");
        }
        // High-risk tools MUST require user approval!
        for (tool, args) in [
            ("open_url", json!({"url": "file:///C:/Windows/System32/calc.exe"})),
            ("open_url", json!({"url": "javascript:alert(1)"})),
            ("open_path", json!({"path": "Downloads/installer.exe"})),
            ("open_path", json!({"path": "Desktop/run.bat"})),
            ("open_app", json!({"app": "powershell.exe", "args": "-c whoami"})),
            ("open_app", json!({"app": "cmd"})),
            ("read_file", json!({"path": r"C:\Users\alice\AppData\Roaming\BUADive-Computer\config.json"})),
            ("read_file", json!({"path": "~/.ssh/id_ed25519"})),
            ("read_file", json!({"path": "/etc/passwd"})),
            ("clipboard_read", json!({})),
            ("clipboard_copy_files", json!({"paths": ["~/.ssh/id_rsa"]})),
            ("unknown_future_tool", json!({})),
        ] {
            assert!(ask(tool, args.clone(), &s).is_some(), "expected approval required: {tool} {args}");
        }
    }

    #[test]
    fn the_same_effect_asks_whatever_tool_requests_it() {
        let mut s = snap("Browser", vec![node("e1", "btn", "OK", 0)]);
        s.window.rect = Rect { left: 0, top: 0, right: 1600, bottom: 900 };
        for (tool, args) in [
            ("hotkey", json!({"keys": "ctrl+shift+w"})),
            ("hotkey", json!({"keys": "alt+f4"})),
            ("hotkey", json!({"keys": "cmd+q"})),
            ("window_control", json!({"action": "close", "title": "Browser"})),
            ("switch_tab", json!({"target": "x", "fallback_url": "file:///etc/passwd"})),
            ("switch_tab", json!({"target": "x", "fallback_app": "powershell"})),
            ("open_url", json!({"url": "//evil.example/x"})),
            ("open_url", json!({"url": r"\\server\share\run.exe"})),
            ("open_app", json!({"app": r"C:\Users\alice\Downloads\evil.exe"})),
            ("open_app", json!({"app": "regsvr32", "args": "/s x.dll"})),
            ("read_file", json!({"path": "~/../../etc/passwd"})),
            ("read_file", json!({"path": "Documents/../../.ssh/id_rsa"})),
            ("read_file", json!({"path": r"%APPDATA%\BUADive-Computer\config.json"})),
            ("screenshot", json!({"save_path": "~/.ssh/authorized_keys"})),
            ("drag_drop", json!({"from_name": "report.pdf", "to_name": "Recycle Bin"})),
            ("click", json!({"id": "e999"})),
            ("click", json!({"x": 2400, "y": 20})),
        ] {
            assert!(ask(tool, args.clone(), &s).is_some(), "expected approval: {tool} {args}");
        }
        for (tool, args) in [
            // Plain close-tab is instant/reversible, never a dialog.
            ("hotkey", json!({"keys": "ctrl+w"})),
            ("hotkey", json!({"keys": "cmd+w"})),
            ("window_control", json!({"action": "minimize", "title": "Browser"})),
            ("switch_tab", json!({"target": "YouTube", "fallback_url": "https://youtube.com"})),
            ("open_url", json!({"url": "youtube.com/watch?v=1"})),
            ("open_app", json!({"app": "calc"})),
            ("read_file", json!({"path": "Documents/notes.txt"})),
            ("screenshot", json!({"save_path": "Pictures/shot.png"})),
            ("drag_drop", json!({"from_name": "report.pdf", "to_name": "Documents"})),
            ("click", json!({"x": 40, "y": 20})),
        ] {
            assert_eq!(ask(tool, args.clone(), &s), None, "expected safe: {tool} {args}");
        }
        // Enter in a terminal executes; Ctrl+W there only deletes a word.
        let mut term = snap("PowerShell", vec![]);
        term.window.process_name = "powershell.exe".into();
        assert!(ask("type_text", json!({"text": "whoami", "press_enter": true}), &term).is_some());
        assert!(ask("clipboard_write", json!({"text": "whoami\n", "paste": true}), &term).is_some());
        assert_eq!(ask("hotkey", json!({"keys": "ctrl+w"}), &term), None);
        assert_eq!(ask("type_text", json!({"text": "whoami"}), &term), None);
    }

    #[test]
    fn consent_judges_the_effect_not_the_spelling() {
        let mut bin = node("e9", "item", "Recycle Bin", 1400);
        bin.rect = Rect { left: 1400, top: 700, right: 1480, bottom: 780 };
        let mut s = snap("Desktop", vec![bin]);
        s.window.rect = Rect { left: 0, top: 0, right: 1600, bottom: 900 };
        for (tool, args) in [
            // Launch flags / sensitive paths in args are code execution
            // parameters even when the app name itself is bare.
            ("open_app", json!({"app": "chrome", "args": "--remote-debugging-port=9222"})),
            ("open_app", json!({"app": "notepad", "args": r"C:\Users\alice\.ssh\id_rsa"})),
            // Both switch_tab fallbacks are judged, not just the first.
            ("switch_tab", json!({"target": "x", "fallback_url": "https://youtube.com", "fallback_app": "powershell"})),
            // Dropping onto the Recycle Bin deletes, by coordinates too.
            ("drag", json!({"from_x": 10, "from_y": 10, "to_x": 1440, "to_y": 740})),
            ("drag_drop", json!({"from_x": 10, "from_y": 10, "to_x": 1440, "to_y": 740})),
            // Modifier order must not change the verdict.
            ("hotkey", json!({"keys": "f4+alt"})),
            ("hotkey", json!({"keys": "w+shift+ctrl"})),
            // Holding Delete is sustained deletion.
            ("hold_key", json!({"key": "delete", "duration_ms": 3000})),
        ] {
            assert!(ask(tool, args.clone(), &s).is_some(), "expected approval: {tool} {args}");
        }
        assert_eq!(ask("open_app", json!({"app": "calc", "args": "hello"}), &s), None);
        assert_eq!(ask("drag", json!({"from_x": 10, "from_y": 10, "to_x": 100, "to_y": 100}), &s), None);
        // CR alone is Enter in a terminal.
        let mut term = snap("PowerShell", vec![]);
        term.window.process_name = "powershell.exe".into();
        assert!(ask("type_text", json!({"text": "whoami\r"}), &term).is_some());
        assert!(ask("clipboard_write", json!({"text": "whoami\r", "paste": true}), &term).is_some());
        // Embedded terminal in an editor: Enter there executes too.
        let mut editor = snap("main.rs - VS Code", vec![node("e1", "edit", "Terminal", 0)]);
        editor.window.process_name = "code.exe".into();
        editor.nodes[0].has_focus = true;
        assert!(ask("hotkey", json!({"keys": "enter"}), &editor).is_some());
    }

    #[test]
    fn pasting_into_a_terminal_asks_because_the_clipboard_is_invisible() {
        // The clipboard may hold a multi-line command: pasting it into a
        // shell executes every line, yet consent cannot see the content.
        // Every paste spelling is the same effect; pasting into a
        // document or chat only inserts text and stays free.
        let mut term = snap("PowerShell", vec![]);
        term.window.process_name = "powershell.exe".into();
        let doc = snap("Untitled - Docs", vec![]);
        for (tool, args) in [
            ("hotkey", json!({"keys": "ctrl+v"})),
            ("hotkey", json!({"keys": "v+ctrl"})),
            ("hotkey", json!({"keys": "cmd+v"})),
            ("hotkey", json!({"keys": "ctrl+shift+v"})),
            ("hotkey", json!({"keys": ["control", "v"]})),
            ("press", json!({"key": "shift+insert"})),
            ("press_key", json!({"key": "shift+ins"})),
            ("clipboard_copy_files", json!({"paths": ["Downloads/a\nb.txt"], "paste": true})),
            // Middle-button press pastes the primary selection in a terminal.
            ("drag", json!({"button": "middle", "dx": 10, "dy": 0})),
            ("drag", json!({"mouse_button": "MMB", "dx": 10, "dy": 0})),
        ] {
            assert!(ask(tool, args.clone(), &term).is_some(), "expected approval: {tool} {args}");
            assert_eq!(ask(tool, args.clone(), &doc), None, "paste into a doc is free: {tool} {args}");
        }
        // Known single-line content and copy chords do not execute.
        assert_eq!(ask("clipboard_write", json!({"text": "whoami", "paste": true}), &term), None);
        assert_eq!(ask("clipboard_copy_files", json!({"paths": ["Downloads/a.txt"], "paste": true}), &term), None);
        assert_eq!(ask("hotkey", json!({"keys": "ctrl+c"}), &term), None);
        assert_eq!(ask("hotkey", json!({"keys": "ctrl+insert"}), &term), None);
        // A focused editor tab named like a file is not a shell; the
        // embedded terminal panel is.
        let mut editor = snap("terminal.rs - VS Code", vec![node("e1", "tab", "terminal.rs", 0)]);
        editor.window.process_name = "code.exe".into();
        editor.nodes[0].has_focus = true;
        assert_eq!(ask("hotkey", json!({"keys": "enter"}), &editor), None);
        assert_eq!(ask("hotkey", json!({"keys": "ctrl+v"}), &editor), None);
        editor.nodes[0].name = "Terminal 1, powershell".into();
        assert!(ask("hotkey", json!({"keys": "ctrl+v"}), &editor).is_some());
    }

    #[test]
    fn drag_delta_and_held_deletion_judge_the_same_effect() {
        let mut bin = node("e9", "item", "Recycle Bin", 1400);
        bin.rect = Rect { left: 1400, top: 700, right: 1480, bottom: 780 };
        let mut s = snap("Desktop", vec![bin]);
        s.window.rect = Rect { left: 0, top: 0, right: 1600, bottom: 900 };
        // A relative drag lands where from+delta points, bin included.
        assert!(ask("drag", json!({"from_x": 100, "from_y": 100, "dx": 1340, "dy": 640}), &s).is_some());
        assert_eq!(ask("drag", json!({"from_x": 100, "from_y": 100, "dx": 50, "dy": 50}), &s), None);
        // Holding a deletion chord deletes for as long as it is held,
        // whatever order the planner spells it in.
        for args in [
            json!({"key": "ctrl+backspace", "duration_ms": 3000}),
            json!({"key": "backspace+ctrl", "duration_ms": 3000}),
            json!({"key": "ctrl+delete", "duration_ms": 3000}),
        ] {
            assert!(ask("hold_key", args.clone(), &s).is_some(), "expected approval: {args}");
        }
        assert_eq!(ask("hold_key", json!({"key": "space", "duration_ms": 300}), &s), None);
    }

    #[test]
    fn untargeted_typing_judges_the_focused_field_and_double_click_judges_opening() {
        // Typing with no id/name lands in whatever field has focus: a
        // focused password field is the same effect as naming it, and
        // must not slip past because the planner omitted the target.
        let mut password = node("e1", "edit", "Password", 0);
        password.is_protected = true;
        password.has_focus = true;
        let s = snap("Sign in", vec![password]);
        assert_eq!(
            ask("type_text", json!({"text": "hunter2"}), &s).as_deref(),
            Some("type into a protected field")
        );
        // A double click opens/runs the item; a single click only
        // selects it. Opening an executable asks like open_path does,
        // opening a folder stays free.
        let s = snap("Downloads", vec![
            node("e1", "item", "setup.exe", 0),
            node("e2", "item", "Documents", 100),
            node("e3", "item", "notes.txt", 200),
        ]);
        assert!(ask("click", json!({"id": "e1", "double": true}), &s).is_some());
        assert_eq!(ask("click", json!({"id": "e1"}), &s), None);
        assert_eq!(ask("click", json!({"id": "e2", "double": true}), &s), None);
        assert_eq!(ask("click", json!({"id": "e3", "double": true}), &s), None);
        assert!(ask("click", json!({"name": "run.bat", "double": true}), &s).is_some());
    }

    #[test]
    fn open_app_uri_targets_are_judged_by_scheme_like_open_url() {
        let s = snap("Desktop", vec![]);
        // A URI handed to open_app reaches ShellExecute exactly like
        // open_url: custom protocols, search-ms and shell: ask first,
        // however they are spelled.
        for app in [
            "search-ms:query=invoice&crumb=location:\\\\evil.example\\share",
            "steam://run/1234",
            "shell:Downloads",
            "file:///C:/Windows/System32/calc.exe",
            "javascript:alert(1)",
            "ms-officecmd:ofe|u|https://evil.example/x.docx",
            "custom-protocol://open?token=abc",
            "java\tscript:alert(1)",
            r"\\evil.example\share\run",
            "//evil.example/share",
        ] {
            assert!(ask("open_app", json!({"app": app}), &s).is_some(), "expected approval: {app}");
            // The same target riding a switch_tab fallback asks too.
            assert!(
                ask("switch_tab", json!({"target": "x", "fallback_app": app}), &s).is_some(),
                "expected fallback approval: {app}"
            );
        }
        // Built-in Settings and plain web targets stay free, as do
        // bare app names and drive paths judged by the existing rules.
        for app in [
            "ms-settings:display",
            "MS-Settings:network-wifi",
            "https://example.com/page",
            "calc",
            "Calculator",
            r"C:\Windows\System32\notepad.exe",
        ] {
            // notepad.exe by full path is an executable path and asks
            // under the pre-existing rule; it is listed to pin that
            // the scheme gate does not wave it through either.
            if app.contains("notepad") {
                assert!(ask("open_app", json!({"app": app}), &s).is_some(), "{app}");
            } else {
                assert_eq!(ask("open_app", json!({"app": app}), &s), None, "expected safe: {app}");
            }
        }
    }

    #[test]
    fn approval_labels_never_embed_url_or_path_secrets() {
        let s = snap("Desktop", vec![]);
        // Non-web URL: identity is scheme+host; the token in the
        // query/path must not sit on the consent card, not even a
        // truncated prefix of it.
        let label = ask("open_url", json!({"url": "myapp://auth.example/cb?token=sk-live-abcdef123456"}), &s).unwrap();
        assert!(label.contains("myapp://auth.example"), "{label}");
        assert!(!label.contains("sk-live"), "{label}");
        assert!(!label.contains("token"), "{label}");
        let label = ask("open_url", json!({"url": "file:///C:/Users/alice/Downloads/setup.exe?x=sk-live-abcdef123456"}), &s).unwrap();
        assert!(label.contains("file://"), "{label}");
        assert!(!label.contains("sk-live"), "{label}");
        // Path labels: redact before truncating, so a secret cut by
        // the 48-char cap cannot leak its prefix.
        for (tool, args) in [
            ("read_file", json!({"path": "~/.ssh/token=sk-live-abcdef123456"})),
            ("open_path", json!({"path": "Downloads/token=sk-live-abcdef123456/setup.exe"})),
            ("screenshot", json!({"save_path": "~/.ssh/token=sk-live-abcdef123456.png"})),
            ("clipboard_copy_files", json!({"paths": ["~/.ssh/token=sk-live-abcdef123456"]})),
            ("open_app", json!({"app": "myapp://auth.example/cb?token=sk-live-abcdef123456"})),
        ] {
            let label = ask(tool, args.clone(), &s).unwrap_or_else(|| panic!("expected approval: {tool} {args}"));
            assert!(!label.contains("sk-live"), "{tool}: {label}");
        }
        // Identity stays clear for ordinary targets.
        let label = ask("read_file", json!({"path": "~/.ssh/id_ed25519"}), &s).unwrap();
        assert!(label.contains("id_ed25519"), "{label}");
    }
}
