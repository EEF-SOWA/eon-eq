//! What apps play into the output device, for the input device to read back at the same sample times.

use std::sync::atomic::{AtomicU64, Ordering};

pub const FRAMES: u64 = 65536;

/// Stereo f32 frames, each packed in one word. One writer, any readers, no locks.
pub struct Ring {
    frames: [AtomicU64; FRAMES as usize],
    /// Sample time after the last frame written.
    end: AtomicU64,
}

impl Ring {
    pub const fn new() -> Ring {
        Ring {
            frames: [const { AtomicU64::new(0) }; FRAMES as usize],
            end: AtomicU64::new(0),
        }
    }

    fn slot(&self, at: u64) -> &AtomicU64 {
        &self.frames[(at % FRAMES) as usize]
    }

    pub fn write(&self, start: u64, samples: &[f32]) {
        // nothing played in between, so what the ring holds there is a lap old
        let end = self.end.load(Ordering::Relaxed);
        for at in end.max(start.saturating_sub(FRAMES))..start {
            self.slot(at).store(0, Ordering::Relaxed);
        }
        let mut at = start;
        for frame in samples.as_chunks::<2>().0 {
            let word = u64::from(frame[0].to_bits()) | u64::from(frame[1].to_bits()) << 32;
            self.slot(at).store(word, Ordering::Relaxed);
            at += 1;
        }
        self.end.store(at, Ordering::Release);
    }

    /// Silence where nothing was played.
    pub fn read(&self, start: u64, samples: &mut [f32]) {
        let end = self.end.load(Ordering::Acquire);
        for (at, frame) in (start..).zip(samples.as_chunks_mut::<2>().0) {
            let held = at < end && at + FRAMES >= end;
            let word = if held {
                self.slot(at).load(Ordering::Relaxed)
            } else {
                0
            };
            frame[0] = f32::from_bits(word as u32);
            frame[1] = f32::from_bits((word >> 32) as u32);
        }
    }

    pub fn clear(&self) {
        self.end.store(0, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(ring: &Ring, start: u64, frames: usize) -> Vec<f32> {
        let mut out = vec![9.0; frames * 2];
        ring.read(start, &mut out);
        out
    }

    #[test]
    fn reads_back_across_the_wrap() {
        let ring = Ring::new();
        ring.write(FRAMES - 1, &[0.1, 0.2, 0.3, 0.4]);
        assert_eq!(read(&ring, FRAMES - 1, 2), [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn a_stopped_writer_is_silence_not_a_loop() {
        let ring = Ring::new();
        ring.write(100, &[0.5; 20]);
        assert_eq!(read(&ring, 100 + FRAMES, 10), [0.0; 20]);
        assert_eq!(
            read(&ring, 108, 4),
            [0.5, 0.5, 0.5, 0.5, 0.0, 0.0, 0.0, 0.0]
        );
    }

    #[test]
    fn a_gap_is_silence_after_the_writer_returns() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 200]);
        ring.write(FRAMES + 50, &[0.7; 20]);
        assert_eq!(read(&ring, FRAMES + 40, 10), [0.0; 20]);
        assert_eq!(read(&ring, FRAMES + 50, 10), [0.7; 20]);
        // overwritten since
        assert_eq!(read(&ring, 40, 10), [0.0; 20]);
    }
}
