//! ZIP. The index is at the end, so that is fetched first; then the entries
//! are taken in the order they lie in the file, each decoded as it arrives.

use super::tape::Tape;
use super::{Out, Result, UnpackError};
use std::io::BufReader;
use std::sync::atomic::Ordering;
use std::time::SystemTime;
use zip::result::ZipError;
use zip::ZipArchive;

fn fail(e: ZipError) -> UnpackError {
    match e {
        ZipError::UnsupportedArchive(m) if m == ZipError::PASSWORD_REQUIRED => UnpackError::NeedPassword,
        ZipError::InvalidPassword => UnpackError::WrongPassword,
        ZipError::UnsupportedArchive(m) => UnpackError::Unsupported(m.into()),
        ZipError::CompressionMethodNotSupported(n) => {
            UnpackError::Unsupported(format!("compression method {n} isn't supported"))
        }
        e => UnpackError::Damaged(e.to_string()),
    }
}

/// The time stored for an entry: UTC where the archive has it, else the local
/// wall clock ZIP was designed with.
fn modified<R: std::io::Read>(f: &zip::read::ZipFile<'_, R>) -> Option<SystemTime> {
    let utc = f.extra_data_fields().find_map(|x| match x {
        zip::extra_fields::ExtraField::ExtendedTimestamp(t) => t.mod_time(),
        _ => None,
    });
    if let Some(t) = utc {
        return SystemTime::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(t.into()));
    }
    let d = f.last_modified()?;
    use chrono::TimeZone;
    chrono::Local
        .with_ymd_and_hms(
            d.year().into(),
            d.month().into(),
            d.day().into(),
            d.hour().into(),
            d.minute().into(),
            d.second().into(),
        )
        .earliest()
        .map(SystemTime::from)
}

pub fn extract(tape: Tape, out: &mut Out, password: Option<&str>) -> Result<()> {
    let reel = tape.reel();
    // The index is read a few bytes at a time.
    let mut zip = ZipArchive::new(BufReader::with_capacity(64 << 10, tape)).map_err(fail)?;
    let mut order = Vec::with_capacity(zip.len());
    let mut total = 0u64;
    for i in 0..zip.len() {
        let e = zip.by_index_data(i).map_err(fail)?;
        total = total.saturating_add(e.size());
        order.push((e.header_start(), i));
    }
    order.sort_unstable();
    out.stats.total.store(total, Ordering::Relaxed);
    reel.forward(true);

    for (_, i) in order {
        let (name, dir, link) = {
            let e = zip.by_index_data(i).map_err(fail)?;
            let name = match e.name() {
                Ok(n) => n.into_owned(),
                Err(_) => String::from_utf8_lossy(e.name_raw()).into_owned(),
            };
            (name, e.is_dir(), e.is_symlink())
        };
        let Some(rel) = out.place(&name) else { continue };
        if dir {
            out.folder(&rel)?;
            continue;
        }
        if link {
            out.warn(format!("Left out “{name}”: it is a symbolic link"));
            continue;
        }
        if out.have(&rel) {
            continue;
        }
        let mut f = match password {
            Some(p) if zip.by_index_data(i).map_err(fail)?.encrypted() => zip.by_index_decrypt(i, p.as_bytes()),
            _ => zip.by_index(i),
        }
        .map_err(fail)?;
        let (size, time, locked) = (f.size(), modified(&f), f.encrypted());
        #[cfg(unix)]
        let mode = f.unix_mode();
        out.write(&rel, size, time, &mut f).map_err(|e| match e {
            // ZipCrypto lets one wrong password in 256 through to the data.
            Ok(_) if locked => UnpackError::WrongPassword,
            Ok(e) => UnpackError::Damaged(format!("“{name}”: {e}")),
            Err(e) => e,
        })?;
        #[cfg(unix)]
        if let Some(m) = mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(out.root().join(&rel), std::fs::Permissions::from_mode(m & 0o755 | 0o600));
        }
    }
    Ok(())
}
