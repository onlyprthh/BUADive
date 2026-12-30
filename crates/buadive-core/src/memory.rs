use anyhow::{anyhow, Context, Result};
use chrono::{Local, NaiveDateTime, TimeZone};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct MemoryHit {
    pub file: String,
    pub heading: String,
    pub snippet: String,
    pub score: usize,
}

/// Compact working-memory entry tracking a browser tab, URL, or desktop window recently visited
/// by the user or agent so `"go back to <site/app>"` and 5–30 minute recall never lose track of open tabs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecentVisit {
    pub timestamp_epoch: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub tab_title: String,
    pub window_title: String,
    pub process_name: String,
}

/// Persistent human-readable Markdown memory & scratchpad store (`%APPDATA%\BUADive-Computer\memory\`).
///
/// Maintains:
/// - `scratchpad.md`: active working context, pending messages/drafts, multi-task state (deduplicated by heading)
/// - `memory.md`: durable timestamped long-term facts, drafts, people, preferences (searchable across 1M+ tokens)
/// - `session-log.md`: automatic rolling log of every completed turn so nothing is ever lost after diversions
/// - `notes/<topic>.md`: optional topic-specific markdown files
#[derive(Debug, Clone)]
pub struct MemoryStore {
    root: PathBuf,
}

impl Default for MemoryStore {
    fn default() -> Self {
        Self::new_default()
    }
}

impl MemoryStore {
    pub fn new_default() -> Self {
        let root = crate::AppConfig::config_path()
            .parent()
            .map(|p| p.join("memory"))
            .unwrap_or_else(|| std::env::temp_dir().join("buadive-memory"));
        let store = Self { root };
        let _ = store.ensure_initialized();
        store
    }

