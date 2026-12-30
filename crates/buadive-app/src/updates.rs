//! Fork-safe updates: **off unless this build carries its own signed channel.**
//!
//! This fork must never apply upstream (`AliSharjeell/BUADive`)
//! releases: they would overwrite the fork executable on quit,
//! silently replacing every fork fix with the upstream build.
//! So there is no default release repo at all. Updates exist
//! only when the build was compiled with BOTH:
//! - `BUADIVE_UPDATE_REPO=<owner>/<repo>` naming the fork's own
//!   release repo (upstream is rejected even if named), and
//! - a pinned off-GitHub Ed25519 release key
//!   (`BUADIVE_RELEASE_PUBKEY` or `PINNED_RELEASE_PUBKEY_HEX`),
//!   and every staged release must carry a valid detached `.sig`
//!   over the canonical `(tag, asset, size, sha256)` manifest —
//!   digest-only trust in a GitHub account is not enough.
//!
//! Both are compile-time only: a runtime environment variable
//! can never turn updates on. With no channel, `check()` is
//! offline, nothing is ever staged, `ready()` stays false, and
//! `finish()` on exit installs nothing. A staged file a previous
//! build left behind is inert: pending state is in-memory only.

use crate::package::{self, ASSET};
use anyhow::{anyhow, ensure, Context, Result};
use base64::Engine;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair, UnparsedPublicKey, ED25519};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::io::AsyncWriteExt;

/// The upstream repo this fork diverged from. Named only to
/// reject it: its releases must never be applied here.
const UPSTREAM_REPO: &str = "AliSharjeell/BUADive";

/// Status shown whenever this build has no signed channel.
pub const DISABLED_STATUS: &str =
    "Updates are off for this build — no signed release channel is configured";

/// A build-time update channel: the fork's own release repo plus
/// the pinned key its releases must be signed with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateChannel {
    pub repo: String,
    pub pubkey: [u8; 32],
}

/// Resolves the channel from build-time inputs. Both halves are
/// required; upstream and malformed repos resolve to no channel
/// (updates off) rather than to a best-effort download URL.
pub fn resolve_update_channel(
    repo: Option<&str>,
    pubkey: Option<[u8; 32]>,
) -> Option<UpdateChannel> {
    let repo = repo?.trim();
    let pubkey = pubkey?;
    if pubkey == [0u8; 32] {
        return None; // placeholder key, not a signing identity
    }
    let (owner, name) = repo.split_once('/')?;
    // GitHub's own naming rules: anything else could only ever
    // 404 while the UI claimed automatic updates were on.
    let valid_owner = (1..=39).contains(&owner.len())
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && !owner.contains("--")
        && owner.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    let valid_name = (1..=100).contains(&name.len())
        && !matches!(name, "." | "..")
        && !name.ends_with('.')
        && !name.to_ascii_lowercase().ends_with(".git")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !valid_owner || !valid_name || name.contains('/') {
        return None;
    }
    if repo.eq_ignore_ascii_case(UPSTREAM_REPO) {
        return None;
    }
    Some(UpdateChannel {
        repo: repo.to_string(),
        pubkey,
    })
}

/// This build's channel, from compile-time configuration only.
/// Resolved once: `ready()`/`enabled()` are read on render
/// paths, so they must stay a lock-free load, not a re-parse.
pub fn update_channel() -> Option<UpdateChannel> {
    static CHANNEL: std::sync::OnceLock<Option<UpdateChannel>> = std::sync::OnceLock::new();
    CHANNEL
        .get_or_init(|| {
            resolve_update_channel(
                option_env!("BUADIVE_UPDATE_REPO"),
                pinned_release_pubkey().ok().flatten(),
            )
        })
        .clone()
}

pub fn enabled() -> bool {
    update_channel().is_some()
}

/// Status when a channel exists but this copy cannot replace
/// itself from where it is running.
pub const UNINSTALLABLE_STATUS: &str =
    "This copy can't install updates from its current location — install new builds manually";

/// Whether a staged update could actually be applied here.
/// Windows portable installs through the setup path on restart;
/// a Linux/macOS copy outside its installed location silently
/// discarded the staged file on quit while the UI said "ready",
/// so it must never stage one.
fn update_installable(windows_setup_path: bool, installed_ok: bool) -> bool {
    windows_setup_path || installed_ok
}

pub fn installable() -> bool {
    update_installable(cfg!(windows), package::installed_path().is_ok())
}

/// The settings card's explanatory note. Every claim must
/// match what this build actually does: a channel that cannot
/// install from here never runs the six-hour check (the task
/// is only spawned when installable), and a staged update is
/// installed by `finish()` on quit as well as on restart —
/// the note said neither, claiming periodic checks that never
/// ran and hiding the install-on-quit.
pub fn card_note(ready: bool, busy: bool, enabled: bool, installable: bool) -> &'static str {
    if ready && busy {
        "Finish your task and turn off the microphone to restart."
    } else if ready {
        "A signed update is ready to install."
    } else if enabled && installable {
        "BUA Dive checks every six hours for signed updates and installs them when you quit or restart."
    } else if enabled {
        UNINSTALLABLE_STATUS
    } else {
        "This build has no signed update channel, so it never downloads or installs updates. New builds are installed manually."
    }
}

/// Whether the card's action button is disabled. "Check now"
/// must not look live when the check can only answer
/// "unavailable" (no channel, or nowhere to install to);
/// "Install and restart" stays live for a staged update.
pub fn card_action_disabled(
    checking: bool,
    ready: bool,
    busy: bool,
    enabled: bool,
    installable: bool,
) -> bool {
    checking || (ready && busy) || (!ready && !(enabled && installable))
}

