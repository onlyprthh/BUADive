use crate::engine::{is_self_process, UiaEngine};
use crate::types::UiSnapshot;
use anyhow::Result;
use buadive_core::{SteerEvent, SteeringHub};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

#[cfg(windows)]
#[path = "watcher/windows.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "watcher/macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "watcher/linux.rs"]
mod platform;

/// Cloneable subscribe-before-dispatch UIA screen-revision signal (DIVE2.md §Desktop).
/// Callers subscribe before dispatching an action, inspect once after dispatch, and wake on
/// the exact revision bump when Windows reports a relevant foreground/focus/DOM transition.
#[derive(Clone)]
pub struct UiaChangeSignal {
    revision: Arc<AtomicU64>,
    tx: watch::Sender<u64>,
}

impl Default for UiaChangeSignal {
    fn default() -> Self {
        Self::new()
    }
}

impl UiaChangeSignal {
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(0u64);
        Self {
            revision: Arc::new(AtomicU64::new(0)),
            tx,
        }
    }

    pub fn current(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    pub fn notify_change(&self) -> u64 {
        let next = self.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let _ = self.tx.send(next);
        next
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RawWinKind {
    ForegroundChanged,
    FocusChanged,
}

/// A platform focus/foreground event stamped with the task
/// generation that was active when it fired. The bool active flag
/// alone cannot tell a signal queued by the previous task from one
/// belonging to the next: if a task ends and another starts before
/// the debouncer drains the queue, the stale signal woke the new
/// task's subscribe-before-dispatch waiter as if its own action had
/// already changed the screen, and its diff baseline carried over.
#[derive(Debug, Clone, Copy)]
struct RawWinSignal {
    #[allow(dead_code)]
    kind: RawWinKind,
    generation: u64,
}

impl RawWinSignal {
    fn foreground(generation: u64) -> Self {
        Self { kind: RawWinKind::ForegroundChanged, generation }
    }
    fn focus(generation: u64) -> Self {
        Self { kind: RawWinKind::FocusChanged, generation }
    }
}

/// Drain queued signals, dropping every one older than
/// `current_generation`, and return the first that is current (or
/// newer — a task that restarted during the drain). Returning it
/// instead of dropping it matters: a plain drain-all would eat the
/// new task's own first signal queued behind the stale ones.
fn drain_to_current(
    rx: &mpsc::Receiver<RawWinSignal>,
    current_generation: u64,
) -> Option<RawWinSignal> {
    while let Ok(sig) = rx.try_recv() {
        if sig.generation >= current_generation {
            return Some(sig);
        }
    }
    None
}

/// Safe, zero-hang real-time Windows DOM-change watcher.
///
/// Uses `SetWinEventHook(WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS)` ONLY while an agent
/// task is actively running (hooks are unhooked when idle for 0% CPU and zero shell interference).
pub struct UiaEventWatcher {
    active_task: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    signal: UiaChangeSignal,
    /// Serialises task transitions (cold path): the check-then-bump
    /// in set_task_active was racy — two concurrent starters both
    /// saw inactive and bumped twice, staling signals stamped
    /// between the bumps; a starter racing a stopper could leave
    /// active set for a task that had already ended.
    transition: Mutex<()>,
}

/// One task transition, serialised by `lock`. Bump before flipping
/// active, so a producer that sees the task active already stamps
/// the new generation; only a false->true edge is a new task.
fn set_task_active_state(
    active_task: &AtomicBool,
    generation: &AtomicU64,
    lock: &Mutex<()>,
    active: bool,
) {
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if active && !active_task.load(Ordering::SeqCst) {
        generation.fetch_add(1, Ordering::AcqRel);
    }
    active_task.store(active, Ordering::SeqCst);
}

/// Is a queued signal still the live task's? Generation is read
/// before AND after `active`: a task ending and another starting
/// between the two loads otherwise paired the old generation with
/// the new task's active flag and woke the new task's waiter with
/// the previous task's signal.
fn signal_is_current(first_gen: u64, gen_before: u64, active: bool, gen_after: u64) -> bool {
    active && first_gen == gen_before && gen_before == gen_after
}

impl UiaEventWatcher {
    pub fn start(
        uia: UiaEngine,
        hub: SteeringHub,
        debounce_ms: u64,
        runtime: tokio::runtime::Handle,
    ) -> Result<Self> {
        let active_task = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let signal = UiaChangeSignal::new();

        // Bounded: focus events can flood while the debouncer is busy
        // snapshotting; a queued backlog only needs to say "something
        // changed", so producers drop instead of growing memory.
        let (sig_tx, sig_rx) = mpsc::sync_channel::<RawWinSignal>(64);
        // Thread 1: platform focus and foreground signals.
        platform::spawn(
            Arc::clone(&active_task),
            Arc::clone(&generation),
            Arc::clone(&shutdown),
            sig_tx,
        )?;

        // Thread 2: Smart debouncer + structural UIA diff emitter (runs ONLY during active tasks)
        let active_deb = Arc::clone(&active_task);
        let generation_deb = Arc::clone(&generation);
        let shutdown_deb = Arc::clone(&shutdown);
        let signal_deb = signal.clone();
        std::thread::Builder::new()
            .name("buadive-uia-debouncer".into())
            .spawn(move || {
                let mut last_snap: Option<UiSnapshot> = None;
                // A current-generation signal found while draining
                // stale ones, carried to the next iteration instead
                // of being eaten by the drain.
                let mut pending: Option<RawWinSignal> = None;
                let debounce = Duration::from_millis(debounce_ms.clamp(80, 350));

                while !shutdown_deb.load(Ordering::Relaxed) {
                    let first = match pending.take() {
                        Some(sig) => sig,
                        None => match sig_rx.recv_timeout(Duration::from_millis(150)) {
                            Ok(s) => s,
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        },
                    };

                    // Stale (previous task) or idle: never notify,
                    // never diff against the old task's baseline.
                    // Drain what queued behind it, keeping the first
                    // signal that belongs to a current/future task.
                    let gen_before = generation_deb.load(Ordering::Acquire);
                    let active = active_deb.load(Ordering::Relaxed);
                    let current_gen = generation_deb.load(Ordering::Acquire);
                    if !signal_is_current(first.generation, gen_before, active, current_gen) {
                        // Idle: the current generation is the ended
                        // task's, so only a future task's signal
                        // (generation+1, after a restart) survives.
                        let floor = if active { current_gen } else { current_gen + 1 };
                        pending = drain_to_current(&sig_rx, floor);
                        last_snap = None;
                        continue;
                    }
                    let task_gen = first.generation;

                    // Notify subscribe-before-dispatch waiters immediately on real WinEvent!
                    signal_deb.notify_change();

                    // Coalesce burst of WinEvents over debounce window
                    let deadline = Instant::now() + debounce;
                    while Instant::now() < deadline {
                        if shutdown_deb.load(Ordering::Relaxed) {
                            break;
                        }
                        let rem = deadline.saturating_duration_since(Instant::now());
                        match sig_rx.recv_timeout(rem) {
                            Ok(sig) if sig.generation != task_gen => {
                                pending = Some(sig);
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }

                    if shutdown_deb.load(Ordering::Relaxed)
                        || !active_deb.load(Ordering::Relaxed)
                        || generation_deb.load(Ordering::Acquire) != task_gen
                    {
                        last_snap = None;
                        continue;
                    }

                    // Take a bounded foreground UIA snapshot and emit only meaningful structural diffs
                    // (ignore our own Companion UI updates so we never self-steer!).
                    let captured = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        runtime.block_on(uia.capture_foreground(55, true, None))
                    }));
                    let Ok(snap_res) = captured else {
                        // A panicking capture must not kill the
                        // debouncer for the rest of the process:
                        // steering would silently stop forever.
                        // Drop the baseline and wait for the next
                        // signal (which gates any retry).
                        last_snap = None;
                        continue;
                    };
                    // The task may have ended (and another started)
                    // during the snapshot: its diff must not steer
                    // the next task.
                    if !active_deb.load(Ordering::Relaxed)
                        || generation_deb.load(Ordering::Acquire) != task_gen
                    {
                        last_snap = None;
                        continue;
                    }
                    if let Ok(curr) = snap_res {
                        if is_self_process(&curr.window.process_name) {
                            continue;
                        }
                        let diff = last_snap.as_ref().and_then(|prev| curr.diff_from(prev));
                        last_snap = Some(curr);
                        if let Some(d) = diff {
                            signal_deb.notify_change();
                            hub.send(SteerEvent::dom_change(d));
                        }
                    }
                }
            })?;

        Ok(Self {
            active_task,
            generation,
            shutdown,
            signal,
            transition: Mutex::new(()),
        })
    }

    /// Enable or disable live DOM-change steering hooks (unhooks completely when idle!).
    pub fn set_task_active(&self, active: bool) {
        set_task_active_state(&self.active_task, &self.generation, &self.transition, active);
    }

    pub fn active_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.active_task)
    }

    pub fn change_signal(&self) -> UiaChangeSignal {
        self.signal.clone()
    }
}

