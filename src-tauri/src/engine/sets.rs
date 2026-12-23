//! Archives that are extracted while they download.
//!
//! The volumes of one archive are ordinary jobs in the list, but they run
//! together: one feed downloads them in order, one thread extracts them. This
//! module starts such a set, shows its progress on its jobs, and decides what
//! happens when it ends.

use super::*;
use crate::feed::{self, Feed, FeedConfig, Link, Linker, Phase, Stop, VolSpec};
use crate::unpack::{self, Style, UnpackError};

/// What the jobs of one archive have in common.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Key {
    out_dir: String,
    subfolder: String,
    base: String,
}

pub(super) struct SetRun {
    key: Key,
    base: String,
    style: Style,
    /// In volume order, like the feed's.
    ids: Vec<u64>,
    feed: Arc<Feed>,
    stats: Arc<unpack::Stats>,
    /// The volumes are kept, and the user asked about them at the end.
    keep: bool,
    pub(super) paused: bool,
    /// Stopped to make room for another; its jobs stay paused.
    evicted: bool,
}

/// An archive being extracted, for the UI.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetView {
    ids: Vec<u64>,
    name: String,
    files: u64,
    /// Unpacked bytes so far, and in all when the archive says so (else 0).
    bytes: u64,
    total: u64,
    current: String,
    /// Bytes of the archive on disk now.
    held: u64,
    paused: bool,
}

impl Job {
    /// Extracted while it downloads, rather than saved.
    pub(super) fn streams(&self) -> bool {
        self.rec.extract && self.set.is_some()
    }

    pub(super) fn set_key(&self) -> Option<Key> {
        let set = self.set.as_ref().filter(|_| self.rec.extract)?;
        Some(Key {
            out_dir: self.rec.out_dir.clone(),
            subfolder: self.rec.subfolder.clone(),
            base: set.base.to_lowercase(),
        })
    }
}

/// Where the volumes of an unfinished archive are kept.
pub(super) fn stage_dir(folder: &Path, base: &str) -> PathBuf {
    folder.join(format!("{base}{}", unpack::PART))
}

impl Inner {
    /// `ids`, with every other volume of the archives they belong to.
    pub(super) fn whole_sets(&self, ids: &[u64], only_running: bool) -> Vec<u64> {
        let picked: std::collections::HashSet<u64> = ids.iter().copied().collect();
        let keys: Vec<Key> = self
            .jobs
            .iter()
            .filter(|j| picked.contains(&j.rec.id) && j.rec.state != State::Done)
            .filter_map(Job::set_key)
            .filter(|k| !only_running || self.sets.iter().any(|s| s.key == *k))
            .collect();
        self.jobs
            .iter()
            .filter(|j| {
                picked.contains(&j.rec.id)
                    || (j.rec.state != State::Done && j.set_key().is_some_and(|k| keys.contains(&k)))
            })
            .map(|j| j.rec.id)
            .collect()
    }

    fn any_downloading(&self, ids: &[u64]) -> bool {
        self.jobs.iter().any(|j| j.rec.state == State::Downloading && ids.contains(&j.rec.id))
    }

    pub(super) fn in_running_set(&self, id: u64) -> bool {
        self.sets.iter().any(|s| s.ids.contains(&id))
    }

    pub(super) fn set_views(&self) -> Vec<SetView> {
        self.sets
            .iter()
            .filter(|s| !s.evicted)
            .map(|s| SetView {
                ids: s.ids.clone(),
                name: s.base.clone(),
                files: s.stats.files.load(Ordering::Relaxed),
                bytes: s.stats.bytes.load(Ordering::Relaxed),
                total: s.stats.total.load(Ordering::Relaxed),
                current: s.stats.current.lock().unwrap().clone(),
                held: s.feed.held().0,
                paused: s.paused,
            })
            .collect()
    }