    pub fn in_dir(root: PathBuf) -> Self {
        let store = Self { root };
        let _ = store.ensure_initialized();
        store
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolve `path` for writing, refusing any symlink escape from
    /// the root (including a dangling symlink, whose target a write
    /// would create outside). A not-yet-existing file resolves via
    /// its parent, which must itself be inside the root.
    fn contained_path(&self, path: &Path) -> Result<PathBuf> {
        let root = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        if fs::symlink_metadata(path).is_ok() {
            let resolved = fs::canonicalize(path).map_err(|_| {
                anyhow!("invalid memory file path '{}'", path.display())
            })?;
            if !resolved.starts_with(&root) {
                return Err(anyhow!("invalid memory file path '{}'", path.display()));
            }
            return Ok(resolved);
        }
        let parent = path.parent().unwrap_or(&self.root);
        let resolved_parent = fs::canonicalize(parent).map_err(|_| {
            anyhow!("invalid memory file path '{}'", path.display())
        })?;
        if !resolved_parent.starts_with(&root) {
            return Err(anyhow!("invalid memory file path '{}'", path.display()));
        }
        Ok(resolved_parent.join(path.file_name().unwrap_or_default()))
    }

    fn ensure_initialized(&self) -> Result<()> {
        fs::create_dir_all(self.root.join("notes"))
            .with_context(|| format!("failed to create memory dir {}", self.root.display()))?;
        // A symlinked notes/ must not redirect every note outside
        // the root (reads already refuse that escape; writes too).
        let root = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        if let Ok(notes) = fs::canonicalize(self.root.join("notes")) {
            if !notes.starts_with(&root) {
                return Err(anyhow!("memory notes dir escapes the memory root"));
            }
        }
        let scratch = self.root.join("scratchpad.md");
        // symlink_metadata, not exists(): a dangling symlink reports
        // exists()==false and writing would create its target
        // outside the root.
        if fs::symlink_metadata(&scratch).is_err() {
            create_owner_only(
                &scratch,
                "# BUADive Working Scratchpad\n\nActive tasks, drafts, and mid-task context.\n",
            )?;
        }
        let mem = self.root.join("memory.md");
        if fs::symlink_metadata(&mem).is_err() {
            create_owner_only(
                &mem,
                "# BUADive Long-Term Memory\n\nSaved facts, messages, people, and notes across sessions.\n",
            )?;
        }
        Ok(())
    }

    /// Clears all saved memory (`scratchpad.md`, `memory.md`, `session-log.md`,
    /// `recent-tabs.json`, and all topic notes in `notes/`) and re-initializes clean headers.
    pub fn clear_all(&self) -> Result<usize> {
        let mut cleared = 0usize;
        for name in ["scratchpad.md", "memory.md", "session-log.md", "recent-tabs.json"] {
            let p = self.root.join(name);
            if p.is_file() && fs::remove_file(&p).is_ok() {
                cleared += 1;
            }
        }
        // Recursive, without following symlinked dirs: a nested
        // note is still the user's memory and must clear with it.
        let mut stack = vec![self.root.join("notes")];
        while let Some(dir) = stack.pop() {
            if let Ok(entries) = fs::read_dir(&dir) {
                for e in entries.flatten() {
                    let p = e.path();
                    match e.file_type() {
                        Ok(t) if t.is_dir() => stack.push(p),
                        _ if fs::remove_file(&p).is_ok() => cleared += 1,
                        _ => {}
                    }
                }
            }
        }
        self.ensure_initialized()?;
        Ok(cleared)
    }

    /// Saves or updates a Markdown entry in `scratchpad.md`, `memory.md`, or `notes/<key>.md`.
    pub fn save(&self, kind: &str, key: &str, content: &str) -> Result<String> {
        self.ensure_initialized()?;
        // One line: a key with newlines would inject extra markdown
        // headings and split its own section on the next upsert.
        let key_owned = key.split_whitespace().collect::<Vec<_>>().join(" ");
        let key = key_owned.as_str();
        let content = content.trim();
        if key.is_empty() || content.is_empty() {
            return Err(anyhow!("memory_save requires non-empty 'key' and 'content'"));
        }
        let stamp = Local::now().format("%Y-%m-%d %H:%M").to_string();
        match kind.trim().to_ascii_lowercase().as_str() {
            "scratchpad" | "scratch" | "task" => {
                let path = self.contained_path(&self.root.join("scratchpad.md"))?;
                let existing = fs::read_to_string(&path).unwrap_or_default();
                let updated = upsert_markdown_section(&existing, key, &format!("_Updated {}_\n{}", stamp, content));
                // Atomic + owner-only: a crash mid-write must not
                // truncate the whole scratchpad, and drafts in it are
                // private. Same writer the config (API keys) uses.
                crate::paths::write_atomic(&path, updated.as_bytes())?;
                Ok(format!("Saved '{}' to scratchpad.md", key))
            }
            "note" | "topic" => {
                let slug = sanitize_slug(key);
                let rel = format!("notes/{}.md", slug);
                let path = self.contained_path(&self.root.join(&rel))?;
                let mut f = open_owner_only_append(&path)?;
                writeln!(f, "\n## [{}] {}\n{}\n", stamp, key, content)?;
                Ok(format!("Saved '{}' to {}", key, rel))
            }
            _ => {
                let path = self.contained_path(&self.root.join("memory.md"))?;
                let mut f = open_owner_only_append(&path)?;
                writeln!(f, "\n## [{}] {}\n{}\n", stamp, key, content)?;
                Ok(format!("Saved '{}' to memory.md", key))
            }
        }
    }

    /// Appends a compact one-line turn checkpoint to `session-log.md` for long-horizon recall.
    pub fn append_session_turn(&self, goal: &str, summary: &str) {
        let goal = goal.trim();
        let summary = summary.trim();
        if goal.is_empty() || summary.is_empty() {
            return;
        }
        let _ = self.ensure_initialized();
        let Ok(path) = self.contained_path(&self.root.join("session-log.md")) else {
            return;
        };
        // The log is append-only forever and re-enters prompt
        // context: goals/summaries are redacted at write (a spoken
        // password or token URL must not persist), and the file is
        // rotated to its newest half past a bound so a long-lived
        // install's recall/search cost stays flat.
        rotate_session_log(&path);
        if let Ok(mut f) = open_owner_only_append(&path) {
            let stamp = Local::now().format("%Y-%m-%d %H:%M:%S");
            let g_clean = crate::redact::redact_secrets(&goal.replace(['\n', '\r'], " "));
            let s_clean = crate::redact::redact_secrets(&summary.replace(['\n', '\r'], " "));
            let _ = writeln!(f, "- [{}] **Goal**: {} | **Result**: {}", stamp, g_clean, s_clean);
        }
    }

    /// Reads one of the memory markdown files (`scratchpad.md`, `memory.md`, `session-log.md`, or `notes/<name>.md`).
    pub fn read(&self, file: &str, max_chars: usize) -> Result<String> {
        if max_chars == 0 {
            return Ok(String::new());
        }
        self.ensure_initialized()?;
        let clean = file.trim().replace('\\', "/");
        // ':' covers Windows drive paths ("C:/…", "C:…") and NTFS
        // alternate data streams, neither of which contains ".." or
        // starts with '/' yet both escape the root on the target OS.
        if clean.contains("..") || clean.starts_with('/') || clean.contains(':') {
            return Err(anyhow!("invalid memory file path '{}'", file));
        }
        let rel = if clean.is_empty() || clean.eq_ignore_ascii_case("scratchpad") {
            "scratchpad.md".to_string()
        } else if clean.eq_ignore_ascii_case("memory") {
            "memory.md".to_string()
        } else if clean.eq_ignore_ascii_case("session-log") || clean.eq_ignore_ascii_case("log") {
            "session-log.md".to_string()
        } else if clean.ends_with(".md") {
            clean
        } else {
            format!("notes/{}.md", sanitize_slug(&clean))
        };
        let path = self.root.join(&rel);
        if !path.is_file() {
            return Ok(format!("({} does not exist yet)", rel));
        }
        // Containment on the resolved path, not the spelling: a
        // symlink (or junction) inside the root must not smuggle
        // reads to files outside it.
        let root = fs::canonicalize(&self.root).unwrap_or_else(|_| self.root.clone());
        let resolved = fs::canonicalize(&path)?;
        if !resolved.starts_with(&root) {
            return Err(anyhow!("invalid memory file path '{}'", file));
        }
        // Bounded tail read: memory.md only grows, and loading it whole
        // to keep the newest `max_chars` made every recall O(file).
        // A char is at most 4 UTF-8 bytes, so a file longer than
        // 4*max_chars bytes certainly holds more than max_chars chars
        // and its last 4*max_chars bytes contain the whole tail.
        use std::io::{Read, Seek, SeekFrom};
        let mut f = fs::File::open(&resolved)?;
        let len = f.metadata()?.len();
        let window = (max_chars as u64).saturating_mul(4);
        if len <= window {
            let mut raw = String::new();
            f.read_to_string(&mut raw)?;
            let total = raw.chars().count();
            if total <= max_chars {
                return Ok(raw);
            }
            let tail: String = raw.chars().skip(total - max_chars).collect();
            return Ok(format!("…(truncated older entries)\n{}", tail));
        }
        f.seek(SeekFrom::Start(len - window))?;
        let mut bytes = Vec::with_capacity(window as usize);
        f.read_to_end(&mut bytes)?;
        // Drop a partial leading char split by the seek.
        let start = bytes
            .iter()
            .position(|b| b & 0xC0 != 0x80)
            .unwrap_or(bytes.len());
        let text = String::from_utf8_lossy(&bytes[start..]).into_owned();
        let total = text.chars().count();
        let tail: String = text.chars().skip(total.saturating_sub(max_chars)).collect();
        Ok(format!("…(truncated older entries)\n{}", tail))
    }

    /// Fast full-text keyword search across ALL `.md` files in `memory/` (including `notes/*.md`).
    pub fn search(&self, query: &str, max_hits: usize) -> Result<Vec<MemoryHit>> {
        if max_hits == 0 {
            return Ok(Vec::new());
        }
        self.ensure_initialized()?;
        // Hindi-aware tokenization: Devanagari vowel signs are
        // combining marks, so splitting on alphanumeric shattered
        // किताब into क/त/ब fragments that matched unrelated blocks.
        // normalize keeps whole words (and folds nukta/chandrabindu
        // spellings) for Hindi and Hinglish alike.
        let q_norm = crate::hindi::normalize(query);
        let mut terms: Vec<String> = Vec::new();
        for w in q_norm.split_whitespace() {
            if w.chars().count() >= 2
                && !matches!(
                    w,
                    "the" | "and" | "for" | "that" | "this" | "with" | "from" | "what" | "was" | "were" | "did"
                )
                && !terms.iter().any(|t| t == w)
            {
                terms.push(w.to_string());
            }
        }
        if terms.is_empty() {
            return Ok(Vec::new());
        }

        let mut files: Vec<(String, PathBuf)> = Vec::new();
        for name in ["scratchpad.md", "memory.md", "session-log.md"] {
            let p = self.root.join(name);
            if p.is_file() {
                files.push((name.to_string(), p));
            }
        }
        if let Ok(entries) = fs::read_dir(self.root.join("notes")) {
            for e in entries.flatten() {
                let p = e.path();
                if p.extension().and_then(|s| s.to_str()) == Some("md") {
                    if let Some(fname) = p.file_name().and_then(|s| s.to_str()) {
                        files.push((format!("notes/{}", fname), p));
                    }
                }
            }
        }

        let mut hits = Vec::new();
        for (rel, path) in files {
            // Same containment as read(): a symlinked note must not
            // smuggle outside files into search snippets.
            if self.contained_path(&path).is_err() {
                continue;
            }
            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };
            let blocks = split_markdown_blocks(&content);
            let total_blocks = blocks.len().max(1);
            for (idx, (heading, body)) in blocks.into_iter().enumerate() {
                let combined = format!("{}\n{}", heading, body);
                let norm = crate::hindi::normalize(&combined);
                let mut score = 0usize;
                for term in &terms {
                    if norm.contains(term.as_str()) {
                        score += 10;
                    }
                }
                if score == 0 {
                    continue;
                }
                if !q_norm.is_empty() && norm.contains(&q_norm) {
                    score += 25;
                }
                // Slight recency preference for newer entries in append-only files
                score += (idx * 3) / total_blocks;
                // Snippet around the first match, not the block head:
                // a long entry's head may not contain the matched
                // term at all, leaving the model nothing to act on.
                let snippet = snippet_around_match(&combined, &terms);
                hits.push(MemoryHit {
                    file: rel.clone(),
                    heading,
                    snippet,
                    score,
                });
            }
        }

        hits.sort_by(|a, b| b.score.cmp(&a.score));
        hits.truncate(max_hits);
        Ok(hits)
    }

