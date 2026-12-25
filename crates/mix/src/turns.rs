//! Reading several files from one disk at once without making it jump between them all the time:
//! each reads a long part in its turn, and the parts are decoded side by side.

use craft_audio::ByteSource;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

/// The bytes one file reads in a turn. A hard disk takes about ten times as long to read them as
/// to get to them.
const PART: u64 = 16 << 20;

/// Whose turn it is to read. Files opened with clones of the same one take turns.
#[derive(Clone, Debug, Default)]
pub struct ReadTurns(Arc<Mutex<()>>);

/// `file`, read a part at a time in its turn.
pub(crate) struct InTurns<S> {
    file: S,
    turns: ReadTurns,
    part: Mutex<Part>,
}

#[derive(Default)]
struct Part {
    start: u64,
    bytes: Vec<u8>,
}

impl<S: ByteSource> InTurns<S> {
    pub(crate) fn new(file: S, turns: ReadTurns) -> Self {
        InTurns { file, turns, part: Mutex::default() }
    }

    /// Reads into `buf` itself, in turn.
    fn read_directly(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let _turn = self.turns.0.lock().unwrap_or_else(PoisonError::into_inner);
        self.file.read_at(offset, buf)
    }
}

impl<S: ByteSource> ByteSource for InTurns<S> {
    fn len(&self) -> u64 {
        self.file.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut part = self.part.lock().unwrap_or_else(PoisonError::into_inner);
        if part.copy_to(offset, buf) {
            return Ok(());
        }
        let ahead = self.file.len().saturating_sub(offset).min(PART);
        let Ok(ahead) = usize::try_from(ahead) else { return self.read_directly(offset, buf) };
        if ahead <= buf.len() {
            return self.read_directly(offset, buf);
        }
        let mut bytes = std::mem::take(&mut part.bytes);
        bytes.resize(ahead, 0);
        // What can't be read may lie past what was asked for.
        if self.read_directly(offset, &mut bytes).is_err() {
            return self.read_directly(offset, buf);
        }
        *part = Part { start: offset, bytes };
        if part.copy_to(offset, buf) { Ok(()) } else { Err(io::ErrorKind::UnexpectedEof.into()) }
    }
}

impl Part {
    /// Fills `buf` with the bytes at `offset` if it holds them all.
    fn copy_to(&self, offset: u64, buf: &mut [u8]) -> bool {
        let held = || {
            let from = usize::try_from(offset.checked_sub(self.start)?).ok()?;
            self.bytes.get(from..from.checked_add(buf.len())?)
        };
        let Some(held) = held() else { return false };
        buf.copy_from_slice(held);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A long file that counts its reads and can't be read from `broken` on.
    struct Disk {
        reads: AtomicUsize,
        broken: u64,
    }

    fn byte(at: u64) -> u8 {
        (at % 251) as u8
    }

    impl ByteSource for Disk {
        fn len(&self) -> u64 {
            2 * PART + 1_000
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            if offset + buf.len() as u64 > self.broken.min(self.len()) {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            buf.iter_mut().zip(offset..).for_each(|(b, at)| *b = byte(at));
            Ok(())
        }
    }

    fn right(file: &InTurns<Disk>, offset: u64, len: usize) -> bool {
        let mut buf = vec![0; len];
        file.read_at(offset, &mut buf).is_ok() && buf.iter().zip(offset..).all(|(b, at)| *b == byte(at))
    }

    #[test]
    fn a_file_read_in_turns_gives_its_own_bytes_in_few_reads() {
        let file = InTurns::new(Disk { reads: AtomicUsize::new(0), broken: u64::MAX }, ReadTurns::default());
        let step = 300_007;
        let mut pieces = 0;
        for offset in (0..file.len()).step_by(step) {
            assert!(right(&file, offset, step.min((file.len() - offset) as usize)), "at {offset}");
            pieces += 1;
        }
        assert!(file.file.reads.load(Ordering::Relaxed) * 10 < pieces, "the disk is left alone between the parts");
        assert!(right(&file, 5, 100), "going back");
        assert!(!right(&file, file.len() - 5, 10), "past the end");
    }

    #[test]
    fn what_comes_before_a_place_that_cannot_be_read_still_can() {
        let file = InTurns::new(Disk { reads: AtomicUsize::new(0), broken: 5_000 }, ReadTurns::default());
        assert!(right(&file, 0, 1_000) && right(&file, 4_000, 1_000));
        assert!(!right(&file, 4_500, 1_000));
    }
}
