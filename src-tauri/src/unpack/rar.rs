//! RAR, decoded by UnRAR.
//!
//! UnRAR opens and reads the volumes itself, by name. They are sparse files
//! of their full size from the start, and the hook this project adds to
//! UnRAR (`RARSetWaitProc`) holds each read until its bytes have arrived. So
//! any archive UnRAR can extract, solid or not, in one volume or a hundred,
//! is extracted while it downloads.

use super::out::Pending;
use super::{Out, Result, UnpackError};
use crate::feed::{Feed, CHUNK};
use std::cell::RefCell;
use std::ffi::{c_int, c_uint};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use unrar_ng_sys as native;

/// UnRAR keeps its error state in a global, so archives take turns.
static TURN: Mutex<()> = Mutex::new(());

const NAME_ROOM: usize = 32 << 10;

struct Watch {
    feed: Arc<Feed>,
    /// Volume file names, in lower case.
    names: Vec<String>,
    dir: PathBuf,
    last: (usize, u64),
    /// A read failed because its bytes won't come.
    cut: bool,
}

thread_local! {
    static WATCH: RefCell<Option<Watch>> = const { RefCell::new(None) };
}

fn wide_str(p: *const native::WCHAR) -> String {
    if p.is_null() {
        return String::new();
    }
    let mut n = 0;
    // SAFETY: UnRAR passes terminated names; the bound is a second guard.
    while n < NAME_ROOM && unsafe { p.add(n).read_unaligned() } != 0 {
        n += 1;
    }
    let s: Vec<native::WCHAR> = (0..n).map(|i| unsafe { p.add(i).read_unaligned() }).collect();
    from_wide(&s)
}

#[cfg(windows)]
fn from_wide(s: &[native::WCHAR]) -> String {
    String::from_utf16_lossy(s)
}
#[cfg(not(windows))]
fn from_wide(s: &[native::WCHAR]) -> String {
    s.iter().map(|&c| char::from_u32(c as u32).unwrap_or('\u{fffd}')).collect()
}

#[cfg(windows)]
fn to_wide(s: &str) -> Vec<native::WCHAR> {
    s.encode_utf16().chain([0]).collect()
}
#[cfg(not(windows))]
fn to_wide(s: &str) -> Vec<native::WCHAR> {
    s.chars().map(|c| c as native::WCHAR).chain([0]).collect()
}

fn terminated(s: &[native::WCHAR]) -> String {
    from_wide(&s[..s.iter().position(|c| *c == 0).unwrap_or(s.len())])
}

/// Called by UnRAR before it opens or reads a file. See `RARWAITPROC`.
extern "C" fn wait(name: *const native::WCHAR, offset: i64, size: usize) -> c_int {
    let ready = std::panic::catch_unwind(|| {
        WATCH.with_borrow_mut(|w| {
            let Some(w) = w else { return true };
            let path = PathBuf::from(wide_str(name));
            if path.parent() != Some(w.dir.as_path()) {
                return true;
            }
            let file = path.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
            // A name that isn't in the set is a missing volume: UnRAR finds
            // no file and says so.
            let Some(v) = w.names.iter().position(|n| *n == file) else { return true };
            if offset < 0 {
                let ok = w.feed.open(v).is_ok();
                w.cut |= !ok;
                return ok;
            }
            w.last = (v, offset as u64);
            let ok = w.feed.ensure(v, offset as u64, size as u64).is_ok();
            w.cut |= !ok;
            ok
        })
    });
    ready.unwrap_or(false) as c_int
}

/// Where the data of the entry being extracted goes. `user_data` of the callback.
struct Sink {
    feed: Arc<Feed>,
    stats: Arc<super::Stats>,
    file: Option<Pending>,
    error: Option<UnpackError>,
    password: Option<Vec<native::WCHAR>>,
    asked: bool,
    missing: Option<String>,
}

