//! The feed: archive volumes that fill from the network just ahead of the
//! extractor and empty just behind it.
//!
//! Every volume is a sparse file of its full size. Connections write 1 MiB
//! chunks into it wherever they land; the extractor (a blocking thread) reads
//! at any offset and waits until the bytes are there; what it has used is
//! punched out again, so the disk only ever holds a window of the archive.
//!
//! Four rules keep it simple and correct:
//!
//! - A chunk the extractor is waiting for is always fetched first, whatever
//!   the window says. A format may therefore read anywhere (ZIP and 7z keep
//!   their index at the end) and can never deadlock.
//! - Reading a chunk that was already freed fetches it again. Freeing is only
//!   ever an optimisation; being wrong about it costs bandwidth, not data.
//! - What an earlier run left on disk is checked before it is used. The list of
//!   it is always a little old: a crash, or a stop while space is being freed,
//!   leaves chunks on it that are gone.
//! - A server without byte ranges is read once, front to back. Then freed
//!   chunks are gone, and an index at the end means the file is held whole.

use crate::download::{self, check_status, io_err, make_sparse, write_off_thread, DlError, Progress, RateLimiter};
use futures::future::BoxFuture;
use futures::StreamExt;
use reqwest::header::{ACCEPT_ENCODING, CONTENT_RANGE, ETAG};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{watch, Notify};

pub const CHUNK: u64 = 1 << 20;
/// Chunks one request asks for when reading ahead.
const RUN: u64 = 16;
/// The same for a chunk the extractor jumped to, such as an index.
const URGENT_RUN: u64 = 2;
/// Freed space is given back in steps of this many chunks.
const FREE_STEP: u64 = 4;
/// Connections that never read ahead. They also get the next volumes ready.
const EXPRESS: usize = 4;
/// Volumes opened at the same time ahead of need, so that an express
/// connection is always left for what the extractor wants now.
const PREPARE: usize = 3;
const CHUNK_TIMEOUT: Duration = Duration::from_secs(60);
/// Failures in a row, over all connections, before the feed gives up.
const MAX_FAILS: u32 = 12;
const MAX_REFRESHES: u32 = 3;
/// Never read further ahead than this fraction of the free disk space.
const FREE_SHARE: u64 = 4;
const MIN_WINDOW: u64 = 16;

#[derive(Debug, Clone)]
pub struct Link {
    pub url: String,
    pub cookies: Option<String>,
}

/// Resolves volume `n`. The flag asks for a new link because the last one died.
pub type Linker = Arc<dyn Fn(usize, bool) -> BoxFuture<'static, Result<Link, String>> + Send + Sync>;

/// Why a feed ended before the extractor was done with it.
#[derive(Debug, Clone, PartialEq)]
pub enum Stop {
    Cancelled,
    Disk(String),
    /// No link works any more.
    Dead(String),
    Net(String),
    Io(String),
}

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Stop::Cancelled => write!(f, "Stopped"),
            Stop::Disk(m) => write!(f, "Disk full: {m}"),
            Stop::Dead(m) | Stop::Net(m) | Stop::Io(m) => write!(f, "{m}"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Chunk {
    Missing,
    Busy,
    Here,
    Freed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    Run,
    Pause,
    Stop,
}

/// Where a volume is, for the list.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    /// Nothing asked of it yet.
    Waiting,
    /// Getting its link and size.
    Opening,
    /// Its link is ready; its download hasn't begun.
    Ready,
    Downloading,
    /// All of it has arrived; the extractor is still using it.
    Extracting,
    /// The extractor is past it and its space is free again.
    Used,
}

pub struct VolSpec {
    pub name: String,
    pub progress: Arc<Progress>,
}

struct Vol {
    path: PathBuf,
    progress: Arc<Progress>,
    file: Option<Arc<File>>,
    link: Option<Link>,
    /// Counts links, so only the first connection to see one die replaces it.
    link_no: u32,
    refreshes: u32,
    opening: bool,
    opened: bool,
    total: Option<u64>,
    ranges: bool,
    etag: Option<String>,
    map: Vec<Chunk>,
    /// CRC-32 of each chunk on disk.
    sums: Vec<u32>,
    /// Chunks from an earlier run, not checked yet.
    unsure: Vec<bool>,
    /// Chunks already counted as downloaded, so a second fetch isn't.
    counted: Vec<bool>,
    /// Chunks below this are no longer needed.
    floor: u64,
    /// Chunks below this were punched out of the file.
    punched: u64,
    conns: usize,
    /// Fewer than configured once the host answers 429.
    max_conns: usize,
    /// Used up and deleted. Opened anew if it is needed again after all.
    gone: bool,
    /// The one front-to-back download of a server without ranges has begun.
    streaming: bool,
    saved: Option<SavedVol>,
}

impl Vol {
    fn chunks(&self) -> Option<u64> {
        self.total.map(|t| t.div_ceil(CHUNK))
    }
    /// Makes a deleted volume one that was never opened.
    fn revive(&mut self) {
        if std::mem::take(&mut self.gone) {
            self.opened = false;
            self.opening = false;
        }
    }
    fn untouched(&self) -> bool {
        self.conns == 0 && self.map.iter().all(|c| *c == Chunk::Missing)
    }
    fn chunk_len(&self, c: u64) -> u64 {
        match self.total {
            Some(t) => (t - (c * CHUNK).min(t)).min(CHUNK),
            None => CHUNK,
        }
    }
    fn count(&mut self, c: u64) -> bool {
        let i = c as usize;
        if self.counted.len() <= i {
            self.counted.resize(i + 1, false);
        }
        !std::mem::replace(&mut self.counted[i], true)
    }
}

/// A range one connection is working on. Another may take its tail.
struct Run {
    id: u64,
    vol: usize,
    next: u64,
    end: u64,
}

