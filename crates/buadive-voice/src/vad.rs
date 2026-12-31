/// Adaptive, non-poisoning Voice Activity Detector for always-listening Windows microphones.
///
/// Unlike naive calibrators that lock onto speech if the user talks immediately, this tracks
/// the ambient floor asymmetrically (fast downward tracking, ultra-slow upward tracking only
/// during non-speech), so quiet laptop/USB mics trigger on the very first voiced frame.
#[derive(Debug, Clone)]
pub struct SimpleVad {
    noise_floor: f32,
    speech_frames: usize,
    silence_frames: usize,
    in_speech: bool,
    silence_limit_frames: usize,
    /// Steady-level tracking for the hum escape: a fan/USB hum above the
    /// threshold otherwise reads as speech forever (the floor only adapts
    /// during non-speech, and the threshold clamp sat below loud hum).
    steady_frames: usize,
    steady_ref_rms: f32,
    steady_limit_frames: usize,
    /// Consecutive frames below the learned floor. Downward floor
    /// tracking waits for a sustained run of these (see `process`).
    below_floor_frames: usize,
}

impl SimpleVad {
    /// `frame_ms`: duration of each audio chunk (32ms for 512 samples @ 16kHz)
    pub fn new(silence_ms: u64, frame_ms: u64) -> Self {
        let silence_limit_frames = ((silence_ms / frame_ms.max(1)).max(12)) as usize;
        Self {
            noise_floor: 0.0012,
            speech_frames: 0,
            silence_frames: 0,
            in_speech: false,
            silence_limit_frames,
            steady_frames: 0,
            steady_ref_rms: 0.0,
            // ~6 s of level-steady "speech" is ambient hum, not a voice:
            // real speech amplitude varies syllable to syllable.
            steady_limit_frames: (6_000 / frame_ms.max(1)).max(60) as usize,
            below_floor_frames: 0,
        }
    }

    /// Reset per-utterance state while preserving the learned ambient `noise_floor`.
    pub fn reset_utterance(&mut self) {
        self.speech_frames = 0;
        self.silence_frames = 0;
        self.in_speech = false;
        self.steady_frames = 0;
        self.steady_ref_rms = 0.0;
        self.below_floor_frames = 0;
    }

    pub fn reset(&mut self) {
        self.noise_floor = 0.0012;
        self.reset_utterance();
    }

    /// Inherit an in-flight utterance state (Silero degrading to
    /// this fallback mid-speech): without it the fallback starts
    /// not-in-speech, so trailing silence never endpoints the
    /// utterance the neural model had already opened.
    pub(crate) fn seed_speech_state(&mut self, in_speech: bool, silence_frames: usize) {
        self.in_speech = in_speech;
        self.silence_frames = if in_speech {
            silence_frames.min(self.silence_limit_frames.saturating_sub(1))
        } else {
            0
        };
        self.steady_frames = 0;
        self.steady_ref_rms = 0.0;
        self.below_floor_frames = 0;
    }

    pub fn is_in_speech(&self) -> bool {
        self.in_speech
    }

    pub fn silence_limit_frames(&self) -> usize {
        self.silence_limit_frames
    }

    pub fn noise_floor(&self) -> f32 {
        self.noise_floor
    }