    /// Records a visited browser tab, URL, or desktop window into `recent-tabs.json`
    /// so returning to a tab/app 5–30 minutes later resolves its exact live tab title instantly.
    pub fn record_visit(
        &self,
        url: Option<&str>,
        tab_title: &str,
        window_title: &str,
        process_name: &str,
    ) {
        let proc_low = process_name.trim().to_ascii_lowercase();
        let win_trim = window_title.trim();
        let tab_trim = tab_title.trim();
        if matches!(proc_low.as_str(), "buadive.exe" | "buadive" | "bua dive")
            || win_trim.eq_ignore_ascii_case("bua dive")
            || (tab_trim.is_empty() && win_trim.is_empty() && url.is_none())
        {
            return;
        }
        let _ = self.ensure_initialized();
        let now = Local::now().timestamp();
        let clean_url = url
            .map(str::trim)
            .filter(|u| !u.is_empty() && (u.contains("://") || u.contains('.')))
            .map(sanitize_visit_url);
        let host = clean_url.as_deref().and_then(extract_url_host);
        let effective_tab = if !tab_trim.is_empty() {
            tab_trim.to_string()
        } else {
            strip_browser_space_prefix(win_trim)
        };
        if effective_tab.eq_ignore_ascii_case("New Tab") && host.is_none() {
            return;
        }

        let mut visits = self.load_recent_visits();
        // Prune stale visits older than 6 hours
        visits.retain(|v| {
            let age = now.saturating_sub(v.timestamp_epoch);
            (-300..=6 * 3600).contains(&age)
        });

        let eff_low = effective_tab.to_lowercase();
        // Prevent cross-site pollution: never associate a URL/host from one known brand
        // (e.g. youtube.com) with a tab title that explicitly belongs to another brand (e.g. GitHub)!
        let url_brand = host
            .as_deref()
            .and_then(detect_known_site_brand)
            .or_else(|| clean_url.as_deref().and_then(detect_known_site_brand));
        let title_brand = detect_known_site_brand(&effective_tab)
            .or_else(|| detect_known_site_brand(win_trim));
        let (clean_url, host) = match (url_brand, title_brand) {
            (Some(ub), Some(tb)) if ub != tb => (None, None),
            _ => (clean_url, host),
        };

        let mut preserved_url = clean_url.clone();
        let mut preserved_host = host.clone();
        if let Some(pos) = visits.iter().position(|v| {
            let same_host = host.is_some() && v.host == host && v.tab_title.eq_ignore_ascii_case(&effective_tab);
            let same_tab = !eff_low.is_empty()
                && v.tab_title.to_lowercase() == eff_low
                && v.process_name.eq_ignore_ascii_case(process_name.trim());
            let same_url = clean_url.is_some() && v.url == clean_url;
            same_host || same_tab || same_url
        }) {
            let old = visits.remove(pos);
            let old_brand = old.host.as_deref().and_then(detect_known_site_brand);
            let old_conflicts = match (old_brand, title_brand) {
                (Some(ob), Some(tb)) if ob != tb => true,
                _ => false,
            };
            if preserved_url.is_none() && !old_conflicts {
                preserved_url = old.url;
            }
            if preserved_host.is_none() && !old_conflicts {
                preserved_host = old.host;
            }
        }

        visits.push(RecentVisit {
            timestamp_epoch: now,
            url: preserved_url,
            host: preserved_host,
            tab_title: effective_tab,
            window_title: win_trim.to_string(),
            process_name: process_name.trim().to_string(),
        });
        if visits.len() > 30 {
            let drop_n = visits.len() - 30;
            visits.drain(0..drop_n);
        }
        if let Ok(path) = self.contained_path(&self.root.join("recent-tabs.json")) {
            if let Ok(json) = serde_json::to_string_pretty(&visits) {
                let _ = crate::paths::write_atomic(&path, json.as_bytes());
            }
        }
    }