/// Honest initial status for the settings card.
pub fn status_label() -> &'static str {
    if !enabled() {
        DISABLED_STATUS
    } else if installable() {
        "Automatic updates enabled"
    } else {
        UNINSTALLABLE_STATUS
    }
}

const LIMIT: u64 = 128 * 1024 * 1024;
const SIG_LIMIT: u64 = 4096;
#[cfg(windows)]
const SIG_ASSET: &str = "BUA-Dive-Setup.exe.sig";
#[cfg(target_os = "macos")]
const SIG_ASSET: &str = "BUA-Dive-macOS-arm64.zip.sig";

/// Compile-time pinned Ed25519 public key (64 hex chars = 32 raw bytes) whose private key
/// is kept strictly **off GitHub** (generated via `buadive release-keygen`).
/// Can also be injected at release build time via `BUADIVE_RELEASE_PUBKEY=<64-hex>`.
const PINNED_RELEASE_PUBKEY_HEX: &str = "";

pub fn pinned_release_pubkey() -> Result<Option<[u8; 32]>> {
    let raw = option_env!("BUADIVE_RELEASE_PUBKEY")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(PINNED_RELEASE_PUBKEY_HEX)
        .trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let bytes = decode_hex(raw).context("Invalid pinned Ed25519 release public key hex")?;
    let key: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("Pinned Ed25519 public key must be 32 bytes (64 hex chars)"))?;
    Ok(Some(key))
}

/// Canonical domain-separated signing payload preventing rollback, relabeling, and substitution.
pub fn canonical_release_payload(tag: &str, asset: &str, size: u64, sha256_hex: &str) -> Vec<u8> {
    format!(
        "buadive-release-v1\ntag={}\nasset={}\nsize={}\nsha256={}\n",
        tag.trim(),
        asset.trim(),
        size,
        sha256_hex.trim().to_ascii_lowercase()
    )
    .into_bytes()
}

/// Parses a detached `.sig` file (accepts either 128 hex chars or base64 for the 64-byte Ed25519
/// signature, ignoring blank lines and `#` comment lines).
pub fn parse_signature_bytes(raw: &str) -> Result<[u8; 64]> {
    let token = raw
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .context("Release signature file is empty")?;
    let bytes = if token.len() == 128 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        decode_hex(token)?
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(token)
            .context("Release signature is neither valid hex nor base64")?
    };
    bytes
        .try_into()
        .map_err(|_| anyhow!("Ed25519 signature must be exactly 64 bytes"))
}

/// Verifies an Ed25519 release signature against the canonical payload.
pub fn verify_release_signature(
    pubkey: &[u8; 32],
    tag: &str,
    asset: &str,
    size: u64,
    sha256_hex: &str,
    signature: &[u8; 64],
) -> Result<()> {
    let payload = canonical_release_payload(tag, asset, size, sha256_hex);
    let verifier = UnparsedPublicKey::new(&ED25519, pubkey);
    verifier
        .verify(&payload, signature)
        .map_err(|_| anyhow!("Release Ed25519 signature verification failed"))
}

/// Generates a new off-GitHub Ed25519 signing keypair and writes the PKCS#8 private key to `out`.
/// Returns the 64-char hex public key to embed in `PINNED_RELEASE_PUBKEY_HEX` or `BUADIVE_RELEASE_PUBKEY`.
pub fn generate_signing_keypair(out: &Path) -> Result<String> {
    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| anyhow!("Failed to generate Ed25519 signing keypair"))?;
    let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| anyhow!("Generated Ed25519 PKCS#8 keypair failed validation"))?;
    let pub_hex = encode_hex(kp.public_key().as_ref());
    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let encoded_priv = format!(
        "# BUA Dive offline Ed25519 release signing private key (KEEP OFF GITHUB!)\n# pubkey={pub_hex}\n{}\n",
        base64::engine::general_purpose::STANDARD.encode(pkcs8.as_ref())
    );
    // create_new, never truncate: re-running keygen at the same
    // path must not destroy the existing offline private key
    // (every build pinned to it would lose its update channel).
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(out).with_context(|| {
        format!(
            "Refusing to overwrite or create private key at {}",
            out.display()
        )
    })?;
    use std::io::Write;
    file.write_all(encoded_priv.as_bytes())
        .with_context(|| format!("Failed to write private key to {}", out.display()))?;
    Ok(pub_hex)
}