struct State {
    vols: Vec<Vol>,
    runs: Vec<Run>,
    next_run: u64,
    /// Where read-ahead starts: the last chunk read, once `follow` is set.
    cursor: (usize, u64),
    follow: bool,
    /// Read ahead from the start while the extractor looks at the index. Not
    /// after a restart, when the start may be done already.
    eager: bool,
    /// The chunk the extractor is blocked on.
    wanted: Option<(usize, u64)>,
    /// Volumes below this are to be opened, whether or not they are read.
    open_to: usize,
    /// Chunks on disk or on their way.
    held: u64,
    /// How far to read ahead of the extractor. At least the configured
    /// window, and room for as many whole volumes as may download at once:
    /// with less, large ones would come one by one.
    window: u64,
    /// The largest volume opened so far.
    largest: u64,
    /// The most there is room for on the disk.
    room: u64,
    fails: u32,
    stop: Option<Stop>,
}

#[derive(Serialize, Deserialize, Clone, Default)]
struct SavedVol {
    total: u64,
    etag: Option<String>,
    /// Chunk ranges on disk, end exclusive.
    have: Vec<(u64, u64)>,
    /// One for each of those chunks.
    #[serde(default)]
    sums: Vec<u32>,
}

pub struct FeedConfig {
    pub dir: PathBuf,
    pub vols: Vec<VolSpec>,
    pub clients: Vec<reqwest::Client>,
    pub limiter: Arc<RateLimiter>,
    pub linker: Linker,
    pub connections: usize,
    /// Volumes downloading at the same time.
    pub files: usize,
    /// How much of the archive may sit on disk ahead of the extractor.
    pub window_bytes: u64,
    /// Leave the volumes whole instead of deleting what was used.
    pub keep: bool,
}

pub struct Feed {
    state: Mutex<State>,
    /// Wakes the extractor.
    arrived: Condvar,
    /// Wakes idle connections.
    wake: Notify,
    mode: watch::Sender<Mode>,
    dir: PathBuf,
    clients: Vec<reqwest::Client>,
    limiter: Arc<RateLimiter>,
    linker: Linker,
    connections: usize,
    files: usize,
    max_window: u64,
    keep: bool,
    held_peak: AtomicU64,
}

enum Work {
    Open(usize),
    Fetch { id: u64, vol: usize, from: u64 },
    Stream(usize),
    Wait,
    Exit,
}

fn other(msg: impl Into<String>) -> io::Error {
    // Never `Interrupted`: std retries that for ever.
    io::Error::other(msg.into())
}

const STATE_FILE: &str = "feed.json";