extern "C" fn callback(msg: c_uint, user: native::LPARAM, p1: native::LPARAM, p2: native::LPARAM) -> c_int {
    // SAFETY: `user` is the Sink `extract` keeps on its stack until the archive is closed.
    let sink = unsafe { &mut *(user as *mut Sink) };
    match msg {
        native::UCM_PROCESSDATA => {
            if sink.feed.stopped().is_some() {
                return -1;
            }
            // What was read before the current position has been decoded or is
            // in UnRAR's memory. One chunk is kept for good measure.
            if let Some((v, off)) = WATCH.with_borrow(|w| w.as_ref().map(|w| w.last)) {
                sink.feed.release(v, off.saturating_sub(CHUNK));
            }
            let Some(f) = &mut sink.file else { return 1 };
            if p1 == 0 || p2 <= 0 {
                return 1;
            }
            // SAFETY: UnRAR passes its output buffer and its length.
            let data = unsafe { std::slice::from_raw_parts(p1 as *const u8, p2 as usize) };
            match f.write(data, &sink.stats) {
                Ok(()) => 1,
                Err(e) => {
                    sink.error = Some(e);
                    -1
                }
            }
        }
        native::UCM_CHANGEVOLUMEW => {
            if p2 == native::RAR_VOL_NOTIFY {
                return 1;
            }
            let name = wide_str(p1 as *const native::WCHAR);
            sink.missing = Path::new(&name).file_name().map(|n| n.to_string_lossy().into_owned());
            -1
        }
        native::UCM_CHANGEVOLUME => {
            if p2 == native::RAR_VOL_NOTIFY { 1 } else { -1 }
        }
        native::UCM_NEEDPASSWORDW => {
            sink.asked = true;
            let room = usize::try_from(p2).unwrap_or(0);
            match &sink.password {
                Some(pw) if room > 0 => {
                    let n = (pw.len() - 1).min(room - 1);
                    let dst = p1 as *mut native::WCHAR;
                    // SAFETY: UnRAR's buffer holds `room` characters.
                    unsafe {
                        std::ptr::copy_nonoverlapping(pw.as_ptr(), dst, n);
                        *dst.add(n) = 0;
                    }
                    1
                }
                _ => -1,
            }
        }
        native::UCM_NEEDPASSWORD => -1,
        // Dictionaries over 4 GB: allowed, memory permitting.
        native::UCM_LARGEDICT => 1,
        _ => 0,
    }
}

struct Handle(*const native::Handle);
impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: opened by RAROpenArchiveEx and closed once.
        unsafe { native::RARCloseArchive(self.0) };
    }
}

struct Watching;
impl Drop for Watching {
    fn drop(&mut self) {
        WATCH.set(None);
    }
}

fn explain(code: c_int, sink: &mut Sink, locked: bool, name: &str) -> UnpackError {
    if let Some(e) = sink.error.take() {
        return e;
    }
    if let Some(m) = sink.missing.take() {
        return UnpackError::MissingVolume(m);
    }
    let what = if name.is_empty() { String::new() } else { format!("“{name}”: ") };
    match code {
        native::ERAR_MISSING_PASSWORD => UnpackError::NeedPassword,
        native::ERAR_BAD_PASSWORD => UnpackError::WrongPassword,
        native::ERAR_BAD_DATA if locked || sink.asked => {
            if sink.password.is_some() { UnpackError::WrongPassword } else { UnpackError::NeedPassword }
        }
        native::ERAR_BAD_DATA => UnpackError::Damaged(format!("{what}a checksum doesn't match")),
        native::ERAR_BAD_ARCHIVE => UnpackError::Damaged(format!("{what}not a valid RAR archive")),
        native::ERAR_UNKNOWN_FORMAT => UnpackError::Unsupported("it was made by a newer version of RAR".into()),
        native::ERAR_NO_MEMORY | native::ERAR_LARGE_DICT => UnpackError::Unsupported("it needs too much memory".into()),
        native::ERAR_EOPEN => UnpackError::MissingVolume("A part of the archive".into()),
        native::ERAR_EREAD => UnpackError::Damaged(format!("{what}it ends too early")),
        c => UnpackError::Damaged(format!("{what}UnRAR error {c}")),
    }
}

