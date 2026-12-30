use std::f64::consts::PI;

/// Stateful, anti-aliased windowed-sinc resampler that converts arbitrary-rate interleaved
/// microphone callbacks (e.g. 48 kHz / 44.1 kHz stereo WASAPI) into clean 16 kHz mono f32 PCM
/// with continuous phase across callback boundaries (zero clicks, zero aliasing).
pub struct Resampler16k {
    src_rate: u32,
    channels: usize,
    step: f64,
    phase: f64,
    /// Rolling mono input history to support the windowed-sinc kernel across chunks
    buf: Vec<f32>,
    half_taps: usize,
    /// Precomputed polyphase kernel table: `phase_count` rows of
    /// `2*half_taps+1` normalized windowed-sinc coefficients, one row per
    /// fractional phase. Removes the per-sample, per-tap sin/cos from the
    /// audio callback; the hot loop is a table lookup + dot product.
    /// Exact when the rate ratio's reduced denominator is <= 1024
    /// (48 kHz: 1 phase, 44.1 kHz: 160, 22.05 kHz: 320); otherwise the
    /// nearest of 1024 phases (<= 1/2048-sample phase error).
    kernel: Vec<f32>,
    phase_count: usize,
    /// Sticky mono-in-stereo channel lock (determined once after 200ms of audio, never flipping per callback!)
    locked_channel: Option<Option<usize>>,
    calib_frames: usize,
    /// Frames that actually carried sound. Calibration must not lock on
    /// silence: locking "average both channels" after a silent start
    /// halved a mono-in-stereo mic (-6 dB) for the whole session.
    calib_voiced_frames: usize,
    /// Per-channel calibration energy, one entry per input channel:
    /// multichannel interfaces put the mic past channel 2, and a
    /// first-pair-only watch diluted it by the channel count forever.
    calib_e: Vec<f64>,
    /// Energy of the averaged signal over the same window. Averaging
    /// that cancels (polarity-inverted pair) or dilutes far below the
    /// loudest channel shows up here, however the channels are wired.
    calib_avg_e: f64,
    /// Wrong-lock recovery candidate: a channel that carried sound
    /// while the locked channel was essentially silent for one
    /// calibration window, plus frames seen since. A second
    /// consecutive window confirms the mic moved; one window alone
    /// is a notification ding between words and must not steal the
    /// lock. Expires after ~500 ms so two separated dings cannot
    /// combine into a confirmation.
    switch_candidate: Option<(usize, usize)>,
    /// 1-pole 80 Hz DC-blocking high-pass filter state on the 16 kHz output
    hp_prev_x: f32,
    hp_prev_y: f32,
}

impl Resampler16k {
    pub fn new(src_rate: u32, channels: usize) -> Self {
        let src_rate = src_rate.max(8000);
        let channels = channels.max(1);
        let step = src_rate as f64 / 16000.0;
        // Cutoff at 0.90 of the Nyquist limit of the lower rate to eliminate aliasing cleanly
        let cutoff_ratio = if src_rate > 16000 {
            0.90 / step
        } else {
            0.95
        };
        // 17-tap Hann-windowed sinc at <=48 kHz. Above that the kernel
        // must widen with the decimation step or its time span shrinks
        // below one output sample and aliasing returns (a 96/192 kHz
        // interface folded ultrasonic/USB noise into the speech band).
        // Taps per output grow with step, so cost per input sample --
        // the audio-callback budget -- stays flat.
        let half_taps = if step > 3.0 {
            ((8.0 * (step / 3.0).ceil()) as usize).min(64)
        } else {
            8
        };
        let (kernel, phase_count) = build_kernel_table(src_rate, half_taps, cutoff_ratio);
        Self {
            src_rate,
            channels,
            step,
            phase: half_taps as f64,
            buf: vec![0.0f32; half_taps * 2],
            half_taps,
            kernel,
            phase_count,
            locked_channel: if channels == 1 { Some(Some(0)) } else { None },
            calib_frames: 0,
            calib_voiced_frames: 0,
            calib_e: vec![0.0; channels],
            calib_avg_e: 0.0,
            switch_candidate: None,
            hp_prev_x: 0.0,
            hp_prev_y: 0.0,
        }
    }