    /// Pauses the running archives these jobs belong to. The extractor stays
    /// where it is and waits.
    pub(super) fn pause_sets(&mut self, ids: &[u64]) {
        for s in self.sets.iter_mut().filter(|s| s.ids.iter().any(|i| ids.contains(i))) {
            s.paused = true;
            s.feed.pause();
        }
    }

    pub(super) fn resume_sets(&mut self, ids: &[u64]) {
        for s in self.sets.iter_mut().filter(|s| !s.evicted && s.ids.iter().any(|i| ids.contains(i))) {
            s.paused = false;
            s.feed.resume();
        }
    }

    pub(super) fn close_sets(&self, ids: Option<&[u64]>) {
        for s in self.sets.iter().filter(|s| ids.is_none_or(|ids| s.ids.iter().any(|i| ids.contains(i)))) {
            s.feed.close();
        }
    }

    /// Shows where each volume is.
    pub(super) fn show_sets(&mut self) {
        let Inner { sets, jobs, .. } = self;
        for s in sets.iter().filter(|s| !s.paused && !s.evicted) {
            for (v, id) in s.ids.iter().enumerate() {
                let Some(j) = jobs.iter_mut().find(|j| j.rec.id == *id) else { continue };
                let phase = s.feed.phase(v);
                j.unpacked = phase == Phase::Used;
                j.rec.state = match phase {
                    Phase::Waiting => State::Queued,
                    Phase::Opening => State::Resolving,
                    Phase::Ready => State::Ready,
                    Phase::Downloading => State::Downloading,
                    Phase::Extracting | Phase::Used => State::Extracting,
                };
            }
        }
    }
}

impl Engine {
    /// Starts archives while there is room for another download.
    pub(super) fn schedule_sets(self: &Arc<Self>, s: &Settings) {
        loop {
            let mut resolve = None;
            let started = {
                let mut g = self.inner.lock().unwrap();
                if g.disk_full.is_some() {
                    return;
                }
                let busy = g
                    .jobs
                    .iter()
                    .filter(|j| {
                        j.rec.state == State::Downloading
                            // A volume's link got ready early holds no place.
                            || (j.rec.state == State::Ready && !g.in_running_set(j.rec.id))
                    })
                    .count()
                    + g.jobs.iter().filter(|j| j.starting).count()
                    // One that is only opening or extracting holds a place too.
                    + g.sets.iter().filter(|s| !s.paused && !s.evicted && !g.any_downloading(&s.ids)).count();
                if busy >= s.max_active {
                    return;
                }
                // UnRAR extracts one archive at a time.
                let rar_runs = g.sets.iter().any(|r| r.style == Style::Rar && !(r.paused && !r.evicted));
                let now = Instant::now();
                let mut tried: Vec<Key> = Vec::new();
                let mut found = None;
                for j in &g.jobs {
                    let Some(key) = j.set_key() else { continue };
                    if j.removed || j.unnamed() || tried.contains(&key) || !matches!(j.rec.state, State::Queued | State::Ready) {
                        continue;
                    }
                    tried.push(key.clone());
                    if g.sets.iter().any(|r| r.key == key) {
                        continue;
                    }
                    let mut parts: Vec<&Job> = g
                        .jobs
                        .iter()
                        .filter(|j| j.rec.state != State::Done && !j.removed && j.set_key().as_ref() == Some(&key))
                        .collect();
                    // Paused, failed or waiting to try again: all of it is.
                    if parts.iter().any(|j| {
                        !matches!(j.rec.state, State::Queued | State::Ready) || j.retry_after.is_some_and(|t| t > now)
                    }) {
                        continue;
                    }
                    // More volumes may be among the links still without a name.
                    if parts.iter().any(|j| util::drive_download(&j.rec.url).is_some())
                        && g.jobs.iter().any(|j| j.unnamed() && j.rec.out_dir == key.out_dir)
                    {
                        continue;
                    }
                    parts.sort_by_key(|j| j.set.as_ref().map_or(0, |s| s.part));
                    let style = parts[0].set.as_ref().unwrap().style;
                    if style == Style::Rar && rar_runs {
                        continue;
                    }
                    if parts.len() == 1 && parts[0].rec.host == Host::Direct && parts[0].rec.direct.is_none() {
                        // The server may know a better name than the link.
                        found = Some((key, parts.iter().map(|j| j.rec.id).collect::<Vec<_>>(), style, true));
                        break;
                    }
                    found = Some((key, parts.iter().map(|j| j.rec.id).collect(), style, false));
                    break;
                }
                match found {
                    None => false,
                    Some((_, ids, _, true)) => {
                        resolve = Some(ids[0]);
                        let j = g.jobs.iter_mut().find(|j| j.rec.id == ids[0]).unwrap();
                        j.rec.state = State::Resolving;
                        j.starting = true;
                        true
                    }
                    Some((key, ids, style, false)) => {
                        if style == Style::Rar {
                            // A paused one gives up its turn and starts again later.
                            for r in g.sets.iter_mut().filter(|r| r.style == Style::Rar) {
                                r.evicted = true;
                                r.feed.close();
                            }
                            if g.sets.iter().any(|r| r.style == Style::Rar) {
                                return;
                            }
                        }
                        self.start_set(&mut g, key, ids, style, s);
                        true
                    }
                }
            };
            if let Some(id) = resolve {
                self.start_resolve(id, s.clone());
            }
            if !started {
                return;
            }
        }
    }

