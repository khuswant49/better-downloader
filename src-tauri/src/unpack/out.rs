//! The output folder: safe names, whole files, and a list of what is done.

use super::{io, Report, Result, UnpackError};
use crate::download::{aside_path, free_space};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

const DONE_FILE: &str = "done.jsonl";
/// Room left free on the disk.
const MARGIN: u64 = 64 << 20;
/// How long Windows and Linux may hold a finished file in memory. After a
/// crash or a power cut, files finished this shortly before are redone.
const SETTLE_SECS: u64 = 60;
/// Ends the names of unfinished files, and of the folder the volumes are in.
pub const PART: &str = ".bdpart";
const MAX_WARNINGS: usize = 50;

/// Progress, read by the UI while the extraction runs.
#[derive(Default)]
pub struct Stats {
    pub files: AtomicU64,
    /// Unpacked bytes written, and what the archive holds in all (0: unknown).
    pub bytes: AtomicU64,
    pub total: AtomicU64,
    pub current: Mutex<String>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DoneLine {
    p: String,
    s: u64,
    t: u64,
    /// First line only: what was in the folder before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    b: Option<Vec<String>>,
}

fn names_in(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.ends_with(PART) && !n.contains(".bmdpart"))
        .collect();
    v.sort();
    v
}

/// What an extraction has added to its folder: names that weren't there when
/// it began. A folder it only added files to is not among them.
pub fn made_so_far(stage: &Path, root: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(stage.join(DONE_FILE)).unwrap_or_default();
    let lines: Vec<DoneLine> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
    let Some(before) = lines.iter().find_map(|l| l.b.as_ref()) else { return vec![] };
    // Another archive may be going into the same folder. A tar keeps no list
    // of its files, only the note that it started.
    let tops: HashSet<String> =
        lines.iter().filter_map(|l| Path::new(&l.p).components().next()).map(|c| key(Path::new(&c))).collect();
    let unlisted = lines.iter().any(|l| l.b.is_none() && l.p.is_empty());
    names_in(root)
        .into_iter()
        .filter(|n| !before.contains(n) && (unlisted || tops.contains(&key(Path::new(n)))))
        .collect()
}

pub struct Out {
    root: PathBuf,
    stage: PathBuf,
    /// Tells this archive's unfinished files from another's.
    tag: u16,
    pub stats: Arc<Stats>,
    /// Finished in an earlier run, with their sizes.
    earlier: HashMap<String, u64>,
    /// Written by this archive, in any run: a second entry of the same name
    /// replaces them, where a file of the user's is moved aside.
    ours: HashSet<String>,
    log: File,
    checked_space: Option<(Instant, u64)>,
    buf: Vec<u8>,
    report: Report,
}

/// One name per file, however the file system folds case.
fn key(rel: &Path) -> String {
    let s = rel.to_string_lossy();
    if cfg!(any(windows, target_os = "macos")) { s.to_lowercase() } else { s.into_owned() }
}

/// The same after a restart, so a leftover is written over.
fn tag(stage: &Path) -> u16 {
    let name = stage.file_name().unwrap_or_default().to_string_lossy().to_lowercase();
    name.bytes().fold(7u32, |h, b| h.wrapping_mul(0x0100_0193) ^ b as u32) as u16
}