    fn load_recent_visits(&self) -> Vec<RecentVisit> {
        let path = self.root.join("recent-tabs.json");
        let mut visits: Vec<RecentVisit> = fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Vec<RecentVisit>>(&raw).ok())
            .unwrap_or_default();
        // Files written before URL sanitization may still carry
        // credentials/query tokens; never surface them again.
        for visit in &mut visits {
            if let Some(url) = &visit.url {
                visit.url = Some(sanitize_visit_url(url));
            }
        }
        visits
    }

    /// Returns recent visited tabs/windows within `max_age_secs`, newest first.
    pub fn recent_visits(&self, max_age_secs: i64, limit: usize) -> Vec<RecentVisit> {
        let now = Local::now().timestamp();
        self.load_recent_visits()
            .into_iter()
            .rev()
            .filter(|v| {
                let age = now.saturating_sub(v.timestamp_epoch);
                age >= -300 && age <= max_age_secs
            })
            .take(limit)
            .collect()
    }

    /// Returns the most recently recorded host for an exact live tab title (ignoring browser
    /// space prefixes like `"Main: "` and unread prefixes like `"(3) "`), so `switch_tab` never
    /// mistakenly switches a known `github.com` tab when looking for `"youtube"`.
    pub fn host_for_tab_title(&self, tab_title: &str) -> Option<String> {
        let target = normalize_tab_match_key(tab_title);
        if target.len() < 2 {
            return None;
        }
        for visit in self.recent_visits(6 * 3600, 30) {
            let v_tab = normalize_tab_match_key(&visit.tab_title);
            let v_win = normalize_tab_match_key(&visit.window_title);
            if v_tab == target || v_win == target {
                if let Some(h) = visit.host {
                    return Some(h);
                }
            }
        }
        None
    }

    /// Looks up recently observed tab titles matching a site name, domain, or keyword
    /// (e.g. `"youtube"` -> `["(39) lofi music"]`, `"github"` -> `["AliSharjeell/BUADive..."]`),
    /// newest first, so `switch_tab` finds existing tabs even when the tab title omits the brand name!
    pub fn lookup_recent_tab_titles(&self, query: &str) -> Vec<String> {
        let q = query.trim().to_lowercase();
        if q.len() < 2 {
            return Vec::new();
        }
        let expanded = expand_site_aliases(&q);
        let mut titles = Vec::new();
        for visit in self.recent_visits(6 * 3600, 30) {
            let haystack = format!(
                "{} {} {} {}",
                visit.url.as_deref().unwrap_or(""),
                visit.host.as_deref().unwrap_or(""),
                visit.tab_title,
                visit.window_title
            )
            .to_lowercase();
            let matched = expanded.iter().any(|term| haystack.contains(term));
            if !matched {
                continue;
            }
            if !visit.tab_title.is_empty()
                && !is_generic_tab_title(&visit.tab_title)
                && !titles.iter().any(|t: &String| t.to_lowercase() == visit.tab_title.to_lowercase())
            {
                titles.push(visit.tab_title.clone());
            }
            let stripped = strip_browser_space_prefix(&visit.window_title);
            if !stripped.is_empty()
                && !is_generic_tab_title(&stripped)
                && !titles.iter().any(|t: &String| t.to_lowercase() == stripped.to_lowercase())
            {
                titles.push(stripped);
            }
        }
        titles
    }

    /// Returns a compact, high-signal summary of working scratchpad, saved memory facts (with values!),
    /// recently visited tabs/apps, and recent session turns (last 30 minutes) for prompt injection.
    pub fn compact_prompt_context(&self, max_chars: usize) -> String {
        let mut out = String::new();
        let now = Local::now().timestamp();

        if let Some(scratch) = tail_text(&self.root.join("scratchpad.md"), 32_768) {
            let blocks = split_markdown_blocks(&scratch);
            let mut active: Vec<String> = blocks
                .into_iter()
                .filter(|(h, b)| !h.starts_with("# BUADive") && !b.trim().is_empty())
                .rev()
                .take(4)
                .map(|(h, b)| {
                    let body_short: String = b.trim().replace('\n', " ").chars().take(150).collect();
                    format!("- {}: {}", h.trim_start_matches('#').trim(), body_short)
                })
                .collect();
            active.reverse();
            if !active.is_empty() {
                out.push_str("[SCRATCHPAD (scratchpad.md)]:\n");
                out.push_str(&active.join("\n"));
                out.push('\n');
            }
        }

        if let Some(mem) = tail_text(&self.root.join("memory.md"), 32_768) {
            let blocks = split_markdown_blocks(&mem);
            let mut saved: Vec<String> = blocks
                .into_iter()
                .filter(|(h, b)| h.starts_with("## ") && !b.trim().is_empty())
                .rev()
                .take(4)
                .map(|(h, b)| {
                    let clean_h = h.trim_start_matches('#').trim();
                    let body_short: String = b.trim().replace('\n', " ").chars().take(120).collect();
                    format!("- {}: {}", clean_h, body_short)
                })
                .collect();
            saved.reverse();
            if !saved.is_empty() {
                out.push_str("[SAVED MEMORY (memory.md — use memory_search for older entries)]:\n");
                out.push_str(&saved.join("\n"));
                out.push('\n');
            }
        }

        let recent_tabs = self.recent_visits(30 * 60, 6);
        if !recent_tabs.is_empty() {
            let items: Vec<String> = recent_tabs
                .into_iter()
                .map(|v| {
                    let age = format_relative_age(now.saturating_sub(v.timestamp_epoch));
                    let title: String = v.tab_title.chars().take(36).collect();
                    if let Some(host) = v.host {
                        format!("\"{}\" ({}, {})", title, host, age)
                    } else {
                        format!("\"{}\" ({}, {})", title, v.process_name, age)
                    }
                })
                .collect();
            out.push_str("[RECENT TABS & APPS (last 30m — prefer switch_tab over opening duplicate tabs)]: ");
            out.push_str(&items.join(" | "));
            out.push('\n');
        }

        if let Some(log) = tail_text(&self.root.join("session-log.md"), 32_768) {
            let mut recent_turns: Vec<String> = log
                .lines()
                .rev()
                .filter(|l| l.starts_with("- ["))
                .filter_map(|line| {
                    let age_secs = parse_session_log_age_secs(line, now)?;
                    if age_secs > 30 * 60 {
                        return None;
                    }
                    let rest = line.split_once("] ").map(|(_, r)| r).unwrap_or(line);
                    let compact: String = rest
                        .replace("**Goal**: ", "")
                        .replace(" | **Result**: ", " -> ")
                        .chars()
                        .take(120)
                        .collect();
                    Some(format!("- [{}] {}", format_relative_age(age_secs), crate::redact::redact_secrets(&compact)))
                })
                .take(5)
                .collect();
            recent_turns.reverse();
            if !recent_turns.is_empty() {
                out.push_str("[RECENT SESSION MEMORY (last 30m)]:\n");
                out.push_str(&recent_turns.join("\n"));
                out.push('\n');
            }
        }

        if out.chars().count() > max_chars {
            out.chars().take(max_chars).collect()
        } else {
            out
        }
    }
}