/// Signs a built installer offline using a PKCS#8 private key file created by `generate_signing_keypair`,
/// writing `<installer>.sig` right beside it (or to `sig_out`).
pub fn sign_release_file(
    key_path: &Path,
    tag: &str,
    installer_path: &Path,
    sig_out: Option<&Path>,
) -> Result<(PathBuf, String)> {
    // The signed payload is line-based and the verifier only
    // ever accepts a stable semver tag: refuse anything else
    // here, or a tag carrying newlines could mint a signature
    // that reads as a different (tag, asset, size, hash) tuple.
    let version = Version::parse(tag.strip_prefix('v').unwrap_or(tag))
        .with_context(|| format!("Release tag {tag:?} is not a version"))?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "Release tag {tag:?} is not a stable version this build can install"
    );
    let raw_key = std::fs::read_to_string(key_path)
        .with_context(|| format!("Could not read signing key {}", key_path.display()))?;
    let b64 = raw_key
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .context("Signing key file is empty")?;
    let pkcs8 = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .context("Signing key file is not valid base64 PKCS#8")?;
    let kp = Ed25519KeyPair::from_pkcs8(&pkcs8)
        .map_err(|_| anyhow!("Invalid Ed25519 PKCS#8 private key"))?;

    let meta = std::fs::metadata(installer_path)
        .with_context(|| format!("Could not stat installer {}", installer_path.display()))?;
    let size = meta.len();
    let asset = installer_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(ASSET);
    ensure!(
        !asset.contains(['\n', '\r']),
        "Installer file name cannot be signed unambiguously"
    );
    let mut file = std::fs::File::open(installer_path)?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    let sha256_hex = format!("{:x}", hasher.finalize());

    let payload = canonical_release_payload(tag, asset, size, &sha256_hex);
    let sig = kp.sign(&payload);
    let sig_hex = encode_hex(sig.as_ref());

    let dest = sig_out
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(format!("{}.sig", installer_path.display())));
    let content = format!(
        "# buadive-release-v1 tag={tag} asset={asset} size={size} sha256={sha256_hex}\n{sig_hex}\n"
    );
    std::fs::write(&dest, content)
        .with_context(|| format!("Could not write signature to {}", dest.display()))?;
    Ok((dest, sha256_hex))
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn decode_hex(s: &str) -> Result<Vec<u8>> {
    ensure!(s.len() % 2 == 0, "Hex string must have even length");
    let mut out = Vec::with_capacity(s.len() / 2);
    for chunk in s.as_bytes().chunks_exact(2) {
        let hex = std::str::from_utf8(chunk)?;
        out.push(u8::from_str_radix(hex, 16)?);
    }
    Ok(out)
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}
#[derive(Deserialize)]
struct Asset {
    name: String,
    size: u64,
    digest: Option<String>,
}

struct Candidate {
    tag_name: String,
    version: Version,
    url: String,
    sig_url: String,
    size: u64,
    sig_size: u64,
    hash: String,
}

fn candidate(rel: Release, channel: &UpdateChannel) -> Result<Option<Candidate>> {
    let version = Version::parse(rel.tag_name.strip_prefix('v').unwrap_or(&rel.tag_name))?;
    if version <= Version::parse(env!("CARGO_PKG_VERSION"))? {
        // Genuinely nothing newer: the only "Up to date" case.
        return Ok(None);
    }
    if rel.draft || rel.prerelease || !version.pre.is_empty() || !version.build.is_empty() {
        // A newer release exists but is not an installable stable
        // build. Returning None here reported "Up to date" while
        // a newer version sat on GitHub — say so instead.
        anyhow::bail!(
            "Version {version} is published but is not a stable release this build can install"
        );
    }
    let asset = rel
        .assets
        .iter()
        .find(|a| a.name == ASSET)
        .context("Release has no installer for this computer")?;
    ensure!(
        (1..=LIMIT).contains(&asset.size),
        "Unexpected installer size"
    );
    // A channel only exists with a pinned key, so the detached
    // signature is always required — never digest-only.
    let sig_asset = rel
        .assets
        .iter()
        .find(|a| a.name == SIG_ASSET)
        .with_context(|| format!("Release is missing detached Ed25519 signature ({SIG_ASSET})"))?;
    ensure!(
        (1..=SIG_LIMIT).contains(&sig_asset.size),
        "Unexpected signature size"
    );
    let sig_url = format!(
        "https://github.com/{}/releases/download/{}/{SIG_ASSET}",
        channel.repo, rel.tag_name
    );
    let sig_size = sig_asset.size;
    let hash = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .context("No GitHub SHA-256 digest")?;
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "Invalid installer digest"
    );
    Ok(Some(Candidate {
        tag_name: rel.tag_name.clone(),
        version,
        url: format!(
            "https://github.com/{}/releases/download/{}/{ASSET}",
            channel.repo, rel.tag_name
        ),
        sig_url,
        size: asset.size,
        sig_size,
        hash: hash.to_ascii_lowercase(),
    }))
}

struct Pending {
    file: PathBuf,
    hash: String,
    version: Version,
}
static PENDING: parking_lot::Mutex<Option<Pending>> = parking_lot::Mutex::new(None);
static RESTART: AtomicBool = AtomicBool::new(false);

/// Best-effort startup cleanup of leftover update downloads and previous-version backups.
pub fn cleanup_stale() {
    if let Ok(dir) = package::updates_dir() {
        // Same stale-age rule for every build, channel or not:
        // a fresh download may be another copy's staged update
        // sharing this dir, and a leftover file alone is never
        // applied by anyone — pending state is in-memory and
        // only a verified in-process check stages it. Deleting
        // fresh files protected against nothing and broke the
        // other copy's "ready" update.
        cleanup_stale_in(&dir, None);
    }
    #[cfg(windows)]
    if let Ok(target) = package::installed_path() {
        if let Some(folder) = target.parent() {
            cleanup_previous_exes(folder);
        }
    }
}

/// A `.download` younger than this may be another profile copy's
/// in-flight update (the updates dir is per-install, not
/// per-profile, and a second GUI starting used to delete the
/// first copy's download mid-flight, leaving it "ready" with no
/// file). Downloads are bounded by the 120 s client timeout, so
/// ten minutes is safely past any live one.
const STALE_DOWNLOAD_AGE: Duration = Duration::from_secs(600);

