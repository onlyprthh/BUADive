use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::f32::consts::PI;
use std::path::{Path, PathBuf};

const EMBED_DIM: usize = 24;
const SAMPLE_RATE: f32 = 16_000.0;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeakerProfile {
    pub owner_label: String,
    pub embedding: Vec<f32>,
    pub samples_enrolled: usize,
    pub threshold: f32,
}

impl SpeakerProfile {
    pub fn default_path() -> PathBuf {
        buadive_core::AppConfig::config_path()
            .parent()
            .map(|p| p.join("voice-profile.json"))
            .unwrap_or_else(|| std::env::temp_dir().join("buadive-voice-profile.json"))
    }

    pub fn load(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let prof: Self = serde_json::from_str(&raw).ok()?;
        Self::sanitized(prof)
    }

    /// A corrupt/hand-edited/migrated profile must not reject (or
    /// accept) every utterance: a zero/non-finite embedding is no
    /// profile, the threshold is clamped to the enrollment range, and
    /// the embedding is renormalized -- matching is a dot product
    /// over assumed-unit vectors, so a scaled embedding otherwise
    /// matches everything or nothing regardless of the speaker.
    fn sanitized(mut prof: Self) -> Option<Self> {
        let norm_sq: f32 = prof.embedding.iter().map(|v| v * v).sum();
        if prof.embedding.len() != EMBED_DIM
            || prof.samples_enrolled == 0
            || !norm_sq.is_finite()
            || norm_sq <= 1e-8
            || !prof.threshold.is_finite()
        {
            return None;
        }
        prof.threshold = prof.threshold.clamp(0.50, 0.95);
        l2_normalize(&mut prof.embedding);
        Some(prof)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create profile dir {}", parent.display()))?;
        }
        let json = serde_json::to_string_pretty(self)?;
        std::fs::write(path, json)
            .with_context(|| format!("failed to write speaker profile {}", path.display()))?;
        Ok(())
    }

    pub fn delete(path: &Path) -> Result<()> {
        if path.exists() {
            std::fs::remove_file(path)
                .with_context(|| format!("failed to delete speaker profile {}", path.display()))?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SpeakerVerdict {
    /// Speaker filtering disabled or no profile enrolled yet.
    Disabled,
    /// Stop / Cancel ALWAYS bypasses speaker verification (DIVE2.md §Voice).
    BypassedForStop,
    /// Audio matches enrolled speaker profile above threshold.
    OwnerMatch { similarity: f32 },
    /// Audio does not match enrolled owner (e.g. background TV or another person).
    NonOwner { similarity: f32 },
    /// Utterance clip too short for reliable verification; fail open for speech capture, never for auth.
    InsufficientAudio,
}

impl SpeakerVerdict {
    pub fn should_accept_for_capture(&self) -> bool {
        !matches!(self, SpeakerVerdict::NonOwner { .. })
    }
}

/// Pure-Rust on-device opt-in speaker verifier.
///
/// Extracts a compact 24-dim vocal-tract spectral-envelope + harmonic-pitch fingerprint from
/// 16 kHz PCM in <1 ms with zero external dependencies. Never blocks Stop and NEVER serves
/// as authorization for consequential desktop actions.
#[derive(Debug, Clone)]
pub struct SpeakerVerifier {
    enabled: bool,
    profile: Option<SpeakerProfile>,
    enrollment_accumulator: Vec<Vec<f32>>,
    threshold: f32,
}

impl SpeakerVerifier {
    pub fn new(enabled: bool, threshold: f32, profile: Option<SpeakerProfile>) -> Self {
        Self {
            enabled,
            // Same sanitization as load: however the profile arrived,
            // an invalid one fails open (Disabled), never NonOwner.
            profile: profile.and_then(SpeakerProfile::sanitized),
            enrollment_accumulator: Vec::new(),
            threshold: if threshold.is_finite() {
                threshold.clamp(0.50, 0.95)
            } else {
                0.78
            },
        }
    }

    pub(crate) fn requires_verification(&self) -> bool {
        self.enabled && self.profile.is_some()
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    pub fn profile(&self) -> Option<&SpeakerProfile> {
        self.profile.as_ref()
    }

    pub fn clear_profile(&mut self) {
        self.profile = None;
        self.enrollment_accumulator.clear();
    }

    /// Adds one enrollment clip (~0.5s+ of 16 kHz voiced PCM) and updates the enrolled profile.
    pub fn enroll_sample(&mut self, owner_label: &str, pcm_16k: &[f32]) -> Result<usize> {
        let emb = extract_voice_embedding(pcm_16k)
            .ok_or_else(|| anyhow!("voice sample too short or silent for enrollment"))?;
        self.enrollment_accumulator.push(emb);
        // Bounded: enrollment is a handful of clips; an unbounded
        // accumulator would grow (and re-average O(n)) forever if a
        // caller kept enrolling in a long session. Oldest clips drop.
        const MAX_ENROLLMENT_CLIPS: usize = 32;
        if self.enrollment_accumulator.len() > MAX_ENROLLMENT_CLIPS {
            self.enrollment_accumulator.remove(0);
        }
        let n = self.enrollment_accumulator.len();
        let mut mean = vec![0.0f32; EMBED_DIM];
        for v in &self.enrollment_accumulator {
            for i in 0..EMBED_DIM {
                mean[i] += v[i] / n as f32;
            }
        }
        // Coherence guard: averaging near-opposite embeddings gives a
        // near-zero mean, and normalizing it manufactured a profile
        // that matched nobody (or a noise direction) -- the owner
        // was rejected on every utterance for the rest of the
        // session. Same-owner clips cohere (mean norm near 1);
        // incoherent enrollment fails and keeps the old profile.
        let coherence = mean.iter().map(|v| v * v).sum::<f32>().sqrt();
        if !coherence.is_finite() || coherence < 0.25 {
            self.enrollment_accumulator.pop();
            return Err(anyhow!(
                "voice sample does not match the enrolled voice; profile unchanged"
            ));
        }
        l2_normalize(&mut mean);
        self.profile = Some(SpeakerProfile {
            owner_label: owner_label.trim().to_string(),
            embedding: mean,
            samples_enrolled: n,
            threshold: self.threshold,
        });
        Ok(n)
    }

    pub fn verify(&self, pcm_16k: &[f32], is_stop_command: bool) -> SpeakerVerdict {
        if is_stop_command {
            return SpeakerVerdict::BypassedForStop;
        }
        if !self.enabled {
            return SpeakerVerdict::Disabled;
        }
        let Some(ref prof) = self.profile else {
            return SpeakerVerdict::Disabled;
        };
        let Some(emb) = extract_voice_embedding(pcm_16k) else {
            return SpeakerVerdict::InsufficientAudio;
        };
        let sim = cosine_similarity(&emb, &prof.embedding);
        // The current setting decides: max(config, profile) froze the
        // enrollment-time threshold over a later, deliberately
        // lowered sensitivity setting, so a false-rejected owner
        // could not fix it in settings. (Profile threshold remains
        // as the enrollment record; `new` clamps the setting.)
        let thr = self.threshold.clamp(0.50, 0.95);
        if sim >= thr {
            SpeakerVerdict::OwnerMatch { similarity: sim }
        } else {
            SpeakerVerdict::NonOwner { similarity: sim }
        }
    }
}

/// Extracts a 24-dim L2-normalized pure-Rust acoustic speaker fingerprint using Goertzel
/// filterbank energies across 20 log-spaced vocal bands (90 Hz .. 4200 Hz), normalized ZCR,
/// low/high spectral tilt, and pitch periodicity features.
pub fn extract_voice_embedding(pcm_16k: &[f32]) -> Option<Vec<f32>> {
    if pcm_16k.len() < 1600 {
        return None;
    }
    let energy: f32 = pcm_16k
        .iter()
        .map(|s| if s.is_finite() { s * s } else { 0.0 })
        .sum::<f32>()
        / pcm_16k.len() as f32;
    let rms = energy.sqrt();
    if !rms.is_finite() || rms < 0.004 {
        return None;
    }

    // 20 log-spaced vocal bands spanning fundamental pitch (90 Hz) through formants F1-F4 (4200 Hz)
    const BANDS: [f32; 20] = [
        95.0, 125.0, 160.0, 205.0, 260.0, 330.0, 420.0, 530.0, 670.0, 840.0, 1050.0, 1300.0,
        1600.0, 1950.0, 2350.0, 2800.0, 3250.0, 3650.0, 3950.0, 4200.0,
    ];

    let frame_len = 512usize;
    let hop = 256usize;
    // Hann window computed once: the old per-band Goertzel recomputed
    // cos() for every sample of every band of every frame (~500k cos
    // calls per verification).
    let hann: Vec<f32> = (0..frame_len)
        .map(|i| 0.5 * (1.0 - (2.0 * PI * i as f32 / (frame_len as f32 - 1.0)).cos()))
        .collect();
    let mut band_acc = [0.0f32; 20];
    let mut zcr_acc = 0.0f32;
    let mut frames = 0usize;

    // Same 48-frame MAC budget, strided across the whole clip: the
    // fixed hop-256 scan covered only the first ~0.8 s, so whoever
    // spoke first owned the verdict for a 3 s capture clip (a TV
    // burst before the owner rejected the owner; the owner opening
    // then handing over passed). Short clips keep the legacy hop-256
    // positions exactly, so enrollment/early-verify embeddings are
    // unchanged; longer clips spread the 48 frames evenly to the
    // exact clip end.
    const MAX_FRAMES: usize = 48;
    let span = pcm_16k.len() - frame_len;
    let positions: Vec<usize> = (0..MAX_FRAMES)
        .map(|i| {
            if span <= (MAX_FRAMES - 1) * hop {
                i * hop
            } else {
                (i as u64 * span as u64 / (MAX_FRAMES - 1) as u64) as usize
            }
        })
        .take_while(|pos| *pos <= span)
        .collect();
    let frame_rms: Vec<f32> = positions
        .iter()
        .map(|pos| {
            let frame = &pcm_16k[*pos..*pos + frame_len];
            (frame.iter().map(|s| s * s).sum::<f32>() / frame_len as f32).sqrt()
        })
        .collect();
    // The frame gate follows the clip's typical frame, not its
    // loudest stretch: relative to whole-clip RMS, a loud opening
    // burst raised the gate above every quiet owner frame after it,
    // so striding covered the owner but the gate discarded them and
    // the burst alone owned the verdict. Median frame RMS is the
    // majority speaker's level; min() with the global RMS keeps the
    // legacy gate when silence dilutes the clip, and the absolute
    // floor keeps digital silence out when the median is silence.
    let mut sorted: Vec<f32> = frame_rms
        .iter()
        .map(|r| if r.is_finite() { *r } else { 0.0 })
        .collect();
    sorted.sort_by(f32::total_cmp);
    let median = if sorted.is_empty() {
        0.0
    } else if sorted.len() % 2 == 1 {
        sorted[sorted.len() / 2]
    } else {
        (sorted[sorted.len() / 2 - 1] + sorted[sorted.len() / 2]) / 2.0
    };
    let reference = if median > 0.0 { rms.min(median) } else { rms };
    let gate = (reference * 0.35).max(0.002f32.min(rms * 0.35));
    for (pos, f_rms) in positions.iter().zip(&frame_rms) {
        let frame = &pcm_16k[*pos..*pos + frame_len];
        if *f_rms >= gate {
            for (bi, &freq) in BANDS.iter().enumerate() {
                let p = goertzel_power(frame, &hann, freq, SAMPLE_RATE);
                band_acc[bi] += (p + 1e-6).ln();
            }
            let mut zc = 0usize;
            for w in frame.windows(2) {
                if (w[0] >= 0.0) != (w[1] >= 0.0) {
                    zc += 1;
                }
            }
            zcr_acc += zc as f32 / frame_len as f32;
            frames += 1;
        }
    }

    if frames == 0 {
        return None;
    }

    let inv = 1.0 / frames as f32;
    let mut emb = Vec::with_capacity(EMBED_DIM);
    let mut band_mean = 0.0f32;
    for b in &mut band_acc {
        *b *= inv;
        band_mean += *b;
    }
    band_mean /= 20.0;

    // Mean-normalize log band energies for volume/microphone-gain invariance!
    for &b in &band_acc {
        emb.push(b - band_mean);
    }

    let low_band: f32 = band_acc[0..6].iter().sum::<f32>() / 6.0;
    let mid_band: f32 = band_acc[6..13].iter().sum::<f32>() / 7.0;
    let high_band: f32 = band_acc[13..20].iter().sum::<f32>() / 7.0;

    emb.push(low_band - mid_band);
    emb.push(mid_band - high_band);
    emb.push(low_band - high_band);
    emb.push((zcr_acc * inv) * 4.0);

    l2_normalize(&mut emb);
    Some(emb)
}

fn goertzel_power(frame: &[f32], hann: &[f32], target_hz: f32, sample_rate: f32) -> f32 {
    let n = frame.len() as f32;
    let omega = 2.0 * PI * target_hz / sample_rate;
    let coeff = 2.0 * omega.cos();
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    for (&sample, &w) in frame.iter().zip(hann) {
        // Hann window reduces spectral leakage across vocal formants
        let clean = if sample.is_finite() { sample } else { 0.0 };
        let s0 = clean * w + coeff * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - coeff * s1 * s2;
    (power / (n * n)).max(0.0)
}

fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 1e-8 {
        for x in v {
            *x /= norm;
        }
    }
}

pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum::<f32>()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synth_voice(base_hz: f32, f1: f32, f2: f32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|i| {
                let t = i as f32 / SAMPLE_RATE;
                0.25 * (2.0 * PI * base_hz * t).sin()
                    + 0.18 * (2.0 * PI * f1 * t).sin()
                    + 0.12 * (2.0 * PI * f2 * t).sin()
            })
            .collect()
    }

    #[test]
    fn enrolls_matches_owner_rejects_distinct_voice_and_always_bypasses_stop() {
        let mut verifier = SpeakerVerifier::new(true, 0.78, None);
        let owner1 = synth_voice(125.0, 520.0, 1450.0, 4096);
        let owner2 = synth_voice(130.0, 540.0, 1500.0, 4096);
        let other = synth_voice(260.0, 920.0, 2700.0, 4096);

        assert_eq!(verifier.enroll_sample("Ali", &owner1).unwrap(), 1);
        assert_eq!(verifier.enroll_sample("Ali", &owner2).unwrap(), 2);

        let v_owner = verifier.verify(&owner2, false);
        assert!(matches!(v_owner, SpeakerVerdict::OwnerMatch { .. }), "{v_owner:?}");

        let v_other = verifier.verify(&other, false);
        assert!(matches!(v_other, SpeakerVerdict::NonOwner { .. }), "{v_other:?}");
        assert!(!v_other.should_accept_for_capture());

        // Stop ALWAYS bypasses speaker verification even for non-owner!
        assert_eq!(verifier.verify(&other, true), SpeakerVerdict::BypassedForStop);

        // Profile round-trips to disk and deletes cleanly
        let tmp = std::env::temp_dir().join(format!("buadive-spk-{}.json", buadive_core::Uuid::new_v4()));
        verifier.profile().unwrap().save(&tmp).unwrap();
        let loaded = SpeakerProfile::load(&tmp).unwrap();
        assert_eq!(loaded.owner_label, "Ali");
        SpeakerProfile::delete(&tmp).unwrap();
        assert!(!tmp.exists());
    }

    #[test]
    fn long_clip_embedding_covers_whole_clip_not_just_opening() {
        // 48 frames at hop 256 cover only the first ~0.8 s: whoever
        // spoke first owned the verdict for a full 3 s capture clip.
        // A cough/TV burst before the owner spoke rejected the owner;
        // the owner opening then handing over to someone else passed.
        // Striding the same 48 frames across the whole clip must flip
        // both verdicts at the same MAC cost.
        let mut verifier = SpeakerVerifier::new(true, 0.78, None);
        let owner = synth_voice(125.0, 520.0, 1450.0, 4096);
        verifier.enroll_sample("Ali", &owner).unwrap();
        let head = 12_800; // exactly the old frame window
        let tail = 48_000 - head; // capture PCM cap
        let mut other_then_owner = synth_voice(260.0, 920.0, 2700.0, head);
        other_then_owner.extend(synth_voice(125.0, 520.0, 1450.0, tail));
        let verdict = verifier.verify(&other_then_owner, false);
        assert!(matches!(verdict, SpeakerVerdict::OwnerMatch { .. }), "{verdict:?}");
        let mut owner_then_other = synth_voice(125.0, 520.0, 1450.0, head);
        owner_then_other.extend(synth_voice(260.0, 920.0, 2700.0, tail));
        let verdict = verifier.verify(&owner_then_other, false);
        assert!(matches!(verdict, SpeakerVerdict::NonOwner { .. }), "{verdict:?}");
    }

    #[test]
    fn loud_opening_burst_does_not_gate_out_the_quiet_owner_majority() {
        // Striding fixed frame coverage, but the frame gate was
        // relative to whole-clip RMS: a loud 0.8 s TV burst raised
        // the gate above every quiet owner frame in the remaining
        // 2.2 s, so the embedding was the burst alone and the owner
        // majority was rejected. The gate must follow the clip's
        // typical (median) frame, not its loudest stretch.
        let mut verifier = SpeakerVerifier::new(true, 0.78, None);
        let owner = synth_voice(125.0, 520.0, 1450.0, 4096);
        verifier.enroll_sample("Ali", &owner).unwrap();
        let head = 12_800;
        let tail = 48_000 - head;
        let loud_other: Vec<f32> = synth_voice(260.0, 920.0, 2700.0, head)
            .iter().map(|s| s * 3.0).collect();
        let quiet_owner: Vec<f32> = synth_voice(125.0, 520.0, 1450.0, tail)
            .iter().map(|s| s * 0.25).collect();
        let mut clip = loud_other;
        clip.extend(quiet_owner);
        let verdict = verifier.verify(&clip, false);
        assert!(matches!(verdict, SpeakerVerdict::OwnerMatch { .. }), "{verdict:?}");
        // Mirror: loud owner majority, quiet other tail still passes,
        // and a loud other majority still rejects.
        let loud_owner: Vec<f32> = synth_voice(125.0, 520.0, 1450.0, tail)
            .iter().map(|s| s * 3.0).collect();
        let quiet_other: Vec<f32> = synth_voice(260.0, 920.0, 2700.0, head)
            .iter().map(|s| s * 0.25).collect();
        let mut clip = quiet_other;
        clip.extend(loud_owner);
        let verdict = verifier.verify(&clip, false);
        assert!(matches!(verdict, SpeakerVerdict::OwnerMatch { .. }), "{verdict:?}");
        let mut clip: Vec<f32> = synth_voice(125.0, 520.0, 1450.0, head)
            .iter().map(|s| s * 0.25).collect();
        clip.extend(synth_voice(260.0, 920.0, 2700.0, tail).iter().map(|s| s * 3.0));
        let verdict = verifier.verify(&clip, false);
        assert!(matches!(verdict, SpeakerVerdict::NonOwner { .. }), "{verdict:?}");
    }

    #[test]
    fn scaled_profile_embedding_is_normalized_before_matching() {
        // Cosine here is a bare dot product over assumed-unit vectors:
        // a profile whose embedding is scaled (hand-edited, migrated)
        // either matches everything (norm > 1) or nothing (norm << 1),
        // rejecting the owner on every utterance.
        let mut verifier = SpeakerVerifier::new(true, 0.78, None);
        let owner = synth_voice(125.0, 520.0, 1450.0, 4096);
        verifier.enroll_sample("Ali", &owner).unwrap();
        let mut prof = verifier.profile().unwrap().clone();
        for v in &mut prof.embedding {
            *v *= 0.01;
        }
        let verifier = SpeakerVerifier::new(true, 0.78, Some(prof));
        let verdict = verifier.verify(&owner, false);
        assert!(matches!(verdict, SpeakerVerdict::OwnerMatch { .. }), "{verdict:?}");
        // A NaN config threshold must not reject everyone either.
        let verifier = SpeakerVerifier::new(true, f32::NAN, verifier.profile().cloned());
        let verdict = verifier.verify(&owner, false);
        assert!(matches!(verdict, SpeakerVerdict::OwnerMatch { .. }), "{verdict:?}");
    }

    #[test]
    fn lowering_the_threshold_setting_actually_lowers_the_bar() {
        // Verify used max(config, profile): the threshold frozen into
        // the profile at enrollment overrode a later, deliberately
        // lowered sensitivity setting forever, so an owner being
        // false-rejected could not fix it in settings.
        let mut verifier = SpeakerVerifier::new(true, 0.95, None);
        let owner = synth_voice(125.0, 520.0, 1450.0, 4096);
        verifier.enroll_sample("Ali", &owner).unwrap();
        let near = synth_voice(165.0, 640.0, 1750.0, 4096);
        let strict = verifier.verify(&near, false);
        assert!(
            matches!(strict, SpeakerVerdict::NonOwner { similarity } if similarity > 0.50),
            "probe clip must sit between the two thresholds: {strict:?}"
        );
        let relaxed = SpeakerVerifier::new(true, 0.50, verifier.profile().cloned());
        let verdict = relaxed.verify(&near, false);
        assert!(matches!(verdict, SpeakerVerdict::OwnerMatch { .. }), "{verdict:?}");
    }

    #[test]
    fn enrollment_that_cancels_itself_out_never_replaces_the_profile() {
        // Averaging near-opposite embeddings yields a near-zero mean;
        // normalizing it produced a profile that matched nobody (or
        // a noise direction), rejecting the owner on every utterance
        // for the rest of the session. Incoherent enrollment must
        // fail and keep the previous profile.
        let mut verifier = SpeakerVerifier::new(true, 0.78, None);
        let owner = synth_voice(125.0, 520.0, 1450.0, 4096);
        verifier.enroll_sample("Ali", &owner).unwrap();
        let before = verifier.profile().unwrap().embedding.clone();
        // Seed the accumulator with cancelling unit vectors, then
        // enroll once more: the mean coherence collapses.
        let mut a = vec![0.0f32; EMBED_DIM];
        a[0] = 1.0;
        let mut b = vec![0.0f32; EMBED_DIM];
        b[0] = -1.0;
        verifier.enrollment_accumulator = vec![a.clone(), b.clone(), a, b];
        assert!(verifier.enroll_sample("Ali", &owner).is_err());
        assert_eq!(verifier.profile().unwrap().embedding, before);
        assert!(matches!(
            verifier.verify(&owner, false),
            SpeakerVerdict::OwnerMatch { .. }
        ));
    }

    #[test]
    fn corrupt_profile_cannot_reject_every_utterance() {
        // A hand-edited/corrupt profile with threshold > 1 would make
        // every final a NonOwner rejection; load must clamp it, and a
        // zero embedding is not a profile at all.
        let tmp = std::env::temp_dir().join(format!("buadive-spk-{}.json", buadive_core::Uuid::new_v4()));
        let mut emb = vec![0.0f32; EMBED_DIM];
        emb[0] = 1.0;
        std::fs::write(
            &tmp,
            serde_json::json!({
                "owner_label": "Ali",
                "embedding": emb,
                "samples_enrolled": 1,
                "threshold": 2.0,
            })
            .to_string(),
        )
        .unwrap();
        let loaded = SpeakerProfile::load(&tmp).expect("profile loads");
        assert!(loaded.threshold <= 0.95, "threshold {}", loaded.threshold);
        std::fs::write(
            &tmp,
            serde_json::json!({
                "owner_label": "Ali",
                "embedding": vec![0.0f32; EMBED_DIM],
                "samples_enrolled": 1,
                "threshold": 0.78,
            })
            .to_string(),
        )
        .unwrap();
        assert!(SpeakerProfile::load(&tmp).is_none());
        let _ = std::fs::remove_file(&tmp);
    }
}