/// Session-log rotation bound: past this, keep the newest half.
const SESSION_LOG_MAX_BYTES: u64 = 2 * 1024 * 1024;

fn rotate_session_log(path: &Path) {
    let Ok(meta) = fs::metadata(path) else { return };
    if meta.len() <= SESSION_LOG_MAX_BYTES {
        return;
    }
    let keep = (SESSION_LOG_MAX_BYTES / 2) as usize;
    let Some(tail) = tail_text(path, keep) else { return };
    // Start at a line boundary so no half-entry survives rotation.
    let tail = match tail.find("\n- [") {
        Some(i) => &tail[i + 1..],
        None => tail.as_str(),
    };
    let _ = crate::paths::write_atomic(path, tail.as_bytes());
}

/// Create a private memory file owner-only (0600 on Unix) from birth;
/// an existing file (or a race winner) is left exactly as it is.
fn create_owner_only(path: &Path, contents: &str) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut f) => Ok(f.write_all(contents.as_bytes())?),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Append handle for private memory files: created owner-only, and an
/// existing file left world-readable by an older build is tightened
/// on Unix (best-effort; Windows ACLs already scope %APPDATA%).
fn open_owner_only_append(path: &Path) -> Result<fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = file.metadata() {
            if meta.permissions().mode() & 0o077 != 0 {
                let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            }
        }
    }
    Ok(file)
}

fn extract_url_host(url: &str) -> Option<String> {
    let after_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    let host_port = after_scheme.split(['/', '?', '#']).next()?.trim();
    let host = host_port
        .rsplit('@')
        .next()?
        .split(':')
        .next()?
        .trim()
        .trim_start_matches("www.")
        .to_ascii_lowercase();
    if host.is_empty() || !host.contains('.') {
        None
    } else {
        Some(host)
    }
}

fn strip_browser_space_prefix(title: &str) -> String {
    let t = title.trim();
    // Dia / Arc prefix window titles with the Space name, e.g. "Main: (170) WhatsApp"
    if let Some((prefix, rest)) = t.split_once(": ") {
        if prefix.len() <= 20 && !prefix.contains("http") && !rest.trim().is_empty() {
            return rest.trim().to_string();
        }
    }
    t.to_string()
}

pub fn normalize_tab_match_key(title: &str) -> String {
    let stripped = strip_browser_space_prefix(title);
    let mut s = stripped.trim();
    // Strip leading unread counter like "(39) " or "(170) "
    if let Some(rest) = s.strip_prefix('(') {
        if let Some((digits, after)) = rest.split_once(')') {
            if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
                s = after.trim();
            }
        }
    }
    s.to_lowercase()
}

pub fn detect_known_site_brand(text: &str) -> Option<&'static str> {
    let low = text.trim().to_ascii_lowercase();
    if low.is_empty() {
        return None;
    }
    const BRANDS: &[(&str, &[&str])] = &[
        ("youtube", &["youtube.com", "youtu.be", "youtube"]),
        ("github", &["github.com", "github"]),
        ("whatsapp", &["web.whatsapp.com", "whatsapp"]),
        ("docs", &["docs.google.com", "google docs"]),
        ("sheets", &["sheets.google.com", "google sheets"]),
        ("slides", &["slides.google.com", "google slides"]),
        ("drive", &["drive.google.com", "google drive"]),
        ("gmail", &["mail.google.com", "gmail"]),
        ("excalidraw", &["excalidraw.com", "excalidraw"]),
        ("chess", &["chess.com"]),
        ("linkedin", &["linkedin.com", "linkedin"]),
        ("huggingface", &["huggingface.co", "hugging face"]),
        ("chatgpt", &["chatgpt.com", "chatgpt"]),
        ("claude", &["claude.ai"]),
        ("gemini", &["gemini.google.com"]),
        ("reddit", &["reddit.com", "reddit"]),
        ("figma", &["figma.com", "figma"]),
        ("notion", &["notion.so", "notion"]),
    ];
    for (brand, needles) in BRANDS {
        if needles.iter().any(|n| low.contains(n)) {
            return Some(*brand);
        }
    }
    None
}

fn is_generic_tab_title(title: &str) -> bool {
    let k = normalize_tab_match_key(title);
    matches!(
        k.as_str(),
        "" | "new tab" | "untitled" | "feed" | "home" | "settings" | "profile" | "dashboard" | "notifications"
    )
}

fn expand_site_aliases(q: &str) -> Vec<String> {
    let mut terms = vec![q.to_string()];
    let extras: &[&str] = match q {
        "whatsapp" | "whats app" => &["web.whatsapp.com", "whatsapp"],
        "youtube" | "you tube" | "yt" => &["youtube.com", "youtu.be", "youtube"],
        "gmail" | "google mail" | "email" | "mail" => &["mail.google.com", "gmail", "inbox"],
        "docs" | "google docs" | "google doc" => &["docs.google.com", "google docs"],
        "sheets" | "google sheets" => &["sheets.google.com", "google sheets"],
        "slides" | "google slides" => &["slides.google.com", "google slides"],
        "drive" | "google drive" => &["drive.google.com", "google drive"],
        "calendar" | "google calendar" => &["calendar.google.com", "google calendar"],
        "x" | "twitter" => &["x.com", "twitter.com", "/ x"],
        "github" | "git hub" => &["github.com", "github"],
        "excalidraw" => &["excalidraw.com", "excalidraw"],
        "linkedin" | "linked in" => &["linkedin.com", "linkedin"],
        "chess" | "chess.com" => &["chess.com", "chess"],
        "krillion" | "krillian" => &["krillion.io", "krillion"],
        "chatgpt" | "chat gpt" => &["chatgpt.com", "chatgpt"],
        "claude" => &["claude.ai", "claude"],
        "gemini" => &["gemini.google.com", "gemini"],
        "notion" => &["notion.so", "notion"],
        "figma" => &["figma.com", "figma"],
        "reddit" => &["reddit.com", "reddit"],
        "netflix" => &["netflix.com", "netflix"],
        _ => &[],
    };
    for e in extras {
        if !terms.iter().any(|t| t == e) {
            terms.push((*e).to_string());
        }
    }
    terms
}