impl Feed {
    pub fn new(cfg: FeedConfig) -> io::Result<Arc<Self>> {
        std::fs::create_dir_all(&cfg.dir)?;
        let mut saved: std::collections::HashMap<String, SavedVol> = std::fs::read(cfg.dir.join(STATE_FILE))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        let eager = saved.is_empty();
        let vols = cfg
            .vols
            .into_iter()
            .map(|v| Vol {
                path: cfg.dir.join(&v.name),
                saved: saved.remove(&v.name),
                progress: v.progress,
                file: None,
                link: None,
                link_no: 0,
                refreshes: 0,
                opening: false,
                opened: false,
                total: None,
                ranges: false,
                etag: None,
                map: Vec::new(),
                sums: Vec::new(),
                unsure: Vec::new(),
                counted: Vec::new(),
                floor: 0,
                punched: 0,
                conns: 0,
                max_conns: cfg.connections.max(1),
                gone: false,
                streaming: false,
            })
            .collect();
        let max_window = (cfg.window_bytes / CHUNK).max(MIN_WINDOW);
        Ok(Arc::new(Self {
            state: Mutex::new(State {
                vols,
                runs: Vec::new(),
                next_run: 0,
                cursor: (0, 0),
                follow: false,
                eager,
                wanted: None,
                open_to: 1,
                held: 0,
                window: max_window,
                largest: 0,
                room: u64::MAX,
                fails: 0,
                stop: None,
            }),
            arrived: Condvar::new(),
            wake: Notify::new(),
            mode: watch::channel(Mode::Run).0,
            dir: cfg.dir,
            clients: cfg.clients,
            limiter: cfg.limiter,
            linker: cfg.linker,
            connections: cfg.connections.max(1),
            files: cfg.files.max(1),
            max_window,
            keep: cfg.keep,
            held_peak: AtomicU64::new(0),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    // ── control ─────────────────────────────────────────────────────────────

    pub fn pause(&self) {
        self.mode.send_if_modified(|m| {
            let was = *m;
            if was == Mode::Run {
                *m = Mode::Pause;
            }
            was == Mode::Run
        });
    }

    pub fn resume(&self) {
        self.mode.send_if_modified(|m| {
            let was = *m;
            if was == Mode::Pause {
                *m = Mode::Run;
            }
            was == Mode::Pause
        });
        self.arrived.notify_all();
        self.wake.notify_waiters();
    }

    /// Ends the feed: connections close and a blocked extractor gets an error.
    pub fn close(&self) {
        self.halt(Stop::Cancelled);
    }

    fn halt(&self, why: Stop) {
        self.lock().stop.get_or_insert(why);
        self.mode.send_replace(Mode::Stop);
        self.arrived.notify_all();
        self.wake.notify_waiters();
    }

    pub fn stopped(&self) -> Option<Stop> {
        self.lock().stop.clone()
    }

    pub fn volumes(&self) -> usize {
        self.lock().vols.len()
    }

    pub fn path(&self, vol: usize) -> PathBuf {
        self.lock().vols[vol].path.clone()
    }

    /// Bytes of the archive on disk now, and the most there ever were.
    pub fn held(&self) -> (u64, u64) {
        (self.lock().held * CHUNK, self.held_peak.load(Ordering::Relaxed) * CHUNK)
    }

    pub fn phase(&self, vol: usize) -> Phase {
        let g = self.lock();
        let v = &g.vols[vol];
        if !v.opened {
            return if v.opening { Phase::Opening } else { Phase::Waiting };
        }
        let Some(n) = v.chunks() else { return Phase::Downloading };
        if v.floor >= n {
            Phase::Used
        } else if (v.floor..n).all(|c| matches!(v.map.get(c as usize), Some(Chunk::Here | Chunk::Freed))) {
            Phase::Extracting
        } else if v.conns == 0 && v.progress.done.load(Ordering::Relaxed) == 0 {
            Phase::Ready
        } else {
            Phase::Downloading
        }
    }

    // ── reading (called from the extractor's thread, blocks) ────────────────

    /// From here on, read-ahead starts at the last chunk read. Before it, the
    /// extractor is looking at the index and the start is what comes next.
    pub fn follow(&self) {
        self.lock().follow = true;
    }

    /// The same, for an extractor that has skipped ahead to here.
    pub fn follow_at(&self, vol: usize, off: u64) {
        let mut g = self.lock();
        if !g.follow {
            g.follow = true;
            g.cursor = (vol, off / CHUNK);
        }
    }

    /// Waits until volume `vol` has a link, a size and a file.
    pub fn open(&self, vol: usize) -> io::Result<()> {
        let mut g = self.lock();
        g.open_to = g.open_to.max(vol + 1);
        g.vols[vol].revive();
        self.wake.notify_waiters();
        loop {
            if let Some(s) = &g.stop {
                return Err(other(s.to_string()));
            }
            if g.vols[vol].opened {
                return Ok(());
            }
            g = self.arrived.wait_timeout(g, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Starts opening every volume, for an archive whose index is in the last.
    pub fn open_all(&self) {
        let mut g = self.lock();
        g.open_to = g.vols.len();
        self.wake.notify_waiters();
    }

    /// The volume's size. A server that doesn't tell it is read to the end first.
    pub fn size(&self, vol: usize) -> io::Result<u64> {
        self.open(vol)?;
        let mut c = 0;
        loop {
            if let Some(t) = self.lock().vols[vol].total {
                return Ok(t);
            }
            if self.wait_chunk(vol, c)? {
                c += 1;
            }
        }
    }

    /// Waits for one chunk. False when the volume ends before it.
    fn wait_chunk(&self, vol: usize, c: u64) -> io::Result<bool> {
        let mut g = self.lock();
        if g.follow {
            g.cursor = (vol, c);
        }
        loop {
            if let Some(s) = &g.stop {
                return Err(other(s.to_string()));
            }
            // A paused extractor waits too, even for what is there already.
            if *self.mode.borrow() == Mode::Pause {
                g = self.arrived.wait_timeout(g, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
                continue;
            }
            let v = &g.vols[vol];
            if v.opened && v.chunks().is_some_and(|n| c >= n) {
                g.wanted = None;
                return Ok(false);
            }
            match v.map.get(c as usize) {
                Some(Chunk::Here) if v.unsure.get(c as usize) == Some(&true) => {
                    drop(g);
                    self.check(vol, c);
                    g = self.lock();
                    continue;
                }
                Some(Chunk::Here) => {
                    if g.wanted == Some((vol, c)) {
                        g.wanted = None;
                    }
                    return Ok(true);
                }
                Some(Chunk::Freed) if !v.ranges => {
                    return Err(other("the server can't send an earlier part of the file again"));
                }
                _ => {}
            }
            g.vols[vol].revive();
            g.open_to = g.open_to.max(vol + 1);
            g.wanted = Some((vol, c));
            self.wake.notify_waiters();
            g = self.arrived.wait_timeout(g, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Compares a chunk an earlier run left with what was downloaded then. One
    /// that is gone is fetched again, and so are its neighbours: they tend to
    /// go together, and are then fetched together.
    fn check(&self, vol: usize, c: u64) {
        let mut buf = vec![0u8; CHUNK as usize];
        for c in c..c + RUN {
            let (file, len, sum) = {
                let g = self.lock();
                let v = &g.vols[vol];
                let i = c as usize;
                let (Some(Chunk::Here), Some(true), Some(file)) = (v.map.get(i), v.unsure.get(i), v.file.clone()) else { return };
                (file, v.chunk_len(c) as usize, v.sums[i])
            };
            let good = read_exact_at(&file, &mut buf[..len], c * CHUNK).is_ok() && crc32fast::hash(&buf[..len]) == sum;
            let mut g = self.lock();
            let v = &mut g.vols[vol];
            v.unsure[c as usize] = false;
            if good {
                return;
            }
            v.map[c as usize] = Chunk::Missing;
            g.held -= 1;
        }
    }

    pub fn read_at(&self, vol: usize, off: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let c = off / CHUNK;
        // The last chunk may be freed by now; its end is still the end.
        if self.lock().vols[vol].total.is_some_and(|t| off >= t) || !self.wait_chunk(vol, c)? {
            return Ok(0);
        }
        let (file, len) = {
            let g = self.lock();
            let v = &g.vols[vol];
            // Whatever follows and is already here comes along in one read.
            let mut end = c + 1;
            while v.map.get(end as usize) == Some(&Chunk::Here)
                && v.unsure.get(end as usize) != Some(&true)
                && end * CHUNK < off + buf.len() as u64 {
                end += 1;
            }
            let end = v.total.map_or(end * CHUNK, |t| t.min(end * CHUNK));
            (v.file.clone().ok_or_else(|| other("volume is not open"))?, end.saturating_sub(off))
        };
        let n = (buf.len() as u64).min(len) as usize;
        read_exact_at(&file, &mut buf[..n], off)?;
        Ok(n)
    }

    /// Waits until every byte of the range that exists is on disk, for a
    /// decoder that reads the volume's file itself.
    pub fn ensure(&self, vol: usize, off: u64, len: u64) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        for c in off / CHUNK..=(off + len - 1) / CHUNK {
            if !self.wait_chunk(vol, c)? {
                break;
            }
        }
        Ok(())
    }

    /// Everything before this point has been used: give its space back.
    pub fn release(&self, vol: usize, off: u64) {
        for v in 0..=vol {
            self.release_in(v, if v == vol { off } else { u64::MAX });
            if !self.keep {
                self.remove_used(v);
            }
        }
    }

    /// Deletes a volume the extractor is past. Its space is free already, but
    /// an empty file of the full size looks like it isn't.
    fn remove_used(&self, vol: usize) {
        let mut g = self.lock();
        let v = &mut g.vols[vol];
        // Without ranges it couldn't be fetched again.
        if v.gone || !v.opened || !v.ranges || v.conns > 0 || v.chunks().is_none_or(|n| v.floor < n) {
            return;
        }
        // While the decoder has it open this fails, and is tried again.
        if std::fs::remove_file(&v.path).is_ok() {
            v.file = None;
            v.gone = true;
        }
    }

    /// Fetches whatever the extractor had no use for, so that the volumes are
    /// whole files. For `keep`, after the extraction.
    pub fn complete(&self) -> io::Result<()> {
        let n = {
            let mut g = self.lock();
            g.follow = true;
            g.vols.iter_mut().for_each(|v| v.floor = 0);
            g.vols.len()
        };
        for v in 0..n {
            self.open(v)?;
            let mut c = 0;
            while self.wait_chunk(v, c)? {
                c += 1;
            }
        }
        Ok(())
    }

    fn release_in(&self, vol: usize, off: u64) {
        let (file, from, to, whole) = {
            let mut g = self.lock();
            let v = &mut g.vols[vol];
            let Some(file) = v.file.clone() else { return };
            let end = v.chunks().unwrap_or(v.map.len() as u64);
            let floor = if v.total.is_some_and(|t| off >= t) { end } else { (off / CHUNK).min(end) };
            if floor <= v.floor || (floor < end && floor - v.floor < FREE_STEP) {
                return;
            }
            if self.keep {
                v.floor = floor;
                return;
            }
            let mut freed = 0;
            for c in v.floor..floor {
                match v.map.get(c as usize) {
                    Some(Chunk::Here) => {
                        v.map[c as usize] = Chunk::Freed;
                        freed += 1;
                    }
                    // Skipped over: it counts as dealt with.
                    Some(Chunk::Missing) => {
                        let len = v.chunk_len(c);
                        if v.count(c) {
                            v.progress.done.fetch_add(len, Ordering::Relaxed);
                        }
                    }
                    _ => {}
                }
            }
            let from = v.punched;
            v.floor = floor;
            v.punched = floor;
            let whole = v.total.is_some() && floor == end && v.conns == 0;
            g.held -= freed;
            (file, from, floor, whole)
        };
        punch(&file, from, to, whole);
        self.wake.notify_waiters();
    }

    // ── connections ─────────────────────────────────────────────────────────

    /// Runs the connections until the feed is closed or fails.
    pub async fn run(self: Arc<Self>) {
        let n = {
            let vols = self.lock().vols.len();
            self.connections * self.files.min(vols)
        };
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..n.clamp(1, 64) {
            set.spawn(self.clone().connection(false));
        }
        // The others may all be busy reading ahead when the extractor needs
        // a new volume, or a chunk somewhere else.
        for _ in 0..EXPRESS {
            set.spawn(self.clone().connection(true));
        }
        let mut mode = self.mode.subscribe();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        let mut n = 0u32;
        while *mode.borrow_and_update() != Mode::Stop {
            tokio::select! {
                _ = tick.tick() => {
                    self.fit_window();
                    n += 1;
                    if n % 2 == 0 {
                        self.save();
                    }
                }
                r = mode.changed() => if r.is_err() { break },
            }
        }
        while set.join_next().await.is_some() {}
        self.save();
    }

    /// Reads ahead less when the disk is short of room.
    fn fit_window(&self) {
        let free = download::free_space(&self.dir).unwrap_or(u64::MAX) / CHUNK;
        let mut g = self.lock();
        g.room = free / FREE_SHARE + g.held / 2;
        self.set_window(&mut g);
    }

    fn set_window(&self, g: &mut State) {
        // One more, so that the next can start while the last to arrive is
        // still being extracted.
        let side_by_side = if g.vols.len() > 1 { g.largest * (self.files as u64 + 1) } else { 0 };
        g.window = self.max_window.max(side_by_side).min(g.room).max(MIN_WINDOW);
    }

    fn save(&self) {
        let map: std::collections::BTreeMap<String, SavedVol> = {
            let g = self.lock();
            g.vols
                .iter()
                .filter_map(|v| {
                    let name = v.path.file_name()?.to_string_lossy().into_owned();
                    if !v.opened {
                        // Kept from an earlier run and not looked at in this one.
                        return v.saved.clone().map(|s| (name, s));
                    }
                    if !v.ranges {
                        return None;
                    }
                    let mut have: Vec<(u64, u64)> = Vec::new();
                    let mut sums = Vec::new();
                    for (c, _) in v.map.iter().enumerate().filter(|(_, s)| **s == Chunk::Here) {
                        sums.push(v.sums[c]);
                        let c = c as u64;
                        match have.last_mut() {
                            Some(l) if l.1 == c => l.1 = c + 1,
                            _ => have.push((c, c + 1)),
                        }
                    }
                    Some((name, SavedVol { total: v.total?, etag: v.etag.clone(), have, sums }))
                })
                .collect()
        };
        if let Ok(b) = serde_json::to_vec(&map) {
            let p = self.dir.join(STATE_FILE);
            let tmp = p.with_extension("json.tmp");
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(tmp, p);
            }
        }
    }

    fn pick(&self, express: bool) -> Work {
        let mode = *self.mode.borrow();
        let mut g = self.lock();
        let g = &mut *g;
        if mode == Mode::Stop || g.stop.is_some() {
            return Work::Exit;
        }
        if mode == Mode::Pause {
            return Work::Wait;
        }

        // What the extractor is waiting for comes first, window or not.
        if let Some((v, c)) = g.wanted {
            let vol = &mut g.vols[v];
            if vol.opened && vol.ranges {
                match vol.map.get(c as usize) {
                    Some(Chunk::Missing | Chunk::Freed) => return g.claim(v, c, URGENT_RUN),
                    Some(Chunk::Busy) => {
                        // Deep inside another connection's range: take it over from there.
                        if let Some(r) = g.runs.iter().position(|r| r.vol == v && r.next + 2 < c && c < r.end) {
                            return g.split(r, c);
                        }
                    }
                    _ => {}
                }
            }
        }
        for v in 0..g.open_to.min(g.vols.len()) {
            if !g.vols[v].opened && !g.vols[v].opening {
                g.vols[v].opening = true;
                return Work::Open(v);
            }
        }

        if !(g.follow || g.eager) {
            return Work::Wait;
        }
        let (cv, cc) = g.cursor;
        if express {
            // The next volumes' links, so that a download that ends is
            // followed by another at once. Each link can take seconds.
            let opening = g.vols.iter().filter(|v| v.opening && !v.opened).count();
            let mut ready = 0;
            for v in cv..g.vols.len() {
                let vol = &mut g.vols[v];
                if !vol.opened {
                    if vol.opening {
                        ready += 1;
                    } else if opening < PREPARE {
                        vol.opening = true;
                        return Work::Open(v);
                    }
                } else if v > cv && vol.untouched() {
                    ready += 1;
                }
                if ready >= self.files {
                    break;
                }
            }
            return Work::Wait;
        }
        // Chunks between the extractor and the volume being looked at.
        let mut ahead = 0;
        // Volumes still arriving. One that is here and only waits for the
        // extractor doesn't take another's place.
        let mut arriving = 0;
        for v in cv..g.vols.len() {
            if ahead >= g.window || arriving >= self.files {
                break;
            }
            if g.vols[v].opened && !g.vols[v].ranges && !g.vols[v].streaming {
                g.vols[v].streaming = true;
                return Work::Stream(v);
            }
            if !g.vols[v].opened {
                if !g.vols[v].opening {
                    g.vols[v].opening = true;
                    return Work::Open(v);
                }
                break;
            }
            let vol = &g.vols[v];
            let start = if v == cv { cc.max(vol.floor) } else { vol.floor };
            arriving += vol.map[(start as usize).min(vol.map.len())..].iter().any(|c| matches!(c, Chunk::Missing | Chunk::Busy)) as usize;
            let first = ahead;
            ahead += (vol.map.len() as u64).saturating_sub(start);
            if !vol.ranges || vol.conns >= vol.max_conns {
                continue;
            }
            // Measured from the extractor, not by what is on disk: chunks kept
            // from an earlier run must not stop the gap before them filling.
            let limit = (start + (g.window - first)).min(vol.map.len() as u64);
            if let Some(c) = (start..limit).find(|c| vol.map[*c as usize] == Chunk::Missing) {
                return g.claim(v, c, (limit - c).min(RUN));
            }
            // Nothing left to start: share the largest range still coming, so
            // the last megabytes don't crawl along on one slow connection.
            let big = g
                .runs
                .iter()
                .enumerate()
                .filter(|(_, r)| r.vol == v && r.end - r.next >= 4)
                .max_by_key(|(_, r)| r.end - r.next)
                .map(|(i, r)| (i, r.next + (r.end - r.next) / 2));
            if let Some((i, mid)) = big {
                return g.split(i, mid);
            }
        }
        Work::Wait
    }

    async fn connection(self: Arc<Self>, express: bool) {
        let mut mode = self.mode.subscribe();
        loop {
            let woken = self.wake.notified();
            tokio::pin!(woken);
            woken.as_mut().enable();
            let result = match self.pick(express) {
                Work::Exit => return,
                Work::Wait => {
                    tokio::select! {
                        _ = woken => {}
                        _ = mode.changed() => {}
                        _ = tokio::time::sleep(Duration::from_millis(400)) => {}
                    }
                    continue;
                }
                Work::Open(v) => {
                    let link_no = self.lock().vols[v].link_no;
                    let r = self.open_volume(v).await;
                    if r.is_err() {
                        self.lock().vols[v].opening = false;
                    }
                    self.arrived.notify_all();
                    r.map_err(|e| (v, link_no, e))
                }
                Work::Fetch { id, vol, from } => {
                    let link_no = self.lock().vols[vol].link_no;
                    let r = self.fetch(id, vol, from, &mut mode).await;
                    self.finish_run(id);
                    r.map_err(|e| (vol, link_no, e))
                }
                Work::Stream(v) => {
                    let r = self.stream(v, &mut mode).await;
                    if let Err(e) = &r {
                        if !matches!(e, DlError::Cancelled) {
                            // It can't be picked up again from the middle.
                            self.halt(match e {
                                DlError::DiskFull(m) => Stop::Disk(m.clone()),
                                DlError::LinkDead(m) => Stop::Dead(m.clone()),
                                e => Stop::Net(format!("{e}. This server can't resume a download")),
                            });
                        }
                    }
                    r.map_err(|e| (v, 0, e))
                }
            };
            self.wake.notify_waiters();
            if let Err((v, link_no, e)) = result {
                self.failed(v, link_no, e, &mut mode).await;
            }
        }
    }

    /// Gives back what a connection claimed and did not fetch.
    fn finish_run(&self, id: u64) {
        let mut g = self.lock();
        let Some(i) = g.runs.iter().position(|r| r.id == id) else { return };
        let r = g.runs.swap_remove(i);
        let vol = &mut g.vols[r.vol];
        let mut lost = 0;
        for c in r.next..r.end {
            if vol.map[c as usize] == Chunk::Busy {
                vol.map[c as usize] = Chunk::Missing;
                lost += 1;
                if c < vol.floor && !self.keep && vol.count(c) {
                    let len = vol.chunk_len(c);
                    vol.progress.done.fetch_add(len, Ordering::Relaxed);
                }
            }
        }
        vol.conns -= 1;
        let conns = vol.conns;
        vol.progress.conns.store(conns, Ordering::Relaxed);
        g.held -= lost;
    }

    async fn failed(&self, v: usize, link_no: u32, e: DlError, mode: &mut watch::Receiver<Mode>) {
        let wait = match e {
            DlError::Cancelled => return,
            DlError::DiskFull(m) => return self.halt(Stop::Disk(m)),
            DlError::Io(m) => return self.halt(Stop::Io(m)),
            DlError::Busy(after) => {
                let mut g = self.lock();
                g.fails += 1;
                let vol = &mut g.vols[v];
                vol.max_conns = vol.conns.clamp(1, vol.max_conns.max(1));
                if g.fails > MAX_FAILS {
                    drop(g);
                    return self.halt(Stop::Net("The host keeps limiting connections (HTTP 429)".into()));
                }
                Duration::from_secs(if after > 0 { after } else { 3 * g.fails as u64 })
            }
            DlError::LinkDead(m) => {
                let first = {
                    let mut g = self.lock();
                    let vol = &mut g.vols[v];
                    // Others that ran into the same dead link leave it to the first.
                    let first = vol.link_no == link_no && !vol.opening;
                    if first {
                        vol.opening = true;
                        vol.refreshes += 1;
                    }
                    if vol.refreshes > MAX_REFRESHES {
                        drop(g);
                        return self.halt(Stop::Dead(format!("The host keeps refusing the download ({m})")));
                    }
                    first
                };
                if first {
                    let link = tokio::select! {
                        l = (self.linker)(v, true) => l,
                        _ = until(mode, Mode::Stop) => return,
                    };
                    let mut g = self.lock();
                    g.vols[v].opening = false;
                    match link {
                        Ok(l) => {
                            g.vols[v].link = Some(l);
                            g.vols[v].link_no += 1;
                        }
                        Err(m) => {
                            drop(g);
                            return self.halt(Stop::Dead(m));
                        }
                    }
                    return;
                }
                Duration::from_secs(1)
            }
            DlError::Net(m) => {
                let mut g = self.lock();
                g.fails += 1;
                if g.fails > MAX_FAILS {
                    drop(g);
                    return self.halt(Stop::Net(m));
                }
                Duration::from_millis(400 * g.fails as u64)
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = until(mode, Mode::Stop) => {}
        }
    }

    fn request(&self, v: usize, link: &Link, range: Option<(u64, u64)>) -> reqwest::RequestBuilder {
        let client = &self.clients[v % self.clients.len()];
        // A transfer encoding would shift every offset.
        let mut b = client.get(&link.url).header("Accept", "*/*").header(ACCEPT_ENCODING, "identity");
        if let Some(r) = crate::util::referer_for(&link.url) {
            b = b.header("Referer", r);
        }
        if let Some(c) = &link.cookies {
            b = b.header("Cookie", c);
        }
        if let Some((from, to)) = range {
            b = b.header("Range", format!("bytes={from}-{}", to - 1));
        }
        b
    }

    async fn open_volume(&self, v: usize) -> Result<(), DlError> {
        let mut link = self.lock().vols[v].link.clone();
        if link.is_none() {
            let mut mode = self.mode.subscribe();
            let l = tokio::select! {
                l = (self.linker)(v, false) => l,
                _ = until(&mut mode, Mode::Stop) => return Err(DlError::Cancelled),
            };
            let l = match l {
                Ok(l) => l,
                Err(m) => {
                    self.halt(Stop::Dead(m));
                    return Err(DlError::Cancelled);
                }
            };
            self.lock().vols[v].link = Some(l.clone());
            link = Some(l);
        }
        let link = link.unwrap();
        let mut mode = self.mode.subscribe();
        let resp = tokio::select! {
            r = self.request(v, &link, Some((0, 1))).send() => r.map_err(net)?,
            _ = until(&mut mode, Mode::Stop) => return Err(DlError::Cancelled),
        };
        check_status(&resp)?;
        let etag = resp.headers().get(ETAG).and_then(|h| h.to_str().ok()).map(str::to_string);
        let (total, ranges) = match content_range(&resp) {
            Some((_, total)) if resp.status() == StatusCode::PARTIAL_CONTENT => (Some(total), true),
            _ => (resp.content_length().filter(|n| *n > 0), false),
        };
        drop(resp);

        let path = self.lock().vols[v].path.clone();
        let saved = self.lock().vols[v].saved.take().filter(|s| {
            ranges
                && Some(s.total) == total
                && s.sums.len() as u64 == s.have.iter().map(|(a, b)| b.saturating_sub(*a)).sum::<u64>()
                && (s.etag.is_none() || etag.is_none() || s.etag == etag)
                && std::fs::metadata(&path).is_ok_and(|m| m.len() == s.total)
        });
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(saved.is_none())
            .open(&path)
            .map_err(|e| io_err(e, &self.dir))?;
        make_sparse(&file);
        if let Some(t) = total {
            file.set_len(t).map_err(|e| io_err(e, &self.dir))?;
        }

        let mut g = self.lock();
        let vol = &mut g.vols[v];
        vol.file = Some(Arc::new(file));
        vol.total = total;
        vol.ranges = ranges;
        vol.etag = etag;
        vol.opening = false;
        vol.opened = true;
        vol.floor = 0;
        vol.punched = 0;
        let n = total.map_or(0, |t| t.div_ceil(CHUNK));
        vol.map = vec![Chunk::Missing; n as usize];
        vol.counted = vec![false; n as usize];
        vol.sums = vec![0; n as usize];
        vol.unsure = vec![false; n as usize];
        vol.progress.total.store(total.unwrap_or(0), Ordering::Relaxed);
        let mut done = 0;
        let mut held = 0;
        let saved = saved.unwrap_or_default();
        let mut sums = saved.sums.into_iter();
        for (a, b) in saved.have {
            for c in a..b.min(n) {
                let Some(sum) = sums.next() else { break };
                vol.map[c as usize] = Chunk::Here;
                vol.sums[c as usize] = sum;
                vol.unsure[c as usize] = true;
                vol.count(c);
                done += vol.chunk_len(c);
                held += 1;
            }
        }
        vol.progress.done.store(done, Ordering::Relaxed);
        g.held += held;
        if n > g.largest {
            g.largest = n;
            self.set_window(&mut g);
        }
        Ok(())
    }

    /// One request, for as much of its range as other connections leave it.
    async fn fetch(&self, id: u64, v: usize, from: u64, mode: &mut watch::Receiver<Mode>) -> Result<(), DlError> {
        let (link, total, file, end, progress, etag) = {
            let g = self.lock();
            let vol = &g.vols[v];
            let end = g.runs.iter().find(|r| r.id == id).map_or(from, |r| r.end);
            let (Some(l), Some(t), Some(f)) = (vol.link.clone(), vol.total, vol.file.clone()) else {
                return Err(DlError::Net("volume is not open".into()));
            };
            (l, t, f, end, vol.progress.clone(), vol.etag.clone())
        };
        let range = (from * CHUNK, (end * CHUNK).min(total));
        let resp = tokio::select! {
            r = self.request(v, &link, Some(range)).send() => r.map_err(net)?,
            _ = until_not(mode, Mode::Run) => return Err(DlError::Cancelled),
        };
        check_status(&resp)?;
        if resp.status() != StatusCode::PARTIAL_CONTENT {
            return Err(DlError::Net("server ignored the byte range".into()));
        }
        match content_range(&resp) {
            Some((start, t)) if start == range.0 && t == total => {}
            // Bytes of another file would end up inside this one.
            Some((_, t)) if t != total => {
                self.halt(Stop::Net("The file changed on the server while it was downloading".into()));
                return Err(DlError::Cancelled);
            }
            _ => return Err(DlError::Net("server sent a different byte range".into())),
        }
        let now = resp.headers().get(ETAG).and_then(|h| h.to_str().ok());
        // Mirrors and CDN nodes may tag the same file differently, so only a
        // strong tag from the very link the volume was opened with counts.
        if let (Some(a), Some(b)) = (etag.as_deref(), now) {
            if a != b && !a.starts_with("W/") && self.lock().vols[v].link_no == 0 {
                self.halt(Stop::Net("The file changed on the server while it was downloading".into()));
                return Err(DlError::Cancelled);
            }
        }

        let mut body = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::with_capacity(CHUNK as usize);
        let mut c = from;
        // Counted as they arrive, taken back if the chunk is never finished.
        let mut pending = 0u64;
        let result = loop {
            let next = tokio::select! {
                n = tokio::time::timeout(CHUNK_TIMEOUT, body.next()) => n,
                _ = until_not(mode, Mode::Run) => break Err(DlError::Cancelled),
            };
            let bytes = match next {
                Err(_) => break Err(DlError::Net("no data for 60 s".into())),
                Ok(None) => break Err(DlError::Net("server closed the connection early".into())),
                Ok(Some(Err(e))) => break Err(net(e)),
                Ok(Some(Ok(b))) => b,
            };
            self.limiter.take(bytes.len()).await;
            let mut rest = &bytes[..];
            let mut ended = None;
            while !rest.is_empty() {
                let (len, fresh) = {
                    let g = self.lock();
                    let vol = &g.vols[v];
                    (vol.chunk_len(c), !vol.counted.get(c as usize).copied().unwrap_or(false))
                };
                let take = ((len as usize) - buf.len()).min(rest.len());
                buf.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                if fresh {
                    pending += take as u64;
                    progress.done.fetch_add(take as u64, Ordering::Relaxed);
                }
                if buf.len() as u64 == len {
                    let sum = crc32fast::hash(&buf);
                    let (back, r) = write_off_thread(&file, std::mem::take(&mut buf), c * CHUNK).await;
                    if let Err(e) = r {
                        ended = Some(Err(io_err(e, &self.dir)));
                        break;
                    }
                    buf = back;
                    buf.clear();
                    pending = 0;
                    let more = self.landed(id, v, c, sum, &file);
                    c += 1;
                    if !more {
                        ended = Some(Ok(()));
                        break;
                    }
                }
            }
            if let Some(r) = ended {
                break r;
            }
        };
        progress.done.fetch_sub(pending, Ordering::Relaxed);
        result
    }

    /// A chunk is on disk. False when the connection has nothing more to fetch.
    fn landed(&self, id: u64, v: usize, c: u64, sum: u32, file: &File) -> bool {
        let more = {
            let mut g = self.lock();
            g.fails = 0;
            let vol = &mut g.vols[v];
            vol.refreshes = 0;
            vol.count(c);
            let unwanted = c < vol.floor && !self.keep;
            // The extractor went past the rest of this range too.
            let passed = c + 1 < vol.floor && !self.keep;
            vol.map[c as usize] = if unwanted { Chunk::Freed } else { Chunk::Here };
            vol.sums[c as usize] = sum;
            vol.unsure[c as usize] = false;
            if unwanted {
                // Before anyone can ask for it again.
                punch(file, c, c + 1, false);
                g.held -= 1;
            }
            self.held_peak.fetch_max(g.held, Ordering::Relaxed);
            let more = match g.runs.iter_mut().find(|r| r.id == id) {
                Some(r) => {
                    r.next = c + 1;
                    r.next < r.end && !passed
                }
                None => false,
            };
            more
        };
        self.arrived.notify_all();
        more
    }

    /// The only download a server without byte ranges allows.
    async fn stream(&self, v: usize, mode: &mut watch::Receiver<Mode>) -> Result<(), DlError> {
        let (link, file, progress, expected) = {
            let mut g = self.lock();
            let vol = &mut g.vols[v];
            vol.conns = 1;
            vol.progress.conns.store(1, Ordering::Relaxed);
            (vol.link.clone().unwrap(), vol.file.clone().unwrap(), vol.progress.clone(), vol.total)
        };
        let resp = tokio::select! {
            r = self.request(v, &link, None).send() => r.map_err(net)?,
            _ = until(mode, Mode::Stop) => return Err(DlError::Cancelled),
        };
        check_status(&resp)?;
        let mut body = resp.bytes_stream();
        let mut buf: Vec<u8> = Vec::with_capacity(CHUNK as usize);
        let mut c = 0u64;
        let mut got = 0u64;
        loop {
            // Leave the bytes in the socket while the extractor catches up,
            // unless it is waiting for something further on.
            loop {
                let woken = self.wake.notified();
                tokio::pin!(woken);
                woken.as_mut().enable();
                let go = {
                    let g = self.lock();
                    let needed = g.wanted.is_some_and(|(w, k)| w == v && k >= c);
                    let at = if g.cursor.0 == v { g.cursor.1 } else { 0 };
                    *self.mode.borrow() == Mode::Run && (c < at + g.window || needed)
                };
                if go {
                    break;
                }
                tokio::select! {
                    _ = woken => {}
                    _ = until(mode, Mode::Stop) => return Err(DlError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(400)) => {}
                }
            }
            let next = tokio::select! {
                n = tokio::time::timeout(CHUNK_TIMEOUT, body.next()) => n.map_err(|_| DlError::Net("no data for 60 s".into()))?,
                _ = until(mode, Mode::Stop) => return Err(DlError::Cancelled),
            };
            let (bytes, last) = match next {
                None => (Default::default(), true),
                Some(b) => (b.map_err(net)?, false),
            };
            self.limiter.take(bytes.len()).await;
            got += bytes.len() as u64;
            progress.done.fetch_add(bytes.len() as u64, Ordering::Relaxed);
            let mut rest = &bytes[..];
            loop {
                let take = (CHUNK as usize - buf.len()).min(rest.len());
                buf.extend_from_slice(&rest[..take]);
                rest = &rest[take..];
                let full = buf.len() as u64 == CHUNK;
                if !full && !(last && !buf.is_empty()) {
                    break;
                }
                let (back, r) = write_off_thread(&file, std::mem::take(&mut buf), c * CHUNK).await;
                r.map_err(|e| io_err(e, &self.dir))?;
                buf = back;
                buf.clear();
                let mut g = self.lock();
                let vol = &mut g.vols[v];
                if vol.map.len() <= c as usize {
                    vol.map.resize(c as usize + 1, Chunk::Missing);
                }
                vol.map[c as usize] = Chunk::Here;
                vol.count(c);
                if last && rest.is_empty() {
                    // Together with the last chunk, which may be short.
                    vol.total.get_or_insert(got);
                }
                g.held += 1;
                self.held_peak.fetch_max(g.held, Ordering::Relaxed);
                drop(g);
                self.arrived.notify_all();
                c += 1;
                if rest.is_empty() {
                    break;
                }
            }
            if last {
                break;
            }
        }
        if expected.is_some_and(|t| t != got) {
            return Err(DlError::Net("connection closed before the file was complete".into()));
        }
        let mut g = self.lock();
        let vol = &mut g.vols[v];
        vol.total = Some(got);
        vol.conns = 0;
        vol.progress.total.store(got, Ordering::Relaxed);
        vol.progress.conns.store(0, Ordering::Relaxed);
        drop(g);
        self.arrived.notify_all();
        Ok(())
    }
}

impl State {
    /// Hands `len` chunks from `c` on, or as many as are free, to a connection.
    fn claim(&mut self, v: usize, c: u64, len: u64) -> Work {
        let vol = &mut self.vols[v];
        let mut end = c;
        while end < c + len.max(1) && matches!(vol.map.get(end as usize), Some(Chunk::Missing | Chunk::Freed)) {
            // Only the chunk asked for is worth fetching a second time.
            if end > c && vol.map[end as usize] == Chunk::Freed {
                break;
            }
            vol.map[end as usize] = Chunk::Busy;
            end += 1;
        }
        // It is about to be on disk again, so it has to be freed again.
        vol.punched = vol.punched.min(c);
        vol.floor = vol.floor.min(c);
        self.held += end - c;
        self.start(v, c, end)
    }

    /// Takes the range from `at` on away from another connection.
    fn split(&mut self, run: usize, at: u64) -> Work {
        let (v, end) = (self.runs[run].vol, self.runs[run].end);
        self.runs[run].end = at;
        self.start(v, at, end)
    }

    fn start(&mut self, v: usize, from: u64, end: u64) -> Work {
        let id = self.next_run;
        self.next_run += 1;
        self.runs.push(Run { id, vol: v, next: from, end });
        let vol = &mut self.vols[v];
        vol.conns += 1;
        vol.progress.conns.store(vol.conns, Ordering::Relaxed);
        Work::Fetch { id, vol: v, from }
    }
}

fn net(e: reqwest::Error) -> DlError {
    // The link itself stays out of messages: it can carry a token.
    let e = e.without_url();
    let mut msg = e.to_string();
    let mut src = std::error::Error::source(&e);
    while let Some(s) = src {
        msg = s.to_string();
        src = s.source();
    }
    DlError::Net(msg)
}

async fn until(mode: &mut watch::Receiver<Mode>, m: Mode) {
    if mode.wait_for(|x| *x == m).await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn until_not(mode: &mut watch::Receiver<Mode>, m: Mode) {
    if mode.wait_for(|x| *x != m).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// `bytes 5-9/100` → (5, 100).
fn content_range(resp: &reqwest::Response) -> Option<(u64, u64)> {
    let v = resp.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    let (range, total) = v.trim().strip_prefix("bytes")?.trim().split_once('/')?;
    Some((range.split_once('-')?.0.trim().parse().ok()?, total.trim().parse().ok()?))
}

/// Gives the space of these chunks back to the disk.
fn punch(file: &File, from: u64, to: u64, whole: bool) {
    let freed = to <= from || hatchzip_core::punch_hole(file, from * CHUNK, (to - from) * CHUNK).unwrap_or(false);
    if !freed && whole {
        // FAT and exFAT can't free the middle of a file, but the extractor is
        // past all of this one.
        let _ = file.set_len(0);
    }
}

#[cfg(windows)]
fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = f.seek_read(buf, off)?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf = &mut buf[n..];
        off += n as u64;
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    f.read_exact_at(buf, off)
}

/// Forgets what was downloaded and not yet used, when it may be damaged.
pub fn discard(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(STATE_FILE));
}
