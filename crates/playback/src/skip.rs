//! Finds where the input device skipped during a take, and how much sound is missing there.
//!
//! The input callback notes each block it captures: when its first frame was captured, by the
//! device's own report, and how many frames it holds ([`BlockRing`], no lock and no memory). The
//! take writer compares the two ([`Skips`]): while nothing is lost, the clock and the frames so
//! far run side by side; after a skip the clock is ahead by what is missing, and stays ahead.
//!
//! A length counts as sure only when the device reported the skip, the clock was steady before
//! and after it and says the same afterwards, and the output played on without a skip of its own
//! (the song would have waited with it, and the take still fits). See [`Doubt`].

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// Blocks the ring holds: over a second of 16-frame blocks at 48 kHz, read every 10 ms.
const NOTES: usize = 4096;
/// Blocks, and seconds of sound, looked at on each side of a skip. An output that skipped at the
/// same time says so within that time.
const STEADY_BLOCKS: usize = 8;
const STEADY_SECONDS: f64 = 0.25;
/// The clock can move this many blocks after the device's report.
const REPORT_EARLY: usize = 2;
/// A gap has to be this many times bigger than how much the clock wobbles.
const CLEAR: f64 = 4.0;
/// A longer gap is an interruption (a sleeping computer), not a skip.
const LONGEST_SECONDS: f64 = 4.0;

/// One captured block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Note {
    /// When its first frame was captured, in nanoseconds of the device's clock.
    pub(crate) at: u64,
    pub(crate) frames: u32,
    /// Skips the device had reported by then.
    pub(crate) reports: u32,
}

/// The notes on their way from the input callback to the take writer.
pub(crate) struct BlockRing {
    slots: Box<[(AtomicU64, AtomicU64)]>,
    head: AtomicUsize,
    tail: AtomicUsize,
    /// A note didn't fit: where later blocks are is no longer known.
    full: AtomicBool,
    pub(crate) reports: AtomicU32,
}

impl Default for BlockRing {
    fn default() -> Self {
        Self::new()
    }
}

impl BlockRing {
    pub(crate) fn new() -> BlockRing {
        BlockRing {
            slots: (0..NOTES).map(|_| Default::default()).collect(),
            head: AtomicUsize::new(0),
            tail: AtomicUsize::new(0),
            full: AtomicBool::new(false),
            reports: AtomicU32::new(0),
        }
    }

    /// The input callback's part. Call it before the block's samples are queued, so the writer
    /// never sees samples it knows nothing about.
    pub(crate) fn push(&self, at: u64, frames: usize) {
        let head = self.head.load(Ordering::Relaxed);
        if head.wrapping_sub(self.tail.load(Ordering::Acquire)) >= self.slots.len() {
            self.full.store(true, Ordering::Release);
            return;
        }
        if let Some((time, rest)) = self.slots.get(head % NOTES) {
            time.store(at, Ordering::Relaxed);
            let frames = u64::from(u32::try_from(frames).unwrap_or(u32::MAX));
            rest.store(frames << 32 | u64::from(self.reports.load(Ordering::Relaxed)), Ordering::Relaxed);
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
    }

    fn pop(&self) -> Option<Note> {
        let tail = self.tail.load(Ordering::Relaxed);
        if tail == self.head.load(Ordering::Acquire) {
            return None;
        }
        let (time, rest) = self.slots.get(tail % NOTES)?;
        let rest = rest.load(Ordering::Relaxed);
        let note = Note { at: time.load(Ordering::Relaxed), frames: (rest >> 32) as u32, reports: rest as u32 };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(note)
    }

    /// Forget what is in it: a new take starts.
    pub(crate) fn clear(&self) {
        self.tail.store(self.head.load(Ordering::Acquire), Ordering::Release);
        self.full.store(false, Ordering::Release);
    }
}

/// What the output has been through, as far as it says.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct OutputState {
    /// Skips it reported; `None` when this system doesn't report them, or the output is gone.
    pub(crate) skips: Option<u64>,
    /// Times it was called clearly later than the callback before it asked for.
    pub(crate) late: u64,
}

