//! Reference-based acoustic echo cancellation (hybrid wave 8).
//!
//! True AEC needs the *reference*: the exact samples sent to the
//! speakers. Today spoken feedback is a platform TTS subprocess
//! (PowerShell `System.Speech`, `say`, espeak), so no reference PCM
//! exists in-process and the live self-echo defence is the
//! transcript-level guard in `speech_out` (plus macOS
//! VoiceProcessingIO and the Windows driver APO on the non-raw mic
//! path). Faking cancellation without a reference would only deafen
//! the user — the exact root an earlier wave removed when frame
//! energy alone cancelled feedback.
//!
//! This module is the canceller for the path that *does* have a
//! reference: local synthesis (the Kokoro pattern — sentence chunks
//! synthesized in-process, played through the existing `cpal`
//! dependency). It is pure Rust, no new dependency, and deliberately
//! not wired into capture until a reference signal exists to feed
//! it; see `docs/research/hybrid-wave8-voice.md` for why WebRTC AEC3
//! (BSD-3, C++/abseil build), SpeexDSP (BSD-style C) and RNNoise
//! (BSD-3, noise suppression — not AEC) were not adopted instead.
//!
//! Algorithm: NLMS adaptive FIR over the reference, with a fixed
//! reference delay (speaker→room→mic propagation) and a double-talk
//! freeze: when the mic carries far more energy than the predicted
//! echo, the user is talking over the feedback and adaptation stops
//! for that block, so the filter never learns to cancel the user.

/// Adaptive echo canceller for 16 kHz mono f32, matching the capture
/// pipeline's frame format. Feed it the mic frame and the reference
/// frame that was playing while the mic frame was captured.
pub struct EchoCanceller {
    /// Adaptive FIR taps over the delayed reference history.
    taps: Vec<f32>,
    /// Ring of recent reference samples, newest last conceptually;
    /// `head` is the write position.
    reference: Vec<f32>,
    head: usize,
    /// Samples of fixed delay applied to the reference before the
    /// adaptive filter (propagation + output buffering).
    delay: usize,
    /// NLMS step size, 0..2; 0.5 converges fast without ringing on
    /// speech-like references.
    step: f32,
    /// Running sum of squares of the delayed reference window the
    /// taps see, maintained incrementally (one add/subtract per
    /// sample) instead of re-summing every tap per sample — that
    /// was a full extra FIR pass per sample. Recomputed exactly
    /// every `POWER_RESYNC_SAMPLES` so f32 drift cannot accumulate.
    ref_power: f32,
    samples_since_resync: usize,
    /// Reused extended-history buffer for the double-talk
    /// prediction; allocating it per block put a heap allocation
    /// on the audio path.
    history_scratch: Vec<f32>,
}

/// ~1 s at 16 kHz: exact power resync cadence (see `ref_power`).
const POWER_RESYNC_SAMPLES: usize = 16_384;