    fn start_set(self: &Arc<Self>, g: &mut Inner, key: Key, ids: Vec<u64>, style: Style, s: &Settings) {
        let mut names = Vec::new();
        let mut vols = Vec::new();
        let mut first_part = 1;
        let (mut out, mut base, mut password) = (PathBuf::new(), String::new(), None);
        for (n, id) in ids.iter().enumerate() {
            let j = g.jobs.iter_mut().find(|j| j.rec.id == *id).unwrap();
            j.rec.state = State::Queued;
            j.rec.error = None;
            j.rec.needs_password = false;
            j.unpacked = false;
            j.retry_after = None;
            if n == 0 {
                j.rec.state = State::Resolving;
                out = j.rec.unpack_dir();
                let set = j.set.as_ref().unwrap();
                base = set.base.clone();
                first_part = set.part;
                password = j.rec.password.clone();
            }
            names.push(j.rec.name.clone());
            vols.push(VolSpec { name: j.rec.name.clone(), progress: j.progress.clone() });
        }
        g.dirty = true;
        let stage = stage_dir(&out, &base);
        let gap = {
            let parts: Vec<u32> =
                ids.iter().filter_map(|id| g.jobs.iter().find(|j| j.rec.id == *id)?.set.as_ref().map(|s| s.part)).collect();
            parts.windows(2).find(|w| w[1] != w[0] + 1).map(|w| w[0] + 1)
        };
        let linker: Linker = {
            let (me, ids) = (self.clone(), ids.clone());
            Arc::new(move |v, fresh| {
                let (me, id) = (me.clone(), ids[v]);
                Box::pin(async move { me.volume_link(id, fresh).await })
            })
        };
        let feed = Feed::new(FeedConfig {
            dir: stage.clone(),
            vols,
            clients: g.clients.clone(),
            limiter: self.limiter.clone(),
            linker,
            connections: s.connections,
            files: s.max_active,
            window_bytes: s.buffer_mb << 20,
            keep: !s.delete_parts,
        });
        let feed = match feed {
            Ok(f) => f,
            Err(e) => {
                let m = format!("Can't write to {}: {e}", out.display());
                for j in g.jobs.iter_mut().filter(|j| ids.contains(&j.rec.id)) {
                    j.rec.state = State::Failed;
                    j.rec.error = Some(m.clone());
                }
                return;
            }
        };
        let stats = Arc::new(unpack::Stats::default());
        g.sets.push(SetRun {
            key: key.clone(),
            base: base.clone(),
            style,
            ids: ids.clone(),
            feed: feed.clone(),
            stats: stats.clone(),
            keep: !s.delete_parts,
            paused: false,
            evicted: false,
        });

        let me = self.clone();
        let keep = !s.delete_parts;
        let req = unpack::Request { feed: feed.clone(), names, style, out: out.clone(), stage: stage.clone(), password, stats };
        tauri::async_runtime::spawn(async move {
            // A cut file with a piece missing would only look damaged.
            let missing = match (style, first_part, gap) {
                (_, p, _) if p > 1 => Some(1),
                (Style::Joined, _, Some(g)) => Some(g),
                _ => None,
            };
            let result = if let Some(n) = missing {
                Err(UnpackError::MissingVolume(format!("Part {n} of {base}")))
            } else {
                me.log("info", format!("{base}: extracting while it downloads → {}", out.display()));
                let net = tauri::async_runtime::spawn(feed.clone().run());
                let (f, b) = (feed.clone(), base.clone());
                let log = me.clone();
                let r = tauri::async_runtime::spawn_blocking(move || {
                    let r = unpack::run(req);
                    if keep && r.is_ok() {
                        log.log("info", format!("{b}: extracted, fetching the rest of the parts to keep"));
                        if f.complete().is_err() {
                            return Err(UnpackError::Stopped(f.stopped().unwrap_or(Stop::Cancelled)));
                        }
                    }
                    r
                })
                .await;
                feed.close();
                let _ = net.await;
                r.unwrap_or_else(|_| Err(UnpackError::Damaged("the extractor crashed on it".into())))
            };
            me.finish_set(&key, &base, result, &stage).await;
        });
    }

