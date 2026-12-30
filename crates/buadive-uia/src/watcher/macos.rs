//! Polls focus while a task runs. Observers would need a run loop per watched app.
use super::RawWinSignal;
use crate::ax;
use anyhow::Result;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

pub(super) fn disarm() {}

pub(super) fn spawn(
    active: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    sig_tx: mpsc::SyncSender<RawWinSignal>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("buadive-focus-watcher".into())
        .spawn(move || {
            let mut last_window = None;
            let mut last_focus = None;
            let mut seen_generation = generation.load(Ordering::Acquire);
            while !shutdown.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(120));
                if !active.load(Ordering::Relaxed) || !ax::trusted() {
                    (last_window, last_focus) = (None, None);
                    continue;
                }
                // New task generation: reset the baseline instead
                // of diffing this task against the previous one's.
                let task_gen = generation.load(Ordering::Acquire);
                if task_gen != seen_generation {
                    seen_generation = task_gen;
                    (last_window, last_focus) = (None, None);
                    continue;
                }
                let Some(pid) = ax::focused_app_pid().filter(|p| *p != std::process::id() as i32) else {
                    continue;
                };
                let app = ax::app(pid);
                let window = ax::element(&app, "AXFocusedWindow").and_then(|w| ax::window_id(&w));
                let focus = ax::element(&app, "AXFocusedUIElement");
                let signal = if last_window.is_some_and(|w| w != (pid, window)) {
                    Some(RawWinSignal::foreground(task_gen))
                } else if last_window.is_some() && last_focus != focus {
                    Some(RawWinSignal::focus(task_gen))
                } else {
                    None
                };
                last_window = Some((pid, window));
                last_focus = focus;
                if let Some(s) = signal {
                    match sig_tx.try_send(s) {
                        Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    }
                }
            }
        })?;
    Ok(())
}
