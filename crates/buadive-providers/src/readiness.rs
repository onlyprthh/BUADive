use buadive_core::{ByokConfig, ProviderKind, ReasoningEffort};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::future::Future;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// Scoped readiness identity bound to provider, account, endpoint/credentials fingerprint,
/// model, reasoning effort, and live connection generation (DIVE2.md §1).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ReadinessKey {
    pub codex_fast: bool,
    pub isolated: bool,
    pub provider: ProviderKind,
    pub account_id: Option<uuid::Uuid>,
    pub endpoint_fingerprint: u64,
    pub model: String,
    pub effort: ReasoningEffort,
    pub connection_generation: u64,
}

impl ReadinessKey {
    pub fn build(
        provider: ProviderKind,
        account_id: Option<uuid::Uuid>,
        byok: &ByokConfig,
        model: &str,
        effort: ReasoningEffort,
        connection_generation: u64,
    ) -> Self {
        Self {
            codex_fast: false,
            isolated: false,
            endpoint_fingerprint: endpoint_fingerprint(&provider, byok),
            provider,
            account_id,
            model: model.trim().to_string(),
            effort,
            connection_generation,
        }
    }
}

/// Computes a non-reversible fingerprint of the configured endpoint & credential state
/// so changing an API key or base URL immediately invalidates cached readiness without
/// ever storing secrets in the cache key.
pub(crate) fn endpoint_fingerprint(kind: &ProviderKind, byok: &ByokConfig) -> u64 {
    let mut h = DefaultHasher::new();
    kind.id().hash(&mut h);
    match kind {
        // The effective credential/endpoint the transport will send,
        // not the raw fields: a stranded nvapi- key in the OpenAI
        // fields is NVIDIA's key, and an empty base means the hosted
        // default — fingerprinting raw fields missed the first (a
        // key change kept stale readiness) and split the second.
        ProviderKind::OpenAiByok | ProviderKind::NvidiaByok => {
            if let Some((key, base, _)) = byok.openai_compatible(kind) {
                base.trim_end_matches('/').hash(&mut h);
                key.hash(&mut h);
            }
        }
        ProviderKind::AnthropicByok => {
            let base = byok.anthropic_base_url.trim().trim_end_matches('/');
            if base.is_empty() { "https://api.anthropic.com" } else { base }.hash(&mut h);
            byok.anthropic_api_key.trim().hash(&mut h);
        }
        ProviderKind::FreebuffByok => byok.freebuff_api_key.trim().hash(&mut h),
        ProviderKind::GeminiByok => {
            let base = byok.gemini_base_url.trim().trim_end_matches('/');
            if base.is_empty() {
                "https://generativelanguage.googleapis.com"
            } else {
                base
            }
            .hash(&mut h);
            byok.gemini_api_key.trim().hash(&mut h);
        }
        _ => {}
    }
    h.finish()
}

#[derive(Debug, Clone)]
struct ReadyEntry {
    verified_at: Instant,
    latency_ms: u64,
}

type InflightOutcome = Option<Result<u64, String>>;

/// Prefix marking a probe that DEFERRED to a live turn instead of
/// running (see `ProviderEngine::ensure_ready`). Deferral is not a
/// failure: the probe never sent a request, so it must not invalidate
/// cached readiness — a live turn completing during the deferral
/// refreshes the cache via `mark_ready`, and treating the deferred
/// probe as a failure would wipe that fresh entry and force a
/// quota-spending re-probe next turn.
pub(crate) const DEFERRED_PROBE_PREFIX: &str = "Model check deferred";

/// Short-TTL scoped readiness cache with single-flight coalescing.
///
/// Guarantees:
/// - Installed CLI or model list alone NEVER marks readiness.
/// - Concurrent readiness checks for the same `ReadinessKey` coalesce into ONE probe.
/// - Valid session turns refresh the TTL automatically so subsequent local commands dispatch in <15ms.
/// - Logout, disconnect, quota, auth failure, model rejection, or settings change invalidate immediately.
#[derive(Clone, Default)]
pub struct ReadinessCache {
    entries: Arc<Mutex<HashMap<ReadinessKey, ReadyEntry>>>,
    inflight: Arc<Mutex<HashMap<ReadinessKey, watch::Receiver<InflightOutcome>>>>,
}

