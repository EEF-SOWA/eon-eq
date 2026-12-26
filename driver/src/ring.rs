//! What apps play into the output device, for the input device to read back at the same sample times.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

pub const FRAMES: u64 = 65536;

/// Stereo f32 frames, each packed in one word. One writer, any readers, no locks.
pub struct Ring {
    frames: [AtomicU64; FRAMES as usize],
    /// Odd while a write that doesn't follow the last one is under way: `floor`, `end` and the slots don't match then.
    seq: AtomicU64,
    /// Sample time after the last frame written.
    end: AtomicU64,
    /// Sample time after the last frame whose slot write has begun; published before slots.
    begin: AtomicU64,
    /// Earliest sample time whose slot holds valid data in this stretch.
    floor: AtomicU64,
    /// Everything from here to `end` was written without a gap. Only the writer uses it.
    run_start: AtomicU64,
    /// Fewest frames that were left after a read while the writer ran; `u32::MAX` before the first.
    min_headroom: AtomicU32,
    /// Writes that came after their frames were read.
    underruns: AtomicU64,
    /// What reads wanted past the `end` they saw, from the first missing frame on; `u64::MAX` and 0 for nothing. Only
    /// a write into that makes it an underrun: a writer that paused comes back later than that.
    missed_start: AtomicU64,
    missed_end: AtomicU64,
    /// The stretch the last `clear` ended, for a miss in it that is noted only after that. Its end is 0 once checked.
    cleared_start: AtomicU64,
    cleared_end: AtomicU64,
}

/// Whether frames of the stretch were missed, both as start and end.
fn overlap(miss: (u64, u64), stretch: (u64, u64)) -> bool {
    miss.0 < stretch.1 && miss.1 > stretch.0
}

impl Ring {
    pub const fn new() -> Ring {
        Ring {
            frames: [const { AtomicU64::new(0) }; FRAMES as usize],
            seq: AtomicU64::new(0),
            end: AtomicU64::new(0),
            begin: AtomicU64::new(0),
            floor: AtomicU64::new(0),
            run_start: AtomicU64::new(0),
            min_headroom: AtomicU32::new(u32::MAX),
            underruns: AtomicU64::new(0),
            missed_start: AtomicU64::new(u64::MAX),
            missed_end: AtomicU64::new(0),
            cleared_start: AtomicU64::new(0),
            cleared_end: AtomicU64::new(0),
        }
    }

    fn slot(&self, at: u64) -> &AtomicU64 {
        &self.frames[(at % FRAMES) as usize]
    }

    pub fn write(&self, start: u64, samples: &[f32]) {
        let finish = start + (samples.len() / 2) as u64;
        let end = self.end.load(Ordering::Relaxed);
        let run_start = self.run_start.load(Ordering::Relaxed);
        let forward = end > 0 && start >= end && start < end.saturating_add(FRAMES);
        let cleared = self.take_cleared();
        if let Some(miss) = self.take_miss() {
            let (lo, hi) = miss;
            // a read during an earlier write may note its miss only after that write looked
            let late = overlap(miss, (run_start, end));
            // a writer that goes on also gets to what was missed past this write
            let now = hi > start && hi - start < FRAMES && (forward || lo < finish);
            if late || now {
                self.min_headroom.store(0, Ordering::Relaxed);
            }
            if late || now || overlap(miss, cleared) {
                self.underruns.fetch_add(1, Ordering::Relaxed);
            }
        }
        if forward {
            // publish the range before any slot it writes, so a reader that sees one of
            // these slots also sees that its interval was reached and can drop the read
            self.begin.store(finish, Ordering::Relaxed);
            fence(Ordering::Release);
            // nothing played in between, so what the ring holds there is a lap old
            for at in end..start {
                self.slot(at).store(0, Ordering::Relaxed);
            }
        } else {
            self.seq.fetch_add(1, Ordering::Relaxed);
            fence(Ordering::Release);
            self.end.store(0, Ordering::Relaxed);
            // every slot outside this write is of another stretch, so reading skips it instead of zeroing it
            self.floor.store(start, Ordering::Relaxed);
            self.begin.store(finish, Ordering::Relaxed);
        }
        if !forward || start > end {
            self.run_start.store(start, Ordering::Relaxed);
        }
        for (at, frame) in (start..).zip(samples.as_chunks::<2>().0) {
            let word = u64::from(frame[0].to_bits()) | u64::from(frame[1].to_bits()) << 32;
            self.slot(at).store(word, Ordering::Relaxed);
        }
        self.end.store(finish, Ordering::Release);
        if !forward {
            self.seq.fetch_add(1, Ordering::Release);
        }
    }

