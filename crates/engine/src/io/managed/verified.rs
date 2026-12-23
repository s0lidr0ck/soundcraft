//! Keep the handle that was hashed. Check each block again when fetching it for
//! playback, so an in-place edit cannot splice different audio into the session. When that handle
//! stops working (its drive was unplugged and is back, say), the file is opened again by its path,
//! and the same check says whether it is still the same audio.
use craft_audio::ByteSource;
use std::{io, sync::Mutex};

pub(super) const BLOCK: usize = 128 * 1024;

type Reopen<S> = Box<dyn Fn() -> io::Result<S> + Send + Sync>;

/// The file, and the block last read from it.
struct Open<S> {
    file: S,
    index: Option<u64>,
    block: Vec<u8>,
}

pub(super) struct Verified<S> {
    size: u64,
    hashes: Vec<blake3::Hash>,
    open: Mutex<Open<S>>,
    reopen: Reopen<S>,
}

impl<S: ByteSource> Verified<S> {
    /// Reads all of `file` for its digest, giving up (with an error) between blocks when `stop` says to.
    /// `reopen` opens the file again, once `file` can't be read any more.
    pub(super) fn new(file: S, reopen: Reopen<S>, stop: &dyn Fn() -> bool) -> io::Result<(Self, [u8; 32])> {
        let size = file.len();
        let mut hashes = Vec::new();
        let mut hash = blake3::Hasher::new();
        let mut buf = vec![0; BLOCK];
        for start in (0..size).step_by(BLOCK) {
            if stop() {
                return Err(io::Error::other("stopped"));
            }
            let bytes = &mut buf[..(size - start).min(BLOCK as u64) as usize];
            file.read_at(start, bytes)?;
            hash.update(bytes);
            hashes.push(blake3::hash(bytes));
        }
        Ok((Self { size, hashes, open: Mutex::new(Open { file, index: None, block: buf }), reopen }, *hash.finalize().as_bytes()))
    }

    fn read_block(&self, file: &S, index: u64, block: &mut [u8]) -> io::Result<()> {
        file.read_at(index * BLOCK as u64, block)?;
        if self.hashes.get(index as usize) != Some(&blake3::hash(block)) {
            return Err(io::Error::other("recording changed after verification"));
        }
        Ok(())
    }
}

impl<S: ByteSource> ByteSource for Verified<S> {
    fn len(&self) -> u64 {
        self.size
    }
    fn read_at(&self, mut offset: u64, mut dst: &mut [u8]) -> io::Result<()> {
        if offset.checked_add(dst.len() as u64).is_none_or(|end| end > self.size) {
            return Err(io::Error::other("range outside recording"));
        }
        let mut open = self.open.lock().map_err(|_| io::Error::other("recording cache unavailable"))?;
        let Open { file, index: held, block } = &mut *open;
        while !dst.is_empty() {
            let index = offset / BLOCK as u64;
            let start = index * BLOCK as u64;
            if *held != Some(index) {
                *held = None;
                block.resize((self.size - start).min(BLOCK as u64) as usize, 0);
                if let Err(err) = self.read_block(file, index, block) {
                    let again = (self.reopen)().ok().filter(|again| again.len() == self.size).ok_or(err)?;
                    self.read_block(&again, index, block)?;
                    *file = again;
                }
                *held = Some(index);
            }
            let bytes = &block[(offset - start) as usize..];
            let n = dst.len().min(bytes.len());
            dst[..n].copy_from_slice(&bytes[..n]);
            dst = &mut dst[n..];
            offset += n as u64;
        }
        Ok(())
    }
}