fn format_relative_age(secs: i64) -> String {
    if secs < 60 {
        "just now".to_string()
    } else if secs < 3600 {
        format!("{}m ago", secs / 60)
    } else {
        format!("{}h ago", secs / 3600)
    }
}

fn parse_session_log_age_secs(line: &str, now_epoch: i64) -> Option<i64> {
    let inner = line.strip_prefix("- [")?;
    let (stamp, _) = inner.split_once(']')?;
    let naive = NaiveDateTime::parse_from_str(stamp.trim(), "%Y-%m-%d %H:%M:%S").ok()?;
    let dt = Local.from_local_datetime(&naive).single()?;
    Some(now_epoch.saturating_sub(dt.timestamp()))
}

fn sanitize_slug(raw: &str) -> String {
    // Unicode alphanumeric, not ASCII-only: a Hindi/Russian/Chinese
    // key used to collapse to the same "note" file as every other
    // non-ASCII topic. Path separators and Windows-invalid chars
    // are not alphanumeric and still become '-'.
    let slug: String = raw
        .chars()
        .flat_map(|c| {
            if c.is_alphanumeric() {
                c.to_lowercase().collect::<Vec<_>>()
            } else {
                vec!['-']
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "note".to_string()
    } else {
        trimmed.chars().take(48).collect::<String>().trim_end_matches('-').to_string()
    }
}

/// A stored visit URL with credentials, query and fragment removed:
/// signed/tokenized URLs must not persist in recent-tabs.json or
/// ride into prompt context. Scheme, host and path are the recall
/// signal; the rest is where secrets live.
fn sanitize_visit_url(url: &str) -> String {
    let url = url.trim();
    let no_frag = url.split('#').next().unwrap_or(url);
    let no_query = no_frag.split('?').next().unwrap_or(no_frag);
    match no_query.split_once("://") {
        Some((scheme, rest)) => {
            let (authority, path) = match rest.find('/') {
                Some(i) => (&rest[..i], &rest[i..]),
                None => (rest, ""),
            };
            let host = authority.rsplit('@').next().unwrap_or(authority);
            format!("{scheme}://{host}{path}")
        }
        None => {
            let (authority, path) = match no_query.find('/') {
                Some(i) => (&no_query[..i], &no_query[i..]),
                None => (no_query, ""),
            };
            let host = authority.rsplit('@').next().unwrap_or(authority);
            format!("{host}{path}")
        }
    }
}

/// Last `max_chars` chars of a file, bounded: compact context only
/// needs the newest blocks, but read whole append-only files on
/// every turn. Lossy on invalid UTF-8 (a crash-torn append must
/// not void recall).
fn tail_text(path: &Path, max_chars: usize) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let window = (max_chars as u64).saturating_mul(4);
    if len > window {
        f.seek(SeekFrom::Start(len - window)).ok()?;
    }
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let total = text.chars().count();
    if total > max_chars {
        Some(text.chars().skip(total - max_chars).collect())
    } else {
        Some(text)
    }
}

fn snippet_around_match(combined: &str, terms: &[String]) -> String {
    let trimmed = combined.trim();
    let low = trimmed.to_lowercase();
    let pos = terms.iter().filter_map(|t| low.find(t.as_str())).min();
    let Some(pos) = pos else {
        return trimmed.chars().take(360).collect();
    };
    let match_char = low[..pos].chars().count();
    let start = match_char.saturating_sub(80);
    let mut snippet: String = trimmed.chars().skip(start).take(360).collect();
    if start > 0 {
        snippet = format!("…{snippet}");
    }
    snippet
}

fn upsert_markdown_section(existing: &str, key: &str, new_body: &str) -> String {
    let target_header = format!("## {}", key);
    let target_low = target_header.to_ascii_lowercase();
    let lines: Vec<&str> = existing.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len() + 4);
    let mut replaced = false;
    let mut skipping = false;

    for line in lines {
        if line.starts_with("## ") {
            if skipping {
                skipping = false;
            }
            if line.trim().to_ascii_lowercase() == target_low {
                out.push(target_header.clone());
                out.push(new_body.to_string());
                out.push(String::new());
                replaced = true;
                skipping = true;
                continue;
            }
        }
        if !skipping {
            out.push(line.to_string());
        }
    }

    if !replaced {
        if !out.last().is_some_and(|l| l.trim().is_empty()) {
            out.push(String::new());
        }
        out.push(target_header);
        out.push(new_body.to_string());
        out.push(String::new());
    }
    out.join("\n")
}