    /// Silence where nothing was played, and all of it when the time jumps meanwhile.
    pub fn read(&self, start: u64, samples: &mut [f32], writer_running: bool) {
        let seq = self.seq.load(Ordering::Acquire);
        if seq % 2 == 1 {
            samples.fill(0.0);
            return;
        }
        let end = self.end.load(Ordering::Acquire);
        let floor = self.floor.load(Ordering::Acquire);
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
        fence(Ordering::Acquire);
        let end_after = self.end.load(Ordering::Acquire);
        let begin_after = self.begin.load(Ordering::Acquire);
        let seq_after = self.seq.load(Ordering::Acquire);
        let limit = start.saturating_add(FRAMES);
        if seq_after != seq || end_after > limit || begin_after > limit {
            samples.fill(0.0);
            return;
        }
        let frames = (samples.len() / 2) as u64;
        if writer_running && end > 0 && frames > 0 {
            let read_end = start.saturating_add(frames);
            if read_end <= end {
                let head = (end - read_end).min(u64::from(u32::MAX)) as u32;
                self.min_headroom.fetch_min(head, Ordering::Relaxed);
            } else {
                self.note_miss(start.max(end), read_end);
            }
        }
    }

    fn note_miss(&self, start: u64, end: u64) {
        self.missed_start.fetch_min(start, Ordering::Relaxed);
        self.missed_end.fetch_max(end, Ordering::Release);
    }

    /// The frames missed since the last call, as start and end.
    fn take_miss(&self) -> Option<(u64, u64)> {
        let hi = self.missed_end.swap(0, Ordering::Acquire);
        if hi == 0 {
            return None;
        }
        // the last call may have taken the start of a miss whose end came after it: its last frame is still sure
        let lo = self.missed_start.swap(u64::MAX, Ordering::Relaxed);
        Some((lo.min(hi - 1), hi))
    }

    /// The stretch the last `clear` ended, once.
    fn take_cleared(&self) -> (u64, u64) {
        (
            self.cleared_start.load(Ordering::Relaxed),
            self.cleared_end.swap(0, Ordering::Relaxed),
        )
    }

    /// Forgets what was played and its headroom, but not the underruns, which nobody may have seen yet.
    pub fn clear(&self) {
        let end = self.end.load(Ordering::Relaxed);
        let run_start = self.run_start.load(Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::Release);
        self.end.store(0, Ordering::Relaxed);
        self.begin.store(0, Ordering::Relaxed);
        let cleared = self.take_cleared();
        if let Some(miss) = self.take_miss()
            && (overlap(miss, (run_start, end)) || overlap(miss, cleared))
        {
            self.underruns.fetch_add(1, Ordering::Relaxed);
        }
        self.cleared_start.store(run_start, Ordering::Relaxed);
        self.cleared_end.store(end, Ordering::Relaxed);
        self.min_headroom.store(u32::MAX, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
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
        self.take_miss();
        self.take_cleared();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    struct Stop<'a>(&'a AtomicBool);

    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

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
        assert_eq!(read(&ring, 200_000, 10), [0.0; 20]);
    }

