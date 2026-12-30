//! Dive 3 Phase 5 one-command MCP client installer (`buadive connect`, inspired by Freefall).
//!
//! Atomically registers `buadive mcp` in Claude Code, Codex, Antigravity, Cursor, OpenCode,
//! or T3 Code JSON MCP config files with UTF-8 BOM stripping and `--dry-run` preview.

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum McpClient {
    Claude,
    Codex,
    Antigravity,
    Cursor,
    OpenCode,
}

impl McpClient {
    pub const ALL: [Self; 5] = [
        Self::Claude,
        Self::Codex,
        Self::Antigravity,
        Self::Cursor,
        Self::OpenCode,
    ];

    pub fn from_str_loose(s: &str) -> Result<Vec<Self>> {
        match s.trim().to_ascii_lowercase().as_str() {
            "all" => Ok(Self::ALL.to_vec()),
            "claude" | "claude-code" => Ok(vec![Self::Claude]),
            "codex" => Ok(vec![Self::Codex]),
            "antigravity" | "agy" => Ok(vec![Self::Antigravity]),
            "cursor" => Ok(vec![Self::Cursor]),
            "opencode" => Ok(vec![Self::OpenCode]),
            other => Err(anyhow!(
                "Unknown client '{other}'. Supported: claude, codex, antigravity, cursor, opencode, all"
            )),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Cursor => "Cursor",
            Self::OpenCode => "OpenCode",
        }
    }

    pub fn config_path_in(self, home: &Path) -> PathBuf {
        match self {
            Self::Claude => home.join(".claude.json"),
            Self::Codex => home.join(".codex").join("mcp.json"),
            Self::Antigravity => home.join(".gemini").join("antigravity").join("mcp_config.json"),
            Self::Cursor => home.join(".cursor").join("mcp.json"),
            Self::OpenCode => home.join(".config").join("opencode").join("mcp.json"),
        }
    }
}

/// Inserts or updates `mcpServers.buadive` inside a client JSON config file cleanly
/// (strips any UTF-8 BOM, preserves all existing keys, writes atomically via temp file + rename).
pub fn upsert_mcp_config(path: &Path, exe_path: &Path, dry_run: bool) -> Result<String> {
    let mut root: Value = if path.is_file() {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("Could not read {}", path.display()))?;
        let cleaned = raw.trim_start_matches('\u{feff}').trim();
        if cleaned.is_empty() {
            json!({})
        } else {
            serde_json::from_str(cleaned)
                .with_context(|| format!("Existing JSON in {} is malformed", path.display()))?
        }
    } else {
        json!({})
    };

    let obj = root
        .as_object_mut()
        .ok_or_else(|| anyhow!("Config {} must contain a JSON object at top level", path.display()))?;
    let servers = obj
        .entry("mcpServers".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    let servers_obj = servers
        .as_object_mut()
        .ok_or_else(|| anyhow!("'mcpServers' in {} is not a JSON object", path.display()))?;

    servers_obj.insert(
        "buadive".to_string(),
        json!({
            "command": exe_path.to_string_lossy(),
            "args": ["mcp"]
        }),
    );

    let formatted = serde_json::to_string_pretty(&root)?;
    if !dry_run {
        // Write through a symlinked config (dotfiles setups) to its
        // target: renaming over the link would silently replace it
        // with a regular file and fork the user's config.
        let target = if std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
        } else {
            path.to_path_buf()
        };
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = target.with_extension(format!("{}.tmp", std::process::id()));
        std::fs::write(&tmp, format!("{formatted}\n"))?;
        // MCP configs routinely hold other servers' API keys in
        // env blocks. The temp file is created with default
        // permissions, so renaming it over a 0600 config would
        // silently widen access to those secrets: carry the
        // existing file's permissions onto the replacement.
        #[cfg(unix)]
        if let Ok(meta) = std::fs::metadata(&target) {
            let _ = std::fs::set_permissions(&tmp, meta.permissions());
        }
        std::fs::rename(&tmp, &target)?;
    }
    Ok(formatted)
}

pub fn run_connect(client_arg: &str, dry_run: bool) -> Result<()> {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("Could not determine home directory (USERPROFILE/HOME unset)"))?;
    let exe = std::env::current_exe().context("Could not locate buadive.exe")?;
    let clients = McpClient::from_str_loose(client_arg)?;

    for client in clients {
        let cfg_path = client.config_path_in(&home);
        let preview = upsert_mcp_config(&cfg_path, &exe, dry_run)?;
        if dry_run {
            println!(
                "[dry-run] Would register BUA Dive MCP in {} ({}):\n{}\n",
                client.label(),
                cfg_path.display(),
                preview
            );
        } else {
            println!(
                "Connected {} → {} (command: {} mcp)",
                client.label(),
                cfg_path.display(),
                exe.display()
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upserts_buadive_mcp_preserving_existing_servers_and_stripping_utf8_bom() {
        let dir = std::env::temp_dir().join(format!("bua-connect-{}", std::process::id()));
        let cfg = McpClient::Cursor.config_path_in(&dir);
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        // Seed with UTF-8 BOM and an existing MCP server
        std::fs::write(
            &cfg,
            "\u{feff}{\"theme\":\"dark\",\"mcpServers\":{\"other\":{\"command\":\"node\"}}}",
        )
        .unwrap();

        let exe = PathBuf::from(r"C:\Program Files\BUA Dive\buadive.exe");
        // Dry-run leaves disk untouched
        let dry = upsert_mcp_config(&cfg, &exe, true).unwrap();
        assert!(dry.contains("\"buadive\""));
        let disk_before = std::fs::read_to_string(&cfg).unwrap();
        assert!(!disk_before.contains("\"buadive\""));

        // Real write updates atomically and preserves `theme` and `other`
        upsert_mcp_config(&cfg, &exe, false).unwrap();
        let written: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(written["theme"], "dark");
        assert_eq!(written["mcpServers"]["other"]["command"], "node");
        assert_eq!(written["mcpServers"]["buadive"]["args"], json!(["mcp"]));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[test]
    fn upsert_preserves_config_permissions_and_symlink_target() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("bua-connect-perm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.json");
        std::fs::write(&real, "{\"mcpServers\":{\"other\":{\"env\":{\"KEY\":\"x\"}}}}").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("mcp.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        upsert_mcp_config(&link, Path::new("/opt/buadive"), false).unwrap();
        assert!(
            std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink(),
            "symlink not replaced by a regular file"
        );
        assert_eq!(
            std::fs::metadata(&real).unwrap().mode() & 0o777,
            0o600,
            "0600 config (other servers' keys) not widened by the rename"
        );
        assert!(std::fs::read_to_string(&real).unwrap().contains("buadive"));
        let _ = std::fs::remove_dir_all(dir);
    }
}
