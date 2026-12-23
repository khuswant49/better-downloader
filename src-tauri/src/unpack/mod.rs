//! Extraction out of a [`Feed`], while the archive is still being downloaded.
//!
//! One driver per kind of archive. All of them write through [`Out`], which
//! owns the rules every format shares: names can't leave the output folder, a
//! file under its own name is always whole, nothing of the user's is
//! overwritten, and what is finished is remembered for a restart.

mod names;
mod out;
mod rar;
mod sevenz;
mod tape;
mod tar;
mod zip;

pub use names::{set_of, SetName, Style};
pub use out::{made_so_far, Out, Stats, PART};

use crate::feed::{Feed, Stop};
use std::path::PathBuf;
use std::sync::Arc;
use tape::Tape;

#[derive(Debug)]
pub enum UnpackError {
    /// The feed ended: paused, cancelled, or the download failed.
    Stopped(Stop),
    /// The file is no archive this can read. It should be saved as it is.
    NotArchive,
    NeedPassword,
    WrongPassword,
    MissingVolume(String),
    Damaged(String),
    Unsupported(String),
    Disk(String),
    Io(String),
}

impl std::fmt::Display for UnpackError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UnpackError::Stopped(s) => write!(f, "{s}"),
            UnpackError::NotArchive => write!(f, "Not an archive"),
            UnpackError::NeedPassword => write!(f, "This archive needs a password"),
            UnpackError::WrongPassword => write!(f, "That password is wrong"),
            UnpackError::MissingVolume(m) => write!(f, "{m} is missing. Add its link, then retry"),
            UnpackError::Damaged(m) => write!(f, "The archive is damaged: {m}"),
            UnpackError::Unsupported(m) => write!(f, "Can't extract this archive: {m}"),
            UnpackError::Disk(m) => write!(f, "Disk full: {m}"),
            UnpackError::Io(m) => write!(f, "Write error: {m}"),
        }
    }
}

type Result<T> = std::result::Result<T, UnpackError>;

pub struct Request {
    pub feed: Arc<Feed>,
    /// Volume file names, in order.
    pub names: Vec<String>,
    pub style: Style,
    pub out: PathBuf,
    /// Where the volumes and the progress of this extraction are kept.
    pub stage: PathBuf,
    pub password: Option<String>,
    pub stats: Arc<Stats>,
}

#[derive(Debug, Default)]
pub struct Report {
    pub files: u64,
    pub bytes: u64,
    /// New names in the output folder.
    pub roots: Vec<String>,
    /// Things left out, in words, for the log.
    pub warnings: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Zip,
    SevenZ,
    Rar,
    Tar,
    Packed(tar::Packing),
}

fn sniff(head: &[u8]) -> Option<Kind> {
    use tar::Packing::*;
    Some(match head {
        [b'P', b'K', 3, 4, ..] | [b'P', b'K', 5, 6, ..] => Kind::Zip,
        [b'7', b'z', 0xBC, 0xAF, 0x27, 0x1C, ..] => Kind::SevenZ,
        [b'R', b'a', b'r', b'!', 0x1A, 0x07, ..] => Kind::Rar,
        [0x1F, 0x8B, ..] => Kind::Packed(Gzip),
        [b'B', b'Z', b'h', b'1'..=b'9', ..] => Kind::Packed(Bzip2),
        [0xFD, b'7', b'z', b'X', b'Z', 0x00, ..] => Kind::Packed(Xz),
        [0x28, 0xB5, 0x2F, 0xFD, ..] => Kind::Packed(Zstd),
        _ if tar::is_header(head) => Kind::Tar,
        _ => return None,
    })
}

/// Extracts the archive the feed holds. Blocks: call it off the async runtime.
pub fn run(req: Request) -> Result<Report> {
    let feed = req.feed.clone();
    let r = extract(req);
    // Whatever a decoder made of a read that failed, this is why it failed.
    match (r, feed.stopped()) {
        (Err(_), Some(stop)) => Err(UnpackError::Stopped(stop)),
        (r, _) => r,
    }
}

fn extract(req: Request) -> Result<Report> {
    let feed = req.feed.clone();
    let mut head = vec![0u8; 512];
    let mut n = 0;
    while n < head.len() {
        match feed.read_at(0, n as u64, &mut head[n..]).map_err(io)? {
            0 => break,
            k => n += k,
        }
    }
    head.truncate(n);
    let kind = sniff(&head).ok_or(UnpackError::NotArchive)?;
    if req.style == Style::Rar && kind != Kind::Rar {
        return Err(UnpackError::Damaged("the first part is not a RAR archive".into()));
    }

    let mut out = Out::new(&req.out, &req.stage, req.stats.clone()).map_err(io)?;
    let pw = req.password.as_deref();
    let tape = || Tape::new(feed.clone());
    match kind {
        Kind::Zip => zip::extract(tape().map_err(io)?, &mut out, pw)?,
        Kind::SevenZ => sevenz::extract(tape().map_err(io)?, &mut out, pw)?,
        Kind::Rar => rar::extract(&feed, &req.names, &mut out, pw)?,
        Kind::Tar => tar::extract(tape().map_err(io)?, None, &req.names[0], &mut out)?,
        Kind::Packed(p) => tar::extract(tape().map_err(io)?, Some(p), &req.names[0], &mut out)?,
    }
    Ok(out.finish())
}

fn io(e: std::io::Error) -> UnpackError {
    if crate::download::is_disk_full(&e) {
        UnpackError::Disk("there is no room for the next file".into())
    } else {
        UnpackError::Io(e.to_string())
    }
}

#[cfg(test)]
mod tests;