/// Why the length of a skip isn't sure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doubt {
    /// The clock moved, the device reported nothing.
    NotReported,
    /// The device reported a skip, the clock shows none.
    ClockStayed,
    /// Too close to the start or the end of the take, or to another skip.
    TooClose,
    /// The clock wobbles too much to tell.
    Wobbly,
    /// The device changed its block size there, and its times with it.
    BlockSize,
    TooLong,
    /// The output skipped as well, or may have.
    Output,
}

/// A skip of the input, or a jump of its clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Skip {
    /// Frames of the take before it.
    pub(crate) at: u64,
    /// Frames missing there, as the clock has it.
    pub(crate) missing: i64,
    /// How much the clock wobbles around it, in frames.
    pub(crate) wobble: f64,
    pub(crate) block: u32,
    pub(crate) output: OutputState,
    pub(crate) reported: bool,
    pub(crate) doubt: Option<Doubt>,
}

#[derive(Debug, Clone, Copy)]
struct Block {
    note: Note,
    /// Frames of the take before it.
    start: u64,
    /// How far the clock is ahead of the frames, in frames, counted from the take's first block.
    ahead: f64,
    output: OutputState,
}

/// Compares the clock with the frames of one take.
pub(crate) struct Skips {
    rate: f64,
    first: Option<u64>,
    frames: u64,
    blocks: VecDeque<Block>,
    /// The place in `blocks` of a possible skip that isn't settled, and whether it was reported.
    open: Option<(usize, bool)>,
    /// The ring overflowed: nothing is sure any more.
    lost_count: bool,
    /// For [`Skips::summary`]: blocks, the smallest and the largest, the most the clock moved from one
    /// block to the next, and by how much it was ahead of the frames at the end.
    seen: (u64, u32, u32, f64, f64),
}

fn median(values: impl Iterator<Item = f64>) -> f64 {
    let mut v: Vec<f64> = values.collect();
    v.sort_unstable_by(f64::total_cmp);
    v.get(v.len() / 2).copied().unwrap_or(0.0)
}

fn wobble(blocks: &[Block]) -> f64 {
    let (low, high) = blocks.iter().fold((f64::INFINITY, f64::NEG_INFINITY), |(l, h), b| (l.min(b.ahead), h.max(b.ahead)));
    (high - low).max(0.0)
}

impl Skips {
    pub(crate) fn new(rate: u32) -> Skips {
        Skips {
            rate: f64::from(rate.max(1)),
            first: None,
            frames: 0,
            blocks: VecDeque::new(),
            open: None,
            lost_count: false,
            seen: (0, u32::MAX, 0, 0.0, 0.0),
        }
    }

    /// Take in what the input callback noted; `output` is how the output is doing now. Each skip is
    /// handed to `found` as soon as it is settled.
    pub(crate) fn read(&mut self, ring: &BlockRing, output: OutputState, mut found: impl FnMut(Skip)) {
        while let Some(note) = ring.pop() {
            // Before the note: one that comes after a lost one can't be counted on.
            self.lost_count |= ring.full.load(Ordering::Acquire);
            if let Some(skip) = self.block(note, output) {
                found(skip);
            }
        }
        self.lost_count |= ring.full.load(Ordering::Acquire);
    }