    #[test]
    fn a_write_back_in_time_hides_the_newer_frames() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 64]);
        ring.write(65_568, &[0.7; 64]);
        ring.write(65_536, &[0.9; 20]);
        assert_eq!(read(&ring, 65_536, 10), [0.9; 20]);
        assert_eq!(read(&ring, 65_546, 54), [0.0; 108]);
    }

    #[test]
    fn a_rewind_after_a_full_lap_hides_the_old_frames() {
        let ring = Ring::new();
        ring.write(1000, &vec![0.5; 2 * FRAMES as usize]);
        ring.write(5000, &[0.9; 20]);
        assert_eq!(read(&ring, 4900, 100), [0.0; 200]);
        assert_eq!(read(&ring, 5000, 10), [0.9; 20]);
        assert_eq!(read(&ring, 5010, 100), [0.0; 200]);
        assert_eq!(read(&ring, 1000 + FRAMES - 10, 10), [0.0; 20]);
    }

    #[test]
    fn a_read_while_the_time_jumps_is_silent_and_not_measured() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 200]);
        ring.write(100, &[0.5; 200]);
        assert_eq!(ring.seq.load(Ordering::Relaxed), 2, "only the first jumped");
        ring.seq.fetch_add(1, Ordering::Relaxed);
        for start in [150, 195] {
            let mut out = [9.0; 20];
            ring.read(start, &mut out, true);
            assert_eq!(out, [0.0; 20]);
        }
        assert_eq!(ring.stats(), (u32::MAX, 0));
        assert_eq!(ring.take_miss(), None);
    }

    #[test]
    fn a_read_never_mixes_stretches() {
        use std::time::{Duration, Instant};
        const BLOCK: u64 = 16;
        const BLOCKS: u64 = 16;
        // in the same slots, so each jump, a lap on or back, overwrites what the last stretch left
        let start_of = |tag: u64| tag % 2 * 2 * FRAMES;
        let ring = Ring::new();
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                for tag in 1.. {
                    if done.load(Ordering::Relaxed) {
                        break;
                    }
                    for block in 0..BLOCKS {
                        let samples = [tag as f32; 2 * BLOCK as usize];
                        ring.write(start_of(tag) + block * BLOCK, &samples);
                    }
                }
            });
            let t = Instant::now();
            let (mut heard, mut mixed) = (0, None);
            while mixed.is_none()
                && (t.elapsed() < Duration::from_millis(50)
                    || heard == 0 && t.elapsed() < Duration::from_secs(5))
            {
                for side in [0, 1] {
                    let out = read(&ring, start_of(side), (BLOCK * BLOCKS) as usize);
                    let mut tags = out.iter().filter(|&&v| v != 0.0);
                    if let Some(&first) = tags.next() {
                        heard += 1;
                        if first as u64 % 2 != side || tags.any(|&v| v != first) {
                            mixed = Some(out);
                        }
                    }
                }
            }
            // before the asserts, or a failed one would wait for the writer forever
            done.store(true, Ordering::Relaxed);
            assert_eq!(mixed, None);
            assert!(heard > 0);
        });
    }

    #[test]
    fn a_miss_next_to_what_was_written_is_no_underrun() {
        // it ends where the stretch starts
        let ring = Ring::new();
        ring.write(2000, &[0.5; 256]);
        ring.note_miss(1990, 2000);
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 0));
        // it starts where a write after a jump ends, or goes a lap past its start
        for (lo, hi) in [(100, 110), (10, FRAMES)] {
            let ring = Ring::new();
            ring.note_miss(lo, hi);
            ring.write(0, &[0.5; 200]);
            assert_eq!(ring.stats(), (u32::MAX, 0), "{lo}..{hi}");
        }
    }

    #[test]
    fn a_miss_noted_between_two_clears_is_an_underrun() {
        let ring = Ring::new();
        ring.write(1000, &[0.5; 256]);
        ring.clear();
        ring.note_miss(1000, 1064);
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 1));
    }

    #[test]
    fn a_reset_forgets_the_cleared_stretch() {
        let ring = Ring::new();
        ring.write(1000, &[0.5; 256]);
        ring.clear();
        ring.reset_stats();
        ring.note_miss(1000, 1064);
        ring.write(5000, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 0));
    }

    #[test]
    fn a_miss_only_partly_written_is_an_underrun_when_cleared() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 2000]);
        ring.write(1000, &[0.5; 64]);
        ring.note_miss(1000, 1064);
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 1));
    }

    #[test]
    fn a_late_miss_across_a_gap_is_an_underrun() {
        let ring = Ring::new();
        ring.write(1000, &[0.5; 256]);
        ring.note_miss(1000, 1206);
        ring.write(1256, &[0.5; 256]);
        assert_eq!(ring.stats(), (0, 1));
    }

    #[test]
    fn misses_in_a_row_count_from_the_first_frame() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 2000]);
        ring.write(1000, &[0.5; 64]);
        ring.note_miss(1000, 1032);
        ring.note_miss(1032, 1096);
        ring.clear();
        assert_eq!(ring.stats(), (u32::MAX, 1));
    }

    #[test]
    fn a_miss_noted_after_the_clear_is_an_underrun() {
        let ring = Ring::new();
        ring.write(1000, &[0.5; 256]);
        ring.clear();
        ring.note_miss(1000, 1064);
        ring.write(5000, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 1));
        // the stretch before the clear is checked once
        ring.note_miss(1000, 1064);
        ring.write(5128, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 1));
        // what was past its end was never written, also when the time starts over
        ring.clear();
        ring.note_miss(5256, 5300);
        ring.write(0, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 1));
    }

    #[test]
    fn a_reader_ahead_of_the_next_write_is_an_underrun() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 64]);
        ring.read(64, &mut [0.0; 128], true);
        ring.write(32, &[0.5; 64]);
        assert_eq!(ring.stats(), (0, 1));
    }

    #[test]
    fn a_pause_right_after_the_end_is_no_underrun() {
        let ring = Ring::new();
        ring.write(0, &[0.5; 2000]);
        ring.read(1000, &mut [0.0; 128], true);
        ring.write(2000, &[0.5; 256]);
        assert_eq!(ring.stats(), (u32::MAX, 0));
    }

    #[test]
    fn a_continuous_lap_during_a_read_is_silence_not_the_next_lap() {
        use std::time::{Duration, Instant};
        const BLOCK: u64 = 256;
        const WINDOW: usize = 8_192;
        let ring = Ring::new();
        // lap 0 is 1.0, lap 1 is 2.0, and so on
        ring.write(0, &vec![1.0; 2 * FRAMES as usize]);
        assert_eq!(read(&ring, 0, 4), [1.0; 8]);
        let done = AtomicBool::new(false);
        let (mut bad, mut reads) = (None, 0);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut at = FRAMES;
                while !done.load(Ordering::Relaxed) {
                    let value = ((at / FRAMES) + 1) as f32;
                    let block = [value; 2 * BLOCK as usize];
                    for _ in 0..FRAMES / BLOCK {
                        if done.load(Ordering::Relaxed) {
                            break;
                        }
                        ring.write(at, &block);
                        at += BLOCK;
                    }
                }
            });
            let _stop = Stop(&done);
            let mut out = vec![9.0; WINDOW * 2];
            let t = Instant::now();
            while (t.elapsed() < Duration::from_millis(100) || reads == 0)
                && t.elapsed() < Duration::from_secs(5)
                && bad.is_none()
            {
                // read just behind the writer's lagging edge so its lap overwrites recur during the read
                let pos = ring.end.load(Ordering::Acquire);
                let lap = pos / FRAMES;
                if lap == 0 {
                    continue;
                }
                let start = (lap - 1) * FRAMES;
                out.fill(9.0);
                ring.read(start, &mut out, false);
                reads += 1;
                if let Some(&v) = out.iter().find(|&&v| v != 0.0 && v != lap as f32) {
                    bad = Some(v);
                }
            }
        });
        assert_eq!(bad, None);
        assert!(reads > 0);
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