    /// A link for one volume, from the first of its hosts that gives one.
    async fn volume_link(self: Arc<Self>, id: u64, mut fresh: bool) -> Result<Link, String> {
        struct Clear<'a>(&'a Attention, String);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.clear(&self.1);
            }
        }
        let s = self.settings();
        let mut attempts = 0;
        let mut refreshed = fresh;
        loop {
            let (url, name, direct, cookies) = self
                .with_job(id, |j| (j.rec.url.clone(), j.rec.name.clone(), j.rec.direct.clone(), j.rec.cookies.clone()))
                .ok_or("removed")?;
            if let Some(url) = direct.filter(|_| !fresh) {
                return Ok(Link { url, cookies });
            }
            fresh = true;
            let _clear = Clear(&self.attention, name.clone());
            let ctx = self.extract_ctx(s.clone());
            match extract::resolve(&ctx, &url, &name).await {
                Ok(r) => {
                    self.with_job(id, |j| {
                        j.rec.direct = Some(r.url.clone());
                        j.rec.cookies = r.cookies.clone();
                    });
                    return Ok(Link { url: r.url, cookies: r.cookies });
                }
                Err(e) => {
                    let (m, wait) = match e {
                        ResolveError::Dead(m) => (m, None),
                        ResolveError::Retry(m) => {
                            attempts += 1;
                            (m, (attempts <= s.retries).then(|| 2u64.pow(attempts.min(5)).min(30)))
                        }
                    };
                    if let Some(secs) = wait {
                        self.log("warn", format!("{name}: {m}. Retrying in {secs}s"));
                        tokio::time::sleep(Duration::from_secs(secs)).await;
                        continue;
                    }
                    let next = self.with_job(id, |j| j.rec.next_mirror().then_some(j.rec.host)).flatten();
                    let Some(host) = next else {
                        return Err(if refreshed { format!("No new link: {m}") } else { m });
                    };
                    self.log("warn", format!("{name}: {m}. Trying the {} mirror", host_label(host)));
                    attempts = 0;
                    refreshed = false;
                }
            }
        }
    }

    async fn finish_set(
        self: &Arc<Self>,
        key: &Key,
        base: &str,
        result: Result<unpack::Report, UnpackError>,
        stage: &Path,
    ) {
        let retries = self.settings().retries;
        let mut log: Vec<(&'static str, String)> = Vec::new();
        let mut disk_full = None;
        // Jobs still see the set as running here, so nothing starts on its files.
        let keep = self.inner.lock().unwrap().sets.iter().any(|s| s.key == *key && s.keep);
        let kept = if keep && result.is_ok() { self.keep_parts(key, stage) } else { Default::default() };
        match &result {
            Ok(_) | Err(UnpackError::NotArchive | UnpackError::Unsupported(_)) => remove_dir(stage).await,
            // What is on disk may be what is damaged.
            Err(UnpackError::Damaged(_)) => feed::discard(stage),
            _ => {}
        }
        {
            let mut g = self.inner.lock().unwrap();
            let Some(i) = g.sets.iter().position(|s| s.key == *key) else { return };
            let run = g.sets.remove(i);
            g.dirty = true;
            let members = g.jobs.iter().filter(|j| j.set_key().as_ref() == Some(key)).count();
            let mut jobs: Vec<&mut Job> = g.jobs.iter_mut().filter(|j| run.ids.contains(&j.rec.id)).collect();
            let all = |jobs: &mut Vec<&mut Job>, st: State, error: Option<String>| {
                for j in jobs.iter_mut() {
                    j.unpacked = false;
                    j.rec.state = st;
                    j.rec.error = error.clone();
                }
            };
            match result {
                Ok(rep) => {
                    let note = format!("Extracted {} file{}", rep.files, if rep.files == 1 { "" } else { "s" });
                    all(&mut jobs, State::Done, None);
                    for (n, j) in jobs.iter_mut().enumerate() {
                        // What the extractor never needed counts as done too.
                        let total = j.progress.total.load(Ordering::Relaxed);
                        j.progress.done.store(total, Ordering::Relaxed);
                        j.rec.finished_at = Some(util::now_ms());
                        j.rec.extracted = true;
                        j.rec.password = None;
                        j.rec.note = Some(note.clone());
                        j.rec.roots = if n == 0 { rep.roots.clone() } else { vec![] };
                        j.rec.kept = kept.get(&j.rec.id).cloned();
                        j.rec.ask_delete = j.rec.kept.is_some();
                    }
                    log.push(("ok", format!("{base}: {}, {:.2} GB", note.to_lowercase(), rep.bytes as f64 / 1e9)));
                    log.extend(rep.warnings.into_iter().map(|w| ("warn", format!("{base}: {w}"))));
                }
                Err(UnpackError::Stopped(Stop::Cancelled)) => {
                    // An evicted one may have been resumed since.
                    if !run.evicted {
                        all(&mut jobs, if run.paused { State::Paused } else { State::Queued }, None);
                    }
                }
                Err(e @ (UnpackError::Disk(_) | UnpackError::Stopped(Stop::Disk(_)))) => {
                    let m = match e {
                        UnpackError::Disk(m) | UnpackError::Stopped(Stop::Disk(m)) => m,
                        _ => unreachable!(),
                    };
                    all(&mut jobs, State::Paused, Some(format!("Disk full: {m}")));
                    disk_full = Some(m);
                }
                Err(UnpackError::Stopped(Stop::Net(m))) => {
                    let n = jobs.first().map_or(0, |j| j.rec.attempts) + 1;
                    if n > retries.max(1) + 2 {
                        all(&mut jobs, State::Failed, Some(m.clone()));
                        log.push(("error", format!("{base}: {m}")));
                    } else {
                        all(&mut jobs, State::Queued, Some(m.clone()));
                        for j in jobs.iter_mut() {
                            j.rec.attempts = n;
                            j.retry_after = Some(Instant::now() + Duration::from_secs(5 * n as u64));
                        }
                        log.push(("warn", format!("{base}: {m}. Will retry")));
                    }
                }
                Err(e @ (UnpackError::NotArchive | UnpackError::Unsupported(_))) => {
                    all(&mut jobs, State::Queued, None);
                    for j in jobs.iter_mut() {
                        j.rec.extract = false;
                        j.rec.note = Some(match &e {
                            UnpackError::NotArchive => "Not an archive, saved as it is".into(),
                            e => format!("{e}. Saved as it is"),
                        });
                        j.progress.done.store(0, Ordering::Relaxed);
                    }
                    log.push(("warn", format!("{base}: {e}. Saving it as it is")));
                }
                // Its link was added in the meantime.
                Err(UnpackError::MissingVolume(_)) if members > run.ids.len() => all(&mut jobs, State::Queued, None),
                Err(e) => {
                    let m = e.to_string();
                    all(&mut jobs, State::Failed, Some(m.clone()));
                    let locked = matches!(e, UnpackError::NeedPassword | UnpackError::WrongPassword);
                    for j in jobs.iter_mut() {
                        j.rec.needs_password = locked;
                        if locked {
                            j.rec.password = None;
                        }
                    }
                    log.push((if locked { "warn" } else { "error" }, format!("{base}: {m}")));
                }
            }
        }
        self.drop_removed();
        for (l, m) in log {
            self.log(l, m);
        }
        if let Some(m) = disk_full {
            self.stop_for_disk(m);
        }
        self.wake.notify_one();
    }

    /// Moves the whole volumes of an extracted archive out of their working
    /// folder. The file each job's volume became.
    fn keep_parts(&self, key: &Key, stage: &Path) -> std::collections::HashMap<u64, String> {
        let parts: Vec<(u64, String, PathBuf)> = {
            let g = self.inner.lock().unwrap();
            let Some(run) = g.sets.iter().find(|s| s.key == *key) else { return Default::default() };
            let jobs = g.jobs.iter().filter(|j| run.ids.contains(&j.rec.id));
            jobs.map(|j| (j.rec.id, j.rec.name.clone(), j.rec.unpack_dir())).collect()
        };
        let mut kept = std::collections::HashMap::new();
        for (id, name, dir) in parts {
            let mut to = dir.join(&name);
            if to.symlink_metadata().is_ok() {
                to = download::aside_path(&to);
            }
            match std::fs::rename(stage.join(&name), &to) {
                Ok(()) => {
                    kept.insert(id, to.file_name().unwrap_or_default().to_string_lossy().into_owned());
                }
                Err(e) => self.log("warn", format!("{name} couldn't be kept: {e}")),
            }
        }
        kept
    }

    /// The user's answer about the parts of an extracted archive. How many
    /// couldn't be deleted.
    pub fn settle_parts(&self, ids: &[u64], delete: bool) -> usize {
        let parts: Vec<(u64, PathBuf)> = {
            let mut g = self.inner.lock().unwrap();
            g.dirty = true;
            let jobs = g.jobs.iter_mut().filter(|j| ids.contains(&j.rec.id));
            jobs.filter_map(|j| {
                j.rec.ask_delete = false;
                Some((j.rec.id, j.rec.unpack_dir().join(j.rec.kept.as_ref()?)))
            })
            .collect()
        };
        if !delete {
            return 0;
        }
        let mut failed = 0;
        for (id, path) in parts {
            match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    failed += 1;
                    self.log("warn", format!("{} couldn't be deleted: {e}", path.display()));
                }
                _ => {
                    self.with_job(id, |j| j.rec.kept = None);
                }
            }
        }
        failed
    }

    /// Tries a locked archive again with this password. It is kept in memory
    /// until the archive is extracted, and never saved.
    pub fn set_password(&self, ids: &[u64], password: &str) {
        let ids = self.inner.lock().unwrap().whole_sets(ids, false);
        {
            let mut g = self.inner.lock().unwrap();
            for j in g.jobs.iter_mut().filter(|j| ids.contains(&j.rec.id) && j.streams()) {
                j.rec.password = Some(password.to_string()).filter(|p| !p.is_empty());
            }
        }
        self.resume(&ids);
    }
}

/// Windows may hold a file for a moment after it is closed.
async fn remove_dir(dir: &Path) {
    for wait in [0, 100, 400, 1000] {
        tokio::time::sleep(Duration::from_millis(wait)).await;
        match std::fs::remove_dir_all(dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {}
            _ => return,
        }
    }
}
