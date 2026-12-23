//! `Read + Seek` over the volumes of a feed, as one file.

use crate::feed::Feed;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

struct Shared {
    feed: Arc<Feed>,
    /// Where each volume starts, then where the last one ends. Holds only the
    /// first start while a single file's size isn't known.
    starts: Vec<u64>,
    /// Free what was read as it is read. For formats that only move forward.
    auto: AtomicBool,
    /// Furthest byte read.
    seen: AtomicU64,
}

pub struct Tape {
    shared: Arc<Shared>,
    pos: u64,
}

/// Controls a [`Tape`] that a decoder has taken over.
#[derive(Clone)]
pub struct Reel(Arc<Shared>);

impl Tape {
    pub fn new(feed: Arc<Feed>) -> io::Result<Self> {
        let n = feed.volumes();
        let mut starts = vec![0];
        if n > 1 {
            // All at once: each one costs a link and a request.
            feed.open_all();
            for v in 0..n {
                starts.push(starts[v] + feed.size(v)?);
            }
        }
        let shared = Shared { feed, starts, auto: AtomicBool::new(false), seen: AtomicU64::new(0) };
        Ok(Self { shared: Arc::new(shared), pos: 0 })
    }

    pub fn reel(&self) -> Reel {
        Reel(self.shared.clone())
    }

    fn end(&self) -> io::Result<u64> {
        match self.shared.starts[..] {
            [_] => self.shared.feed.size(0),
            _ => Ok(*self.shared.starts.last().unwrap()),
        }
    }
}

impl Shared {
    fn locate(&self, pos: u64) -> (usize, u64) {
        if self.starts.len() == 1 {
            return (0, pos);
        }
        let v = self.starts.partition_point(|s| *s <= pos).saturating_sub(1).min(self.starts.len() - 2);
        (v, pos - self.starts[v])
    }
}

impl Reel {
    /// Reading moves forward from here on: read ahead of it, and with
    /// `free`, give back what is behind it.
    pub fn forward(&self, free: bool) {
        self.0.feed.follow();
        self.0.auto.store(free, Ordering::Relaxed);
    }

    /// Everything read so far has been used.
    pub fn free_seen(&self) {
        let (v, off) = self.0.locate(self.0.seen.load(Ordering::Relaxed));
        self.0.feed.release(v, off);
    }

    /// Forgets how far reading got, before work that moves around.
    pub fn restart_seen(&self) {
        self.0.seen.store(0, Ordering::Relaxed);
    }
}

impl Read for Tape {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let s = &self.shared;
        let (v, off) = s.locate(self.pos);
        if s.auto.load(Ordering::Relaxed) {
            // The reader has taken everything before this position.
            s.feed.release(v, off);
        }
        let n = s.feed.read_at(v, off, buf)?;
        self.pos += n as u64;
        s.seen.fetch_max(self.pos, Ordering::Relaxed);
        Ok(n)
    }
}

impl Seek for Tape {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => self.end()?.checked_add_signed(d),
        };
        self.pos = pos.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        Ok(self.pos)
    }
}
