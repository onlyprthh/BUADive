use std::collections::VecDeque;

#[derive(Debug, Clone)]
pub struct TimestampedFrame {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub rms: f32,
    pub voiced: bool,
    pub samples: Vec<f32>,
}

/// Ephemeral in-memory timestamped PCM frame ring buffer (DIVE2.md §Voice / AmphionLive).
///
/// Preserves ~1.5s of 16 kHz frames across utterance and barge-in boundaries, tracking
/// `last_consumed_seq` so replaying across an interruption boundary recovers opening words
/// like "no, Ahmed" without ever dropping "no" or duplicating earlier already-transcribed audio.
#[derive(Debug, Clone)]
pub struct AudioRingBuffer {
    frames: VecDeque<TimestampedFrame>,
    capacity: usize,
    next_seq: u64,
    last_consumed_seq: u64,
}

impl AudioRingBuffer {
    pub fn new(capacity_frames: usize) -> Self {
        let cap = capacity_frames.max(4);
        Self {
            frames: VecDeque::with_capacity(cap + 1),
            capacity: cap,
            next_seq: 1,
            last_consumed_seq: 0,
        }
    }

    pub fn push(&mut self, timestamp_ms: u64, rms: f32, voiced: bool, samples: Vec<f32>) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        if self.frames.len() >= self.capacity {
            self.frames.pop_front();
        }
        self.frames.push_back(TimestampedFrame {
            seq,
            timestamp_ms,
            rms,
            voiced,
            samples,
        });
        seq
    }

    /// Borrowed-frame push for the capture hot path: pre-onset frames
    /// arrive every 32 ms for as long as the mic is on (hours of
    /// silence included), so the evicted frame's buffer is recycled
    /// instead of allocating a fresh `Vec` per frame forever.
    pub fn push_slice(&mut self, timestamp_ms: u64, rms: f32, voiced: bool, samples: &[f32]) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        let mut buf = if self.frames.len() >= self.capacity {
            self.frames.pop_front().map(|f| f.samples).unwrap_or_default()
        } else {
            Vec::new()
        };
        buf.clear();
        buf.extend_from_slice(samples);
        self.frames.push_back(TimestampedFrame {
            seq,
            timestamp_ms,
            rms,
            voiced,
            samples: buf,
        });
        seq
    }

    pub fn mark_consumed(&mut self, seq: u64) {
        if seq > self.last_consumed_seq {
            self.last_consumed_seq = seq;
        }
    }

    pub fn last_consumed_seq(&self) -> u64 {
        self.last_consumed_seq
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Returns only unconsumed frames (`seq > last_consumed_seq`), capped to the newest `max_frames`,
    /// and marks them consumed so a subsequent replay can never double-feed the same audio.
    pub fn take_unconsumed_for_replay(&mut self, max_frames: usize) -> Vec<TimestampedFrame> {
        if max_frames == 0 {
            return Vec::new();
        }
        let floor = self.last_consumed_seq;
        // Clone only the frames actually replayed (the newest
        // `max_frames` unconsumed), not every unconsumed frame twice.
        let matching = self.frames.iter().filter(|f| f.seq > floor).count();
        let skip = matching.saturating_sub(max_frames);
        let slice: Vec<TimestampedFrame> = self
            .frames
            .iter()
            .filter(|f| f.seq > floor)
            .skip(skip)
            .cloned()
            .collect();
        if let Some(last) = slice.last() {
            self.last_consumed_seq = self.last_consumed_seq.max(last.seq);
        }
        slice
    }

    /// Flattens unconsumed replay frames into a contiguous 16 kHz PCM vector ready for STT feeding.
    pub fn take_unconsumed_pcm(&mut self, max_frames: usize) -> Vec<f32> {
        let frames = self.take_unconsumed_for_replay(max_frames);
        let total: usize = frames.iter().map(|f| f.samples.len()).sum();
        let mut pcm = Vec::with_capacity(total);
        for f in frames {
            pcm.extend_from_slice(&f.samples);
        }
        pcm
    }

    /// Returns true only when recent frames contain sustained voiced speech (preventing brief
    /// ambient bangs, keyboard clacks, or transient background noises from triggering interruption).
    pub fn has_sustained_speech(&self, lookback_frames: usize, min_voiced: usize, min_rms: f32) -> bool {
        let voiced_count = self
            .frames
            .iter()
            .rev()
            .take(lookback_frames.max(1))
            .filter(|f| f.voiced && f.rms >= min_rms)
            .count();
        voiced_count >= min_voiced.max(1)
    }

    /// Clears ephemeral audio memory (never touches disk).
    pub fn clear(&mut self) {
        self.frames.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replays_only_unconsumed_frames_across_interruption_boundary() {
        let mut ring = AudioRingBuffer::new(16);
        let s1 = ring.push(0, 0.05, true, vec![1.0; 4]);
        let s2 = ring.push(32, 0.06, true, vec![2.0; 4]);
        ring.mark_consumed(s2);

        // Interruption speech ("no, Ahmed") arrives right across the boundary
        let _s3 = ring.push(64, 0.08, true, vec![3.0; 4]);
        let s4 = ring.push(96, 0.09, true, vec![4.0; 4]);

        let replay = ring.take_unconsumed_for_replay(12);
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0].samples, vec![3.0; 4]);
        assert_eq!(replay[1].samples, vec![4.0; 4]);
        assert!(replay[0].seq > s1);
        assert_eq!(ring.last_consumed_seq(), s4);

        // Replaying again immediately returns ZERO duplicate frames!
        assert!(ring.take_unconsumed_for_replay(12).is_empty());
    }

    #[test]
    fn push_slice_recycles_the_evicted_frame_buffer() {
        let mut ring = AudioRingBuffer::new(4);
        for i in 0..4 {
            ring.push_slice(i * 32, 0.01, false, &[i as f32; 512]);
        }
        let warm_ptrs: Vec<_> = ring.frames.iter().map(|f| f.samples.as_ptr()).collect();
        // Silence-hours steady state: every further frame must reuse
        // one of the warm allocations, never allocate a new one.
        for i in 4..200 {
            ring.push_slice(i * 32, 0.01, false, &[i as f32; 512]);
            assert!(warm_ptrs.contains(&ring.frames.back().unwrap().samples.as_ptr()));
            assert_eq!(ring.frames.back().unwrap().samples[0], i as f32);
            assert_eq!(ring.len(), 4);
        }
    }

    #[test]
    fn zero_frame_replay_returns_nothing_and_consumes_nothing() {
        let mut ring = AudioRingBuffer::new(16);
        ring.push(0, 0.05, true, vec![1.0; 4]);
        ring.push(32, 0.06, true, vec![2.0; 4]);
        assert!(ring.take_unconsumed_for_replay(0).is_empty());
        assert_eq!(ring.last_consumed_seq(), 0);
        assert_eq!(ring.take_unconsumed_for_replay(2).len(), 2);
    }

    #[test]
    fn ignores_single_frame_background_transient_for_interruption() {
        let mut ring = AudioRingBuffer::new(16);
        ring.push(0, 0.002, false, vec![0.0; 4]);
        ring.push(32, 0.12, true, vec![0.2; 4]); // single desk thump
        ring.push(64, 0.002, false, vec![0.0; 4]);
        assert!(!ring.has_sustained_speech(6, 3, 0.015));

        ring.push(96, 0.05, true, vec![0.1; 4]);
        ring.push(128, 0.06, true, vec![0.1; 4]);
        ring.push(160, 0.05, true, vec![0.1; 4]);
        assert!(ring.has_sustained_speech(6, 3, 0.015));
    }
}