    #[inline]
    fn highpass_16k(&mut self, x: f32) -> f32 {
        // 1-pole DC blocker / ~80 Hz high-pass at 16 kHz (R = 0.969) removes analog mic DC bias & 50/60 Hz hum
        let y = 0.969 * (self.hp_prev_y + x - self.hp_prev_x);
        self.hp_prev_x = x;
        self.hp_prev_y = if y.is_finite() { y } else { 0.0 };
        self.hp_prev_y.clamp(-1.0, 1.0)
    }

    pub fn push_interleaved(&mut self, interleaved: &[f32]) -> Vec<f32> {
        let mut out = Vec::new();
        self.push_interleaved_into(interleaved, &mut out);
        out
    }

    /// Hot-path form: writes into the caller's recycled buffer (cleared
    /// first, capacity kept) so the audio callback allocates nothing
    /// per callback once warm.
    pub fn push_interleaved_into(&mut self, interleaved: &[f32], out: &mut Vec<f32>) {
        out.clear();
        let frames = interleaved.len() / self.channels;
        if frames == 0 {
            return;
        }

        // Fast-path when mic is already 16 kHz mono
        if self.src_rate == 16000 && self.channels == 1 {
            out.reserve(frames);
            for &s in interleaved {
                let clean = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
                let y = self.highpass_16k(clean);
                out.push(y);
            }
            return;
        }

        // Convert interleaved multi-channel to clean mono with ZERO per-callback channel flipping.
        self.buf.reserve(frames);
        if self.channels == 1 {
            for &s in interleaved {
                self.buf.push(if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 });
            }
        } else {
            // Monitor channel energies always, in every mode. Averaging
            // can lock before anyone speaks (hum on both channels) and
            // speech may then arrive mono-in-stereo; a locked channel
            // can also be wrong for the rest of the session (mic moved
            // to the other input, first window was one-sided noise) --
            // monitoring only while averaging made that lock deaf
            // forever. Cost is one multiply per input sample inside
            // the conversion pass (48 kHz stereo: 96k mult/s, beside
            // the kernel's ~272k MAC/s); decisions take effect from
            // the next callback, never per callback.
            if let Some((_, age)) = &mut self.switch_candidate {
                *age += frames;
                if *age > (self.src_rate as usize / 2).max(4000) {
                    self.switch_candidate = None;
                }
            }
            let mode = self.locked_channel.unwrap_or(None);
            for i in 0..frames {
                let mut frame_e = 0.0f64;
                let mut sum = 0.0f32;
                let mut finite = 0usize;
                for c in 0..self.channels {
                    let v = interleaved[i * self.channels + c];
                    if v.is_finite() {
                        sum += v;
                        finite += 1;
                        let e = v as f64 * v as f64;
                        self.calib_e[c] += e;
                        frame_e += e;
                    }
                }
                let v = match mode {
                    Some(c) => interleaved[i * self.channels + c],
                    // A NaN on one channel must not halve the other:
                    // average only the finite channels.
                    None => {
                        if finite == 0 {
                            0.0
                        } else {
                            sum / finite as f32
                        }
                    }
                };
                self.calib_avg_e += v as f64 * v as f64;
                if frame_e > 1e-8 {
                    self.calib_voiced_frames += 1;
                }
                self.buf.push(if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 });
            }
            {
                // (Monitoring block: kept scoped so the decision below
                // reads as one unit.)
                self.calib_frames += frames;
                // Decide once ~200ms of audio AND ~100ms of actual sound
                // have been seen, so we never inject switching clicks
                // and never lock on a silent start. A channel under 1%
                // of the other's energy (10% amplitude: faint dead-
                // channel noise) is not carrying speech.
                if self.calib_frames >= (self.src_rate as usize / 5).max(1600)
                    && self.calib_voiced_frames >= (self.src_rate as usize / 10).max(800)
                {
                    let (loudest, &max_e) = self
                        .calib_e
                        .iter()
                        .enumerate()
                        .max_by(|a, b| a.1.total_cmp(b.1))
                        .unwrap_or((0, &0.0));
                    let others_e: f64 = self.calib_e.iter().sum::<f64>() - max_e;
                    match mode {
                        Some(locked) => {
                            // Wrong-lock recovery: the locked channel
                            // is essentially silent while another
                            // carries the sound. Two consecutive
                            // windows confirm (one is a ding between
                            // words); any window where the locked
                            // channel carries sound clears the
                            // candidate. A locked channel that is
                            // loud (even with hum) never switches --
                            // speech on it is still audible, and
                            // flipping would risk the live channel.
                            if loudest != locked
                                && max_e > 1e-9
                                && self.calib_e[locked] < max_e * 0.01
                            {
                                if self.switch_candidate.map(|(c, _)| c) == Some(loudest) {
                                    self.locked_channel = Some(Some(loudest));
                                    self.switch_candidate = None;
                                } else {
                                    self.switch_candidate = Some((loudest, 0));
                                }
                            } else {
                                self.switch_candidate = None;
                            }
                        }
                        None => {
                            self.switch_candidate = None;
                            // Lock the loudest channel when it alone
                            // carries speech (the rest under 1% of
                            // its energy), or when averaging destroys
                            // the signal: an inverted pair cancels to
                            // ~0 and a lone live channel among many
                            // dilutes below 20% of its own energy.
                            // In-phase channels average at full level
                            // and stay averaged.
                            let chosen = if max_e > 1e-9
                                && (others_e < max_e * 0.01
                                    || self.calib_avg_e < max_e * 0.20)
                            {
                                Some(loudest)
                            } else {
                                None
                            };
                            if self.locked_channel.is_none() || chosen.is_some() {
                                self.locked_channel = Some(chosen);
                            }
                        }
                    }
                    // Fresh window for the next monitor decision.
                    self.calib_frames = 0;
                    self.calib_voiced_frames = 0;
                    self.calib_e.fill(0.0);
                    self.calib_avg_e = 0.0;
                }
            }
        }

        if self.src_rate == 16000 {
            let start = self.half_taps * 2;
            out.extend(self.buf.drain(start..));
            for s in out.iter_mut() {
                *s = self.highpass_16k(*s);
            }
            return;
        }

        out.reserve(((frames as f64) / self.step).ceil() as usize + 2);
        let limit = (self.buf.len().saturating_sub(self.half_taps + 1)) as f64;
        let taps = self.half_taps * 2 + 1;

        while self.phase < limit {
            let center = self.phase.floor() as usize;
            let frac = self.phase - center as f64;
            // Nearest polyphase row; exact for common mic rates (see table).
            let row = ((frac * self.phase_count as f64).round() as usize) % self.phase_count;
            let coeffs = &self.kernel[row * taps..(row + 1) * taps];
            let window = &self.buf[center - self.half_taps..center + self.half_taps + 1];
            // Coefficients are pre-normalized, so this is the whole kernel.
            let mut acc = 0.0f32;
            for (sample, coeff) in window.iter().zip(coeffs) {
                acc += sample * coeff;
            }
            out.push(self.highpass_16k(acc.clamp(-1.0, 1.0)));
            self.phase += self.step;
        }

        // Keep only the required lookback tail in `self.buf` and shift `self.phase` accordingly
        let consume = (self.phase.floor() as usize).saturating_sub(self.half_taps);
        if consume > 0 && consume < self.buf.len() {
            self.buf.drain(0..consume);
            self.phase -= consume as f64;
        }
    }
}