    fn enough<'a>(&self, blocks: impl IntoIterator<Item = &'a Block>) -> bool {
        let (count, frames) = blocks.into_iter().fold((0, 0), |(n, f), b| (n + 1, f + u64::from(b.note.frames)));
        count >= STEADY_BLOCKS && frames as f64 >= STEADY_SECONDS * self.rate
    }

    fn block(&mut self, note: Note, output: OutputState) -> Option<Skip> {
        let first = *self.first.get_or_insert(note.at);
        let ahead = (note.at as i128 - i128::from(first)) as f64 * self.rate / 1e9 - self.frames as f64;
        let before = self.blocks.back().copied();
        self.blocks.push_back(Block { note, start: self.frames, ahead, output });
        self.frames += u64::from(note.frames);
        let i = self.blocks.len() - 1;
        let moved = before.map_or(0.0, |b| ahead - b.ahead);
        self.seen = (self.seen.0 + 1, self.seen.1.min(note.frames), self.seen.2.max(note.frames), self.seen.3.max(moved.abs()), ahead);
        let reported = before.is_some_and(|b| b.note.reports != note.reports);
        // A report takes the place of a jump of the clock that was only noticed.
        if reported && !self.open.is_some_and(|(_, reported)| reported) {
            self.open = Some((i, true));
        } else if self.open.is_none() && moved.abs() >= f64::from(note.frames.max(1)) / 2.0 {
            self.open = Some((i, false));
        }
        match self.open {
            Some((at, _)) if self.enough(self.blocks.iter().skip(at + REPORT_EARLY)) => self.settle(),
            Some(_) => None,
            None => {
                // Keep what the look back needs.
                while self.enough(self.blocks.iter().skip(1)) {
                    self.blocks.pop_front();
                }
                None
            }
        }
    }

    /// The take ends: settle what is still open.
    pub(crate) fn finish(&mut self) -> Option<Skip> {
        self.settle()
    }

    fn settle(&mut self) -> Option<Skip> {
        let (open, reported) = self.open.take()?;
        let blocks: Vec<Block> = self.blocks.iter().copied().collect();
        let jump = |i: usize| Some(blocks.get(i)?.ahead - blocks.get(i.checked_sub(1)?)?.ahead);
        let last = if reported { open + REPORT_EARLY } else { open };
        let at = (open..=last).filter_map(|i| Some((i, jump(i)?))).max_by(|a, b| a.1.abs().total_cmp(&b.1.abs())).map_or(open, |(i, _)| i);
        let (before, after) = blocks.split_at(at.min(blocks.len()));
        let missing = median(after.iter().map(|b| b.ahead)) - median(before.iter().map(|b| b.ahead));
        let wobble = wobble(before).max(wobble(after));
        let largest = |side: &[Block]| side.iter().map(|b| b.note.frames).max().unwrap_or(0);
        let block = largest(before).max(largest(after));
        let stayed = missing < f64::from(block) / 2.0;
        let opened = blocks.get(open).map_or(0, |b| b.note.reports);
        let again = blocks.last().is_some_and(|b| b.note.reports != opened);
        let outputs = (blocks.first().map(|b| b.output).unwrap_or_default(), blocks.last().map(|b| b.output).unwrap_or_default());
        let doubt = if !reported {
            Some(Doubt::NotReported)
        } else if self.lost_count || again || !self.enough(before) || !self.enough(after) {
            Some(Doubt::TooClose)
        } else if largest(before) != largest(after) {
            Some(Doubt::BlockSize)
        } else if stayed {
            Some(Doubt::ClockStayed)
        } else if missing <= CLEAR * wobble {
            Some(Doubt::Wobbly)
        } else if missing > LONGEST_SECONDS * self.rate {
            Some(Doubt::TooLong)
        } else if outputs.0.skips.is_none() || outputs.0.skips != outputs.1.skips {
            Some(Doubt::Output)
        } else {
            None
        };
        let start = blocks.get(at).map_or(self.frames, |b| b.start);
        let output =
            OutputState { skips: outputs.1.skips.zip(outputs.0.skips).map(|(b, a)| b.saturating_sub(a)), late: outputs.1.late - outputs.0.late };
        // What came before it no longer tells how steady the clock is.
        if reported || missing.abs() >= f64::from(block) / 2.0 {
            self.blocks.drain(..at.min(self.blocks.len()));
        } else {
            return None;
        }
        Some(Skip { at: start, missing: missing.round() as i64, wobble, block, output, reported, doubt })
    }

    /// One line about the take's clock, for the log.
    pub(crate) fn summary(&self) -> String {
        let (blocks, least, most, moved, ahead) = self.seen;
        let ms = |frames: f64| frames * 1000.0 / self.rate;
        format!(
            "{blocks} blocks of {} to {most} frames at {} Hz, the clock moved at most {:.3} ms from block to block and ended {:+.3} ms ahead of {:.1} s of sound{}",
            least.min(most),
            self.rate,
            ms(moved),
            ms(ahead),
            self.frames as f64 / self.rate,
            if self.lost_count { ", some blocks weren't counted" } else { "" }
        )
    }

    /// `skip`, for the log.
    pub(crate) fn describe(&self, skip: &Skip) -> String {
        let ms = |frames: f64| frames * 1000.0 / self.rate;
        format!(
            "at {:.3} s the clock says {:+} frames ({:+.2} ms) are missing, wobble {:.3} ms, blocks of {}, the device {}, output skips {}, late output calls {}: {}",
            skip.at as f64 / self.rate,
            skip.missing,
            ms(skip.missing as f64),
            ms(skip.wobble),
            skip.block,
            if skip.reported { "reported it" } else { "reported nothing" },
            skip.output.skips.map_or("not known".into(), |n| n.to_string()),
            skip.output.late,
            skip.doubt.map_or("sure".into(), |d| format!("not sure ({d:?})")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;
    const GOOD: OutputState = OutputState { skips: Some(0), late: 0 };

    /// A pretend input: its clock, the frames it sends, and the skips found in them.
    struct Input {
        rate: u32,
        /// Frames of real time gone by.
        clock: f64,
        /// How far each time it gives is off, in frames, one after the other.
        wobble: Vec<f64>,
        sent: usize,
        reports: u32,
        output: OutputState,
        skips: Skips,
        found: Vec<Skip>,
    }

    impl Input {
        fn new(rate: u32) -> Input {
            Input { rate, clock: 1e6, wobble: vec![0.0], sent: 0, reports: 0, output: GOOD, skips: Skips::new(rate), found: Vec::new() }
        }

        fn send(&mut self, frames: u32) {
            let at = self.clock + self.wobble[self.sent % self.wobble.len()];
            let note = Note { at: (at * 1e9 / f64::from(self.rate)) as u64, frames, reports: self.reports };
            self.clock += f64::from(frames);
            self.sent += 1;
            self.found.extend(self.skips.block(note, self.output));
        }

        fn play(&mut self, seconds: f64, block: u32) {
            (0..(seconds * f64::from(self.rate) / f64::from(block)).ceil() as usize).for_each(|_| self.send(block));
        }

        fn skip(&mut self, frames: f64) {
            self.clock += frames;
            self.reports += 1;
        }

        fn end(mut self) -> Vec<Skip> {
            self.found.extend(self.skips.finish());
            self.found
        }
    }

    fn sure(found: &[Skip]) -> Vec<(u64, i64)> {
        found.iter().filter(|s| s.doubt.is_none()).map(|s| (s.at, s.missing)).collect()
    }

    #[test]
    fn a_reported_skip_is_as_long_as_the_clock_says_at_any_rate_and_block_size() {
        for (rate, block) in [(44_100, 64), (48_000, 256), (48_000, 480), (96_000, 1024), (192_000, 4096), (48_000, 8192)] {
            let mut input = Input::new(rate);
            input.play(3.0, block);
            let (at, missing) = (input.skips.frames, f64::from(block) * 2.5);
            input.skip(missing);
            input.play(3.0, block);
            let found = input.end();
            assert!(matches!(sure(&found)[..], [(a, m)] if a == at && (m as f64 - missing).abs() <= 1.0), "{rate} Hz, blocks of {block}: {found:?}");
        }
    }

    #[test]
    fn a_device_running_fast_or_slow_never_looks_like_a_skip() {
        for drift in [-0.001, 0.001] {
            let mut input = Input::new(RATE);
            for _ in 0..60 * 188 {
                input.send(256);
                input.clock += 256.0 * drift;
            }
            assert_eq!(input.end(), []);
        }
    }

    #[test]
    fn a_wobbly_clock_without_a_skip_is_never_sure() {
        let mut input = Input::new(RATE);
        // Times that are late by up to three blocks, now and then.
        input.wobble = vec![0.0, 3.0, 0.0, 400.0, 10.0, 0.0, 0.0, 768.0, 0.0, 90.0, 0.0];
        input.play(5.0, 256);
        input.reports += 1;
        input.play(5.0, 256);
        assert_eq!(sure(&input.end()), []);
    }

    #[test]
    fn a_skip_not_clearly_longer_than_the_wobble_is_not_sure() {
        let mut input = Input::new(RATE);
        input.wobble = vec![0.0, 100.0, 40.0];
        input.play(2.0, 256);
        input.skip(300.0);
        input.play(2.0, 256);
        let found = input.end();
        assert!(matches!(found[..], [Skip { doubt: Some(Doubt::Wobbly), .. }]), "{found:?}");
    }

    #[test]
    fn a_jump_nobody_reported_is_noticed_and_not_sure() {
        let mut input = Input::new(RATE);
        input.play(2.0, 256);
        input.clock += 900.0;
        input.play(2.0, 256);
        let found = input.end();
        assert!(matches!(found[..], [Skip { doubt: Some(Doubt::NotReported), .. }]), "{found:?}");
    }

    #[test]
    fn two_skips_close_together_are_not_sure_and_one_later_is() {
        let mut input = Input::new(RATE);
        input.play(2.0, 256);
        input.skip(700.0);
        input.play(0.1, 256);
        input.skip(900.0);
        input.play(2.0, 256);
        assert_eq!(sure(&input.found), []);
        let at = input.skips.frames;
        input.skip(1100.0);
        input.play(2.0, 256);
        assert_eq!(sure(&input.end()), [(at, 1100)]);
    }

    #[test]
    fn a_skip_near_the_start_or_the_end_is_not_sure() {
        for (before, after) in [(0.1, 2.0), (2.0, 0.1)] {
            let mut input = Input::new(RATE);
            input.play(before, 256);
            input.skip(700.0);
            input.play(after, 256);
            let found = input.end();
            assert!(matches!(found[..], [Skip { doubt: Some(Doubt::TooClose), .. }]), "{found:?}");
        }
    }

    #[test]
    fn a_device_that_changes_its_block_size_is_not_sure() {
        let mut input = Input::new(RATE);
        input.play(2.0, 256);
        input.skip(700.0);
        input.play(2.0, 512);
        let found = input.end();
        assert!(matches!(found[..], [Skip { doubt: Some(Doubt::BlockSize), .. }]), "{found:?}");
    }

    #[test]
    fn a_skip_is_not_sure_when_the_output_skipped_too_or_cannot_say() {
        for (before, after) in [(Some(0), Some(1)), (None, None), (Some(0), None)] {
            let mut input = Input::new(RATE);
            input.output.skips = before;
            input.play(2.0, 256);
            input.skip(700.0);
            input.play(0.1, 256);
            // The output says so a little later.
            input.output.skips = after;
            input.play(2.0, 256);
            let found = input.end();
            assert!(matches!(found[..], [Skip { doubt: Some(Doubt::Output), .. }]), "{found:?}");
        }
    }

    #[test]
    fn a_report_that_comes_a_block_early_still_finds_the_place() {
        let mut input = Input::new(RATE);
        input.play(2.0, 256);
        input.reports += 1;
        input.send(256);
        let at = input.skips.frames;
        input.clock += 700.0;
        input.play(2.0, 256);
        assert_eq!(sure(&input.end()), [(at, 700)]);
    }

    #[test]
    fn a_full_ring_leaves_nothing_sure() {
        let (ring, mut skips) = (BlockRing::new(), Skips::new(RATE));
        let mut found = Vec::new();
        let block = |n: u64| ring.push(n * 256 * 1_000_000_000 / 48_000, 256);
        (0..NOTES as u64 + 10).for_each(block);
        skips.read(&ring, GOOD, |s| found.push(s));
        ring.reports.fetch_add(1, Ordering::Relaxed);
        (NOTES as u64 + 20..NOTES as u64 + 400).for_each(block);
        skips.read(&ring, GOOD, |s| found.push(s));
        assert!(!found.is_empty() && sure(&found).is_empty(), "{found:?}");
    }
}