impl Drop for UiaEventWatcher {
    fn drop(&mut self) {
        self.active_task.store(false, Ordering::SeqCst);
        self.shutdown.store(true, Ordering::SeqCst);
        platform::disarm();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn subscribe_before_dispatch_wakes_immediately_on_change() {
        let signal = UiaChangeSignal::new();
        let mut rx = signal.subscribe();
        assert_eq!(signal.current(), 0);
        let bumped = signal.notify_change();
        assert_eq!(bumped, 1);
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow(), 1);
    }

    #[test]
    fn stale_generation_signals_are_dropped_current_ones_kept() {
        // A signal queued by the previous task must not wake the
        // next task, and draining it must not eat the next task's
        // own signal queued behind it.
        let (tx, rx) = mpsc::channel::<RawWinSignal>();
        tx.send(RawWinSignal::foreground(1)).unwrap();
        tx.send(RawWinSignal::focus(1)).unwrap();
        tx.send(RawWinSignal::focus(2)).unwrap();
        let kept = drain_to_current(&rx, 2).expect("current-gen signal kept");
        assert_eq!(kept.generation, 2);
        assert!(drain_to_current(&rx, 2).is_none());
        // A future generation (task restarted during the drain) is
        // kept for the next loop, never dropped as stale.
        tx.send(RawWinSignal::foreground(3)).unwrap();
        assert_eq!(drain_to_current(&rx, 2).unwrap().generation, 3);
    }