fn now() -> u64 {
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Out {
    pub fn new(root: &Path, stage: &Path, stats: Arc<Stats>) -> std::io::Result<Self> {
        std::fs::create_dir_all(root)?;
        std::fs::create_dir_all(stage)?;
        let log_path = stage.join(DONE_FILE);
        let text = std::fs::read_to_string(&log_path).unwrap_or_default();
        let lines: Vec<DoneLine> = text.lines().filter_map(|l| serde_json::from_str(l).ok()).collect();
        // An orderly stop ends the list with an empty line.
        let clean = text.is_empty() || text.ends_with("\n\n");
        let newest = lines.iter().map(|l| l.t).max().unwrap_or(0);
        let mut earlier = HashMap::new();
        let mut ours = HashSet::new();
        for l in lines.into_iter().filter(|l| l.b.is_none()) {
            ours.insert(l.p.clone());
            if clean || l.t + SETTLE_SECS < newest {
                earlier.insert(l.p, l.s);
            } else {
                earlier.remove(&l.p);
            }
        }
        stats.files.store(0, Ordering::Relaxed);
        stats.bytes.store(0, Ordering::Relaxed);
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(log_path)?;
        if text.is_empty() {
            let line = DoneLine { p: String::new(), s: 0, t: 0, b: Some(names_in(root)) };
            log.write_all(format!("{}\n", serde_json::to_string(&line)?).as_bytes())?;
        } else if !text.ends_with('\n') {
            log.write_all(b"\n")?;
        }
        Ok(Self {
            root: root.to_path_buf(),
            stage: stage.to_path_buf(),
            tag: tag(stage),
            stats,
            earlier,
            ours,
            log,
            checked_space: None,
            buf: vec![0; 1 << 20],
            report: Report::default(),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Whether an earlier run of this extraction got anywhere.
    pub fn resumed(&self) -> bool {
        !self.ours.is_empty()
    }

    pub fn warn(&mut self, msg: String) {
        match self.report.warnings.len() {
            n if n < MAX_WARNINGS => self.report.warnings.push(msg),
            MAX_WARNINGS => self.report.warnings.push("More entries were left out".into()),
            _ => {}
        }
    }

    pub fn finish(mut self) -> Report {
        self.report.files = self.stats.files.load(Ordering::Relaxed);
        self.report.bytes = self.stats.bytes.load(Ordering::Relaxed);
        self.report.roots = made_so_far(&self.stage, &self.root);
        std::mem::take(&mut self.report)
    }

    /// An entry's name as a path inside the output folder. An entry that
    /// can't have one is left out with a warning rather than failing the rest.
    pub fn place(&mut self, name: &str) -> Option<PathBuf> {
        let rel = hatchzip_core::archive::safe_path(name).filter(|p| !p.as_os_str().is_empty());
        let Some(rel) = rel else {
            self.warn(format!("Left out “{name}”: its path leads outside the folder"));
            return None;
        };
        // Names Windows can't hold are changed as little as possible.
        let clean: PathBuf = rel
            .components()
            .map(|c| {
                let part = c.as_os_str().to_string_lossy();
                if cfg!(windows) { crate::util::windows_name(&part) } else { part.into_owned() }
            })
            .collect();
        if clean != rel {
            self.warn(format!("“{name}” was saved as “{}”", clean.display()));
        }
        Some(clean)
    }

    pub fn folder(&mut self, rel: &Path) -> Result<()> {
        std::fs::create_dir_all(self.root.join(rel)).map_err(io)
    }

    /// Whether an earlier run finished this file. If so it counts as done.
    pub fn have(&mut self, rel: &Path) -> bool {
        let Some(&size) = self.earlier.get(&key(rel)) else { return false };
        if !std::fs::metadata(self.root.join(rel)).is_ok_and(|m| m.is_file() && m.len() == size) {
            return false;
        }
        self.stats.files.fetch_add(1, Ordering::Relaxed);
        self.stats.bytes.fetch_add(size, Ordering::Relaxed);
        true
    }

    /// Notes that this extraction has begun, for a format that keeps no list
    /// of its files here.
    pub fn mark_started(&mut self) -> Result<()> {
        let line = serde_json::to_string(&DoneLine { p: String::new(), s: 0, t: now(), b: None }).unwrap_or_default();
        self.log.write_all(format!("{line}\n").as_bytes()).map_err(io)
    }

    fn check_space(&mut self, size: u64) -> Result<()> {
        // Asking for every small file would cost more than writing it.
        let left = match self.checked_space {
            Some((at, left)) if at.elapsed().as_secs() < 2 => left,
            _ => free_space(&self.root).unwrap_or(u64::MAX),
        };
        if left < size.saturating_add(MARGIN) {
            return Err(UnpackError::Disk(format!(
                "the next file needs {:.2} GB, {:.2} GB free",
                size as f64 / 1e9,
                left as f64 / 1e9
            )));
        }
        self.checked_space = Some((Instant::now(), left - size));
        Ok(())
    }

    /// Starts a file. Nothing is under its own name until [`Pending::commit`].
    pub fn begin(&mut self, rel: &Path, size: u64) -> Result<Pending> {
        self.check_space(size)?;
        let dest = self.root.join(rel);
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir).map_err(io)?;
        }
        let mut tmp = dest.clone().into_os_string();
        // Two archives may bring a file of the same name at the same time.
        tmp.push(format!(".{:04x}{PART}", self.tag));
        let tmp = PathBuf::from(tmp);
        let file = File::create(&tmp).map_err(io)?;
        *self.stats.current.lock().unwrap() = rel.to_string_lossy().into_owned();
        Ok(Pending { file: Some(file), tmp, rel: rel.to_path_buf(), dest, written: 0 })
    }

    /// Writes a whole file from a decoder that checks its own data.
    /// `Err(Ok(e))` is a failed read, for the format to explain.
    pub fn write(
        &mut self,
        rel: &Path,
        size: u64,
        time: Option<SystemTime>,
        from: &mut dyn Read,
    ) -> std::result::Result<(), std::result::Result<std::io::Error, UnpackError>> {
        let mut p = self.begin(rel, size).map_err(Err)?;
        let mut buf = std::mem::take(&mut self.buf);
        let r = loop {
            match from.read(&mut buf) {
                Ok(0) => break Ok(()),
                Ok(n) => {
                    if let Err(e) = p.write(&buf[..n], &self.stats) {
                        break Err(Err(e));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => break Err(Ok(e)),
            }
        };
        self.buf = buf;
        r?;
        self.commit(p, time).map_err(Err)
    }

    pub fn commit(&mut self, mut p: Pending, time: Option<SystemTime>) -> Result<()> {
        let file = p.file.take().expect("a pending file is open");
        if let Some(t) = time {
            let _ = file.set_modified(t);
        }
        drop(file);
        let k = key(&p.rel);
        if std::fs::symlink_metadata(&p.dest).is_ok() && !self.ours.contains(&k) {
            let aside = aside_path(&p.dest);
            std::fs::rename(&p.dest, &aside).map_err(io)?;
            self.warn(format!(
                "“{}” was already there; the old one was kept as “{}”",
                p.rel.display(),
                aside.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
        std::fs::rename(&p.tmp, &p.dest).map_err(io)?;
        let line = serde_json::to_string(&DoneLine { p: k.clone(), s: p.written, t: now(), b: None }).unwrap_or_default();
        self.log.write_all(format!("{line}\n").as_bytes()).map_err(io)?;
        self.ours.insert(k);
        self.stats.files.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// A second name for a file already extracted, written as a copy.
    pub fn copy(&mut self, rel: &Path, target: &Path) -> Result<()> {
        let from = self.root.join(target);
        let Ok(mut f) = File::open(&from) else {
            self.warn(format!("Left out “{}”: it links to “{}”, which isn't there", rel.display(), target.display()));
            return Ok(());
        };
        let meta = f.metadata().map_err(io)?;
        self.write(rel, meta.len(), meta.modified().ok(), &mut f).map_err(|e| match e {
            Ok(e) => io(e),
            Err(e) => e,
        })
    }
}

impl Drop for Out {
    fn drop(&mut self) {
        // The orderly end `Out::new` looks for.
        let _ = self.log.write_all(b"\n");
    }
}

/// A file being written under a temporary name, deleted if it is dropped.
pub struct Pending {
    file: Option<File>,
    tmp: PathBuf,
    rel: PathBuf,
    dest: PathBuf,
    written: u64,
}

impl Pending {
    pub fn write(&mut self, data: &[u8], stats: &Stats) -> Result<()> {
        self.file.as_mut().expect("a pending file is open").write_all(data).map_err(io)?;
        self.written += data.len() as u64;
        stats.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.file.take().is_some() {
            let _ = std::fs::remove_file(&self.tmp);
        }
    }
}