pub fn extract(feed: &Arc<Feed>, names: &[String], out: &mut Out, password: Option<&str>) -> Result<()> {
    let _turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    let first = feed.path(0);
    WATCH.set(Some(Watch {
        feed: feed.clone(),
        names: names.iter().map(|n| n.to_lowercase()).collect(),
        dir: first.parent().map(Path::to_path_buf).unwrap_or_default(),
        last: (0, 0),
        cut: false,
    }));
    let _watching = Watching;
    // SAFETY: a plain function, set again to the same value each time.
    unsafe { native::RARSetWaitProc(Some(wait)) };

    let mut sink = Sink {
        feed: feed.clone(),
        stats: out.stats.clone(),
        file: None,
        error: None,
        password: password.map(to_wide),
        asked: false,
        missing: None,
    };
    let sink_ptr = &raw mut sink;
    let path = to_wide(&first.to_string_lossy());
    // SAFETY: an all-zero struct is how unrar.dll asks for it.
    let mut open: native::OpenArchiveDataEx = unsafe { std::mem::zeroed() };
    open.archive_name_w = path.as_ptr();
    open.open_mode = native::RAR_OM_EXTRACT;
    open.callback = Some(callback);
    open.user_data = sink_ptr as native::LPARAM;
    // SAFETY: `path` and `sink` outlive the handle. From here on `sink` is
    // only used through `sink_ptr`, never while a call into UnRAR runs.
    let raw = unsafe { native::RAROpenArchiveEx(&raw const open) };
    let sink = || unsafe { &mut *sink_ptr };
    let result = open.open_result as c_int;
    if raw.is_null() {
        return Err(explain(result, sink(), false, ""));
    }
    let handle = Handle(raw);
    if result != native::ERAR_SUCCESS {
        return Err(explain(result, sink(), false, ""));
    }
    let flags = open.flags;
    if flags & native::ROADF_VOLUME != 0 && flags & native::ROADF_FIRSTVOLUME == 0 {
        return Err(UnpackError::MissingVolume("The first part of the archive".into()));
    }

    // After a restart the finished files are skipped first, and nothing should
    // be fetched for those. A solid archive decodes them again.
    let skipping = out.resumed() && flags & native::ROADF_SOLID == 0;
    if !skipping {
        feed.follow();
    }

    let mut redir = vec![0 as native::WCHAR; NAME_ROOM];
    let mut long = vec![0 as native::WCHAR; NAME_ROOM];
    // SAFETY: as above.
    let mut h: Box<native::HeaderDataEx> = Box::new(unsafe { std::mem::zeroed() });
    loop {
        redir[0] = 0;
        long[0] = 0;
        h.redir_name = redir.as_mut_ptr();
        h.redir_name_size = redir.len() as c_uint;
        h.file_name_ex = long.as_mut_ptr();
        h.file_name_ex_size = long.len() as c_uint;
        // SAFETY: the handle is open and the buffers are as long as they say.
        match unsafe { native::RARReadHeaderEx(handle.0, &raw const *h) } {
            native::ERAR_SUCCESS => {}
            // A header that can't be read looks like the end to UnRAR.
            native::ERAR_END_ARCHIVE if WATCH.with_borrow(|w| w.as_ref().is_some_and(|w| w.cut)) => {
                return Err(UnpackError::Io("the archive could not be read to its end".into()));
            }
            native::ERAR_END_ARCHIVE => break,
            code => return Err(explain(code, sink(), flags & native::ROADF_ENCHEADERS != 0, "")),
        }
        // Everything before this header has been used, or skipped.
        if let Some((v, off)) = WATCH.with_borrow(|w| w.as_ref().map(|w| w.last)) {
            feed.release(v, off.saturating_sub(CHUNK));
        }
        let mut name = terminated(&long);
        if name.is_empty() {
            let short = h.filename_w;
            name = terminated(&short);
        }
        let size = (h.unp_size_high as u64) << 32 | h.unp_size as u64;
        let size = if size == i64::MAX as u64 { 0 } else { size };
        let locked = h.flags & native::RHDF_ENCRYPTED != 0;
        let time = filetime((h.mtime_high as u64) << 32 | h.mtime_low as u64);

        let mut pending = None;
        let mut copy = None;
        if let Some(rel) = out.place(&name) {
            if h.flags & native::RHDF_DIRECTORY != 0 {
                out.folder(&rel)?;
            } else {
                match h.redir_type {
                    0 if out.have(&rel) => {}
                    0 => pending = Some(out.begin(&rel, size)?),
                    // Hard links and files RAR stored once: another entry has the data.
                    4 | 5 => copy = out.place(&terminated(&redir)).map(|target| (rel, target)),
                    _ => out.warn(format!("Left out “{name}”: it is a symbolic link")),
                }
            }
        }
        let extracting = pending.is_some();
        if let Some((v, off)) = WATCH.with_borrow(|w| w.as_ref().filter(|_| extracting).map(|w| w.last)) {
            feed.follow_at(v, off);
        }
        sink().file = pending;
        // SAFETY: as for the header. TEST decodes and checks, and hands the
        // data to the callback instead of writing it.
        let op = if extracting { native::RAR_TEST } else { native::RAR_SKIP };
        let code = unsafe { native::RARProcessFileW(handle.0, op, std::ptr::null(), std::ptr::null()) };
        let pending = sink().file.take();
        if code != native::ERAR_SUCCESS {
            return Err(explain(code, sink(), locked, &name));
        }
        if let Some(p) = pending {
            out.commit(p, time)?;
        }
        if let Some((rel, target)) = copy {
            if !out.have(&rel) {
                out.copy(&rel, &target)?;
            }
        }
    }
    Ok(())
}

/// A Windows file time: 100 ns steps since 1601.
fn filetime(t: u64) -> Option<SystemTime> {
    const TO_1970: u64 = 116_444_736_000_000_000;
    let since = t.checked_sub(TO_1970)?;
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_nanos(since.checked_mul(100)?))
}