impl ReadinessCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns cached verification latency if `key` is still fresh within `ttl`.
    pub fn fresh_ready(&self, key: &ReadinessKey, ttl: Duration) -> Option<u64> {
        let mut guard = self.entries.lock();
        if let Some(entry) = guard.get(key) {
            if entry.verified_at.elapsed() <= ttl {
                return Some(entry.latency_ms);
            }
            guard.remove(key);
        }
        None
    }

    /// Records or refreshes a verified readiness acknowledgement for `key`.
    pub fn mark_ready(&self, key: ReadinessKey, latency_ms: u64) {
        self.entries.lock().insert(
            key,
            ReadyEntry {
                verified_at: Instant::now(),
                latency_ms,
            },
        );
    }

    /// Invalidates a specific readiness key (e.g. on rejected model or settings change).
    pub fn invalidate_key(&self, key: &ReadinessKey) {
        self.entries.lock().remove(key);
    }

    /// Invalidates every cached readiness entry for `(provider, account_id)`.
    pub fn invalidate_account(&self, provider: &ProviderKind, account_id: Option<uuid::Uuid>) {
        self.entries
            .lock()
            .retain(|k, _| !(&k.provider == provider && k.account_id == account_id));
    }

    /// Clears all cached readiness entries.
    pub fn clear(&self) {
        self.entries.lock().clear();
    }

    /// Runs `probe` once for concurrent callers sharing `key` and caches successful verification.
    /// Returns `(latency_ms, was_cached_or_coalesced)`.
    pub async fn check_coalesced<F, Fut>(
        &self,
        key: ReadinessKey,
        ttl: Duration,
        probe: F,
    ) -> Result<(u64, bool), String>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<u64, String>>,
    {
        if let Some(_prev_ms) = self.fresh_ready(&key, ttl) {
            return Ok((0, true));
        }

        // Either join an existing in-flight probe for the exact same key or become the leader.
        let mut follower_rx: Option<watch::Receiver<InflightOutcome>> = None;
        let mut leader_tx: Option<watch::Sender<InflightOutcome>> = None;
        {
            let mut guard = self.inflight.lock();
            if let Some(existing_rx) = guard.get(&key) {
                follower_rx = Some(existing_rx.clone());
            } else {
                let (tx, rx) = watch::channel(None);
                guard.insert(key.clone(), rx);
                leader_tx = Some(tx);
            }
        }

        if let Some(mut rx) = follower_rx {
            loop {
                if let Some(outcome) = rx.borrow().clone() {
                    return outcome.map(|ms| (ms, true));
                }
                if rx.changed().await.is_err() {
                    return Err("Readiness probe cancelled before completion.".into());
                }
            }
        }

        // Leader executes the probe. RAII guard guarantees cleanup even if cancelled/dropped!
        struct InflightCleanup {
            map: Arc<Mutex<HashMap<ReadinessKey, watch::Receiver<InflightOutcome>>>>,
            key: ReadinessKey,
            tx: Option<watch::Sender<InflightOutcome>>,
        }
        impl Drop for InflightCleanup {
            fn drop(&mut self) {
                self.map.lock().remove(&self.key);
                if let Some(tx) = self.tx.take() {
                    let _ = tx.send(Some(Err("Readiness probe cancelled.".into())));
                }
            }
        }

        let mut cleanup = InflightCleanup {
            map: Arc::clone(&self.inflight),
            key: key.clone(),
            tx: leader_tx,
        };

        // An empty error string is not a diagnosis: a probe that
        // failed with the empty-Ok reply signal (or any blank
        // failure) must surface named, never as a blank UI error.
        // Normalizing here covers every probe caller at the one
        // choke point they all pass through.
        let result = probe().await.map_err(|e| {
            if e.trim().is_empty() {
                "Model check failed: the model returned an empty reply.".to_string()
            } else {
                e
            }
        });
        match &result {
            Ok(ms) => self.mark_ready(key.clone(), *ms),
            // Deferred probes never ran: leave any cached entry (fresh
            // or not) exactly as it was. Real failures still invalidate.
            Err(e) if e.starts_with(DEFERRED_PROBE_PREFIX) => {}
            Err(_) => self.invalidate_key(&key),
        }
        self.inflight.lock().remove(&key);
        if let Some(tx) = cleanup.tx.take() {
            let _ = tx.send(Some(result.clone()));
        }
        result.map(|ms| (ms, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn coalesces_concurrent_readiness_checks_and_respects_invalidation() {
        let cache = ReadinessCache::new();
        let byok = ByokConfig::default();
        let key = ReadinessKey::build(
            ProviderKind::Antigravity,
            None,
            &byok,
            "gemini-helium",
            ReasoningEffort::Low,
            1,
        );
        let calls = Arc::new(AtomicUsize::new(0));

        let c1 = cache.clone();
        let k1 = key.clone();
        let n1 = Arc::clone(&calls);
        let t1 = tokio::spawn(async move {
            c1.check_coalesced(k1, Duration::from_secs(60), || async move {
                n1.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(40)).await;
                Ok(42)
            })
            .await
        });

        let c2 = cache.clone();
        let k2 = key.clone();
        let n2 = Arc::clone(&calls);
        let t2 = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(8)).await;
            c2.check_coalesced(k2, Duration::from_secs(60), || async move {
                n2.fetch_add(1, Ordering::SeqCst);
                Ok(99)
            })
            .await
        });

        let (r1, r2) = tokio::join!(t1, t2);
        assert_eq!(r1.unwrap(), Ok((42, false)));
        assert_eq!(r2.unwrap(), Ok((42, true)));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "concurrent checks must coalesce");

        // Subsequent check hits cache immediately
        let r3 = cache
            .check_coalesced(key.clone(), Duration::from_secs(60), || async {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(100)
            })
            .await;
        assert_eq!(r3, Ok((0, true)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Changing model, effort, connection generation, or API key misses cache
        let diff_gen = ReadinessKey::build(
            ProviderKind::Antigravity,
            None,
            &byok,
            "gemini-helium",
            ReasoningEffort::Low,
            2,
        );
        assert!(cache.fresh_ready(&diff_gen, Duration::from_secs(60)).is_none());

        // Account invalidation clears cached readiness immediately
        cache.invalidate_account(&ProviderKind::Antigravity, None);
        assert!(cache.fresh_ready(&key, Duration::from_secs(60)).is_none());
    }

    #[tokio::test]
    async fn deferred_probe_does_not_invalidate_cached_readiness() {
        // Race the deferral fix exists for: a probe defers to a live
        // turn, the turn completes and refreshes the cache via
        // mark_ready, then the deferred probe returns its Err. That
        // Err must not wipe the fresh entry (it would force a
        // quota-spending re-probe next turn); a real failure must.
        let cache = ReadinessCache::new();
        let byok = ByokConfig::default();
        let key = ReadinessKey::build(
            ProviderKind::NvidiaByok,
            None,
            &byok,
            "nvidia/nemotron-3.5-super-vl-120b-a12b",
            ReasoningEffort::None,
            0,
        );
        let marking = cache.clone();
        let mark_key = key.clone();
        let res = cache
            .check_coalesced(key.clone(), Duration::from_secs(60), || async move {
                marking.mark_ready(mark_key, 123);
                Err(format!("{DEFERRED_PROBE_PREFIX} while a turn is running"))
            })
            .await;
        assert!(res.is_err(), "deferral still surfaces as Err to the caller");
        assert_eq!(
            cache.fresh_ready(&key, Duration::from_secs(60)),
            Some(123),
            "deferred probe wiped the live turn's fresh readiness entry"
        );

        cache.invalidate_key(&key);
        let marking = cache.clone();
        let mark_key = key.clone();
        let res = cache
            .check_coalesced(key.clone(), Duration::from_secs(60), || async move {
                marking.mark_ready(mark_key, 456);
                Err("HTTP 401 unauthorized".to_string())
            })
            .await;
        assert!(res.is_err());
        assert!(
            cache.fresh_ready(&key, Duration::from_secs(60)).is_none(),
            "a real probe failure must still invalidate cached readiness"
        );
    }

    #[tokio::test]
    async fn failed_probe_is_never_cached_as_ready() {
        let cache = ReadinessCache::new();
        let mut byok = ByokConfig::default();
        byok.openai_api_key = "bad".into();
        let key = ReadinessKey::build(
            ProviderKind::OpenAiByok,
            None,
            &byok,
            "gpt-5.4-mini",
            ReasoningEffort::Low,
            0,
        );
        let res = cache
            .check_coalesced(key.clone(), Duration::from_secs(60), || async {
                Err("invalid api key".into())
            })
            .await;
        assert!(res.is_err());
        assert!(cache.fresh_ready(&key, Duration::from_secs(60)).is_none());
    }

    #[tokio::test]
    async fn empty_probe_error_is_never_surfaced_as_an_empty_string() {
        // An empty/whitespace probe failure (the empty-Ok reply
        // signal reaching ensure_ready as Err(text)) must surface as
        // a diagnosis, not a blank error the UI renders as nothing.
        let cache = ReadinessCache::new();
        let byok = ByokConfig::default();
        for raw in ["", "   ", "\n\t"] {
            let key = ReadinessKey::build(
                ProviderKind::NvidiaByok,
                None,
                &byok,
                "m",
                ReasoningEffort::None,
                0,
            );
            let err = cache
                .check_coalesced(key, Duration::from_secs(60), || async {
                    Err(raw.to_string())
                })
                .await
                .unwrap_err();
            assert!(!err.trim().is_empty(), "empty error surfaced for {raw:?}");
        }
    }

    #[test]
    fn fingerprint_uses_the_effective_nvidia_credentials() {
        // A stranded nvapi- key in the OpenAI fields is the credential
        // NVIDIA actually sends (openai_compatible); changing it must
        // invalidate readiness, and spelling the default endpoint
        // explicitly must not.
        let mut a = ByokConfig::default();
        a.openai_api_key = "nvapi-first".into();
        let mut b = a.clone();
        b.openai_api_key = "nvapi-second".into();
        let ka = ReadinessKey::build(ProviderKind::NvidiaByok, None, &a, "m", ReasoningEffort::None, 0);
        let kb = ReadinessKey::build(ProviderKind::NvidiaByok, None, &b, "m", ReasoningEffort::None, 0);
        assert_ne!(ka.endpoint_fingerprint, kb.endpoint_fingerprint);
        let mut c = ByokConfig::default();
        c.nvidia_api_key = "nvapi-first".into();
        c.nvidia_base_url = buadive_core::config::NVIDIA_BASE_URL.into();
        let kc = ReadinessKey::build(ProviderKind::NvidiaByok, None, &c, "m", ReasoningEffort::None, 0);
        assert_eq!(ka.endpoint_fingerprint, kc.endpoint_fingerprint);
    }
}
