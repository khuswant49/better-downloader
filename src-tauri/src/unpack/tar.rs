//! tar, compressed tar, and single compressed files: streams by nature.
//!
//! The tar itself is read by HatchZip's pipe extractor, which was written for
//! `curl … | hatchzip extract -` and handles long names, links and hostile
//! entries. Here the pipe is the feed.

use super::tape::Tape;
use super::{Out, Result, UnpackError};
use std::io::{self, BufReader, Cursor, Read};
use std::sync::atomic::Ordering;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Packing {
    Gzip,
    Bzip2,
    Xz,
    Zstd,
}

/// Whether 512 bytes are a tar header: its checksum says so.
pub fn is_header(b: &[u8]) -> bool {
    if b.len() < 512 || b[0] == 0 {
        return false;
    }
    let stored = std::str::from_utf8(&b[148..156]).ok().and_then(|s| {
        u32::from_str_radix(s.trim_matches(|c| c == ' ' || c == '\0'), 8).ok()
    });
    let sum: u32 = b[..512].iter().enumerate().map(|(i, &x)| if (148..156).contains(&i) { 32 } else { x as u32 }).sum();
    stored == Some(sum)
}

/// Counts what comes out of the decompressor.
struct Counted<R> {
    inner: R,
    stats: Arc<super::Stats>,
}

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.stats.bytes.fetch_add(n as u64, Ordering::Relaxed);
        Ok(n)
    }
}

pub fn extract(tape: Tape, packing: Option<Packing>, name: &str, out: &mut Out) -> Result<()> {
    tape.reel().forward(true);
    let raw = BufReader::with_capacity(256 << 10, tape);
    let mut data: Box<dyn Read> = match packing {
        None => Box::new(raw),
        Some(Packing::Gzip) => Box::new(flate2::bufread::MultiGzDecoder::new(raw)),
        Some(Packing::Bzip2) => Box::new(bzip2::bufread::MultiBzDecoder::new(raw)),
        Some(Packing::Xz) => Box::new(lzma_rust2::XzReader::new(raw, true)),
        Some(Packing::Zstd) => {
            let mut d = zstd::stream::read::Decoder::with_buffer(raw).map_err(super::io)?;
            // `zstd --long=31`; the default stops at 128 MiB windows.
            let _ = d.window_log_max(31);
            Box::new(d)
        }
    };

    let mut head = Vec::with_capacity(512);
    data.by_ref().take(512).read_to_end(&mut head).map_err(damaged)?;
    let is_tar = packing.is_none() || is_header(&head);
    let data = Cursor::new(head).chain(data);
    if is_tar {
        untar(data, out)
    } else {
        single(data, name, out)
    }
}

fn damaged(e: io::Error) -> UnpackError {
    UnpackError::Damaged(e.to_string())
}

fn untar(data: impl Read, out: &mut Out) -> Result<()> {
    let data = Counted { inner: data, stats: out.stats.clone() };
    let resumed = out.resumed();
    // So a restart knows that files already there came from this archive.
    out.mark_started()?;
    let done = hatchzip_core::stream::extract(data, out.root(), 64 << 20).map_err(|e| {
        // HatchZip adds advice for its own command line after the cause.
        let text = format!("{e:#}");
        let text = text.split(". ").next().unwrap_or(&text).to_string();
        if e.is::<hatchzip_core::stream::NoSpace>() {
            UnpackError::Disk(text)
        } else if e.is::<hatchzip_core::archive::Damaged>() {
            UnpackError::Damaged(text)
        } else {
            match e.chain().find_map(|c| c.downcast_ref::<io::Error>()) {
                Some(c) if crate::download::is_disk_full(c) => UnpackError::Disk(text),
                _ => UnpackError::Damaged(text),
            }
        }
    })?;
    out.stats.files.store(done.files + if resumed { done.kept.len() as u64 } else { 0 }, Ordering::Relaxed);
    if !resumed {
        for p in &done.kept {
            out.warn(format!("“{}” was already there and was kept; the archive's copy was left out", p.display()));
        }
    }
    for p in done.skipped.iter().chain(&done.not_linked) {
        out.warn(format!("Left out “{}”", p.display()));
    }
    Ok(())
}

/// `dump.sql.gz` → `dump.sql`.
fn single(mut data: impl Read, name: &str, out: &mut Out) -> Result<()> {
    let stem = match name.rsplit_once('.') {
        Some((s, e)) if ["gz", "bz2", "xz", "zst"].contains(&e.to_ascii_lowercase().as_str()) => s,
        _ => name,
    };
    let Some(rel) = out.place(stem) else {
        return Err(UnpackError::Unsupported("its name can't be used for a file".into()));
    };
    if out.have(&rel) {
        return Ok(());
    }
    out.write(&rel, 0, None, &mut data).map_err(|e| e.map_or_else(|e| e, damaged))
}