fn gcd(a: u32, b: u32) -> u32 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// Build the polyphase kernel table once at stream open. This is the only
/// place sin/cos run; coefficients are normalized per row so DC gain is 1.
fn build_kernel_table(src_rate: u32, half_taps: usize, cutoff_ratio: f64) -> (Vec<f32>, usize) {
    if src_rate == 16000 {
        return (Vec::new(), 1);
    }
    let denom = (16000 / gcd(src_rate, 16000)) as usize;
    let phase_count = denom.min(1024);
    let taps = half_taps * 2 + 1;
    let win_denom = half_taps as f64 + 1.0;
    let mut kernel = Vec::with_capacity(phase_count * taps);
    for row in 0..phase_count {
        let frac = row as f64 / phase_count as f64;
        let start = kernel.len();
        let mut norm = 0.0f64;
        for k in -(half_taps as isize)..=(half_taps as isize) {
            let x = k as f64 - frac;
            let sinc = if x.abs() < 1e-9 {
                1.0
            } else {
                let arg = PI * cutoff_ratio * x;
                arg.sin() / arg
            };
            // Hann window over [-half_taps-1, +half_taps+1]
            let w = 0.5 * (1.0 + (PI * x / win_denom).cos());
            let coeff = sinc * w;
            norm += coeff;
            kernel.push(coeff as f32);
        }
        if norm.abs() > 1e-9 {
            for coeff in &mut kernel[start..] {
                *coeff = (*coeff as f64 / norm) as f32;
            }
        }
    }
    (kernel, phase_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48k_sine_to_16k_cleanly_across_chunk_boundaries() {
        let mut r = Resampler16k::new(48000, 2);
        // Generate 1 second of 1000 Hz sine at 48 kHz stereo, fed in 480-frame (10ms) WASAPI chunks
        let mut out = Vec::new();
        for chunk_idx in 0..100 {
            let mut chunk = Vec::with_capacity(480 * 2);
            for i in 0..480 {
                let t = (chunk_idx * 480 + i) as f64 / 48000.0;
                let s = (2.0 * PI * 1000.0 * t).sin() as f32 * 0.5;
                chunk.push(s);
                chunk.push(s);
            }
            out.extend(r.push_interleaved(&chunk));
        }
        // Expect ~16000 output samples and clean non-clipped amplitude ~0.5
        assert!((out.len() as i32 - 16000).abs() < 40, "got {} samples", out.len());
        let peak = out[200..15000].iter().map(|s| s.abs()).fold(0.0f32, f32::max);
        assert!(peak > 0.45 && peak < 0.55, "unexpected peak {}", peak);
    }

    #[test]
    fn into_form_reuses_the_caller_buffer_and_matches_allocating_form() {
        let chunk: Vec<f32> = (0..960).map(|i| (i as f32 * 0.01).sin() * 0.4).collect();
        let mut a = Resampler16k::new(48000, 2);
        let mut b = Resampler16k::new(48000, 2);
        let mut buf: Vec<f32> = Vec::with_capacity(1024);
        let ptr = buf.as_ptr();
        for round in 0..50 {
            let expected = a.push_interleaved(&chunk);
            b.push_interleaved_into(&chunk, &mut buf);
            assert_eq!(buf, expected);
            assert_eq!(buf.as_ptr(), ptr, "output buffer reallocated");
            let _ = round;
        }
        // 16 kHz mono fast path also writes into the same buffer.
        let mut mono = Resampler16k::new(16000, 1);
        mono.push_interleaved_into(&chunk[..512], &mut buf);
        assert_eq!(buf.len(), 512);
        assert_eq!(buf.as_ptr(), ptr);
    }

    #[test]
    fn kernel_table_is_exact_polyphase_for_common_rates_and_normalized() {
        // 48k -> step 3 exactly: one phase. 44.1k -> 441/160: 160 phases.
        assert_eq!(Resampler16k::new(48000, 1).phase_count, 1);
        assert_eq!(Resampler16k::new(44100, 1).phase_count, 160);
        assert_eq!(Resampler16k::new(22050, 1).phase_count, 320);
        // Odd rates cap at 1024 nearest phases instead of a huge table.
        assert_eq!(Resampler16k::new(47999, 1).phase_count, 1024);
        let r = Resampler16k::new(44100, 1);
        assert_eq!(r.kernel.len(), 160 * 17);
        for row in r.kernel.chunks_exact(17) {
            let sum: f32 = row.iter().sum();
            assert!((sum - 1.0).abs() < 1e-5, "row DC gain {sum}");
        }
    }

    #[test]
    fn silent_start_does_not_lock_channel_averaging() {
        // 250 ms of silence, then a left-only mono-in-stereo mic: the
        // output must reach full amplitude, not the -6 dB average.
        let mut r = Resampler16k::new(48000, 2);
        for _ in 0..25 {
            r.push_interleaved(&vec![0.0f32; 480 * 2]);
        }
        let mut out = Vec::new();
        for chunk in 0..50 {
            let mut c = Vec::new();
            for i in 0..480 {
                let t = (chunk * 480 + i) as f64 / 48000.0;
                let s = (2.0 * PI * 1000.0 * t).sin() as f32 * 0.5;
                c.push(s);
                c.push(0.0);
            }
            out.extend(r.push_interleaved(&c));
        }
        let peak = out[out.len() / 2..]
            .iter()
            .map(|s| s.abs())
            .fold(0.0f32, f32::max);
        assert!(peak > 0.45, "left-only peak after silent start: {peak}");
    }

    fn stereo_sine(r: &mut Resampler16k, chunks: usize, left: f32, right: f32) -> Vec<f32> {
        let mut out = Vec::new();
        for chunk in 0..chunks {
            let mut c = Vec::new();
            for i in 0..480 {
                let t = (chunk * 480 + i) as f64 / 48000.0;
                let s = (2.0 * PI * 1000.0 * t).sin() as f32;
                c.push(s * left);
                c.push(s * right);
            }
            out.extend(r.push_interleaved(&c));
        }
        out
    }

    fn peak(out: &[f32]) -> f32 {
        out.iter().map(|s| s.abs()).fold(0.0f32, f32::max)
    }

    #[test]
    fn nan_channel_does_not_halve_the_live_channel_before_lock() {
        let mut r = Resampler16k::new(48000, 2);
        let mut out = Vec::new();
        for chunk in 0..10 {
            let mut c = Vec::new();
            for i in 0..480 {
                let t = (chunk * 480 + i) as f64 / 48000.0;
                c.push((2.0 * PI * 1000.0 * t).sin() as f32 * 0.5);
                c.push(f32::NAN);
            }
            out.extend(r.push_interleaved(&c));
        }
        assert!(peak(&out[100..]) > 0.45, "peak {}", peak(&out[100..]));
    }

    #[test]
    fn quiet_dead_channel_noise_does_not_block_mono_lock() {
        // Right channel carries only faint noise (4% amplitude): averaging
        // forever would halve the speech; the lock must pick the live one.
        let mut r = Resampler16k::new(48000, 2);
        let out = stereo_sine(&mut r, 50, 0.5, 0.02);
        assert!(peak(&out[out.len() / 2..]) > 0.45, "peak {}", peak(&out[out.len() / 2..]));
    }

    #[test]
    fn hum_locked_averaging_switches_when_speech_arrives_on_one_channel() {
        // Fan hum on both channels locks "average" before anyone speaks;
        // speech then arrives mono-in-stereo. Averaging must not stick
        // at -6 dB for the whole session.
        let mut r = Resampler16k::new(48000, 2);
        let _ = stereo_sine(&mut r, 50, 0.01, 0.01);
        let out = stereo_sine(&mut r, 50, 0.5, 0.01);
        assert!(peak(&out[out.len() / 2..]) > 0.45, "peak {}", peak(&out[out.len() / 2..]));
    }

    #[test]
    fn wrong_channel_lock_recovers_when_speech_moves_to_the_other_channel() {
        // Locking was one-way: once a channel was chosen, monitoring
        // stopped, so speech that later arrived only on the other
        // channel (mic moved to the other input, first window was a
        // one-sided noise burst) was discarded for the whole session.
        // A locked channel that goes essentially silent while the
        // other carries sustained sound must hand over.
        let mut r = Resampler16k::new(48000, 2);
        let _ = stereo_sine(&mut r, 50, 0.5, 0.0); // locks left
        let out = stereo_sine(&mut r, 80, 0.0, 0.5); // speech now right-only
        assert!(
            peak(&out[out.len() / 2..]) > 0.45,
            "right-only speech after a left lock must recover, peak {}",
            peak(&out[out.len() / 2..])
        );
    }

    #[test]
    fn a_brief_one_sided_ding_does_not_steal_the_channel_lock() {
        // The recovery above must not flip on a short notification
        // ding on the other channel while the user is between words:
        // one calibration window of other-channel sound is not a
        // moved microphone.
        let mut r = Resampler16k::new(48000, 2);
        let _ = stereo_sine(&mut r, 50, 0.5, 0.0); // locks left
        let _ = stereo_sine(&mut r, 20, 0.0, 0.5); // ~200 ms ding, right
        let out = stereo_sine(&mut r, 50, 0.5, 0.0); // user speaks left again
        assert!(
            peak(&out[out.len() / 2..]) > 0.45,
            "left speech after a right ding must stay locked, peak {}",
            peak(&out[out.len() / 2..])
        );
    }

    #[test]
    fn high_rate_interfaces_keep_speech_and_reject_aliases() {
        // 96/192 kHz interfaces: a 1 kHz tone survives at full level,
        // a 12 kHz tone (above the 8 kHz output Nyquist) must not fold
        // back into the speech band. The kernel widens with the
        // decimation step to hold its time span.
        for src_rate in [96_000u32, 192_000] {
            for (freq, lo, hi) in [(1_000.0f64, 0.45f32, 0.55f32), (12_000.0, 0.0, 0.05)] {
                let mut r = Resampler16k::new(src_rate, 1);
                let mut out = Vec::new();
                let total = src_rate as usize;
                let mut done = 0usize;
                while done < total {
                    let n = 1024.min(total - done);
                    let chunk: Vec<f32> = (0..n)
                        .map(|i| {
                            let t = (done + i) as f64 / src_rate as f64;
                            (2.0 * PI * freq * t).sin() as f32 * 0.5
                        })
                        .collect();
                    out.extend(r.push_interleaved(&chunk));
                    done += n;
                }
                assert!((out.len() as i32 - 16000).abs() < 40, "{src_rate} {freq}: {} samples", out.len());
                let peak = peak(&out[500..15000]);
                assert!(peak >= lo && peak <= hi, "{src_rate}Hz {freq}Hz peak {peak}");
            }
        }
    }

    #[test]
    fn mic_on_a_later_channel_of_a_multichannel_interface_is_not_diluted() {
        // 4/8-channel USB interfaces put the mic on channel 3+ while
        // channels 1-2 are silent: calibration that only watches the
        // first pair locks "average everything" and dilutes speech
        // by the channel count (-12 dB at 4 ch) for the whole session.
        let mut r = Resampler16k::new(48000, 4);
        let mut out = Vec::new();
        for chunk in 0..50 {
            let mut c = Vec::new();
            for i in 0..480 {
                let t = (chunk * 480 + i) as f64 / 48000.0;
                let s = (2.0 * PI * 1000.0 * t).sin() as f32 * 0.5;
                c.extend_from_slice(&[0.0, 0.0, s, 0.0]);
            }
            out.extend(r.push_interleaved(&c));
        }
        assert!(peak(&out[out.len() / 2..]) > 0.45, "peak {}", peak(&out[out.len() / 2..]));
    }

    #[test]
    fn inverted_stereo_pair_does_not_cancel_to_silence() {
        // A stereo pair with one channel polarity-inverted (wiring /
        // driver) averages to near-silence at full speech level on
        // both channels: energy calibration sees two live channels
        // and locks averaging forever.
        let mut r = Resampler16k::new(48000, 2);
        let out = stereo_sine(&mut r, 50, 0.5, -0.5);
        assert!(peak(&out[out.len() / 2..]) > 0.45, "peak {}", peak(&out[out.len() / 2..]));
    }

    #[test]
    fn upsamples_8k_telephony_rate_cleanly() {
        let mut r = Resampler16k::new(8000, 1);
        let mut out = Vec::new();
        for chunk in 0..100 {
            let c: Vec<f32> = (0..80)
                .map(|i| {
                    let t = (chunk * 80 + i) as f64 / 8000.0;
                    (2.0 * PI * 1000.0 * t).sin() as f32 * 0.5
                })
                .collect();
            out.extend(r.push_interleaved(&c));
        }
        assert!((out.len() as i32 - 16000).abs() < 40, "got {} samples", out.len());
        let peak = peak(&out[200..15000]);
        assert!(peak > 0.45 && peak < 0.55, "unexpected peak {peak}");
    }

    #[test]
    fn resamples_44k1_and_odd_rate_sine_cleanly() {
        for src_rate in [44100u32, 47999] {
            let mut r = Resampler16k::new(src_rate, 1);
            let mut out = Vec::new();
            let total = src_rate as usize; // 1 second
            let mut done = 0usize;
            while done < total {
                let n = 441.min(total - done);
                let chunk: Vec<f32> = (0..n)
                    .map(|i| {
                        let t = (done + i) as f64 / src_rate as f64;
                        (2.0 * PI * 1000.0 * t).sin() as f32 * 0.5
                    })
                    .collect();
                out.extend(r.push_interleaved(&chunk));
                done += n;
            }
            assert!((out.len() as i32 - 16000).abs() < 40, "{src_rate}: {} samples", out.len());
            let peak = out[200..15000].iter().map(|s| s.abs()).fold(0.0f32, f32::max);
            assert!(peak > 0.45 && peak < 0.55, "{src_rate}: peak {peak}");
        }
    }
}