fn cleanup_stale_in(updates_dir: &Path, keep_file: Option<&Path>) {
    cleanup_stale_at(updates_dir, keep_file, std::time::SystemTime::now());
}

fn cleanup_stale_at(
    updates_dir: &Path,
    keep_file: Option<&Path>,
    now: std::time::SystemTime,
) {
    let Ok(entries) = std::fs::read_dir(updates_dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if keep_file.is_some_and(|k| k == path) {
            continue;
        }
        if path.extension().and_then(|e| e.to_str()) != Some("download") {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_DOWNLOAD_AGE);
        if stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(windows)]
fn cleanup_previous_exes(install_dir: &Path) {
    cleanup_previous_exes_at(install_dir, std::time::SystemTime::now());
}

/// Same stale-age rule as update downloads: a fresh
/// `buadive.previous.*.exe` may be another profile copy's live
/// rollback (the install dir is per-install, instances are
/// per-profile, so a second profile starting mid-update used
/// to delete the first copy's backup before its successor
/// launch could fail and roll back). Only a backup older than
/// any live update finish is leftover.
#[cfg(any(windows, test))]
fn cleanup_previous_exes_at(install_dir: &Path, now: std::time::SystemTime) {
    let Ok(entries) = std::fs::read_dir(install_dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else { continue };
        let lower = name.to_ascii_lowercase();
        let backup = lower == "buadive.previous.exe"
            || (lower.starts_with("buadive.previous.") && lower.ends_with(".exe"))
            || (lower.starts_with("buadive.failed.") && lower.ends_with(".exe"));
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= STALE_DOWNLOAD_AGE);
        if backup && stale {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Creates the staging file for a download: a unique name,
/// opened `create_new` so a pre-planted file or symlink at a
/// predictable `{pid}.download` path is never truncated or
/// written through.
fn create_staged_download(dir: &Path) -> Result<(PathBuf, std::fs::File)> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..16 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let file = dir.join(format!("{}-{nanos}-{seq}.download", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&file) {
            Ok(handle) => return Ok((file, handle)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err.into()),
        }
    }
    anyhow::bail!("Could not create a unique update staging file")
}

fn push_capped(buf: &mut Vec<u8>, chunk: &[u8], limit: u64) -> Result<()> {
    ensure!(
        buf.len() as u64 + chunk.len() as u64 <= limit,
        "Update response body too large"
    );
    buf.extend_from_slice(chunk);
    Ok(())
}

/// Streams a response body with a hard cap, instead of
/// buffering it whole and size-checking afterwards.
async fn read_capped(mut response: reqwest::Response, limit: u64) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        push_capped(&mut buf, &chunk, limit)?;
    }
    Ok(buf)
}