fn split_markdown_blocks(content: &str) -> Vec<(String, String)> {
    let mut blocks = Vec::new();
    let mut cur_heading = String::new();
    let mut cur_body = String::new();

    for line in content.lines() {
        if line.starts_with("# ") || line.starts_with("## ") || line.starts_with("### ") {
            if !cur_heading.is_empty() || !cur_body.trim().is_empty() {
                blocks.push((cur_heading.clone(), cur_body.clone()));
            }
            cur_heading = line.trim().to_string();
            cur_body.clear();
        } else if line.starts_with("- [") {
            // Session log lines are each their own searchable unit
            if !cur_heading.is_empty() || !cur_body.trim().is_empty() {
                blocks.push((cur_heading.clone(), cur_body.clone()));
                cur_heading.clear();
                cur_body.clear();
            }
            blocks.push(("session-log".to_string(), line.to_string()));
        } else {
            cur_body.push_str(line);
            cur_body.push('\n');
        }
    }
    if !cur_heading.is_empty() || !cur_body.trim().is_empty() {
        blocks.push((cur_heading, cur_body));
    }
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unicode_memory_and_tab_search_preserve_display_case() {
        let dir = std::env::temp_dir().join(format!("buadive-unicode-{}", uuid::Uuid::new_v4()));
        let store = MemoryStore::in_dir(dir.clone());
        store.save("memory", "Встреча с Иваном", "José's café order").unwrap();
        for query in ["встреча иваном", "JOSÉ CAFÉ"] {
            let hits = store.search(query, 5).unwrap();
            assert!(hits.iter().any(|h| h.snippet.contains("José's café order")));
        }
        let title = "Москва — Википедия";
        store.record_visit(None, title, title, "firefox");
        assert_eq!(store.lookup_recent_tab_titles("москва"), [title]);
        assert_eq!(store.lookup_recent_tab_titles("ВИКИПЕДИЯ"), [title]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saves_updates_scratchpad_and_recalls_across_long_memory() {
        let dir = std::env::temp_dir().join(format!("buadive-mem-test-{}", uuid::Uuid::new_v4()));
        let store = MemoryStore::in_dir(dir.clone());

        store
            .save("memory", "Message for Ahmad", "Tell Ahmad the build ships at 8 PM sharp.")
            .unwrap();
        store
            .save("scratchpad", "Active Task", "Step 1: check Gmail, Step 2: reply to Ahmad")
            .unwrap();
        store
            .save("scratchpad", "Active Task", "Step 2: reply to Ahmad on WhatsApp")
            .unwrap();
        store.append_session_turn("Open Gmail", "Summarized 4 emails including NayaPay.");

        let scratch = store.read("scratchpad.md", 4000).unwrap();
        assert!(scratch.contains("reply to Ahmad on WhatsApp"));
        assert!(!scratch.contains("Step 1: check Gmail"));

        let hits = store.search("Ahmad build ships", 5).unwrap();
        assert!(!hits.is_empty());
        assert_eq!(hits[0].file, "memory.md");
        assert!(hits[0].snippet.contains("8 PM sharp"));

        let log_hits = store.search("NayaPay Gmail", 5).unwrap();
        assert!(log_hits.iter().any(|h| h.file == "session-log.md"));

        let ctx = store.compact_prompt_context(1400);
        assert!(ctx.contains("Active Task"));
        assert!(ctx.contains("Message for Ahmad"));
        assert!(ctx.contains("8 PM sharp"));
        assert!(ctx.contains("Open Gmail -> Summarized 4 emails"));

        // Verify recent-tabs working memory remembers URL -> non-brand tab titles!
        store.record_visit(
            Some("https://web.whatsapp.com/"),
            "WhatsApp",
            "Main: (170) WhatsApp",
            "Dia.exe",
        );
        store.record_visit(
            Some("https://www.youtube.com/watch?v=12345"),
            "(39) lofi music",
            "Main: (39) lofi music - YouTube",
            "Dia.exe",
        );
        store.record_visit(None, "BUA Dive", "BUA Dive", "buadive.exe");

        let yt_tabs = store.lookup_recent_tab_titles("youtube");
        assert!(yt_tabs.iter().any(|t| t == "(39) lofi music"));
        let wa_tabs = store.lookup_recent_tab_titles("whatsapp");
        assert!(wa_tabs.iter().any(|t| t == "WhatsApp"));

        let ctx2 = store.compact_prompt_context(1600);
        assert!(ctx2.contains("[RECENT TABS & APPS"));
        assert!(ctx2.contains("web.whatsapp.com"));
        assert!(ctx2.contains("(39) lofi music"));
        assert!(!ctx2.contains("BUA Dive"));

        // Verify clear_all wipes scratchpad, long-term memory, session log, notes, and recent tabs!
        store.save("note", "Project Ideas", "Some saved topic note").unwrap();
        let cleared = store.clear_all().unwrap();
        assert!(cleared >= 4);
        assert!(store.search("Ahmad", 5).unwrap().is_empty());
        assert!(store.recent_visits(3600, 10).is_empty());
        assert!(store.compact_prompt_context(1600).trim().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_never_escapes_the_memory_root() {
        let dir = std::env::temp_dir().join(format!("buadive-mem-escape-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!("buadive-mem-outside-{}.md", uuid::Uuid::new_v4()));
        std::fs::write(&outside, "OUTSIDE-SECRET").unwrap();
        let store = MemoryStore::in_dir(dir.clone());
        // A Windows drive path is absolute on the target OS even though
        // it contains no ".." and does not start with '/'.
        assert!(store.read("C:/Users/x/secret.md", 100).is_err());
        assert!(store.read("C:secret.md", 100).is_err());
        // A symlink planted inside notes/ must not smuggle reads out.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, dir.join("notes/escape.md")).unwrap();
            let got = store.read("notes/escape.md", 100);
            assert!(
                got.as_ref().map_or(true, |s| !s.contains("OUTSIDE-SECRET")),
                "symlink escape leaked: {got:?}"
            );
        }
        // Legitimate notes still read, tail-truncated on char boundaries.
        store.save("note", "Plan", &"नमस्ते ".repeat(50)).unwrap();
        let tail = store.read("notes/plan.md", 10).unwrap();
        assert!(tail.starts_with("…(truncated older entries)\n"), "{tail}");
        assert_eq!(tail.chars().count(), "…(truncated older entries)\n".chars().count() + 10);
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&outside);
    }

    #[test]
    fn guards_against_cross_site_tab_pollution_and_tracks_exact_hosts() {
        let dir = std::env::temp_dir().join(format!("buadive-tabguard-{}", uuid::Uuid::new_v4()));
        let store = MemoryStore::in_dir(dir.clone());

        store.record_visit(
            Some("https://www.youtube.com/@alisharjeelofficial"),
            "Ali Sharjeel",
            "Main: Ali Sharjeel - YouTube",
            "Dia.exe",
        );
        store.record_visit(
            Some("https://github.com/AliSharjeell"),
            "AliSharjeell (Ali Sharjeel)",
            "Main: AliSharjeell (Ali Sharjeel)",
            "Dia.exe",
        );
        // Attempted cross-site corruption: youtube URL paired with a GitHub title must NOT bind!
        store.record_visit(
            Some("https://www.youtube.com/"),
            "Pull requests · GitHub",
            "Main: Pull requests · GitHub",
            "Dia.exe",
        );

        assert_eq!(
            store.host_for_tab_title("AliSharjeell (Ali Sharjeel)").as_deref(),
            Some("github.com")
        );
        assert_eq!(store.host_for_tab_title("Pull requests · GitHub"), None);
        assert_eq!(
            normalize_tab_match_key("Main: (169) WhatsApp"),
            "whatsapp"
        );
        assert_ne!(
            normalize_tab_match_key("Ali Sharjeel"),
            normalize_tab_match_key("AliSharjeell (Ali Sharjeel)")
        );
        assert_eq!(detect_known_site_brand("github.com"), Some("github"));
        assert_eq!(detect_known_site_brand("https://www.youtube.com/"), Some("youtube"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hindi_notes_get_distinct_files_and_whole_word_search() {
        let dir = std::env::temp_dir().join(format!("buadive-hindi-mem-{}", uuid::Uuid::new_v4()));
        let store = MemoryStore::in_dir(dir.clone());
        // A non-ASCII key must not collapse every Hindi topic into
        // the same notes/note.md.
        store.save("note", "मेरा नोट", "पहला विषय").unwrap();
        store.save("note", "दूसरा नोट", "दूसरा विषय").unwrap();
        let first = store.read("मेरा नोट", 4000).unwrap();
        assert!(first.contains("पहला विषय") && !first.contains("दूसरा विषय"), "{first}");
        // Devanagari vowel signs are part of the word: searching
        // किताब must not match a block that merely contains the
        // fragments क / त / ब in other words.
        store.save("memory", "किताब", "मेरी किताब मेज़ पर है").unwrap();
        store.save("memory", "समय", "कल तुम कब आओगे").unwrap();
        let hits = store.search("किताब", 5).unwrap();
        assert!(hits.iter().any(|h| h.snippet.contains("किताब")), "{hits:?}");
        assert!(!hits.iter().any(|h| h.snippet.contains("कल तुम")), "{hits:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recorded_visit_urls_never_persist_credentials_or_query() {
        let dir = std::env::temp_dir().join(format!("buadive-visit-url-{}", uuid::Uuid::new_v4()));
        let store = MemoryStore::in_dir(dir.clone());
        store.record_visit(
            Some("https://user:pass-secret@example.com/path?token=query-secret#frag"),
            "Example", "Example", "firefox",
        );
        let visits = store.recent_visits(3600, 10);
        assert_eq!(visits.len(), 1);
        assert_eq!(visits[0].url.as_deref(), Some("https://example.com/path"));
        assert_eq!(visits[0].host.as_deref(), Some("example.com"));
        let raw = fs::read_to_string(dir.join("recent-tabs.json")).unwrap();
        assert!(!raw.contains("secret"), "{raw}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_log_redacts_secrets_and_scratchpad_write_is_atomic_owner_only() {
        let dir = std::env::temp_dir().join(format!("buadive-mem-redact-{}", uuid::Uuid::new_v4()));
        let store = MemoryStore::in_dir(dir.clone());
        store.append_session_turn(
            "login password=hunter2pw at https://user:pw2secret@example.com/?token=toksecret",
            "done token=toksecret",
        );
        let log = fs::read_to_string(dir.join("session-log.md")).unwrap();
        for secret in ["hunter2pw", "pw2secret", "toksecret"] {
            assert!(!log.contains(secret), "{secret} in {log}");
        }
        assert!(log.contains("example.com"), "{log}");
        store.save("scratchpad", "Task", "draft body").unwrap();
        // No temp leftovers from the atomic write.
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp-")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for name in ["scratchpad.md", "session-log.md"] {
                let mode = fs::metadata(dir.join(name)).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{name} mode {mode:o}");
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn memory_writes_never_follow_symlinks_outside_the_root() {
        let dir = std::env::temp_dir().join(format!("buadive-mem-write-{}", uuid::Uuid::new_v4()));
        let outside = std::env::temp_dir().join(format!("buadive-mem-out-{}.md", uuid::Uuid::new_v4()));
        fs::write(&outside, "OUTSIDE").unwrap();
        let store = MemoryStore::in_dir(dir.clone());
        std::os::unix::fs::symlink(&outside, dir.join("notes/plan.md")).unwrap();
        assert!(store.save("note", "Plan", "injected").is_err());
        assert_eq!(fs::read_to_string(&outside).unwrap(), "OUTSIDE");
        // Dangling symlink: exists() is false, so initialization and
        // appends used to create/write through it outside the root.
        let dangling = std::env::temp_dir().join(format!("buadive-mem-dangle-{}.md", uuid::Uuid::new_v4()));
        fs::remove_file(dir.join("memory.md")).unwrap();
        std::os::unix::fs::symlink(&dangling, dir.join("memory.md")).unwrap();
        assert!(store.save("memory", "Key", "injected").is_err());
        assert!(!dangling.exists(), "write created a file outside the root");
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_file(&outside);
        let _ = fs::remove_file(&dangling);
    }

    #[test]
    fn search_snippet_shows_the_match_and_zero_hits_means_zero() {
        let dir = std::env::temp_dir().join(format!("buadive-mem-snippet-{}", uuid::Uuid::new_v4()));
        let store = MemoryStore::in_dir(dir.clone());
        let filler = "filler ".repeat(200);
        store.save("memory", "Long", &format!("{filler}needleword at the end")).unwrap();
        let hits = store.search("needleword", 5).unwrap();
        assert!(hits.iter().any(|h| h.snippet.contains("needleword")), "{hits:?}");
        assert!(store.search("needleword", 0).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn future_visits_expire_and_clear_all_reaches_nested_notes() {
        let dir = std::env::temp_dir().join(format!("buadive-mem-future-{}", uuid::Uuid::new_v4()));
        let store = MemoryStore::in_dir(dir.clone());
        let future = Local::now().timestamp() + 86_400;
        fs::write(dir.join("recent-tabs.json"), format!(
            r#"[{{"timestamp_epoch":{future},"url":null,"host":"example.com","tab_title":"Example","window_title":"Example","process_name":"firefox"}}]"#
        )).unwrap();
        assert!(store.recent_visits(3600, 10).is_empty(),
            "a future-dated visit must not stay recent forever");
        fs::create_dir_all(dir.join("notes/sub")).unwrap();
        fs::write(dir.join("notes/sub/deep.md"), "deep").unwrap();
        store.clear_all().unwrap();
        assert!(!dir.join("notes/sub/deep.md").exists(), "nested note survived clear_all");
        let _ = fs::remove_dir_all(&dir);
    }
}
