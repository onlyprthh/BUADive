use super::*;
pub(super) fn disarm() {}
pub(super) fn spawn(
    active: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
    shutdown: Arc<AtomicBool>,
    tx: mpsc::SyncSender<RawWinSignal>,
) -> Result<()> {
    std::thread::Builder::new()
        .name("buadive-atspi-watch".into())
        .spawn(move || {
            let mut last = None;
            let mut seen_generation = generation.load(Ordering::Acquire);
            let worker = buadive_core::linux::Worker::new(crate::engine::SCRIPT, 2);
            while !shutdown.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(240));
                if !active.load(Ordering::Relaxed) {
                    last = None;
                    continue;
                }
                // A new task generation invalidates the focus
                // baseline: comparing across tasks would emit the
                // previous task's last state as this task's change.
                let task_gen = generation.load(Ordering::Acquire);
                if task_gen != seen_generation {
                    seen_generation = task_gen;
                    last = None;
                    continue;
                }
                let Ok((current, focused)) = worker
                    .call::<(Option<isize>, Option<crate::UiNode>)>(serde_json::json!(["watch"]))
                else {
                    continue;
                };
                let next = (current, focused.map(|n| n.fingerprint()));
                if let Some(prev) = last.replace(next.clone()) {
                    if prev != next {
                        match tx.try_send(if prev.0 != current {
                            RawWinSignal::foreground(task_gen)
                        } else {
                            RawWinSignal::focus(task_gen)
                        }) {
                            Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                            Err(mpsc::TrySendError::Disconnected(_)) => break,
                        }
                    }
                }
            }
        })?;
    Ok(())
}