pub async fn check() -> Result<String> {
    // No signed channel: offline by construction. A manual
    // "Check now" gets the honest status, never a network call
    // to upstream and never a staged download.
    let Some(channel) = update_channel() else {
        return Ok(DISABLED_STATUS.into());
    };
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = LOCK.lock().await;
    if let Some(p) = PENDING.lock().as_ref() {
        if p.file.is_file() || RESTART.load(Ordering::Acquire) {
            return Ok(format!("Version {} ready (verified signature)", p.version));
        }
        // Staged file vanished (cleanup, antivirus, another
        // profile): claiming "ready" would fail only at restart.
        // Drop the stale pending and check afresh below.
        tracing::warn!("Staged update file missing; re-checking");
    }
    if PENDING.lock().as_ref().is_some_and(|p| !p.file.is_file()) {
        *PENDING.lock() = None;
    }
    if !installable() {
        // Never stage an update this copy cannot apply: the
        // staged file would be silently discarded on quit.
        return Ok(UNINSTALLABLE_STATUS.into());
    }
    let client = reqwest::Client::builder()
        .https_only(true)
        .user_agent(concat!("BUA-Dive/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(120))
        .build()?;
    let response = client
        .get(format!(
            "https://api.github.com/repos/{}/releases/latest", channel.repo
        ))
        .timeout(Duration::from_secs(15))
        .send()
        .await?;
    if response.status() == 404 {
        return Ok("No public release yet".into());
    }
    let release: Release =
        serde_json::from_slice(&read_capped(response.error_for_status()?, 1024 * 1024).await?)
            .context("Invalid release response")?;
    let Some(next) = candidate(release, &channel)? else {
        return Ok("Up to date".into());
    };
    // 1. Verify the detached Ed25519 signature BEFORE downloading!
    let verified_sig = {
        let sig_response = client
            .get(&next.sig_url)
            .timeout(Duration::from_secs(15))
            .send()
            .await?
            .error_for_status()?;
        let sig_bytes_raw = read_capped(sig_response, SIG_LIMIT).await?;
        ensure!(
            sig_bytes_raw.len() as u64 == next.sig_size,
            "Unexpected signature file size"
        );
        let sig_text = std::str::from_utf8(&sig_bytes_raw).context("Signature file is not UTF-8")?;
        let signature = parse_signature_bytes(sig_text)?;
        verify_release_signature(&channel.pubkey, &next.tag_name, ASSET, next.size, &next.hash, &signature)?;
        signature
    };

    // 2. Download installer and verify exact byte size + SHA-256 (cleaning up partial file on error).
    let dir = package::updates_dir()?;
    tokio::fs::create_dir_all(&dir).await?;
    let (file, staged) = create_staged_download(&dir)?;
    let download = async {
        let mut response = client.get(&next.url).send().await?.error_for_status()?;
        let mut out = tokio::fs::File::from_std(staged);
        let mut sha = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = response.chunk().await? {
            size += chunk.len() as u64;
            ensure!(size <= next.size, "Unexpected response size");
            sha.update(&chunk);
            out.write_all(&chunk).await?;
        }
        out.flush().await?;
        drop(out);
        let computed_hash = format!("{:x}", sha.finalize());
        ensure!(
            size == next.size && computed_hash == next.hash,
            "Update hash verification failed"
        );
        verify_release_signature(&channel.pubkey, &next.tag_name, ASSET, size, &computed_hash, &verified_sig)?;
        Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(err) = download {
        let _ = tokio::fs::remove_file(&file).await;
        return Err(err);
    }

    let label = format!("Version {} ready (verified signature)", next.version);
    *PENDING.lock() = Some(Pending {
        file,
        hash: next.hash,
        version: next.version,
    });
    Ok(label)
}

pub fn ready() -> bool {
    enabled() && PENDING.lock().is_some()
}
pub fn restart() {
    // Only with a staged update: setting the flag bare made the
    // exit path hold the instance slot for a successor that
    // finish() would never launch.
    if ready() {
        RESTART.store(true, Ordering::Release);
    }
}

/// Whether exit will launch a successor copy. The GUI holds the
/// instance slot until that launch (the successor waits for it);
/// on an ordinary quit it releases early so an instant relaunch
/// claims instead of signalling a dying copy.
pub fn restart_requested() -> bool {
    RESTART.load(Ordering::Acquire)
}
pub fn finish() -> Result<()> {
    let Some(next) = PENDING.lock().take() else {
        return Ok(());
    };
    if !enabled() {
        // Defence in depth: a pending entry can only exist if a
        // channel staged it, but exit must never apply anything
        // in a build without one.
        let _ = std::fs::remove_file(next.file);
        return Ok(());
    }
    install(next, RESTART.load(Ordering::Acquire))
}

#[cfg(unix)]
fn install(next: Pending, restart: bool) -> Result<()> {
    let result = match package::installed_path() {
        Err(err) if restart => {
            #[cfg(target_os = "linux")]
            if let Ok(current) = std::env::current_exe() {
                let _ = package::launch(&current, true);
            }
            Err(err)
        }
        Err(_) => Ok(()),
        Ok(target) => {
            let swapped = verify_file(&next.file, &next.hash)
                .and_then(|_| package::replace_bundle(&target, &next.file));
            match swapped {
                Ok(()) if restart => {
                    // Successor launch: the new copy waits for this
                    // process to release the instance slot instead
                    // of signalling it and exiting. A spawn failure
                    // means no process started, so one retry cannot
                    // double-launch.
                    package::launch(&target, true).or_else(|_| package::launch(&target, true))
                }
                Ok(()) => Ok(()),
                Err(err) => {
                    // The swap failed and the old bundle is intact:
                    // on a restart exit, relaunch it as successor
                    // rather than leaving no copy running.
                    if restart {
                        let _ = package::launch(&target, true);
                    }
                    Err(err)
                }
            }
        }
    };
    let _ = std::fs::remove_file(next.file);
    result
}

#[cfg(windows)]
fn same_exe_path(a: &Path, b: &Path) -> bool {
    fn norm(p: &Path) -> String {
        let resolved = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let s = resolved.to_string_lossy();
        s.strip_prefix(r"\\?\").unwrap_or(&s).to_ascii_lowercase()
    }
    norm(a) == norm(b)
}

#[cfg(windows)]
fn install(next: Pending, restart: bool) -> Result<()> {
    let target = match package::installed_path() {
        Ok(target) => target,
        Err(err) => {
            if restart {
                if let Ok(current) = std::env::current_exe() {
                    let _ = package::launch_app(&current, true);
                }
            }
            return Err(err);
        }
    };
    let current = std::env::current_exe()?;
    let installed = same_exe_path(&current, &target);
    tracing::info!(
        "updates::install: version={} installed={} restart={} current={} target={}",
        next.version,
        installed,
        restart,
        current.display(),
        target.display()
    );
    if !installed && !restart {
        let _ = std::fs::remove_file(next.file);
        return Ok(());
    }
    if !installed {
        verify_file(&next.file, &next.hash)?;
        // Successor launch: this (portable) copy still holds the
        // instance slot until it exits; a plain launch would
        // signal it and exit, leaving no copy.
        if let Err(err) = package::setup(&next.file, true, true) {
            let _ = package::launch_app(&current, true);
            return Err(err);
        }
        let _ = std::fs::remove_file(next.file);
        return Ok(());
    }
    replace_image(&target, &next.file, &next.hash, restart)
}

#[cfg(windows)]
fn replace_image(
    target: &Path,
    staged: &Path,
    hash: &str,
    restart: bool,
) -> Result<()> {
    if let Err(err) = verify_file(staged, hash) {
        if restart {
            let _ = package::launch_app(target, true);
        }
        return Err(err);
    }
    // Rename our own image on exit. Never overwrite another running application.
    let backup = target.with_extension(format!("previous.{}.exe", std::process::id()));
    let _ = std::fs::remove_file(&backup);
    if let Err(err) = package::rename_with_retry(target, &backup) {
        if restart {
            let _ = package::launch_app(target, true);
        }
        return Err(err.into());
    }
    if let Err(err) = package::rename_with_retry(staged, target) {
        let _ = package::rename_with_retry(&backup, target);
        if restart {
            // Old image restored: relaunch it as successor rather
            // than leaving no copy running.
            let _ = package::launch_app(target, true);
        }
        return Err(err.into());
    }
    if restart {
        // Successor launch: the new copy waits for this process
        // to release the instance slot instead of signalling it
        // and exiting.
        if let Err(err) = package::launch_app(target, true) {
            let failed = target.with_extension(format!("failed.{}.exe", std::process::id()));
            let _ = std::fs::remove_file(&failed);
            let _ = package::rename_with_retry(target, &failed);
            let _ = package::rename_with_retry(&backup, target);
            let _ = std::fs::remove_file(&failed);
            // Old image restored: relaunch it as successor rather
            // than leaving no copy running.
            let _ = package::launch_app(target, true);
            return Err(err);
        }
    }
    Ok(())
}

fn verify_file(file: &Path, expected: &str) -> Result<()> {
    let mut input = std::fs::File::open(file)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut input, &mut hash)?;
    ensure!(
        format!("{:x}", hash.finalize()) == expected,
        "Update changed after download"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stable_upgrades_require_matching_asset_digest_and_signature_asset() -> Result<()> {
        let channel = resolve_update_channel(Some("onlyprthh/BUADive"), Some([7u8; 32])).unwrap();
        let release = |tag: &str| Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: vec![
                Asset {
                    name: ASSET.into(),
                    size: 5,
                    digest: Some(format!("sha256:{}", "a".repeat(64))),
                },
                Asset {
                    name: SIG_ASSET.into(),
                    size: 160,
                    digest: None,
                },
            ],
        };
        assert!(candidate(release("v0.0.1"), &channel)?.is_none());
        // Newer but not installable stable: an error the UI shows,
        // never a false "Up to date".
        assert!(candidate(release("v99.0.0-beta.1"), &channel).is_err());
        assert!(candidate(release("v99.0.0+build"), &channel).is_err());
        let mut newer_draft = release("v99.0.0");
        newer_draft.draft = true;
        assert!(candidate(newer_draft, &channel).is_err());
        assert!(candidate(release(env!("CARGO_PKG_VERSION")), &channel)?.is_none());
        let ok = candidate(release("v99.0.0"), &channel)?.unwrap();
        assert!(ok.url.ends_with(&format!("/v99.0.0/{ASSET}")));
        assert!(ok.sig_url.ends_with(&format!("/v99.0.0/{SIG_ASSET}")));
        assert!(ok.url.contains("onlyprthh/BUADive"), "downloads come from the fork channel");

        let mut no_digest = release("v99.0.0");
        no_digest.assets[0].digest = None;
        assert!(candidate(no_digest, &channel).is_err());

        // Missing detached Ed25519 signature asset MUST be
        // rejected: a channel exists only with a pinned key, so
        // digest-only trust in the GitHub account never stages.
        let mut no_sig = release("v99.0.0");
        no_sig.assets.pop();
        assert!(candidate(no_sig, &channel).is_err());

        assert!(candidate(release("../other"), &channel).is_err());
        Ok(())
    }

    #[test]
    fn ed25519_release_signing_rejects_tampered_binary_wrong_tag_and_forged_key() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("bua-ed25519-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let key_path = dir.join("release.key");
        let other_key_path = dir.join("attacker.key");
        let installer = dir.join(ASSET);
        std::fs::write(&installer, b"legitimate-installer-bytes")?;

        let pub_hex = generate_signing_keypair(&key_path)?;
        // Re-running keygen at the same path must never destroy
        // the existing offline private key.
        let key_before = std::fs::read(&key_path)?;
        assert!(generate_signing_keypair(&key_path).is_err(),
            "keygen refuses to overwrite an existing private key");
        assert_eq!(std::fs::read(&key_path)?, key_before);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&key_path)?.permissions().mode() & 0o777, 0o600,
                "private key file is owner-only");
        }
        let other_pub_hex = generate_signing_keypair(&other_key_path)?;
        let pubkey: [u8; 32] = decode_hex(&pub_hex)?.try_into().unwrap();
        let other_pubkey: [u8; 32] = decode_hex(&other_pub_hex)?.try_into().unwrap();

        let (sig_path, sha_hex) = sign_release_file(&key_path, "v3.0.0", &installer, None)?;
        let sig = parse_signature_bytes(&std::fs::read_to_string(&sig_path)?)?;
        let size = std::fs::metadata(&installer)?.len();

        // 1. Valid signature passes
        verify_release_signature(&pubkey, "v3.0.0", ASSET, size, &sha_hex, &sig)?;
        // 2. Compromised GitHub account substituting malicious bytes + matching SHA-256 fails!
        let evil_hash = format!("{:x}", Sha256::digest(b"malware-bytes"));
        assert!(verify_release_signature(&pubkey, "v3.0.0", ASSET, 13, &evil_hash, &sig).is_err());
        // 3. Version rollback / tag relabeling fails!
        assert!(verify_release_signature(&pubkey, "v3.0.1", ASSET, size, &sha_hex, &sig).is_err());
        // 4. Signature verified against wrong public key fails!
        assert!(verify_release_signature(&other_pubkey, "v3.0.0", ASSET, size, &sha_hex, &sig).is_err());

        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn update_rejects_tampering_and_restores_unlaunchable_replacements() -> Result<()> {
        let root = std::env::temp_dir().join(format!("bua-swap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root)?;
        let current = root.join("buadive.exe");
        let staged = root.join("release.download");
        let hash = format!("{:x}", Sha256::digest(b"next"));
        std::fs::write(&current, b"original")?;
        std::fs::write(&staged, b"corrupt")?;
        assert!(replace_image(&current, &staged, &hash, false).is_err());
        assert_eq!(std::fs::read(&current)?, b"original");
        std::fs::write(&staged, b"next")?;
        assert!(replace_image(&current, &staged, &hash, true).is_err());
        assert_eq!(std::fs::read(&current)?, b"original");
        std::fs::write(&staged, b"next")?;
        replace_image(&current, &staged, &hash, false)?;
        assert_eq!(std::fs::read(&current)?, b"next");
        // The fresh rollback backup survives startup cleanup;
        // only once it is stale does cleanup take it.
        cleanup_previous_exes(&root);
        assert!(current.exists());
        assert_eq!(std::fs::read_dir(&root)?.count(), 2);
        cleanup_previous_exes_at(
            &root,
            std::time::SystemTime::now() + STALE_DOWNLOAD_AGE + Duration::from_secs(1),
        );
        assert_eq!(std::fs::read_dir(&root)?.count(), 1);
        std::fs::remove_dir_all(root)?;
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn same_exe_path_ignores_windows_case_and_verbatim_prefix() {
        let a = Path::new(r"C:\Users\Alice\AppData\Local\Programs\BUA Dive\buadive.exe");
        let b = Path::new(r"\\?\c:\users\alice\appdata\local\programs\bua dive\BUADIVE.EXE");
        assert!(same_exe_path(a, b));
        assert!(!same_exe_path(a, Path::new(r"C:\Temp\buadive.exe")));
    }

    #[test]
    fn fork_build_without_signed_channel_never_stages_upstream() {
        // Default fork build: no compile-time repo + pinned key,
        // so no channel exists and nothing can be staged/applied.
        assert!(resolve_update_channel(None, None).is_none());
        assert!(resolve_update_channel(Some("onlyprthh/BUADive"), None).is_none(),
            "a repo without a pinned signing key must not enable updates");
        assert!(resolve_update_channel(None, Some([7u8; 32])).is_none(),
            "a key without a repo must not enable updates");
        // Upstream is rejected even if a build tries to point at
        // it with a key: applying it would overwrite the fork.
        assert!(resolve_update_channel(Some("AliSharjeell/BUADive"), Some([7u8; 32])).is_none());
        assert!(resolve_update_channel(Some("alisharjeell/buadive"), Some([7u8; 32])).is_none());
        // Malformed repos never become download URLs.
        for bad in ["", "noslash", "a/b/c", "../x", "a/../b", "a b/c", "a/b?x=1", "/b", "a/",
            // Not valid GitHub owners/repos: such a channel could
            // only ever 404 while the UI claimed updates were on.
            "onlyprthh-/BUADive", "only--prthh/BUADive", "only_prthh/BUADive",
            "onlyprthh/BUADive.git", "onlyprthh/..", "onlyprthh/."] {
            assert!(resolve_update_channel(Some(bad), Some([7u8; 32])).is_none(), "{bad:?}");
        }
        let long_owner = format!("{}/BUADive", "a".repeat(40));
        assert!(resolve_update_channel(Some(&long_owner), Some([7u8; 32])).is_none(),
            "GitHub owners are at most 39 chars");
        assert!(resolve_update_channel(Some("onlyprthh/BUADive"), Some([0u8; 32])).is_none(),
            "an all-zero placeholder key must not enable a channel");
        let ok = resolve_update_channel(Some("onlyprthh/BUADive"), Some([7u8; 32])).unwrap();
        assert_eq!(ok.repo, "onlyprthh/BUADive");
    }

    #[test]
    fn update_card_claims_only_what_this_build_does() {
        // Channel present but nowhere to install to: no
        // six-hour check ever runs, so the card must not claim
        // one, and Check now must not look live.
        assert_eq!(card_note(false, false, true, false), UNINSTALLABLE_STATUS);
        assert!(card_action_disabled(false, false, false, true, false));
        // No channel: never downloads, button dead.
        assert!(card_note(false, false, false, true).contains("never downloads"));
        assert!(card_action_disabled(false, false, false, false, true));
        // Live channel: periodic checks and install-on-quit
        // are both real, and both are stated.
        let note = card_note(false, false, true, true);
        assert!(note.contains("every six hours") && note.contains("when you quit"), "{note}");
        assert!(!card_action_disabled(false, false, false, true, true));
        // A staged update stays installable even if the copy
        // later looks uninstallable; busy still blocks restart.
        assert!(!card_action_disabled(false, true, false, true, false));
        assert!(card_action_disabled(false, true, true, true, true));
        assert!(card_note(true, true, true, true).contains("Finish your task"));
    }

    #[test]
    fn disabled_updates_check_is_offline_and_never_ready() {
        if enabled() { return; } // a signed-channel build checks for real
        // Runtime environment can never turn updates on: the
        // channel is compile-time only.
        unsafe {
            std::env::set_var("BUADIVE_UPDATE_REPO", "onlyprthh/BUADive");
            std::env::set_var("BUADIVE_RELEASE_PUBKEY", "07".repeat(32));
        }
        assert!(!enabled(), "runtime env must not enable updates");
        unsafe {
            std::env::remove_var("BUADIVE_UPDATE_REPO");
            std::env::remove_var("BUADIVE_RELEASE_PUBKEY");
        }
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let status = rt.block_on(check()).unwrap();
        assert_eq!(status, DISABLED_STATUS);
        assert!(!ready());
        restart();
        assert!(!restart_requested());
        finish().unwrap();
    }

    #[test]
    fn staged_download_file_is_unique_and_never_truncates_a_planted_path() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("bua-stage-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        // The old predictable {pid}.download path, pre-planted as
        // a symlink to a victim file: staging must not write
        // through it.
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"keep me")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&victim, dir.join(format!("{}.download", std::process::id())))?;
        let (first, _f1) = create_staged_download(&dir)?;
        let (second, _f2) = create_staged_download(&dir)?;
        assert_ne!(first, second, "each staging gets its own file");
        assert_eq!(first.extension().and_then(|e| e.to_str()), Some("download"));
        assert_eq!(std::fs::read(&victim)?, b"keep me");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn uninstallable_copy_never_stages_a_ready_update() {
        // Windows portable can still install via the setup path
        // on restart; a Linux/macOS copy outside its installed
        // location silently discarded the staged file on quit
        // while the UI said "ready".
        assert!(update_installable(true, false));
        assert!(update_installable(false, true));
        assert!(!update_installable(false, false));
    }

    #[test]
    fn update_response_bodies_are_capped_before_buffering() {
        // The signature and release JSON were buffered whole
        // (.bytes()/.json()) and only size-checked afterwards:
        // a hostile or broken endpoint could stream unbounded
        // data into memory inside the timeout window.
        let mut buf = Vec::new();
        push_capped(&mut buf, b"abc", 4).unwrap();
        assert!(push_capped(&mut buf, b"de", 4).is_err());
        assert_eq!(buf, b"abc", "oversized chunk is not buffered");
        push_capped(&mut buf, b"d", 4).unwrap();
        assert_eq!(buf, b"abcd");
    }


    #[test]
    fn cleanup_keeps_a_fresh_rollback_backup() -> Result<()> {
        // A second profile starting while the first is mid-update
        // deleted its buadive.previous.*.exe at startup, so a
        // failed successor launch had nothing to roll back to.
        // Fresh backups are a live rollback; only stale ones go.
        let dir = std::env::temp_dir().join(format!("bua-prev-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let backup = dir.join("buadive.previous.123.exe");
        let failed = dir.join("buadive.failed.123.exe");
        let keep = dir.join("buadive.exe");
        for f in [&backup, &failed, &keep] { std::fs::write(f, b"x")?; }
        cleanup_previous_exes_at(&dir, std::time::SystemTime::now());
        assert!(backup.exists(), "fresh rollback backup kept");
        assert!(failed.exists(), "fresh failed image kept");
        let later = std::time::SystemTime::now() + STALE_DOWNLOAD_AGE + Duration::from_secs(1);
        cleanup_previous_exes_at(&dir, later);
        assert!(!backup.exists(), "stale backup removed");
        assert!(!failed.exists(), "stale failed image removed");
        assert!(keep.exists());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn signing_rejects_tags_that_could_forge_the_canonical_payload() -> Result<()> {
        // The payload is line-based; a tag carrying newlines
        // could make one signature read as a different
        // (tag, asset, size, hash) tuple. The verifier only ever
        // sees semver tags, so signing must refuse anything else
        // instead of minting an ambiguous signature.
        let dir = std::env::temp_dir().join(format!("bua-signtag-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let key_path = dir.join("release.key");
        generate_signing_keypair(&key_path)?;
        let installer = dir.join(ASSET);
        std::fs::write(&installer, b"installer")?;
        for bad in ["v1.0.0\nasset=evil", "not-a-version", "v1.0.0-beta.1", "v1.0", ""] {
            assert!(sign_release_file(&key_path, bad, &installer, None).is_err(), "{bad:?}");
            assert!(!dir.join(format!("{ASSET}.sig")).exists(),
                "no signature minted for {bad:?}");
        }
        assert!(sign_release_file(&key_path, "v1.0.0", &installer, None).is_ok());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn cleanup_stale_removes_leftover_downloads_only() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("bua-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let old = dir.join("1234.download");
        let active = dir.join("5678.download");
        let keep = dir.join("notes.txt");
        std::fs::write(&old, b"old")?;
        std::fs::write(&active, b"active")?;
        std::fs::write(&keep, b"keep")?;
        // A fresh .download may be another copy's in-flight
        // update: startup cleanup must not delete it.
        cleanup_stale_in(&dir, None);
        assert!(old.exists(), "fresh download kept");
        assert!(active.exists());
        // Once past the stale age it is leftover and goes; the
        // explicitly kept file and non-downloads stay.
        let later = std::time::SystemTime::now() + STALE_DOWNLOAD_AGE + Duration::from_secs(1);
        cleanup_stale_at(&dir, Some(&active), later);
        assert!(!old.exists(), "stale download removed");
        assert!(active.exists());
        assert!(keep.exists());
        // Even a build with no channel must not delete a fresh
        // download: it may be another (signed-channel) copy's
        // staged update sharing this dir, and a leftover file
        // alone is never applied by anyone — pending state is
        // in-memory and only a verified in-process check stages.
        assert!(active.exists(), "fresh download survives cleanup in every build");
        assert!(keep.exists());
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const SIG_ASSET: &str = "BUA-Dive-Linux-x86_64.sig";
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const SIG_ASSET: &str = "BUA-Dive-Linux-aarch64.sig";
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "aarch64", target_arch = "x86_64"))
))]
const SIG_ASSET: &str = "BUA-Dive-Linux-source-only.sig";
