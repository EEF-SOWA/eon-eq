//! What apps play into the output device, for the input device to read back at the same sample times.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const FRAMES: u64 = 65536;

/// Stereo f32 frames, each packed in one word. One writer, any readers, no locks.
pub struct Ring {
    frames: [AtomicU64; FRAMES as usize],
    /// Sample time after the last frame written.
    end: AtomicU64,
    /// Earliest sample time whose slot holds valid data in this stretch.
    floor: AtomicU64,
    /// Everything from here to `end` was written without a gap. Only the writer uses it.
    run_start: AtomicU64,
    /// Fewest frames that were left after a read while the writer ran; `u32::MAX` before the first.
    min_headroom: AtomicU32,
    /// Writes that came after their frames were read.
    underruns: AtomicU64,
    /// How far reads went past the `end` they saw. Only a write into that makes it an underrun: a writer that paused
    /// comes back later than that.
    missed_end: AtomicU64,
}

impl Ring {
    pub const fn new() -> Ring {
        Ring {
            frames: [const { AtomicU64::new(0) }; FRAMES as usize],
            end: AtomicU64::new(0),
            floor: AtomicU64::new(0),
            run_start: AtomicU64::new(0),
            min_headroom: AtomicU32::new(u32::MAX),
            underruns: AtomicU64::new(0),
            missed_end: AtomicU64::new(0),
        }
    }

    fn slot(&self, at: u64) -> &AtomicU64 {
        &self.frames[(at % FRAMES) as usize]
    }

