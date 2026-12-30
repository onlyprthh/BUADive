use crate::acp::WarmAcpClient;
use crate::byok::WarmByokClient;
use crate::claude_stream::WarmClaudeClient;
use crate::cli_runners::{run_cli_turn_with_opts, CliTurnOptions};
use crate::codex_app::WarmCodexClient;
use crate::readiness::{ReadinessCache, ReadinessKey, DEFERRED_PROBE_PREFIX};
use crate::types::{ProviderCapabilities, TurnDelta, TurnRequest, TurnResponse};
use anyhow::Result;
use buadive_core::{ByokConfig, NetworkMonitor, ProviderKind, ReasoningEffort};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex, Notify};

/// One CLI scope's cancel signal: the Notify wakes a running
/// one-shot turn, the generation latches the cancel for a turn
/// still connecting — notify_waiters alone has no memory, so a
/// Stop landing during a cold connect was lost and the fallback
/// turn it fell through to ran anyway.
struct CliCancelScope {
    notify: Arc<Notify>,
    generation: AtomicU64,
}

impl CliCancelScope {
    fn cancel(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

/// Unified multi-subscription BYOS + BYOK provider engine with persistent warm sessions across
/// Antigravity/Cursor/Kiro/OpenCode (ACP), Codex (`app-server`), Claude (`stream-json`),
/// BYOK HTTP/2 SSE + prompt caching, and Grok session persistence.
#[derive(Clone)]
pub struct ProviderEngine {
    isolated: bool,
    account: Option<uuid::Uuid>,
    warm_acp: Arc<Mutex<HashMap<(ProviderKind, Option<uuid::Uuid>), Arc<WarmAcpClient>>>>,
    warm_codex: Arc<Mutex<HashMap<Option<uuid::Uuid>, Arc<WarmCodexClient>>>>,
    warm_claude: Arc<Mutex<HashMap<Option<uuid::Uuid>, Arc<WarmClaudeClient>>>>,
    warm_byok: Arc<WarmByokClient>,
    grok_sessions: Arc<Mutex<HashMap<Option<uuid::Uuid>, String>>>,
    opencode_sessions: Arc<Mutex<HashMap<Option<uuid::Uuid>, String>>>,
    /// CLI-fallback cancel signals keyed by (kind, account): one
    /// global Notify let Stop on one provider kill another
    /// provider's (or account's) CLI turn sharing the engine.
    cli_cancel: Arc<parking_lot::Mutex<HashMap<(ProviderKind, Option<uuid::Uuid>), Arc<CliCancelScope>>>>,
    readiness: ReadinessCache,
    conn_generations: Arc<parking_lot::Mutex<HashMap<(ProviderKind, Option<uuid::Uuid>), u64>>>,
    network: NetworkMonitor,
    /// Active first-time CLI cold-start entries keyed by unique guard ID so concurrent / out-of-order
    /// warm-ups or provider switches can NEVER leave a stale `"Starting …"` banner stuck!
    active_startups: Arc<parking_lot::Mutex<Vec<(u64, ProviderKind, String)>>>,
    next_startup_id: Arc<AtomicU64>,
    startup_notify: Arc<parking_lot::RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>,
    /// Serializes cold connects per scope only (warm path never
    /// touches it): concurrent warm-up + first turn for one scope
    /// otherwise both spawn a CLI process and the loser's process
    /// leaks, never shut down, holding the account's auth/session.
    /// Per (kind, account), so a slow Codex cold start never blocks
    /// an unrelated Claude/ACP connect behind it.
    connect_locks:
        Arc<parking_lot::Mutex<HashMap<(ProviderKind, Option<uuid::Uuid>), Arc<Mutex<()>>>>>,
}

impl Default for ProviderEngine {
    fn default() -> Self {
        Self {
            isolated: false,
            account: None,
            warm_acp: Arc::new(Mutex::new(HashMap::new())),
            warm_codex: Arc::new(Mutex::new(HashMap::new())),
            warm_claude: Arc::new(Mutex::new(HashMap::new())),
            warm_byok: Arc::new(WarmByokClient::new()),
            grok_sessions: Arc::new(Mutex::new(HashMap::new())),
            opencode_sessions: Arc::new(Mutex::new(HashMap::new())),
            cli_cancel: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            readiness: ReadinessCache::new(),
            conn_generations: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            network: NetworkMonitor::new(),
            active_startups: Arc::new(parking_lot::Mutex::new(Vec::new())),
            next_startup_id: Arc::new(AtomicU64::new(1)),
            startup_notify: Arc::new(parking_lot::RwLock::new(None)),
            connect_locks: Arc::new(parking_lot::Mutex::new(HashMap::new())),
        }
    }
}

struct StartupStatusGuard {
    id: u64,
    active: Arc<parking_lot::Mutex<Vec<(u64, ProviderKind, String)>>>,
    notify: Arc<parking_lot::RwLock<Option<Arc<dyn Fn() + Send + Sync>>>>,
}

impl Drop for StartupStatusGuard {
    fn drop(&mut self) {
        self.active.lock().retain(|(eid, _, _)| *eid != self.id);
        if let Some(cb) = self.notify.read().clone() {
            cb();
        }
    }
}

impl ProviderEngine {
    pub fn with_cli_isolation(mut self, enabled: bool) -> Self {
        self.isolated = enabled;
        self
    }

    pub fn for_account(&self, account: Option<uuid::Uuid>) -> Self {
        Self {
            isolated: self.isolated,
            account,
            warm_acp: self.warm_acp.clone(),
            warm_codex: self.warm_codex.clone(),
            warm_claude: self.warm_claude.clone(),
            warm_byok: self.warm_byok.clone(),
            grok_sessions: self.grok_sessions.clone(),
            opencode_sessions: self.opencode_sessions.clone(),
            cli_cancel: self.cli_cancel.clone(),
            readiness: self.readiness.clone(),
            conn_generations: self.conn_generations.clone(),
            network: self.network.clone(),
            active_startups: self.active_startups.clone(),
            next_startup_id: self.next_startup_id.clone(),
            startup_notify: self.startup_notify.clone(),
            connect_locks: self.connect_locks.clone(),
        }
    }

    /// Registers a lightweight wakeup callback invoked whenever first-time CLI cold-start status changes.
    pub fn set_startup_notify<F>(&self, f: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        *self.startup_notify.write() = Some(Arc::new(f));
    }

    /// Returns the most recent active CLI cold-start label, or `None` once all boots finish.
    pub fn startup_status(&self) -> Option<String> {
        self.active_startups
            .lock()
            .last()
            .map(|(_, _, lbl)| lbl.clone())
    }

    /// Returns the active CLI cold-start label ONLY if `kind` is currently cold-booting.
    pub fn startup_status_for(&self, kind: &ProviderKind) -> Option<String> {
        self.active_startups
            .lock()
            .iter()
            .rev()
            .find(|(_, k, _)| k == kind)
            .map(|(_, _, lbl)| lbl.clone())
    }

    /// Human-friendly label shown when a local subscription CLI is booting for the first time.
    pub fn cli_startup_label(kind: &ProviderKind) -> Option<&'static str> {
        match kind {
            ProviderKind::Antigravity => Some("Starting agy acp…"),
            ProviderKind::Codex => Some("Starting Codex CLI…"),
            ProviderKind::Claude => Some("Starting Claude CLI…"),
            ProviderKind::Cursor => Some("Starting Cursor CLI…"),
            ProviderKind::OpenCode => Some("Starting OpenCode CLI…"),
            ProviderKind::Kiro => Some("Starting Kiro CLI…"),
            ProviderKind::Grok => Some("Starting Grok CLI…"),
            ProviderKind::Pi => Some("Starting Pi CLI…"),
            ProviderKind::OpenAiByok | ProviderKind::NvidiaByok | ProviderKind::AnthropicByok | ProviderKind::GeminiByok | ProviderKind::FreebuffByok => None,
        }
    }

    /// Returns `true` if the provider already has a warm, alive persistent CLI process (or is BYOK).
    pub async fn is_cli_warm(&self, kind: &ProviderKind) -> bool {
        if kind.is_byok() {
            return true;
        }
        if matches!(kind, ProviderKind::Codex) {
            let guard = self.warm_codex.lock().await;
            return match guard.get(&self.account) {
                Some(c) if c.isolated != self.isolated => false,
                Some(c) => c.is_alive().await,
                None => false,
            };
        }
        if matches!(kind, ProviderKind::Claude) {
            return self
                .warm_claude
                .lock()
                .await
                .get(&self.account)
                .is_some_and(|c| c.isolated == self.isolated);
        }
        if is_acp_provider(kind) {
            let guard = self.warm_acp.lock().await;
            return match guard.get(&(kind.clone(), self.account)) {
                Some(c) => c.is_alive().await,
                None => false,
            };
        }
        false
    }

    fn begin_startup_status(
        &self,
        kind: ProviderKind,
        label: impl Into<String>,
    ) -> StartupStatusGuard {
        let id = self.next_startup_id.fetch_add(1, Ordering::Relaxed);
        self.active_startups.lock().push((id, kind, label.into()));
        if let Some(cb) = self.startup_notify.read().clone() {
            cb();
        }
        StartupStatusGuard {
            id,
            active: Arc::clone(&self.active_startups),
            notify: Arc::clone(&self.startup_notify),
        }
    }

    pub fn capabilities(kind: &ProviderKind) -> ProviderCapabilities {
        ProviderCapabilities::for_kind(kind)
    }

    /// Supply a network monitor with custom probe endpoints for isolated deployments and tests.
    pub fn with_network_monitor(mut self, monitor: NetworkMonitor) -> Self {
        self.network = monitor;
        self
    }

    pub fn network_monitor(&self) -> &NetworkMonitor {
        &self.network
    }

    pub fn connection_generation(&self, kind: &ProviderKind) -> u64 {
        *self
            .conn_generations
            .lock()
            .get(&(kind.clone(), self.account))
            .unwrap_or(&0)
    }

    fn bump_connection_generation(&self, kind: &ProviderKind) -> u64 {
        let mut guard = self.conn_generations.lock();
        let entry = guard.entry((kind.clone(), self.account)).or_insert(0);
        *entry = entry.saturating_add(1);
        *entry
    }

    fn cli_cancel_scope(&self, kind: &ProviderKind) -> Arc<CliCancelScope> {
        self.cli_cancel
            .lock()
            .entry((kind.clone(), self.account))
            .or_insert_with(|| {
                Arc::new(CliCancelScope {
                    notify: Arc::new(Notify::new()),
                    generation: AtomicU64::new(0),
                })
            })
            .clone()
    }

    fn cli_cancel_for(&self, kind: &ProviderKind) -> Arc<Notify> {
        Arc::clone(&self.cli_cancel_scope(kind).notify)
    }

    fn cancel_cli_scope(&self, kind: &ProviderKind) {
        self.cli_cancel_scope(kind).cancel();
    }

    fn connect_lock_for(&self, kind: &ProviderKind) -> Arc<Mutex<()>> {
        self.connect_locks
            .lock()
            .entry((kind.clone(), self.account))
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub fn readiness_key(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        effort: ReasoningEffort,
        codex_fast: bool,
    ) -> ReadinessKey {
        let key = ReadinessKey::build(
            kind.clone(),
            self.account,
            byok,
            model,
            effort,
            self.connection_generation(kind),
        );
        let key = ReadinessKey {
            codex_fast: codex_fast && matches!(kind, ProviderKind::Codex),
            isolated: self.isolated && kind.supports_cli_isolation(),
            ..key
        };
        key
    }

    pub fn is_ready_cached(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        effort: ReasoningEffort,
        codex_fast: bool,
        ttl: Duration,
    ) -> bool {
        let key = self.readiness_key(kind, byok, model, effort, codex_fast);
        self.readiness.fresh_ready(&key, ttl).is_some()
    }

    pub fn mark_ready(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        effort: ReasoningEffort,
        codex_fast: bool,
        latency_ms: u64,
    ) {
        let key = self.readiness_key(kind, byok, model, effort, codex_fast);
        self.readiness.mark_ready(key, latency_ms);
    }

    pub fn invalidate_readiness(&self, kind: &ProviderKind) {
        self.readiness.invalidate_account(kind, self.account);
    }

    /// Coalesced scoped readiness verification: reuses a fresh acknowledgement from the same
    /// session/model/endpoint/generation, coalesces concurrent checks, and holds desktop actions
    /// when readiness is unknown or fails.
    pub async fn ensure_ready<F>(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        effort: ReasoningEffort,
        codex_fast: bool,
        ttl: Duration,
        validate_reply: F,
    ) -> Result<(u64, bool), String>
    where
        F: Fn(&str) -> bool + Send + Sync,
    {
        if model.trim().is_empty() {
            return Err("No model selected. Choose a model in Settings.".into());
        }
        let key = self.readiness_key(kind, byok, model, effort, codex_fast);
        let codex_fast = key.codex_fast;
        let engine = self.clone();
        let kind_owned = kind.clone();
        let byok_owned = byok.clone();
        let model_owned = model.to_string();
        self.readiness
            .check_coalesced(key, ttl, || async move {
                let started = Instant::now();
                // The connection check never thinks: thinking only delays
                // the acknowledgement or eats a small cap into an empty
                // reply. The readiness key still records the real effort.
                let probe = TurnRequest {
                    model: model_owned.clone(),
                    effort: if kind_owned.is_byok() { ReasoningEffort::None } else { effort },
                    codex_fast,
                    new_session: true,
                    system_prompt: "No tools. Respond only to this connection check.".into(),
                    prompt: r#"Connection check only. No actions. Return exactly {"done":"READY"}."#
                        .into(),
                    images: vec![],
                };
                // Hosted BYOK models (NVIDIA NIM especially) cold-start well
                // past the CLI probe budget; a timeout here reads as "connection
                // error" even though the key and model are fine.
                if kind_owned.is_byok() {
                    // Stateless sidecar probe: a send_turn probe carries
                    // new_session, which wipes the live session's history,
                    // and its timeout path cancels in-flight work — a
                    // readiness check must do neither to a running task.
                    // It still warms the same HTTP pool the turn will use.
                    return match engine
                        .warm_byok
                        .run_readiness_probe(
                            engine.account,
                            &kind_owned,
                            &byok_owned,
                            &probe.model,
                            &probe.system_prompt,
                            &probe.prompt,
                            Duration::from_secs(45),
                        )
                        .await
                    {
                        Ok(Some(text)) if validate_reply(&text) => {
                            Ok(started.elapsed().as_millis() as u64)
                        }
                        Ok(Some(text)) => Err(invalid_probe_reply_error(&text)),
                        // A live turn owns this account+kind's quota pool
                        // right now; the probe deferred/yielded instead of
                        // competing with it (and possibly 429ing it). Not
                        // cached as ready or failed (the prefix is how
                        // `check_coalesced` knows to skip invalidation):
                        // the next check after the turn probes for real.
                        Ok(None) => Err(format!(
                            "{DEFERRED_PROBE_PREFIX} while a turn is running; \
                             it will re-check after the turn."
                        )),
                        Err(e) => Err(format!("{e:#}")),
                    };
                }
                match tokio::time::timeout(
                    Duration::from_secs(18),
                    engine.send_turn(&kind_owned, &byok_owned, &probe, None),
                )
                .await
                {
                    Ok(Ok(resp)) if validate_reply(&resp.raw_text) => {
                        Ok(started.elapsed().as_millis() as u64)
                    }
                    Ok(Ok(resp)) => Err(invalid_probe_reply_error(&resp.raw_text)),
                    Ok(Err(e)) => Err(format!("{e:#}")),
                    Err(_) => {
                        engine.cancel_inflight(&kind_owned).await;
                        Err("Model check timed out.".into())
                    }
                }
            })
            .await
    }

    pub async fn disconnect(&self, kind: &ProviderKind) {
        self.bump_connection_generation(kind);
        self.invalidate_readiness(kind);
        if kind.is_byok() {
            // Disconnect is sign-out/setup/account-removal: like the CLI
            // branches below shutting their client down, it must stop
            // this scope's in-flight turn/probe/compaction, not just
            // drop its history while it keeps spending the old
            // credentials' quota. Other scopes are untouched.
            self.warm_byok.cancel_inflight(self.account, kind);
            self.warm_byok.reset_session(self.account, kind).await;
            return;
        }
        // Every CLI kind's in-flight turn is reachable through
        // cli_cancel — Grok/Pi/OpenCode one-shots and the
        // Codex/Claude fallbacks included. Disconnect must stop
        // it, not only shut the warm client down while a fallback
        // turn keeps spending the signed-out account.
        self.cancel_cli_scope(kind);
        if matches!(kind, ProviderKind::Codex) {
            if let Some(client) = self.warm_codex.lock().await.remove(&self.account) {
                client.shutdown().await;
            }
            return;
        }
        if matches!(kind, ProviderKind::Claude) {
            if let Some(client) = self.warm_claude.lock().await.remove(&self.account) {
                client.shutdown().await;
            }
            return;
        }
        if matches!(kind, ProviderKind::Grok) {
            self.grok_sessions.lock().await.remove(&self.account);
        }
        if matches!(kind, ProviderKind::OpenCode) {
            self.opencode_sessions.lock().await.remove(&self.account);
        }
        if let Some(client) = self.warm_acp.lock().await.remove(&(kind.clone(), self.account)) {
            client.shutdown().await;
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Pre-warms a persistent provider (`agy acp`, `codex app-server`, `claude stream-json`,
    /// `opencode acp`, `cursor-agent acp`, `kiro-cli acp`) AND a standby configured session/thread
    /// in the background so Turn 1 has 0ms startup overhead!
    pub async fn warm_up_session(
        &self,
        kind: ProviderKind,
        model: &str,
        effort: ReasoningEffort,
        system_prompt: &str,
    ) -> Result<()> {
        let cold = !self.is_cli_warm(&kind).await;
        let _boot = if cold {
            Self::cli_startup_label(&kind).map(|lbl| self.begin_startup_status(kind.clone(), lbl))
        } else {
            None
        };
        if matches!(kind, ProviderKind::Codex) {
            let client = self.get_or_connect_codex().await?;
            client.prewarm_session(model, effort, system_prompt).await?;
            return Ok(());
        }
        if matches!(kind, ProviderKind::Claude) {
            let client = self.get_or_create_claude().await?;
            client.prewarm_session(model, effort).await?;
            return Ok(());
        }
        if is_acp_provider(&kind) {
            let client = self.get_or_connect_acp(kind).await?;
            client.prewarm_session(model, effort, system_prompt).await?;
        }
        Ok(())
    }

    /// Pre-warms a persistent provider process in the background.
    pub async fn warm_up(&self, kind: ProviderKind) -> Result<()> {
        if matches!(kind, ProviderKind::Codex) {
            let _ = self.get_or_connect_codex().await?;
            return Ok(());
        }
        if matches!(kind, ProviderKind::Claude) {
            let _ = self.get_or_create_claude().await?;
            return Ok(());
        }
        if is_acp_provider(&kind) {
            let _ = self.get_or_connect_acp(kind).await?;
        }
        Ok(())
    }

    /// Runs a lightweight background compaction prompt on an isolated sidecar session
    /// (ACP sidecar `sessionId` or lock-free BYOK HTTP/2 call) without blocking or interfering
    /// with the main active agent turn. Compaction is the lowest-priority
    /// work on its account+kind quota pool: BYOK compaction waits for an
    /// idle gap, yields mid-run to a live turn/readiness probe, and
    /// retries after (see `WarmByokClient::run_compaction_prompt`); ACP
    /// compaction likewise defers, yields mid-run to a live prompt
    /// (cancelling its sidecar session server-side), and retries.
    /// Returns `Ok(None)` cleanly on providers without sidecar support
    /// and when deferral outlasts its total deadline.
    pub async fn compact_context(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        model: &str,
        system_prompt: &str,
        prompt: &str,
    ) -> Result<Option<String>> {
        if kind.is_byok() {
            let text = self
                .warm_byok
                .run_compaction_prompt(self.account, kind, byok, model, system_prompt, prompt)
                .await?;
            return Ok(text.filter(|t| !t.trim().is_empty()));
        }
        if is_acp_provider(kind) {
            let client = self.get_or_connect_acp(kind.clone()).await?;
            // Compaction never thinks (BYOK parity): background
            // bookkeeping at Low only delays the summary past the
            // rollover it was launched for.
            let text = client
                .run_sidecar_prompt_deferred(model, ReasoningEffort::None, system_prompt, prompt)
                .await?;
            return Ok(text.filter(|t| !t.trim().is_empty()));
        }
        Ok(None)
    }

    /// Why another Gemini model took the last turn, if one did.
    pub fn take_handover(&self) -> Option<String> {
        self.warm_byok.take_handover(self.account)
    }

    /// Precise form: only this kind's note, so a concurrent kind's
    /// handover is neither misattributed nor drained by this turn.
    pub fn take_handover_for(&self, kind: &ProviderKind) -> Option<String> {
        self.warm_byok.take_handover_for(self.account, kind)
    }

    pub async fn send_turn(
        &self,
        kind: &ProviderKind,
        byok: &ByokConfig,
        req: &TurnRequest,
        delta_tx: Option<mpsc::UnboundedSender<TurnDelta>>,
    ) -> Result<TurnResponse> {
        if kind.is_byok() {
            return self.warm_byok.send_turn(self.account, kind, byok, req, delta_tx).await;
        }
        // Latched cancel: a Stop landing while this turn is still
        // connecting (no waiter registered yet) must stop the
        // fallback/retry it would otherwise fall through to.
        let cancel_scope = self.cli_cancel_scope(kind);
        let cancel_baseline = cancel_scope.generation.load(Ordering::SeqCst);
        let cancelled = || cancel_scope.generation.load(Ordering::SeqCst) != cancel_baseline;

        // Persistent warm `codex app-server` thread (5-10x faster than cold `codex exec`,
        // preserves OpenAI prompt KV-cache, streams live deltas, and supports `turn/interrupt`).
        // Cleanly falls back to `codex exec` if the installed/mock CLI lacks `app-server`.
        if matches!(kind, ProviderKind::Codex) {
            match self.get_or_connect_codex().await {
                Ok(client) => match client.send_turn(req, delta_tx.clone()).await {
                    Ok(resp) => return Ok(resp),
                    Err(first_err) => {
                        if !is_cancel_or_timeout(&first_err) && !client.is_alive().await {
                            self.warm_codex.lock().await.remove(&self.account);
                            if let Ok(fresh) = self.get_or_connect_codex().await {
                                let mut retry_req = req.clone();
                                retry_req.new_session = true;
                                return fresh.send_turn(&retry_req, delta_tx).await;
                            }
                        }
                        return Err(first_err);
                    }
                },
                Err(connect_err) => {
                    if self.isolated {
                        anyhow::bail!("CLI isolation requires a compatible Codex app-server: {connect_err:#}");
                    }
                    if cancelled() {
                        return Err(anyhow::anyhow!("{} turn cancelled", kind.short_name()));
                    }
                    tracing::warn!(
                        "Warm codex app-server unavailable ({connect_err:#}); falling back to codex exec"
                    );
                    return run_cli_turn_with_opts(
                        kind,
                        self.account,
                        req,
                        delta_tx,
                        CliTurnOptions {
                            isolated: self.isolated,
                            resume_session: None,
                            captured_session_id: None,
                            cancel_notify: Some(self.cli_cancel_for(kind)),
                        },
                    )
                    .await;
                }
            }
        }

        // Persistent warm `claude -p --input-format stream-json` process (0ms respawn,
        // full multi-turn KV-cache memory, native base64 vision images, live streaming).
        // Falls back cleanly to one-shot `claude -p` if stream-json is unsupported.
        if matches!(kind, ProviderKind::Claude) {
            if let Ok(client) = self.get_or_create_claude().await {
                match client.send_turn(req, delta_tx.clone()).await {
                    Ok(resp) => return Ok(resp),
                    Err(err) => {
                        if is_cancel_or_timeout(&err) {
                            return Err(err);
                        }
                        tracing::warn!(
                            "Warm Claude stream-json failed ({err:#}); falling back to one-shot claude -p"
                        );
                    }
                }
            }
            if cancelled() {
                return Err(anyhow::anyhow!("{} turn cancelled", kind.short_name()));
            }
            return run_cli_turn_with_opts(
                kind,
                self.account,
                req,
                delta_tx,
                CliTurnOptions {
                    isolated: self.isolated,
                    resume_session: None,
                    captured_session_id: None,
                    cancel_notify: Some(self.cli_cancel_for(kind)),
                },
            )
            .await;
        }

        // Primary ACP providers keep a warm persistent process + session
        if is_acp_provider(kind) {
            match self.get_or_connect_acp(kind.clone()).await {
                Ok(client) => match client.send_turn(req, delta_tx.clone()).await {
                    Ok(resp) => return Ok(resp),
                    Err(first_err) => {
                        if !client.is_alive().await {
                            self.warm_acp
                                .lock()
                                .await
                                .remove(&(kind.clone(), self.account));
                            // An expired/cancelled prompt already consumed its
                            // budget or was stopped. Replaying it with a fresh
                            // session hides the delay and resurrects the turn.
                            if is_cancel_or_timeout(&first_err) {
                                return Err(first_err);
                            }
                            if let Ok(fresh) = self.get_or_connect_acp(kind.clone()).await {
                                let mut retry_req = req.clone();
                                retry_req.new_session = true;
                                return fresh.send_turn(&retry_req, delta_tx).await;
                            }
                        }
                        return Err(first_err);
                    }
                },
                Err(acp_err) if matches!(kind, ProviderKind::OpenCode) => {
                    tracing::warn!(
                        "Warm opencode acp unavailable ({acp_err:#}); falling back to opencode run"
                    );
                }
                Err(acp_err) => return Err(acp_err),
            }
        }

        // OpenCode CLI fallback (`opencode run --session <id>`) reuses the active session across
        // consecutive commands and creates a new session only on `req.new_session` or prune retry.
        if matches!(kind, ProviderKind::OpenCode) {
            if cancelled() {
                return Err(anyhow::anyhow!("{} turn cancelled", kind.short_name()));
            }
            let existing = if req.new_session {
                self.opencode_sessions.lock().await.remove(&self.account);
                None
            } else {
                self.opencode_sessions.lock().await.get(&self.account).cloned()
            };
            let captured = Arc::new(parking_lot::Mutex::new(None));
            let res = run_cli_turn_with_opts(
                kind,
                self.account,
                req,
                delta_tx.clone(),
                CliTurnOptions {
                    isolated: self.isolated,
                    resume_session: existing.as_ref().map(|sid| (sid.clone(), true)),
                    captured_session_id: Some(Arc::clone(&captured)),
                    cancel_notify: Some(self.cli_cancel_for(kind)),
                },
            )
            .await;
            if let Ok(resp) = res {
                let new_sid = captured.lock().take();
                if let Some(sid) = new_sid {
                    self.opencode_sessions.lock().await.insert(self.account, sid);
                }
                return Ok(resp);
            } else if existing.is_some()
                && !res.as_ref().is_err_and(is_cancel_or_timeout)
            {
                self.opencode_sessions.lock().await.remove(&self.account);
                let retry_captured = Arc::new(parking_lot::Mutex::new(None));
                let retry = run_cli_turn_with_opts(
                    kind,
                    self.account,
                    req,
                    delta_tx,
                    CliTurnOptions {
                        isolated: self.isolated,
                        resume_session: None,
                        captured_session_id: Some(Arc::clone(&retry_captured)),
                        cancel_notify: Some(self.cli_cancel_for(kind)),
                    },
                )
                .await;
                if let Ok(resp) = retry {
                    let new_sid = retry_captured.lock().take();
                    if let Some(sid) = new_sid {
                        self.opencode_sessions.lock().await.insert(self.account, sid);
                    }
                    return Ok(resp);
                }
                return retry;
            } else {
                return res;
            }
        }

        // Grok multi-turn session persistence (`--session-id` on turn 1, `--resume` on turn 2+)
        if matches!(kind, ProviderKind::Grok) {
            if cancelled() {
                return Err(anyhow::anyhow!("{} turn cancelled", kind.short_name()));
            }
            let (sid, is_resume) = {
                let mut guard = self.grok_sessions.lock().await;
                if req.new_session || !guard.contains_key(&self.account) {
                    let fresh = uuid::Uuid::new_v4().to_string();
                    guard.insert(self.account, fresh.clone());
                    (fresh, false)
                } else {
                    (guard.get(&self.account).cloned().unwrap(), true)
                }
            };
            let res = run_cli_turn_with_opts(
                kind,
                self.account,
                req,
                delta_tx.clone(),
                CliTurnOptions {
                    isolated: self.isolated,
                    resume_session: Some((sid, is_resume)),
                    captured_session_id: None,
                    cancel_notify: Some(self.cli_cancel_for(kind)),
                },
            )
            .await;
            if is_resume && res.as_ref().is_err_and(|e| !is_cancel_or_timeout(e)) {
                // If resume failed (e.g. session pruned), start a fresh Grok session cleanly
                let fresh = uuid::Uuid::new_v4().to_string();
                self.grok_sessions
                    .lock()
                    .await
                    .insert(self.account, fresh.clone());
                return run_cli_turn_with_opts(
                    kind,
                    self.account,
                    req,
                    delta_tx,
                    CliTurnOptions {
                        isolated: self.isolated,
                        resume_session: Some((fresh, false)),
                        captured_session_id: None,
                        cancel_notify: Some(self.cli_cancel_for(kind)),
                    },
                )
                .await;
            }
            return res;
        }

        if cancelled() {
            return Err(anyhow::anyhow!("{} turn cancelled", kind.short_name()));
        }
        run_cli_turn_with_opts(
            kind,
            self.account,
            req,
            delta_tx,
            CliTurnOptions {
                isolated: self.isolated,
                resume_session: None,
                captured_session_id: None,
                cancel_notify: Some(self.cli_cancel_for(kind)),
            },
        )
        .await
    }

    pub async fn cancel_inflight(&self, kind: &ProviderKind) {
        if kind.is_byok() {
            self.warm_byok.cancel_inflight(self.account, kind);
            return;
        }
        if matches!(kind, ProviderKind::Codex) {
            let client = self.warm_codex.lock().await.get(&self.account).cloned();
            if let Some(c) = client {
                c.cancel_active_turn().await;
            }
            self.cancel_cli_scope(kind);
            return;
        }
        if matches!(kind, ProviderKind::Claude) {
            let client = self.warm_claude.lock().await.get(&self.account).cloned();
            if let Some(c) = client {
                c.cancel_active_turn().await;
            }
            self.cancel_cli_scope(kind);
            return;
        }
        let client = self
            .warm_acp
            .lock()
            .await
            .get(&(kind.clone(), self.account))
            .cloned();
        if let Some(c) = client {
            c.cancel_active_turn().await;
        }
        self.cancel_cli_scope(kind);
    }

    pub async fn shutdown_all(&self) {
        // Bump every CLI scope's generation first: a cold connect in
        // flight for this account must not insert (resurrect) its
        // client after the drain below — its post-insert generation
        // re-check removes and shuts it down instead.
        for kind in [
            ProviderKind::Codex,
            ProviderKind::Claude,
            ProviderKind::Antigravity,
            ProviderKind::Cursor,
            ProviderKind::Kiro,
            ProviderKind::OpenCode,
            ProviderKind::Grok,
            ProviderKind::Pi,
        ] {
            self.bump_connection_generation(&kind);
        }
        self.grok_sessions.lock().await.clear();
        self.opencode_sessions.lock().await.clear();
        // BYOK has no child process to kill; cancelling every scope is
        // its shutdown, or turns/probes/compactions outlive it.
        self.warm_byok.cancel_all();
        let mut guard = self.warm_acp.lock().await;
        for (_, client) in guard.drain() {
            client.shutdown().await;
        }
        drop(guard);
        let mut cguard = self.warm_codex.lock().await;
        for (_, client) in cguard.drain() {
            client.shutdown().await;
        }
        drop(cguard);
        let mut clguard = self.warm_claude.lock().await;
        for (_, client) in clguard.drain() {
            client.shutdown().await;
        }
        drop(clguard);
        // Shutdown cancels every CLI scope, not one kind's.
        for scope in self.cli_cancel.lock().values() {
            scope.cancel();
        }
    }

    async fn get_or_connect_codex(&self) -> Result<Arc<WarmCodexClient>> {
        // Double-checked under the connect lock: the second check is
        // what stops a concurrent cold connect for this scope from
        // spawning a duplicate process.
        let connect_lock = self.connect_lock_for(&ProviderKind::Codex);
        let _connect = connect_lock.lock().await;
        // Clone out before awaiting: shutdown/is_alive must not run
        // under the map lock, stalling disconnect for every account.
        let existing = self.warm_codex.lock().await.get(&self.account).cloned();
        if let Some(existing) = existing {
            if existing.isolated != self.isolated {
                existing.shutdown().await;
            } else if existing.is_alive().await {
                return Ok(existing);
            }
        }
        let generation = self.connection_generation(&ProviderKind::Codex);

        let _boot = self.begin_startup_status(
            ProviderKind::Codex,
            Self::cli_startup_label(&ProviderKind::Codex).unwrap_or("Starting Codex CLI…"),
        );
        let connected = if self.isolated {
            Arc::new(WarmCodexClient::connect_isolated(self.account).await?)
        } else {
            Arc::new(WarmCodexClient::connect(self.account).await?)
        };
        if self.connection_generation(&ProviderKind::Codex) != generation {
            // Disconnected while connecting: do not resurrect.
            connected.shutdown().await;
            anyhow::bail!("Codex disconnected while connecting");
        }
        self.warm_codex
            .lock()
            .await
            .insert(self.account, Arc::clone(&connected));
        // Re-check after insert: a disconnect that bumped the
        // generation between the check above and the insert found
        // nothing to remove, so without this the client resurrects.
        // A bump after this re-check is safe — disconnect's remove
        // then finds the inserted entry.
        if self.connection_generation(&ProviderKind::Codex) != generation {
            let mut guard = self.warm_codex.lock().await;
            if guard
                .get(&self.account)
                .is_some_and(|c| Arc::ptr_eq(c, &connected))
            {
                guard.remove(&self.account);
            }
            drop(guard);
            connected.shutdown().await;
            anyhow::bail!("Codex disconnected while connecting");
        }
        Ok(connected)
    }

    async fn get_or_create_claude(&self) -> Result<Arc<WarmClaudeClient>> {
        let connect_lock = self.connect_lock_for(&ProviderKind::Claude);
        let _connect = connect_lock.lock().await;
        let existing = self.warm_claude.lock().await.get(&self.account).cloned();
        if let Some(existing) = existing {
            if existing.isolated != self.isolated {
                existing.shutdown().await;
            } else {
                return Ok(existing);
            }
        }
        let _boot = self.begin_startup_status(
            ProviderKind::Claude,
            Self::cli_startup_label(&ProviderKind::Claude).unwrap_or("Starting Claude CLI…"),
        );
        let generation = self.connection_generation(&ProviderKind::Claude);
        let client = WarmClaudeClient::new(self.account)?.with_isolation(self.isolated);
        let created = Arc::new(client);
        if self.connection_generation(&ProviderKind::Claude) != generation {
            created.shutdown().await;
            anyhow::bail!("Claude disconnected while connecting");
        }
        self.warm_claude
            .lock()
            .await
            .insert(self.account, Arc::clone(&created));
        if self.connection_generation(&ProviderKind::Claude) != generation {
            let mut guard = self.warm_claude.lock().await;
            if guard
                .get(&self.account)
                .is_some_and(|c| Arc::ptr_eq(c, &created))
            {
                guard.remove(&self.account);
            }
            drop(guard);
            created.shutdown().await;
            anyhow::bail!("Claude disconnected while connecting");
        }
        Ok(created)
    }

    async fn get_or_connect_acp(&self, kind: ProviderKind) -> Result<Arc<WarmAcpClient>> {
        let connect_lock = self.connect_lock_for(&kind);
        let _connect = connect_lock.lock().await;
        let existing = self
            .warm_acp
            .lock()
            .await
            .get(&(kind.clone(), self.account))
            .cloned();
        if let Some(existing) = existing {
            if existing.is_alive().await {
                return Ok(existing);
            }
        }

        let _boot = self.begin_startup_status(
            kind.clone(),
            Self::cli_startup_label(&kind).unwrap_or("Starting CLI…"),
        );
        let generation = self.connection_generation(&kind);
        let connected = Arc::new(WarmAcpClient::connect(kind.clone(), self.account).await?);
        if self.connection_generation(&kind) != generation {
            connected.shutdown().await;
            anyhow::bail!("{kind:?} disconnected while connecting");
        }
        self.warm_acp
            .lock()
            .await
            .insert((kind.clone(), self.account), Arc::clone(&connected));
        if self.connection_generation(&kind) != generation {
            let mut guard = self.warm_acp.lock().await;
            if guard
                .get(&(kind.clone(), self.account))
                .is_some_and(|c| Arc::ptr_eq(c, &connected))
            {
                guard.remove(&(kind.clone(), self.account));
            }
            drop(guard);
            connected.shutdown().await;
            anyhow::bail!("{kind:?} disconnected while connecting");
        }
        Ok(connected)
    }
}

/// Why a readiness reply did not prove readiness, as a named,
/// bounded error. The reply text itself is not the error: an empty
/// reply (the empty-Ok no-answer signal) surfaced as `Err("")`, and
/// a long reply rode whole into the UI/status. Empty is named;
/// non-empty keeps a short snippet for diagnosis.
fn invalid_probe_reply_error(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return "Model check failed: the model returned an empty reply.".into();
    }
    // Redact before truncating: the snippet is model output shown
    // in the UI, and a credential shape inside it (or straddling
    // the cut) must not ride along.
    let redacted = buadive_core::redact_secrets(trimmed);
    let snippet: String = redacted.chars().take(160).collect();
    format!("Model check failed: unexpected reply: {snippet}")
}

/// A turn the user cancelled, or that already consumed its whole
/// time budget, must never be retried/fallen-back by the engine:
/// replaying it resurrects a stopped turn (the cancel Notify has
/// no latch for the retry to observe) or doubles the wait and
/// quota after a 45s timeout. Every retry/fallback branch in
/// `send_turn` gates on this one classifier.
fn is_cancel_or_timeout(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("cancelled")
        || msg.contains("canceled")
        || msg.contains("timed out")
        || msg.contains("more than 45 seconds")
        || msg.contains("did not accept its prompt in time")
}

fn is_acp_provider(kind: &ProviderKind) -> bool {
    matches!(
        kind,
        ProviderKind::Antigravity
            | ProviderKind::Cursor
            | ProviderKind::Kiro
            | ProviderKind::OpenCode
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn codex_readiness_separates_tiers_and_coalesces_only_matching_probes() {
        let engine = ProviderEngine::new().for_account(Some(uuid::Uuid::new_v4()));
        let kind = ProviderKind::Codex;
        let byok = ByokConfig::default();
        let model = "demo";
        let effort = ReasoningEffort::Low;
        let ttl = Duration::from_secs(60);
        let cached = |fast| engine.is_ready_cached(&kind, &byok, model, effort, fast, ttl);
        let calls = AtomicUsize::new(0);
        let probe = |fast| {
            let key = engine.readiness_key(&kind, &byok, model, effort, fast);
            engine.readiness.check_coalesced(key, ttl, || async {
                calls.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
                Ok(42)
            })
        };

        engine.mark_ready(&kind, &byok, model, effort, false, 1);
        assert!(cached(false));
        assert!(!cached(true));
        let (first, second) = tokio::join!(biased; probe(true), probe(true));
        assert_eq!(first, Ok((42, false)));
        assert_eq!(second, Ok((42, true)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(cached(false) && cached(true));

        engine.invalidate_readiness(&kind);
        let (standard, fast) = tokio::join!(probe(false), probe(true));
        assert_eq!(standard, Ok((42, false)));
        assert_eq!(fast, Ok((42, false)));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            engine.readiness_key(&ProviderKind::Claude, &byok, model, effort, false),
            engine.readiness_key(&ProviderKind::Claude, &byok, model, effort, true),
        );
    }

    #[tokio::test]
    async fn readiness_empty_reply_is_a_named_failure_not_a_blank_error() {
        // The probe model answered with the empty-Ok signal: that is
        // not readiness, and the error must say so instead of
        // surfacing the empty reply text as the error string.
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let body = r#"{"choices":[{"message":{"content":""},"finish_reason":"stop"}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            sock.write_all(resp.as_bytes()).await.unwrap();
        });
        let engine = ProviderEngine::new();
        let byok = ByokConfig {
            nvidia_api_key: "nvapi-test".into(),
            nvidia_base_url: format!("http://{addr}"),
            ..Default::default()
        };
        let err = engine
            .ensure_ready(
                &ProviderKind::NvidiaByok,
                &byok,
                "nvidia/nemotron-3.5-lightning-30b-a3b",
                ReasoningEffort::None,
                false,
                Duration::from_secs(60),
                |text| text.contains("READY"),
            )
            .await
            .unwrap_err();
        server.await.unwrap();
        assert!(err.contains("empty"), "unnamed readiness failure: {err:?}");
    }

    #[tokio::test]
    async fn cli_cancel_is_scoped_by_account_and_kind() {
        // One global Notify meant Stop on Codex also killed a Grok /
        // OpenCode / Pi CLI turn (and another account's) sharing the
        // engine. Cancel identity is (account, kind), like BYOK.
        let engine = ProviderEngine::new().for_account(Some(uuid::Uuid::new_v4()));
        let codex = engine.cli_cancel_for(&ProviderKind::Codex);
        assert!(Arc::ptr_eq(&codex, &engine.cli_cancel_for(&ProviderKind::Codex)));
        let grok = engine.cli_cancel_for(&ProviderKind::Grok);
        assert!(!Arc::ptr_eq(&codex, &grok));
        let other = engine.for_account(Some(uuid::Uuid::new_v4()));
        assert!(!Arc::ptr_eq(&codex, &other.cli_cancel_for(&ProviderKind::Codex)));

        let grok_wait = grok.notified();
        tokio::pin!(grok_wait);
        let _ = grok_wait.as_mut().enable();
        engine.cancel_inflight(&ProviderKind::Codex).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut grok_wait).await.is_err(),
            "cancelling Codex woke the Grok scope"
        );
        let codex_wait = codex.notified();
        tokio::pin!(codex_wait);
        let _ = codex_wait.as_mut().enable();
        engine.cancel_inflight(&ProviderKind::Codex).await;
        tokio::time::timeout(Duration::from_millis(50), &mut codex_wait)
            .await
            .expect("cancelling Codex must wake its own scope");
    }

    #[tokio::test]
    async fn disconnect_cancels_the_cli_fallback_turn_for_every_kind() {
        // Disconnect is sign-out: for Grok/Pi/OpenCode (and the
        // Codex/Claude one-shot fallbacks) the in-flight CLI turn
        // is reached only through cli_cancel. Grok disconnect
        // returned after dropping its session and never notified,
        // so the turn kept spending the signed-out account.
        for kind in [
            ProviderKind::Grok,
            ProviderKind::Pi,
            ProviderKind::OpenCode,
            ProviderKind::Codex,
            ProviderKind::Claude,
            ProviderKind::Antigravity,
        ] {
            let engine = ProviderEngine::new().for_account(Some(uuid::Uuid::new_v4()));
            let cancel = engine.cli_cancel_for(&kind);
            let wait = cancel.notified();
            tokio::pin!(wait);
            let _ = wait.as_mut().enable();
            engine.disconnect(&kind).await;
            tokio::time::timeout(Duration::from_millis(50), &mut wait)
                .await
                .unwrap_or_else(|_| panic!("disconnect({kind:?}) never cancelled its CLI turn"));
        }
        // The readiness error snippet is model output shown in the
        // UI: a credential shape inside it must not ride along.
        let err = invalid_probe_reply_error("sure, token=probe-secret-123456");
        assert!(!err.contains("probe-secret-123456"), "{err}");
    }

    #[test]
    fn connect_locks_are_per_scope_and_shutdown_bumps_generations() {
        let engine = ProviderEngine::new().for_account(Some(uuid::Uuid::new_v4()));
        let codex = engine.connect_lock_for(&ProviderKind::Codex);
        assert!(Arc::ptr_eq(&codex, &engine.connect_lock_for(&ProviderKind::Codex)));
        assert!(!Arc::ptr_eq(&codex, &engine.connect_lock_for(&ProviderKind::Claude)));
        let other = engine.for_account(Some(uuid::Uuid::new_v4()));
        assert!(!Arc::ptr_eq(&codex, &other.connect_lock_for(&ProviderKind::Codex)));
    }

    #[tokio::test]
    async fn shutdown_all_bumps_cli_generations() {
        let engine = ProviderEngine::new().for_account(Some(uuid::Uuid::new_v4()));
        let before = engine.connection_generation(&ProviderKind::Codex);
        engine.shutdown_all().await;
        assert_ne!(engine.connection_generation(&ProviderKind::Codex), before);
        assert_ne!(engine.connection_generation(&ProviderKind::Antigravity), 0);
    }

    #[test]
    fn exposes_cli_startup_labels_and_raii_notifications() {
        assert_eq!(
            ProviderEngine::cli_startup_label(&ProviderKind::Antigravity),
            Some("Starting agy acp…")
        );
        assert_eq!(
            ProviderEngine::cli_startup_label(&ProviderKind::Codex),
            Some("Starting Codex CLI…")
        );
        assert_eq!(
            ProviderEngine::cli_startup_label(&ProviderKind::Claude),
            Some("Starting Claude CLI…")
        );
        assert_eq!(ProviderEngine::cli_startup_label(&ProviderKind::OpenAiByok), None);

        let engine = ProviderEngine::new();
        let scoped = engine.for_account(Some(uuid::Uuid::new_v4()));
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_cb = Arc::clone(&wakes);
        engine.set_startup_notify(move || {
            wakes_cb.fetch_add(1, Ordering::SeqCst);
        });
        assert_eq!(engine.startup_status(), None);
        {
            let g1 = scoped.begin_startup_status(ProviderKind::Antigravity, "Starting agy acp…");
            let g2 = scoped.begin_startup_status(ProviderKind::Codex, "Starting Codex CLI…");
            assert_eq!(
                engine.startup_status_for(&ProviderKind::Antigravity).as_deref(),
                Some("Starting agy acp…")
            );
            assert_eq!(
                engine.startup_status_for(&ProviderKind::Codex).as_deref(),
                Some("Starting Codex CLI…")
            );
            // Dropping g1 BEFORE g2 (out-of-order concurrent completion) must NEVER leak g1 back!
            drop(g1);
            assert_eq!(engine.startup_status_for(&ProviderKind::Antigravity), None);
            assert_eq!(
                engine.startup_status_for(&ProviderKind::Codex).as_deref(),
                Some("Starting Codex CLI…")
            );
            drop(g2);
        }
        assert_eq!(engine.startup_status(), None);
        assert_eq!(engine.startup_status_for(&ProviderKind::Antigravity), None);
        assert_eq!(engine.startup_status_for(&ProviderKind::Codex), None);
        assert_eq!(wakes.load(Ordering::SeqCst), 4);
    }
}

#[cfg(test)]
#[test]
fn isolation_separates_readiness_across_account_scopes() {
    let engine = ProviderEngine::new();
    let isolated = engine.clone().with_cli_isolation(true).for_account(None);
    let key = |e: &ProviderEngine, kind| {
        e.readiness_key(&kind, &ByokConfig::default(), "demo", ReasoningEffort::Low, false)
    };
    for kind in [ProviderKind::Codex, ProviderKind::Claude] {
        assert_ne!(key(&engine, kind.clone()), key(&isolated, kind));
    }
    assert_eq!(key(&engine, ProviderKind::Pi), key(&isolated, ProviderKind::Pi));
}