impl EchoCanceller {
    /// `taps` covers the room tail after the fixed delay: 512 taps
    /// at 16 kHz = 32 ms. `delay_samples` aligns the reference to
    /// the echo's arrival; the caller measures it once per output
    /// device (output latency dominates and is stable per device).
    pub fn new(taps: usize, delay_samples: usize) -> Self {
        let taps = taps.max(1);
        Self {
            taps: vec![0.0; taps],
            reference: vec![0.0; taps + delay_samples],
            head: 0,
            delay: delay_samples,
            step: 0.5,
            ref_power: 0.0,
            samples_since_resync: 0,
            history_scratch: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.taps.fill(0.0);
        self.reference.fill(0.0);
        self.head = 0;
        self.ref_power = 0.0;
        self.samples_since_resync = 0;
    }

    /// Cancel echo from `mic` in place. `reference` is the playback
    /// signal for the same interval; a shorter reference is treated
    /// as silence past its end (feedback stopped mid-frame), a
    /// longer one is truncated to the mic frame.
    pub fn process(&mut self, mic: &mut [f32], reference: &[f32]) {
        if mic.is_empty() {
            return;
        }
        if self.samples_since_resync >= POWER_RESYNC_SAMPLES {
            self.ref_power = self.exact_ref_power();
            self.samples_since_resync = 0;
        }
        // Double-talk decision per block, from energies before any
        // adaptation in this block: if the mic is much louder than
        // the echo the current filter predicts, near-end speech is
        // present and the taps freeze (cancellation still applies).
        // Before convergence the prediction is ~0 and this test
        // would freeze adaptation forever; an unconverged filter
        // always adapts (uncorrelated near-end speech averages out
        // of NLMS), and the freeze engages once the taps carry a
        // real echo path. The prediction convolution (a full FIR
        // pass over the block) only runs when it can change the
        // decision: unconverged taps or a silent mic adapt anyway.
        let mic_energy: f32 = mic.iter().map(|s| s * s).sum();
        let tap_energy: f32 = self.taps.iter().map(|t| t * t).sum();
        let adapt = tap_energy <= 0.01
            || mic_energy <= 1e-6
            || mic_energy <= self.predicted_echo_energy(mic.len(), reference) * 4.0 + 1e-6;

        for (i, sample) in mic.iter_mut().enumerate() {
            let ref_sample = reference.get(i).copied().unwrap_or(0.0);
            let ref_sample = if ref_sample.is_finite() {
                ref_sample.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            // The sample leaving the delayed tap window is the one
            // about to be overwritten (ring = taps + delay); the
            // entering one is the newest delayed sample after the
            // write. Maintain the window power from those two.
            let leaving = self.reference[self.head];
            self.reference[self.head] = ref_sample;
            self.head = (self.head + 1) % self.reference.len();
            let entering = self.reference[self.newest_delayed_index()];
            self.ref_power =
                (self.ref_power + entering * entering - leaving * leaving).max(0.0);
            self.samples_since_resync += 1;

            let echo = self.echo_estimate();
            let clean = if sample.is_finite() {
                *sample - echo
            } else {
                0.0
            };
            if adapt {
                self.adapt(clean);
            }
            *sample = clean.clamp(-1.0, 1.0);
        }
    }

    /// Index of the newest delayed reference sample; the filter
    /// walks backwards from it, wrapping once.
    fn newest_delayed_index(&self) -> usize {
        let len = self.reference.len();
        (self.head + len - 1 - self.delay) % len
    }

    /// The delayed reference window as two contiguous reversed
    /// segments (the ring wraps once): taps pair with
    /// `reference[..=start]` reversed, then `reference[start+1..]`
    /// reversed. Contiguous slices let the compiler vectorize the
    /// FIR passes instead of chasing a wrapping index per tap.
    fn window_segments(&self) -> (usize, usize) {
        // (start, first segment length)
        let start = self.newest_delayed_index();
        (start, (start + 1).min(self.taps.len()))
    }

    fn echo_estimate(&self) -> f32 {
        let (start, first) = self.window_segments();
        let mut echo = 0.0f32;
        for (tap, r) in self.taps[..first]
            .iter()
            .zip(self.reference[..=start].iter().rev())
        {
            echo += tap * r;
        }
        for (tap, r) in self.taps[first..]
            .iter()
            .zip(self.reference[start + 1..].iter().rev())
        {
            echo += tap * r;
        }
        echo
    }

    fn exact_ref_power(&self) -> f32 {
        let (start, first) = self.window_segments();
        let mut power = 0.0f32;
        for r in self.reference[start + 1 - first..=start].iter() {
            power += r * r;
        }
        let rest = self.taps.len() - first;
        for r in self.reference[self.reference.len() - rest..].iter() {
            power += r * r;
        }
        power
    }

    fn adapt(&mut self, error: f32) {
        let gain = self.step * error / (self.ref_power + 1e-6);
        if !gain.is_finite() {
            return;
        }
        let (start, first) = self.window_segments();
        // Split borrows: taps mutate while reference is read.
        let (taps, reference) = (&mut self.taps, &self.reference);
        for (tap, r) in taps[..first]
            .iter_mut()
            .zip(reference[..=start].iter().rev())
        {
            *tap = (*tap + gain * r).clamp(-4.0, 4.0);
        }
        for (tap, r) in taps[first..]
            .iter_mut()
            .zip(reference[start + 1..].iter().rev())
        {
            *tap = (*tap + gain * r).clamp(-4.0, 4.0);
        }
    }

    /// Energy of the echo the current taps predict for this block,
    /// simulated without disturbing state: the reference history
    /// plus the incoming reference, convolved per sample.
    fn predicted_echo_energy(&mut self, mic_len: usize, reference: &[f32]) -> f32 {
        // Build the extended history once in the reused scratch:
        // existing ring in chronological order, then the incoming
        // reference.
        let len = self.reference.len();
        let mut history = std::mem::take(&mut self.history_scratch);
        history.clear();
        history.reserve(len + mic_len);
        for i in 0..len {
            history.push(self.reference[(self.head + i) % len]);
        }
        for i in 0..mic_len {
            let s = reference.get(i).copied().unwrap_or(0.0);
            history.push(if s.is_finite() {
                s.clamp(-1.0, 1.0)
            } else {
                0.0
            });
        }
        let mut energy = 0.0f32;
        for i in 0..mic_len {
            // Newest sample for mic[i] is history[len + i]; the
            // filter reads delay+back steps before it. The window
            // is contiguous in the extended history, reversed.
            let newest = len + i - self.delay;
            let window = &history[newest + 1 - self.taps.len()..=newest];
            let mut echo = 0.0f32;
            for (tap, r) in self.taps.iter().zip(window.iter().rev()) {
                echo += tap * r;
            }
            energy += echo * echo;
        }
        self.history_scratch = history;
        energy
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic speech-like reference: sum of sines with an
    /// amplitude envelope, no RNG.
    fn reference_signal(n: usize) -> Vec<f32> {
        (0..n)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                let env = 0.6 + 0.4 * (2.0 * std::f32::consts::PI * 3.0 * t).sin();
                env * 0.4
                    * ((2.0 * std::f32::consts::PI * 220.0 * t).sin()
                        + 0.6 * (2.0 * std::f32::consts::PI * 517.0 * t).sin()
                        + 0.3 * (2.0 * std::f32::consts::PI * 1231.0 * t).sin())
            })
            .collect()
    }

    /// Echo path: fixed delay + a decaying multi-tap room response.
    fn echo_of(reference: &[f32], delay: usize) -> Vec<f32> {
        let path = [0.7f32, -0.35, 0.22, 0.12, -0.06, 0.03];
        (0..reference.len())
            .map(|i| {
                path.iter()
                    .enumerate()
                    .map(|(k, tap)| {
                        let idx = i as isize - delay as isize - (k * 37) as isize;
                        if idx >= 0 {
                            tap * reference[idx as usize]
                        } else {
                            0.0
                        }
                    })
                    .sum()
            })
            .collect()
    }

    fn energy(samples: &[f32]) -> f32 {
        samples.iter().map(|s| s * s).sum()
    }

    #[test]
    fn nlms_removes_a_delayed_room_echo() {
        let reference = reference_signal(16_000 * 3);
        let echo = echo_of(&reference, 160);
        let mut canceller = EchoCanceller::new(512, 160);
        let mut mic = echo.clone();
        for (mic_frame, ref_frame) in mic.chunks_mut(512).zip(reference.chunks(512)) {
            canceller.process(mic_frame, ref_frame);
        }
        // Judge the last second, after convergence.
        let tail = 16_000;
        let before = energy(&echo[echo.len() - tail..]);
        let after = energy(&mic[mic.len() - tail..]);
        assert!(
            after < before * 0.01,
            "echo must drop >20 dB: before={before} after={after}"
        );
    }

    #[test]
    fn double_talk_freezes_adaptation_and_keeps_the_user() {
        let reference = reference_signal(16_000 * 2);
        let echo = echo_of(&reference, 160);
        let mut canceller = EchoCanceller::new(512, 160);
        let mut mic = echo.clone();
        for (mic_frame, ref_frame) in mic.chunks_mut(512).zip(reference.chunks(512)) {
            canceller.process(mic_frame, ref_frame);
        }
        // User barges in over the feedback: loud near-end speech at a
        // different pitch, plus the continuing echo.
        let user: Vec<f32> = (0..16_000)
            .map(|i| {
                let t = i as f32 / 16_000.0;
                0.5 * (2.0 * std::f32::consts::PI * 340.0 * t).sin()
            })
            .collect();
        let reference2 = reference_signal(16_000);
        let echo2 = echo_of(&reference2, 160);
        let mut mic2: Vec<f32> = user
            .iter()
            .zip(&echo2)
            .map(|(u, e)| (u + e).clamp(-1.0, 1.0))
            .collect();
        for (mic_frame, ref_frame) in mic2.chunks_mut(512).zip(reference2.chunks(512)) {
            canceller.process(mic_frame, ref_frame);
        }
        // The user's voice survives: output energy stays close to
        // the user's own energy (echo removed, user not learned).
        let kept = energy(&mic2[8_000..]);
        let user_energy = energy(&user[8_000..]);
        assert!(
            kept > user_energy * 0.6,
            "near-end speech must survive double-talk: kept={kept} user={user_energy}"
        );
        // And the filter still cancels afterwards (freeze, not reset).
        let reference3 = reference_signal(16_000);
        let echo3 = echo_of(&reference3, 160);
        let mut mic3 = echo3.clone();
        for (mic_frame, ref_frame) in mic3.chunks_mut(512).zip(reference3.chunks(512)) {
            canceller.process(mic_frame, ref_frame);
        }
        assert!(
            energy(&mic3[8_000..]) < energy(&echo3[8_000..]) * 0.05,
            "cancellation must still work after double-talk"
        );
    }

    #[test]
    fn silent_reference_is_a_passthrough_and_nan_never_poisons() {
        let mut canceller = EchoCanceller::new(512, 160);
        let mut mic = vec![0.25f32; 512];
        canceller.process(&mut mic, &[0.0; 512]);
        assert!(mic.iter().all(|s| (*s - 0.25).abs() < 1e-6));

        let mut mic = vec![f32::NAN; 512];
        canceller.process(&mut mic, &vec![f32::NAN; 512]);
        assert!(mic.iter().all(|s| s.is_finite()));
        // Still functional after the poisoned frame.
        let reference = reference_signal(16_000);
        let echo = echo_of(&reference, 160);
        let mut mic = echo.clone();
        for (mic_frame, ref_frame) in mic.chunks_mut(512).zip(reference.chunks(512)) {
            canceller.process(mic_frame, ref_frame);
        }
        assert!(energy(&mic[8_000..]) < energy(&echo[8_000..]) * 0.05);
    }

    #[test]
    fn running_reference_power_tracks_the_exact_window() {
        // The incremental power (one add/subtract per sample) must
        // equal the exact window sum for every delay shape,
        // including delay 0 and a 1-tap filter, across the resync.
        for (taps, delay) in [(512, 160), (512, 0), (1, 0), (1, 300), (37, 11)] {
            let reference = reference_signal(20_000);
            let mut canceller = EchoCanceller::new(taps, delay);
            let mut mic = vec![0.0f32; 512];
            for ref_frame in reference.chunks(512) {
                mic[..ref_frame.len()].fill(0.0);
                canceller.process(&mut mic[..ref_frame.len()], ref_frame);
                let exact = canceller.exact_ref_power();
                assert!(
                    (canceller.ref_power - exact).abs() <= exact.max(1.0) * 1e-4,
                    "taps={taps} delay={delay} running={} exact={exact}",
                    canceller.ref_power
                );
            }
        }
    }
}