    #[test]
    fn concurrent_starts_bump_generation_exactly_once() {
        let active = Arc::new(AtomicBool::new(false));
        let generation = Arc::new(AtomicU64::new(0));
        let lock = Arc::new(Mutex::new(()));
        let threads: Vec<_> = (0..16)
            .map(|_| {
                let (a, g, l) = (Arc::clone(&active), Arc::clone(&generation), Arc::clone(&lock));
                std::thread::spawn(move || set_task_active_state(&a, &g, &l, true))
            })
            .collect();
        for t in threads { t.join().unwrap(); }
        assert_eq!(generation.load(Ordering::SeqCst), 1, "one false->true edge, one bump");
        // Re-asserting active is the same task; a real restart bumps.
        set_task_active_state(&active, &generation, &lock, true);
        assert_eq!(generation.load(Ordering::SeqCst), 1);
        set_task_active_state(&active, &generation, &lock, false);
        set_task_active_state(&active, &generation, &lock, true);
        assert_eq!(generation.load(Ordering::SeqCst), 2);
        // Generation moving between the active loads = task swapped
        // under the debouncer: the old signal is not current.
        assert!(signal_is_current(2, 2, true, 2));
        assert!(!signal_is_current(2, 2, true, 3));
        assert!(!signal_is_current(2, 2, false, 2));
        assert!(!signal_is_current(1, 2, true, 2));
    }
}
