//! 7z. The index is at the end, so that is fetched first; then the blocks are
//! decoded in the order they lie in the file. A solid block is one long
//! compressed stream, which is exactly what a download delivers.

use super::tape::Tape;
use super::{Out, Result, UnpackError};
use sevenz_rust2::{Archive, ArchiveEntry, BlockDecoder, EncoderMethod, Error, Password};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

fn fail(e: Error, password: bool) -> UnpackError {
    match e {
        Error::PasswordRequired => UnpackError::NeedPassword,
        Error::MaybeBadPassword(_) => {
            if password {
                UnpackError::WrongPassword
            } else {
                UnpackError::NeedPassword
            }
        }
        Error::UnsupportedCompressionMethod(m) => {
            UnpackError::Unsupported(format!("compression method {m} isn't supported"))
        }
        Error::Unsupported(m) => UnpackError::Unsupported(m.into_owned()),
        Error::ExternalUnsupported => UnpackError::Unsupported("its index is stored outside the archive".into()),
        Error::MaxMemLimited { .. } => UnpackError::Unsupported("it needs too much memory".into()),
        Error::ChecksumVerificationFailed => UnpackError::Damaged("a checksum doesn't match".into()),
        e => UnpackError::Damaged(e.to_string()),
    }
}

fn is_link(e: &ArchiveEntry) -> bool {
    // 7-Zip on Unix keeps the file mode in the upper half; Windows marks
    // links as reparse points.
    let a = e.windows_attributes;
    e.has_windows_attributes && ((a & 0x8000 != 0 && (a >> 16) & 0o170000 == 0o120000) || a & 0x400 != 0)
}

pub fn extract(mut tape: Tape, out: &mut Out, password: Option<&str>) -> Result<()> {
    let reel = tape.reel();
    let pw = password.map(Password::from).unwrap_or_else(Password::empty);
    let has_pw = password.is_some();
    let archive = Archive::read(&mut tape, &pw).map_err(|e| fail(e, has_pw))?;
    out.stats.total.store(archive.files.iter().map(|f| f.size).sum(), Ordering::Relaxed);

    // Folders and empty files have no data to wait for.
    for (i, f) in archive.files.iter().enumerate() {
        if f.is_anti_item || (f.has_stream && archive.stream_map.file_block_index[i].is_some()) {
            continue;
        }
        let Some(rel) = out.place(&f.name) else { continue };
        if f.is_directory {
            out.folder(&rel)?;
        } else if !out.have(&rel) {
            out.write(&rel, 0, time(f), &mut std::io::empty()).map_err(|e| e.map_or_else(|e| e, super::io))?;
        }
    }

    let threads = std::thread::available_parallelism().map_or(1, |n| n.get() as u32).min(8);
    for b in 0..archive.blocks.len() {
        // Decided up front, so a block that is all there isn't fetched again.
        let decoder = BlockDecoder::new(threads, b, &archive, &pw, &mut tape);
        let plan: Vec<Option<PathBuf>> = decoder
            .entries()
            .iter()
            .map(|f| {
                if !f.has_stream || f.is_anti_item {
                    return None;
                }
                if is_link(f) {
                    out.warn(format!("Left out “{}”: it is a symbolic link", f.name));
                    return None;
                }
                out.place(&f.name).filter(|rel| !out.have(rel))
            })
            .collect();
        if plan.iter().all(Option::is_none) {
            continue;
        }

        // BCJ2 reads four streams side by side, so nothing in the block is
        // behind the reader until all of it is.
        let coders = &archive.blocks[b].coders;
        let jumps = coders.iter().any(|c| c.encoder_method_id() == EncoderMethod::ID_BCJ2);
        let locked = coders.iter().any(|c| c.encoder_method_id() == EncoderMethod::ID_AES256_SHA256);
        reel.restart_seen();
        reel.forward(!jumps);

        let mut mine: Option<UnpackError> = None;
        let mut at = 0;
        let result = decoder.for_each_entries(&mut |f: &ArchiveEntry, data: &mut dyn Read| {
            let rel = plan.get(at).cloned().flatten();
            at += 1;
            // What is left unread, the decoder skips and checks itself.
            let Some(rel) = rel else { return Ok(true) };
            match out.write(&rel, f.size, time(f), data) {
                Ok(()) => Ok(true),
                Err(Ok(e)) => Err(Error::from(e)),
                Err(Err(e)) => {
                    mine = Some(e);
                    Err(Error::from(std::io::Error::other("stopped")))
                }
            }
        });
        if let Some(e) = mine {
            return Err(e);
        }
        if let Err(e) = result {
            return Err(match fail(e, has_pw) {
                // A wrong password decodes to noise.
                UnpackError::Damaged(_) if locked => {
                    if has_pw {
                        UnpackError::WrongPassword
                    } else {
                        UnpackError::NeedPassword
                    }
                }
                e => e,
            });
        }
        reel.free_seen();
    }
    Ok(())
}

fn time(f: &ArchiveEntry) -> Option<SystemTime> {
    f.has_last_modified_date.then(|| f.last_modified_date.into())
}