    /// Returns `(is_voiced_now, rms_level, utterance_ended)`
    pub fn process(&mut self, samples: &[f32]) -> (bool, f32, bool) {
        if samples.is_empty() {
            return (false, 0.0, false);
        }
        // Non-finite samples count as silence: one NaN frame used to
        // poison noise_floor to NaN and deafen the VAD permanently.
        let sum_sq: f32 = samples
            .iter()
            .map(|s| {
                let c = if s.is_finite() { s.clamp(-1.0, 1.0) } else { 0.0 };
                c * c
            })
            .sum();
        let rms = (sum_sq / samples.len() as f32).sqrt();

        // Sensitive threshold that works cleanly on USB & built-in laptop mics.
        // The upper clamp must clear a learned loud hum: capping it at
        // 0.09 left hum above that permanently "voiced". It must also
        // stay below the maximum RMS a clamped frame can produce
        // (1.0): a clipping-level hum learned floor 0.50 and pushed
        // the threshold to 1.05, deaf by construction -- not even a
        // clipped shout could trigger until silence decayed the floor.
        let threshold = (self.noise_floor * 2.1 + 0.0015).clamp(0.0020, 0.98);
        let voiced = rms >= threshold;

        if voiced {
            self.speech_frames += 1;
            self.silence_frames = 0;
            self.below_floor_frames = 0;
            // Trigger immediately on the first voiced frame (backed by 384ms pre-speech ring buffer)
            self.in_speech = true;
            if self.steady_ref_rms > 0.0
                && (rms - self.steady_ref_rms).abs() <= self.steady_ref_rms * 0.07
            {
                self.steady_frames += 1;
                self.steady_ref_rms = self.steady_ref_rms * 0.98 + rms * 0.02;
            } else {
                self.steady_ref_rms = rms;
                self.steady_frames = 1;
            }
            if self.steady_frames >= self.steady_limit_frames {
                // Level-steady for ~6 s: ambient hum the floor never got
                // to learn because it triggered speech on frame zero.
                // Learn it as the floor, end the phantom utterance, and
                // let real (louder, varying) speech trigger above it.
                self.noise_floor = (rms / 1.8).clamp(0.0003, 0.55);
                self.in_speech = false;
                self.speech_frames = 0;
                self.silence_frames = 0;
                self.steady_frames = 0;
                self.steady_ref_rms = 0.0;
                return (false, rms, true);
            }
            (true, rms, false)
        } else {
            // Decay the steady evidence, never reset it on one quiet
            // frame: amplitude-modulated hum dips below the threshold
            // for a frame every few seconds, and a reset there meant
            // the hum escape could never accumulate its ~6 s while
            // the dip was too short to endpoint on silence either --
            // in_speech stuck true forever. A real pause still
            // drains the evidence frame by frame, and the silence
            // endpoint below clears whatever remains, so steady
            // speech cannot accumulate across utterances.
            self.steady_frames = self.steady_frames.saturating_sub(1);
            if self.steady_frames == 0 {
                self.steady_ref_rms = 0.0;
            }
            // Asymmetric ambient floor tracking: drop down quickly in
            // sustained silence, rise very slowly in steady hum. The
            // downward step is 20% a frame, so it must not run on a
            // single below-floor frame: one dip in modulated hum
            // crashed the just-learned floor enough for the hum to
            // re-trigger as speech, restarting the phantom cycle.
            // A frame is not ambient evidence; a silence-limit run
            // of them is, and genuine silence still relearns fast.
            if rms < self.noise_floor {
                self.below_floor_frames += 1;
                if self.below_floor_frames >= self.silence_limit_frames {
                    self.noise_floor =
                        (self.noise_floor * 0.80 + rms * 0.20).clamp(0.0003, 0.55);
                }
            } else {
                self.below_floor_frames = 0;
                if !self.in_speech {
                    // Upward tracking must be glacial AND capped where the
                    // threshold just clears this ambient (floor = rms/1.8,
                    // as the steady-hum escape learns it). Tracking toward
                    // rms itself converged over minutes of always-listening
                    // and raised the threshold to 2.1x ambient, deafening
                    // soft speech over a learned hum for the whole session.
                    // A genuinely louder ambient still escapes via the
                    // steady-hum path above.
                    let target = (rms / 1.8).clamp(0.0003, 0.55);
                    if self.noise_floor < target {
                        self.noise_floor =
                            (self.noise_floor * 0.9999 + target * 0.0001).clamp(0.0003, 0.55);
                    }
                }
            }

            if self.in_speech {
                self.silence_frames += 1;
                if self.silence_frames >= self.silence_limit_frames {
                    self.in_speech = false;
                    self.speech_frames = 0;
                    self.silence_frames = 0;
                    self.steady_frames = 0;
                    self.steady_ref_rms = 0.0;
                    return (false, rms, true);
                }
            } else {
                self.speech_frames = 0;
            }
            (false, rms, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn immediate_speech_on_frame_zero_is_detected_and_ends_after_silence() {
        let mut vad = SimpleVad::new(512, 32);
        let speech = vec![0.012f32; 512];
        let quiet = vec![0.0004f32; 512];

        let (v0, _, ended0) = vad.process(&speech);
        assert!(v0, "speech on very first frame must not be dropped");
        assert!(!ended0);
        assert!(vad.is_in_speech());

        let mut ended = false;
        for _ in 0..20 {
            let (_, _, e) = vad.process(&quiet);
            if e {
                ended = true;
                break;
            }
        }
        assert!(ended, "silence after speech must trigger utterance_ended");
    }

    #[test]
    fn nan_frame_does_not_poison_the_vad() {
        let mut vad = SimpleVad::new(450, 32);
        let (voiced, rms, _) = vad.process(&vec![f32::NAN; 512]);
        assert!(!voiced && rms.is_finite());
        assert!(vad.noise_floor().is_finite());
        let (voiced, _, _) = vad.process(&vec![0.05f32; 512]);
        assert!(voiced, "speech after a NaN frame must still trigger");
    }

    #[test]
    fn steady_hum_escapes_instead_of_reading_as_speech_forever() {
        let mut vad = SimpleVad::new(450, 32);
        let hum = vec![0.03f32; 512];
        let mut ended_at = None;
        for i in 0..400 {
            let (_, _, ended) = vad.process(&hum);
            if ended {
                ended_at = Some(i);
                break;
            }
        }
        let ended_at = ended_at.expect("steady hum must end the phantom utterance");
        assert!(ended_at < 220, "ended at frame {ended_at}");
        // The hum is now the learned floor: it no longer triggers...
        for _ in 0..50 {
            assert!(!vad.process(&hum).0, "learned hum must stay non-voiced");
        }
        // ...but louder, varying speech above it does.
        assert!(vad.process(&vec![0.09f32; 512]).0);
    }

    #[test]
    fn hum_with_periodic_quiet_dips_still_escapes() {
        // Amplitude-modulated hum (fan/AC cycling) dips below the
        // threshold for a frame every few seconds. That dip is far
        // shorter than the silence limit, so the phantom utterance
        // never endpoints on silence -- and resetting the steady
        // evidence on the dip meant the hum escape never fired
        // either: in_speech stuck true forever, segmenting nothing.
        let mut vad = SimpleVad::new(450, 32);
        let hum = vec![0.03f32; 512];
        let dip = vec![0.0004f32; 512];
        let mut ended = false;
        for _ in 0..20 {
            for _ in 0..100 {
                if vad.process(&hum).2 {
                    ended = true;
                }
            }
            if vad.process(&dip).2 {
                ended = true;
            }
            if ended {
                break;
            }
        }
        assert!(ended, "dipping hum must still end the phantom utterance");
        assert!(!vad.is_in_speech());
        for _ in 0..50 {
            assert!(!vad.process(&hum).0, "learned hum must stay non-voiced");
        }
        assert!(
            vad.process(&vec![0.09f32; 512]).0,
            "louder speech above the learned hum must still trigger"
        );
        // Genuine sustained silence (the hum actually stopped) still
        // relearns the floor downward, so soft speech triggers again.
        for _ in 0..100 {
            vad.process(&dip);
        }
        assert!(
            vad.process(&vec![0.01f32; 512]).0,
            "soft speech after sustained silence must trigger (floor {})",
            vad.noise_floor()
        );
    }

    #[test]
    fn learned_hum_floor_does_not_creep_up_and_deafen_soft_speech() {
        let mut vad = SimpleVad::new(450, 32);
        let hum = vec![0.03f32; 512];
        for _ in 0..400 {
            if vad.process(&hum).2 {
                break;
            }
        }
        // ~10 s more of the same hum: the floor must not keep rising
        // toward the hum level (threshold 2.1x floor), or speech at
        // 1.7x the hum RMS stops triggering seconds after the escape.
        for _ in 0..312 {
            assert!(!vad.process(&hum).0);
        }
        assert!(
            vad.process(&vec![0.051f32; 512]).0,
            "soft speech over learned hum must still trigger"
        );
    }

    #[test]
    fn learned_floor_does_not_creep_up_over_a_long_session() {
        // Always-listening runs for hours: upward floor tracking that
        // converges on the ambient RMS itself (instead of stopping
        // where the threshold clears it) raises the threshold to
        // 2.1x ambient within minutes and deafens soft speech over
        // that ambient for the rest of the session.
        let mut vad = SimpleVad::new(450, 32);
        let hum = vec![0.03f32; 512];
        for _ in 0..400 {
            if vad.process(&hum).2 {
                break;
            }
        }
        // ~10.7 minutes more of the same hum.
        for _ in 0..20_000 {
            assert!(!vad.process(&hum).0);
        }
        assert!(
            vad.process(&vec![0.051f32; 512]).0,
            "soft speech over learned hum must still trigger after 10 min (floor {})",
            vad.noise_floor()
        );
    }

    #[test]
    fn loud_steady_hum_is_learned_instead_of_phantom_utterances_forever() {
        // A loud fan/hum at RMS 0.20 sat above both clamps (floor
        // 0.06, threshold 0.09), so the steady escape could never
        // learn it: a phantom utterance ended every ~6 s forever and
        // speech segmentation never settled.
        let mut vad = SimpleVad::new(450, 32);
        let hum = vec![0.20f32; 512];
        let mut ended = false;
        for _ in 0..400 {
            if vad.process(&hum).2 {
                ended = true;
                break;
            }
        }
        assert!(ended, "steady loud hum must end the phantom utterance");
        for _ in 0..50 {
            assert!(!vad.process(&hum).0, "learned loud hum must stay non-voiced");
        }
        assert!(
            vad.process(&vec![0.26f32; 512]).0,
            "speech above the loud hum must still trigger"
        );
    }

    #[test]
    fn clipping_level_hum_never_makes_the_threshold_unreachable() {
        // Steady hum at RMS 0.90 learns floor 0.50, and the threshold
        // formula then sits at 1.05 -- above the maximum RMS a
        // clamped frame can ever produce (1.0). The VAD was deaf by
        // construction: not even a clipped shout could trigger it
        // until silence decayed the floor. The threshold must stay
        // reachable while the learned hum itself stays non-voiced.
        let mut vad = SimpleVad::new(450, 32);
        let hum = vec![0.90f32; 512];
        for _ in 0..400 {
            if vad.process(&hum).2 {
                break;
            }
        }
        for _ in 0..50 {
            assert!(!vad.process(&hum).0, "learned clipping hum must stay non-voiced");
        }
        assert!(
            vad.process(&vec![1.0f32; 512]).0,
            "a clipped shout over the hum must still trigger (floor {})",
            vad.noise_floor()
        );
    }

    #[test]
    fn varying_speech_never_trips_the_hum_escape() {
        let mut vad = SimpleVad::new(450, 32);
        for i in 0..600 {
            let level = if i % 2 == 0 { 0.02 } else { 0.055 };
            let (voiced, _, ended) = vad.process(&vec![level; 512]);
            assert!(voiced && !ended, "frame {i}");
        }
    }

    #[test]
    fn seeded_speech_state_still_endpoints_on_silence() {
        // When Silero degrades mid-utterance, the fallback inherits
        // the in-speech state: seeded silence must still end the
        // utterance instead of hanging it until the hard cap.
        let mut vad = SimpleVad::new(450, 32);
        vad.seed_speech_state(true, 10);
        assert!(vad.is_in_speech());
        let quiet = vec![0.0004f32; 512];
        let mut ended = false;
        for _ in 0..20 {
            if vad.process(&quiet).2 {
                ended = true;
                break;
            }
        }
        assert!(ended, "seeded utterance must endpoint");
        // Seeding non-speech never manufactures an utterance.
        let mut vad = SimpleVad::new(450, 32);
        vad.seed_speech_state(false, 10);
        assert!(!vad.is_in_speech());
        assert!(!vad.process(&quiet).2);
    }
}