    pub fn write(&self, start: u64, samples: &[f32]) {
        let end = self.end.load(Ordering::Relaxed);
        let run_start = self.run_start.load(Ordering::Relaxed);
        let missed = self.missed_end.swap(0, Ordering::Relaxed);
        // a read during an earlier write may note its miss only after that write looked
        let written_since = missed > run_start && missed <= end;
        if written_since || missed > start && missed - start < FRAMES {
            self.min_headroom.store(0, Ordering::Relaxed);
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        if start > end || start < run_start {
            self.run_start.store(start, Ordering::Relaxed);
        }
        if end == 0 || start >= end.saturating_add(FRAMES) {
            // every slot before this is a lap old, so reading skips it instead of zeroing it
            self.floor.store(start, Ordering::Release);
        } else {
            // nothing played in between, so what the ring holds there is a lap old
            for at in end.max(start.saturating_sub(FRAMES))..start {
                self.slot(at).store(0, Ordering::Relaxed);
            }
            if start < self.floor.load(Ordering::Relaxed) {
                self.floor.store(start, Ordering::Release);
            }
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
    pub fn read(&self, start: u64, samples: &mut [f32], writer_running: bool) {
        let end = self.end.load(Ordering::Acquire);
        let floor = self.floor.load(Ordering::Acquire);
        let frames = (samples.len() / 2) as u64;
        if writer_running && end > 0 && frames > 0 {
            let read_end = start.saturating_add(frames);
            if read_end <= end {
                let head = (end - read_end).min(u64::from(u32::MAX)) as u32;
                self.min_headroom.fetch_min(head, Ordering::Relaxed);
            } else {
                self.missed_end.fetch_max(read_end, Ordering::Relaxed);
            }
        }
        for (at, frame) in (start..).zip(samples.as_chunks_mut::<2>().0) {
            let held = at >= floor && at < end && at + FRAMES >= end;
            let word = if held {
                self.slot(at).load(Ordering::Relaxed)
            } else {
                0
            };
            frame[0] = f32::from_bits(word as u32);
            frame[1] = f32::from_bits((word >> 32) as u32);
        }
    }

    /// Forgets what was played and its headroom, but not the underruns, which nobody may have seen yet.
    pub fn clear(&self) {
        let end = self.end.load(Ordering::Relaxed);
        let run_start = self.run_start.load(Ordering::Relaxed);
        self.end.store(0, Ordering::Release);
        let missed = self.missed_end.swap(0, Ordering::Relaxed);
        if missed > run_start && missed <= end {
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        self.min_headroom.store(u32::MAX, Ordering::Relaxed);
    }

    /// The fewest frames of headroom, `u32::MAX` when unobserved, and the underruns.
    pub fn stats(&self) -> (u32, u64) {
        (
            self.min_headroom.load(Ordering::Relaxed),
            self.underruns.load(Ordering::Relaxed),
        )
    }

    pub fn reset_stats(&self) {
        self.min_headroom.store(u32::MAX, Ordering::Relaxed);
        self.underruns.store(0, Ordering::Relaxed);
        self.missed_end.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(ring: &Ring, start: u64, frames: usize) -> Vec<f32> {
        let mut out = vec![9.0; frames * 2];
        ring.read(start, &mut out, false);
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

    #[test]
    fn headroom_is_the_least_of_all_reads() {
        let ring = Ring::new();
        let mut out = [0.0; 20];
        // nothing written yet
        ring.read(0, &mut out, true);
        assert_eq!(ring.stats(), (u32::MAX, 0));
        ring.write(0, &[0.5; 200]);
        for (start, least) in [(50, 40), (70, 20), (60, 20), (90, 0)] {
            ring.read(start, &mut out, true);
            assert_eq!(ring.stats(), (least, 0));
        }
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 0));
    }

    #[test]
    fn a_write_after_its_frames_were_read_is_an_underrun() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 2000]);
        let mut out = [0.0; 256];
        ring.read(950, &mut out, true);
        assert_eq!(ring.stats(), (u32::MAX, 0));
        ring.write(1000, &[0.5; 256]);
        assert_eq!(ring.stats(), (0, 1));
        // counted once
        ring.write(1128, &[0.5; 256]);
        assert_eq!(ring.stats(), (0, 1));
    }

    #[test]
    fn a_miss_noted_after_its_write_is_an_underrun() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 2000]);
        ring.write(1000, &[0.5; 256]);
        // a read of 950..1078 that saw the end at 1000 and got here only now
        ring.missed_end.fetch_max(1078, Ordering::Relaxed);
        assert_eq!(ring.stats(), (u32::MAX, 0));
        ring.write(1128, &[0.5; 256]);
        assert_eq!(ring.stats(), (0, 1));
        // counted once
        ring.write(1256, &[0.5; 256]);
        assert_eq!(ring.stats(), (0, 1));
        // later than a whole write, and with a pause after it
        ring.missed_end.fetch_max(1200, Ordering::Relaxed);
        ring.write(2000, &[0.5; 256]);
        assert_eq!(ring.stats(), (0, 2));
        // what the pause left out was never written
        ring.missed_end.fetch_max(1900, Ordering::Relaxed);
        ring.write(2128, &[0.5; 256]);
        assert_eq!(ring.stats(), (0, 2));
    }

    #[test]
    fn a_late_miss_counts_after_the_time_starts_over() {
        let ring = Ring::new();
        ring.write(9000, &[0.5; 200]);
        ring.clear();
        ring.write(0, &[0.5; 200]);
        ring.missed_end.fetch_max(50, Ordering::Relaxed);
        ring.write(100, &[0.5; 200]);
        assert_eq!(ring.stats(), (0, 1));
    }

    #[test]
    fn only_a_reset_forgets_the_underruns() {
        let ring = Ring::new();
        let mut out = [0.0; 256];
        ring.write(0, &[0.5; 2000]);
        ring.read(950, &mut out, true);
        ring.write(1000, &[0.5; 256]);
        ring.read(1100, &mut out, true);
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 1));
        // the miss before the clear is gone
        ring.write(1128, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 1));
        ring.reset_stats();
        assert_eq!(ring.stats(), (u32::MAX, 0));
    }

    #[test]
    fn a_write_after_clear_does_not_zero_the_old_lap() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 40]);
        let old = ring.slot(10).load(Ordering::Relaxed);
        assert_ne!(old, 0);
        ring.clear();
        ring.write(100_000, &[0.7; 40]);
        assert_eq!(read(&ring, 99_990, 10), [0.0; 20]);
        assert_eq!(read(&ring, 100_000, 10), [0.7; 20]);
        assert_eq!(read(&ring, 65_536, 20), [0.0; 40]);
        assert_eq!(ring.slot(10).load(Ordering::Relaxed), old);
    }

    #[test]
    fn a_full_lap_gap_does_not_zero_the_old_lap() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 40]);
        let old = ring.slot(10).load(Ordering::Relaxed);
        let start = 20 + FRAMES;
        ring.write(start, &[0.7; 40]);
        assert_eq!(read(&ring, start - 10, 10), [0.0; 20]);
        assert_eq!(read(&ring, start, 10), [0.7; 20]);
        assert_eq!(ring.slot(10).load(Ordering::Relaxed), old);
    }

    #[test]
    fn a_late_miss_is_counted_when_cleared() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 2000]);
        ring.write(1000, &[0.5; 256]);
        ring.missed_end.fetch_max(1078, Ordering::Relaxed);
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 1));
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 1));
    }

    #[test]
    fn a_miss_during_a_pause_is_not_counted_when_cleared() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 2000]);
        ring.write(2000, &[0.5; 256]);
        ring.missed_end.fetch_max(1200, Ordering::Relaxed);
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 0));
    }

    #[test]
    fn a_write_before_the_floor_keeps_its_frames_readable() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 20]);
        ring.write(200_000, &[0.7; 20]);
        ring.write(150_000, &[0.9; 20]);
        assert_eq!(read(&ring, 150_000, 10), [0.9; 20]);
    }

    #[test]
    fn a_pause_is_no_underrun() {
        let ring = Ring::new();
        let mut out = [0.0; 256];
        ring.write(0, &[0.5; 2000]);
        for start in [950, 1078, 1206] {
            ring.read(start, &mut out, true);
        }
        assert_eq!(ring.stats(), (u32::MAX, 0));
        // back right where the reads ended
        ring.write(1334, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 0));
        // reads after the writer stopped don't count either
        ring.read(1400, &mut out, false);
        ring.write(1462, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 0));
        // nor does what was missed before a reset
        ring.read(1500, &mut out, true);
        ring.reset_stats();
        ring.write(1590, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 0));
    }
}
