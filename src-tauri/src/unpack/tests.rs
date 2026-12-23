//! Real archives, served over HTTP and extracted while they arrive.

use super::*;
use crate::download::{Progress, RateLimiter};
use crate::feed::{FeedConfig, Link, Linker, Phase, VolSpec, CHUNK};
use crate::testnet::{Opts, Server};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use tempfile::TempDir;

type Files = BTreeMap<String, Vec<u8>>;
const MB: usize = 1 << 20;

// ── content ─────────────────────────────────────────────────────────────────

pub fn noise(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Mostly noise with some text, so the packed size stays near the real one.
fn big_tree(mb: usize) -> Files {
    let mut f = Files::new();
    let each = mb * MB / 5;
    for i in 0..5 {
        f.insert(format!("game/data{i}.pak"), noise(each + i * 777, i as u64 + 1));
    }
    f.insert("game/read me.txt".into(), b"hello there\n".repeat(5000));
    f.insert("game/empty.txt".into(), vec![]);
    f.insert("game/naïve/日本語.txt".into(), b"unicode\n".to_vec());
    for i in 0..40 {
        f.insert(format!("game/many/{i:02}.txt"), format!("file {i}\n").into_bytes());
    }
    f
}

fn small() -> Files {
    let mut f = Files::new();
    f.insert("game/d.pak".into(), noise(6_000, 9));
    f.insert("game/config/settings.ini".into(), b"volume=7\n".repeat(2_000));
    f.insert("game/empty.txt".into(), vec![]);
    f.insert("game/naïve résumé/日本語.txt".into(), "unicode names survive\n".into());
    for i in 0..10 {
        f.insert(format!("game/many/file{i:02}.txt"), format!("file number {i}\n").into());
    }
    f
}

fn sample() -> Files {
    let mut f = small();
    for (i, (n, len)) in [("a.pak", 30_000), ("b.pak", 20_000), ("c.pak", 36_000), ("e.pak", 6_000)].into_iter().enumerate() {
        f.insert(format!("game/{n}"), noise(len, i as u64 + 1));
    }
    f
}

fn lcg(len: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    (0..len)
        .map(|_| {
            x = (x * 1_103_515_245 + 12_345) & 0x7FFF_FFFF;
            (x >> 16) as u8
        })
        .collect()
}

fn text(len: usize, seed: u64) -> Vec<u8> {
    let words: Vec<String> =
        (0..32).map(|i| lcg(2 + i % 5, 1000 + i as u64).iter().map(|b| format!("{b:02x}")).collect()).collect();
    let (mut x, mut out, mut line) = (seed, Vec::new(), 0);
    while out.len() < len {
        let mut picked = Vec::new();
        for _ in 0..3 {
            x = (x * 1_103_515_245 + 12_345) & 0x7FFF_FFFF;
            picked.push(words[(x >> 16) as usize % 32].as_str());
        }
        out.extend(format!("{line:06} {} loads the level and its textures\n", picked.join(" ")).bytes());
        line += 1;
    }
    out.truncate(len);
    out
}

// ── archives ────────────────────────────────────────────────────────────────

fn tar_of(files: &Files) -> Vec<u8> {
    let mut b = ::tar::Builder::new(Vec::new());
    for (n, d) in files {
        let mut h = ::tar::Header::new_gnu();
        h.set_size(d.len() as u64);
        h.set_mode(0o644);
        h.set_mtime(1_700_000_000);
        b.append_data(&mut h, n, &d[..]).unwrap();
    }
    b.into_inner().unwrap()
}

fn gz(d: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    e.write_all(d).unwrap();
    e.finish().unwrap()
}

fn xz(d: &[u8]) -> Vec<u8> {
    let mut e = lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(0)).unwrap();
    e.write_all(d).unwrap();
    e.finish().unwrap()
}

fn bz(d: &[u8]) -> Vec<u8> {
    let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
    e.write_all(d).unwrap();
    e.finish().unwrap()
}

fn zip_of(files: &Files, password: Option<&str>) -> Vec<u8> {
    use ::zip::write::SimpleFileOptions;
    let mut z = ::zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (n, d) in files {
        let mut o = SimpleFileOptions::default()
            .compression_method(if n.ends_with(".pak") { ::zip::CompressionMethod::Stored } else { ::zip::CompressionMethod::Deflated });
        if let Some(p) = password {
            o = o.with_aes_encryption(::zip::AesMode::Aes256, p);
        }
        z.start_file(n.as_str(), o).unwrap();
        z.write_all(d).unwrap();
    }
    z.finish().unwrap().into_inner()
}

fn sevenz_of(files: &Files, solid: bool, password: Option<&str>) -> Vec<u8> {
    use sevenz_rust2::{encoder_options::{AesEncoderOptions, Lzma2Options}, ArchiveEntry, ArchiveWriter, SourceReader};
    let mut w = ArchiveWriter::new(std::io::Cursor::new(Vec::new())).unwrap();
    let mut methods = vec![];
    if let Some(p) = password {
        methods.push(AesEncoderOptions::new(p.into()).into());
    }
    methods.push(Lzma2Options::from_level(0).into());
    w.set_content_methods(methods);
    if solid {
        let (mut es, mut rs) = (vec![], vec![]);
        for (n, d) in files.iter().filter(|(_, d)| !d.is_empty()) {
            es.push(ArchiveEntry::new_file(n));
            rs.push(SourceReader::new(&d[..]));
        }
        w.push_archive_entries(es, rs).unwrap();
        for (n, _) in files.iter().filter(|(_, d)| d.is_empty()) {
            w.push_archive_entry::<&[u8]>(ArchiveEntry::new_file(n), None).unwrap();
        }
    } else {
        for (n, d) in files {
            w.push_archive_entry(ArchiveEntry::new_file(n), (!d.is_empty()).then_some(&d[..])).unwrap();
        }
    }
    w.finish().unwrap().into_inner()
}

/// RAR 5 volumes with stored files, `vol` bytes of data in each.
fn rar_stored(files: &Files, vol: usize) -> Vec<Vec<u8>> {
    fn vint(mut n: u64, out: &mut Vec<u8>) {
        while n >= 0x80 {
            out.push(n as u8 | 0x80);
            n >>= 7;
        }
        out.push(n as u8);
    }
    fn header(kind: u64, flags: u64, data: Option<u64>, body: &[u8]) -> Vec<u8> {
        let mut h = Vec::new();
        vint(kind, &mut h);
        vint(flags, &mut h);
        if let Some(d) = data {
            vint(d, &mut h);
        }
        h.extend(body);
        let mut sized = Vec::new();
        vint(h.len() as u64, &mut sized);
        sized.extend(h);
        let mut out = crc32(&sized).to_le_bytes().to_vec();
        out.extend(sized);
        out
    }
    fn crc32(d: &[u8]) -> u32 {
        let mut c = flate2::Crc::new();
        c.update(d);
        c.sum()
    }
    let start = |n: u64| {
        let mut v = b"Rar!\x1a\x07\x01\x00".to_vec();
        let mut b = Vec::new();
        // Volume, and from the second on its number.
        vint(if n == 0 { 1 } else { 3 }, &mut b);
        if n > 0 {
            vint(n, &mut b);
        }
        v.extend(header(1, 0, None, &b));
        v
    };
    let end = |more: bool| header(5, 0, None, &[more as u8]);
    let (mut vols, mut cur, mut room) = (vec![], start(0), vol);
    for (name, d) in files {
        let (mut at, mut first) = (0, true);
        loop {
            if room == 0 {
                cur.extend(end(true));
                vols.push(std::mem::take(&mut cur));
                cur = start(vols.len() as u64);
                room = vol;
            }
            let n = (d.len() - at).min(room);
            let last = at + n == d.len();
            let mut b = Vec::new();
            vint(4, &mut b); // CRC32 present
            vint(d.len() as u64, &mut b);
            vint(0x20, &mut b);
            // Of the packed part, or of the whole file in its last part.
            b.extend(crc32(if last { d } else { &d[at..at + n] }).to_le_bytes());
            vint(0, &mut b); // stored
            vint(0, &mut b); // Windows
            vint(name.len() as u64, &mut b);
            b.extend(name.as_bytes());
            let flags = 2 | if first { 0 } else { 8 } | if last { 0 } else { 0x10 };
            cur.extend(header(2, flags, Some(n as u64), &b));
            cur.extend(&d[at..at + n]);
            at += n;
            room -= n;
            first = false;
            if last {
                break;
            }
        }
    }
    cur.extend(end(false));
    vols.push(cur);
    vols
}

fn fixture(dir: &str) -> Vec<(String, Vec<u8>)> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(dir);
    let mut v: Vec<(String, Vec<u8>)> = std::fs::read_dir(p)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap())
        })
        .collect();
    v.sort_by_key(|(n, _)| set_of(n).unwrap().part);
    v
}

// ── running ─────────────────────────────────────────────────────────────────

struct Run {
    tmp: TempDir,
    server: Server,
    names: Vec<String>,
    password: Option<String>,
    window: u64,
    connections: usize,
    keep: bool,
    feed: Option<Arc<Feed>>,
}

struct Done {
    result: Result<Report>,
    peak: u64,
}

impl Run {
    fn new(vols: Vec<(String, Vec<u8>)>, opts: Opts) -> Self {
        Self {
            tmp: TempDir::new().unwrap(),
            names: vols.iter().map(|v| v.0.clone()).collect(),
            server: Server::start(vols, opts),
            password: None,
            window: 16 << 20,
            connections: 4,
            keep: false,
            feed: None,
        }
    }
    fn one(name: &str, data: Vec<u8>, opts: Opts) -> Self {
        Self::new(vec![(name.into(), data)], opts)
    }
    fn pw(mut self, p: &str) -> Self {
        self.password = Some(p.into());
        self
    }
    fn out(&self) -> PathBuf {
        self.tmp.path().join("out")
    }
    fn stage(&self) -> PathBuf {
        self.tmp.path().join("stage")
    }

    /// Starts it, as the engine does. `during` runs beside it.
    fn go_with(&mut self, during: impl FnOnce(Arc<Feed>, Arc<Stats>) + Send + 'static) -> Done {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().unwrap();
        let (base, names) = (self.server.url(), self.names.clone());
        let linker: Linker = Arc::new(move |v, _| {
            let url = format!("{base}/{}", names[v]);
            Box::pin(async move { Ok(Link { url, cookies: None }) })
        });
        let client = reqwest::Client::builder().http1_only().no_proxy().build().unwrap();
        let feed = Feed::new(FeedConfig {
            dir: self.stage(),
            vols: self.names.iter().map(|n| VolSpec { name: n.clone(), progress: Arc::new(Progress::default()) }).collect(),
            clients: vec![client],
            limiter: Arc::new(RateLimiter::new()),
            linker,
            connections: self.connections,
            files: 3,
            window_bytes: self.window,
            keep: self.keep,
        })
        .unwrap();
        self.feed = Some(feed.clone());
        let run = rt.spawn(feed.clone().run());
        let stats = Arc::new(Stats::default());
        let side = {
            let (f, s) = (feed.clone(), stats.clone());
            std::thread::spawn(move || during(f, s))
        };
        let result = super::run(Request {
            feed: feed.clone(),
            style: set_of(&self.names[0]).unwrap().style,
            names: self.names.clone(),
            out: self.out(),
            stage: self.stage(),
            password: self.password.clone(),
            stats,
        });
        if self.keep && result.is_ok() {
            feed.complete().unwrap();
        }
        feed.close();
        rt.block_on(run).unwrap();
        side.join().unwrap();
        Done { result, peak: feed.held().1 }
    }
    fn go(&mut self) -> Done {
        self.go_with(|_, _| {})
    }

    fn check(&self, want: &Files) {
        let mut got = Files::new();
        fn walk(root: &Path, dir: &Path, got: &mut Files) {
            for e in std::fs::read_dir(dir).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    walk(root, &p, got);
                } else {
                    let rel = p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/");
                    got.insert(rel, std::fs::read(&p).unwrap());
                }
            }
        }
        walk(&self.out(), &self.out(), &mut got);
        assert_eq!(got.keys().collect::<Vec<_>>(), want.keys().collect::<Vec<_>>());
        for (n, d) in want {
            assert!(got[n] == *d, "{n} differs");
        }
    }
}

/// Extracts and compares; returns the most archive bytes ever on disk.
fn proves(mut r: Run, want: &Files) -> u64 {
    let d = r.go();
    let rep = d.result.unwrap();
    assert_eq!(rep.warnings, Vec::<String>::new());
    r.check(want);
    d.peak
}

fn cut(name: &str, data: Vec<u8>, size: usize) -> Vec<(String, Vec<u8>)> {
    data.chunks(size).enumerate().map(|(i, c)| (format!("{name}.{:03}", i + 1), c.to_vec())).collect()
}

/// The window, and what the connections may have claimed on top of it.
const PEAK: u64 = (16 + 12) << 20;
/// The same for volumes of this size: three arrive at once, and one more waits.
fn peak_of(volume: usize) -> u64 {
    PEAK.max((4 * (volume as u64).div_ceil(CHUNK) + 12) * CHUNK)
}

// ── formats, with the archive larger than the window ────────────────────────

#[test]
fn tar_kinds_hold_only_a_window() {
    let f = big_tree(60);
    let t = tar_of(&f);
    std::thread::scope(|s| {
        for (n, d) in [("a.tar", t.clone()), ("a.tar.gz", gz(&t)), ("a.tar.zst", zstd::encode_all(&t[..], 1).unwrap())] {
            let f = &f;
            s.spawn(move || {
                let peak = proves(Run::one(n, d, Opts::default()), f);
                assert!(peak <= PEAK, "{n}: {peak}");
            });
        }
    });
    let f = big_tree(8);
    let t = tar_of(&f);
    std::thread::scope(|s| {
        let (f, t) = (&f, &t);
        s.spawn(move || proves(Run::one("a.tar.xz", xz(t), Opts::default()), f));
        s.spawn(move || proves(Run::one("a.tar.bz2", bz(t), Opts::default()), f));
    });
}

#[test]
fn zip_holds_only_a_window() {
    let f = big_tree(80);
    let z = zip_of(&f, None);
    let peak = proves(Run::one("a.zip", z.clone(), Opts::default()), &f);
    assert!(peak <= PEAK, "{peak}");
    // Cut in pieces, the index is in the last one.
    let peak = proves(Run::new(cut("a.zip", z, 9 * MB + 5), Opts::default()), &f);
    assert!(peak <= peak_of(9 * MB + 5), "{peak}");
}

#[test]
fn sevenz_holds_only_a_window() {
    let f = big_tree(50);
    std::thread::scope(|s| {
        for solid in [false, true] {
            let f = &f;
            s.spawn(move || {
                let z = sevenz_of(f, solid, None);
                let peak = proves(Run::one("a.7z", z.clone(), Opts::default()), f);
                assert!(peak <= PEAK, "solid {solid}: {peak}");
                let peak = proves(Run::new(cut("a.7z", z, 7 * MB + 1), Opts::default()), f);
                assert!(peak <= peak_of(7 * MB + 1), "solid {solid}, cut: {peak}");
            });
        }
    });
}

#[test]
fn rar_volumes_hold_only_a_window() {
    let f = big_tree(80);
    let vols = |n| -> Vec<(String, Vec<u8>)> {
        rar_stored(&f, n).into_iter().enumerate().map(|(i, d)| (format!("Game.part{:02}.rar", i + 1), d)).collect()
    };
    let set = vols(9 * MB + 3);
    assert!(set.len() > 7);
    let peak = proves(Run::new(set, Opts::default()), &f);
    assert!(peak <= peak_of(9 * MB + 3), "{peak}");
    let one = vec![("Game.rar".to_string(), rar_stored(&f, usize::MAX).remove(0))];
    let peak = proves(Run::new(one, Opts::default()), &f);
    assert!(peak <= PEAK, "{peak}");
}

#[test]
fn archives_made_by_rar() {
    for (set, want, pw) in [
        ("rar5", sample(), None),
        ("rar4", sample(), None),
        ("rar4-solid", small(), None),
        ("rar5-extras", small(), None),
        ("rar5-hp-set", small(), Some("secret")),
        ("rar5-pw-missing", Files::new(), None),
        ("rar4-pw", small(), Some("secret")),
    ] {
        if want.is_empty() {
            continue;
        }
        let mut r = Run::new(fixture(&format!("rar/{set}")), Opts::default());
        r.password = pw.map(Into::into);
        proves(r, &want);
    }
    // Solid sets: UnRAR checks every file against its checksum.
    let mut seen = vec![];
    for (set, pw) in [("rar5-solid-one", None), ("rar5-solid-set", None), ("rar5-solid-pw", Some("secret"))] {
        let mut r = Run::new(fixture(&format!("rar/{set}")), Opts::default());
        r.password = pw.map(Into::into);
        let rep = r.go().result.unwrap();
        assert!(rep.files > 10 && rep.bytes > 600_000, "{set}: {rep:?}");
        seen.push((rep.files, rep.bytes));
    }
    assert!(seen.iter().all(|s| *s == seen[0]));
}

#[test]
fn rar_links() {
    let mut r = Run::new(fixture("rar/rar5-hardlink"), Opts::default());
    r.go().result.unwrap();
    r.check(&Files::from([("game/hard.txt".into(), b"hello\n".to_vec()), ("game/a.txt".into(), b"hello\n".to_vec())]));
    let mut r = Run::new(fixture("rar/rar4-links"), Opts::default());
    let rep = r.go().result.unwrap();
    assert!(rep.warnings.iter().any(|w| w.contains("symbolic link")), "{rep:?}");
}

#[test]
fn every_codec() {
    let want: Files = [
        ("game/text.txt", (0..400).map(|i| format!("line {i}: the quick brown fox jumps over the lazy dog\n")).collect::<String>().into_bytes()),
        ("game/noise.bin", lcg(3000, 12345)),
        ("game/tool.exe", b"MZ".iter().copied().chain((0..20).flat_map(|_| 0..=255u8)).collect()),
    ]
    .into_iter()
    .map(|(n, d)| (n.to_string(), d))
    .collect();
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codecs");
    let mut n = 0;
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let name = e.file_name().to_string_lossy().into_owned();
        println!("{name}");
        proves(Run::one(&name, std::fs::read(e.path()).unwrap(), Opts::default()), &want);
        n += 1;
    }
    assert!(n >= 13);
}

#[test]
fn archives_made_by_7zip() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vendor/hatchzip/crates/core/src/archive/fixtures/7z");
    let get = |n: &str| std::fs::read(dir.join(n)).unwrap();
    let tiny: Files = [
        ("game/text.txt".to_string(), text(20_000, 8)),
        ("game/tool.exe".to_string(), b"MZ".iter().copied().chain((0..20).flat_map(|_| 0..=255u8)).collect()),
    ]
    .into();
    for n in ["bcj2.7z", "lzma.7z", "ppmd.7z", "filter.7z"] {
        proves(Run::one(n, get(n), Opts::default()), &tiny);
    }
    proves(Run::one("e.7z", get("encrypted.7z"), Opts::default()).pw("fixture"), &tiny);
    let large: Files = [
        ("game/data/a.txt".to_string(), text(600_000, 1)),
        ("game/data/b.txt".to_string(), text(900_000, 2)),
        ("game/data/noise.bin".to_string(), lcg(40_000, 3)),
        ("game/data/c.txt".to_string(), text(700_000, 4)),
        ("game/readme.txt".to_string(), b"7z restart point fixture\n".to_vec()),
    ]
    .into();
    proves(Run::one("r.7z", get("resets.7z"), Opts::default()), &large);
}

#[test]
fn single_compressed_file() {
    let d = noise(3 * MB, 5);
    let mut r = Run::one("dump.sql.gz", gz(&d), Opts::default());
    r.go().result.unwrap();
    r.check(&Files::from([("dump.sql".into(), d)]));
}

// ── servers ─────────────────────────────────────────────────────────────────

#[test]
fn a_server_without_ranges() {
    let f = big_tree(40);
    let o = || Opts { ranges: false, ..Default::default() };
    let t = tar_of(&f);
    let peak = proves(Run::one("a.tar.gz", gz(&t), o()), &f);
    assert!(peak <= PEAK, "{peak}");
    // Nor a size.
    proves(Run::one("a.tar.gz", gz(&t), Opts { ranges: false, length: false, ..Default::default() }), &f);
    // The index comes last, so it is held whole, and still extracted.
    proves(Run::one("a.zip", zip_of(&f, None), o()), &f);
    proves(Run::one("a.7z", sevenz_of(&f, true, None), Opts { ranges: false, length: false, ..Default::default() }), &f);
    let vols = rar_stored(&f, 15 * MB).into_iter().enumerate().map(|(i, d)| (format!("g.part{}.rar", i + 1), d)).collect();
    proves(Run::new(vols, o()), &f);
}

#[test]
fn dropped_connections_and_busy_answers() {
    let f = big_tree(40);
    let o = || Opts { drop_after: Some(3 * MB + 123), busy_every: Some(9), ..Default::default() };
    std::thread::scope(|s| {
        let f = &f;
        s.spawn(move || proves(Run::one("a.zip", zip_of(f, None), o()), f));
        s.spawn(move || proves(Run::one("a.tar", tar_of(f), o()), f));
        s.spawn(move || {
            let vols = rar_stored(f, 9 * MB).into_iter().enumerate().map(|(i, d)| (format!("g.part{}.rar", i + 1), d)).collect();
            proves(Run::new(vols, o()), f)
        });
    });
}

#[test]
fn a_dead_link_ends_it() {
    let mut r = Run::one("a.zip", vec![0; 100], Opts { status: Some(404), ..Default::default() });
    let t = Instant::now();
    let e = r.go().result.unwrap_err();
    assert!(matches!(e, UnpackError::Stopped(Stop::Dead(_))), "{e:?}");
    assert!(t.elapsed() < Duration::from_secs(20));
}

// ── what can be wrong with an archive ───────────────────────────────────────

#[test]
fn passwords() {
    let f = small();
    let make: Vec<(&str, Vec<(String, Vec<u8>)>, &str)> = vec![
        ("zip", vec![("a.zip".into(), zip_of(&f, Some("pw")))], "pw"),
        ("7z", vec![("a.7z".into(), sevenz_of(&f, true, Some("pw")))], "pw"),
        ("rar5", fixture("rar/rar5-hp-set"), "secret"),
        ("rar4", fixture("rar/rar4-pw"), "secret"),
        ("rar5 solid", fixture("rar/rar5-solid-pw"), "secret"),
    ];
    for (n, vols, right) in make {
        let e = Run::new(vols.clone(), Opts::default()).go().result.unwrap_err();
        assert!(matches!(e, UnpackError::NeedPassword), "{n}: {e:?}");
        let mut r = Run::new(vols, Opts::default()).pw("wrong");
        let e = r.go().result.unwrap_err();
        assert!(matches!(e, UnpackError::WrongPassword), "{n}: {e:?}");
        // Then the right one, over what is there.
        r.password = Some(right.into());
        r.go().result.unwrap_or_else(|e| panic!("{n}: {e:?}"));
    }
}

#[test]
fn damage_is_noticed() {
    let f = big_tree(5);
    let hurt = |mut d: Vec<u8>| {
        let at = d.len() / 2;
        d[at..at + 40].iter_mut().for_each(|b| *b ^= 0x55);
        d
    };
    let t = tar_of(&f);
    for (n, d) in [
        ("a.zip", hurt(zip_of(&f, None))),
        ("a.7z", hurt(sevenz_of(&f, true, None))),
        ("a.tar.gz", hurt(gz(&t))),
        ("a.rar", hurt(rar_stored(&f, usize::MAX).remove(0))),
        ("b.zip", zip_of(&f, None)[..3 * MB].to_vec()),
        ("b.tar.gz", gz(&t)[..3 * MB].to_vec()),
    ] {
        let mut r = Run::one(n, d, Opts::default());
        let e = r.go().result.unwrap_err();
        assert!(matches!(e, UnpackError::Damaged(_)), "{n}: {e:?}");
        // Nothing half-written is left under a real name.
        for (name, want) in &f {
            if let Ok(got) = std::fs::read(r.out().join(name)) {
                assert!(got == *want, "{n}: {name}");
            }
        }
    }
    let mut r = Run::one("page.zip", b"plain text, no archive".to_vec(), Opts::default());
    assert!(matches!(r.go().result.unwrap_err(), UnpackError::NotArchive));
}

#[test]
fn a_missing_volume_has_a_name() {
    let mut v = fixture("rar/rar5");
    v.remove(3);
    let e = Run::new(v, Opts::default()).go().result.unwrap_err();
    assert!(matches!(&e, UnpackError::MissingVolume(m) if m == "set.part4.rar"), "{e:?}");
    let mut v = fixture("rar/rar5");
    v.remove(0);
    let e = Run::new(v, Opts::default()).go().result.unwrap_err();
    assert!(matches!(e, UnpackError::MissingVolume(_)), "{e:?}");
}

#[test]
fn hostile_names_stay_inside() {
    let evil: Files = [("../up.txt", "a"), ("ok/../../up2.txt", "b"), ("C:/abs.txt", "c"), ("fine.txt", "d"), ("CON.txt", "e")]
        .into_iter()
        .map(|(n, d)| (n.to_string(), d.as_bytes().to_vec()))
        .collect();
    let rar = rar_stored(&evil, usize::MAX).remove(0);
    for (n, d) in [("a.zip", zip_of(&evil, None)), ("a.7z", sevenz_of(&evil, false, None)), ("a.rar", rar)] {
        let mut r = Run::one(n, d, Opts::default());
        let rep = r.go().result.unwrap();
        assert!(!rep.warnings.is_empty(), "{n}");
        assert_eq!(std::fs::read(r.out().join("fine.txt")).unwrap(), b"d");
        let beside: Vec<_> = std::fs::read_dir(r.tmp.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(beside.len(), 2, "{n}: {beside:?}");
        assert!(!Path::new("C:/abs.txt").exists());
    }
}

#[test]
fn a_file_of_the_users_is_kept() {
    let f = small();
    let mut r = Run::one("a.zip", zip_of(&f, None), Opts::default());
    std::fs::create_dir_all(r.out().join("game")).unwrap();
    std::fs::write(r.out().join("game/d.pak"), b"mine").unwrap();
    let rep = r.go().result.unwrap();
    assert_eq!(rep.warnings.len(), 1, "{rep:?}");
    let kept = std::fs::read_dir(r.out().join("game")).unwrap().any(|e| std::fs::read(e.unwrap().path()).is_ok_and(|b| b == b"mine"));
    assert!(kept);
    assert_eq!(std::fs::read(r.out().join("game/d.pak")).unwrap(), f["game/d.pak"]);
}

// ── stopping and starting ───────────────────────────────────────────────────

#[test]
fn restart_goes_on_where_it_was() {
    let f = big_tree(60);
    let rar = |f: &Files| -> Vec<(String, Vec<u8>)> {
        rar_stored(f, 9 * MB).into_iter().enumerate().map(|(i, d)| (format!("g.part{}.rar", i + 1), d)).collect()
    };
    let sets = vec![
        vec![("a.zip".to_string(), zip_of(&f, None))],
        vec![("a.7z".to_string(), sevenz_of(&f, false, None))],
        rar(&f),
        vec![("a.tar.gz".to_string(), gz(&tar_of(&f)))],
    ];
    std::thread::scope(|s| {
        for vols in sets {
            let f = &f;
            s.spawn(move || {
                let name = vols[0].0.clone();
                let whole: usize = vols.iter().map(|v| v.1.len()).sum();
                let mut r = Run::new(vols, Opts { rate: Some(6 * MB), ..Default::default() });
                let d = r.go_with(|feed, stats| {
                    while stats.bytes.load(Ordering::Relaxed) < 30 << 20 && feed.stopped().is_none() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    feed.close();
                });
                assert!(matches!(d.result, Err(UnpackError::Stopped(Stop::Cancelled))), "{name}: {:?}", d.result.map(|_| ()));
                let before = r.server.sent();
                r.go().result.unwrap();
                r.check(f);
                let again = r.server.sent() - before;
                println!("{name}: {whole} in all, {before} before the stop, {again} after");
                if !name.contains(".tar") {
                    // What was finished isn't fetched again.
                    assert!(before + again < whole as u64 + (24 << 20), "{name}: {before} + {again} of {whole}");
                }
            });
        }
    });
}

/// UnRAR takes a header it can't read for the end of the archive. Stopped
/// there, the archive isn't finished.
#[test]
fn a_stop_between_two_files_is_not_the_end() {
    let f: Files = (0..2500).map(|i| (format!("d/{i:04}.txt"), format!("file {i}").into_bytes())).collect();
    let rar = rar_stored(&f, usize::MAX).remove(0);
    for round in 1..=8 {
        let mut r = Run::one("a.rar", rar.clone(), Opts::default());
        let d = r.go_with(move |feed, stats| {
            while stats.files.load(Ordering::Relaxed) < round * 60 && feed.stopped().is_none() {
                std::hint::spin_loop();
            }
            feed.close();
        });
        assert!(matches!(d.result, Err(UnpackError::Stopped(Stop::Cancelled))), "round {round}: {:?}", d.result);
        if round == 1 {
            r.go().result.unwrap();
            r.check(&f);
        }
    }
}

/// After a crash, or a stop at a bad moment, pieces noted as being on the disk
/// may be gone again. They are fetched once more, not extracted as zeros.
#[test]
fn restart_checks_what_is_on_the_disk() {
    use std::io::{Seek, SeekFrom, Write};
    let f = big_tree(40);
    let rar: Vec<_> = rar_stored(&f, 9 * MB).into_iter().enumerate().map(|(i, d)| (format!("g.part{}.rar", i + 1), d)).collect();
    let sets = vec![vec![("a.zip".to_string(), zip_of(&f, None))], vec![("a.7z".to_string(), sevenz_of(&f, false, None))], rar];
    std::thread::scope(|s| {
        for vols in sets {
            let f = &f;
            s.spawn(move || {
                let name = vols[0].0.clone();
                let mut r = Run::new(vols, Opts { rate: Some(6 * MB), ..Default::default() });
                r.go_with(|feed, stats| {
                    while stats.bytes.load(Ordering::Relaxed) < 15 << 20 && feed.stopped().is_none() {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    feed.close();
                });
                let noted: serde_json::Value = serde_json::from_slice(&std::fs::read(r.stage().join("feed.json")).unwrap()).unwrap();
                let mut emptied = 0;
                for (vol, v) in noted.as_object().unwrap() {
                    // A used volume may have been deleted since.
                    let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(r.stage().join(vol)) else { continue };
                    for h in v["have"].as_array().unwrap() {
                        for c in h[0].as_u64().unwrap()..h[1].as_u64().unwrap() {
                            let at = c * MB as u64;
                            file.seek(SeekFrom::Start(at)).unwrap();
                            file.write_all(&vec![0; (v["total"].as_u64().unwrap() - at).min(MB as u64) as usize]).unwrap();
                            emptied += 1;
                        }
                    }
                }
                assert!(emptied > 0, "{name}");
                r.go().result.unwrap_or_else(|e| panic!("{name}: {e:?}"));
                r.check(f);
            });
        }
    });
}

/// Used volumes leave the disk while the rest still arrive, and the next ones
/// are opened before there is room to download them.
#[test]
fn used_volumes_are_deleted_and_the_next_made_ready() {
    let f = big_tree(60);
    let vols: Vec<_> = rar_stored(&f, 6 * MB).into_iter().enumerate().map(|(i, d)| (format!("g.part{:02}.rar", i + 1), d)).collect();
    let n = vols.len();
    let mut r = Run::new(vols, Opts { rate: Some(4 * MB), ..Default::default() });
    let stage = r.stage();
    let (tx, rx) = std::sync::mpsc::channel();
    let d = r.go_with(move |feed, _| {
        let (mut fewest, mut most_on_disk, mut ready) = (usize::MAX, 0u64, 0);
        while feed.stopped().is_none() {
            let phases: Vec<Phase> = (0..n).map(|v| feed.phase(v)).collect();
            let used = phases.iter().filter(|p| **p == Phase::Used).count();
            // The one just finished may still be open.
            if used > 1 && used < n {
                let left = (0..n).filter(|v| phases[*v] == Phase::Used && feed.path(*v).exists()).count();
                fewest = fewest.min(left);
                assert!(left <= 2, "{left} of {used} used volumes are still there");
            }
            let disk: u64 = std::fs::read_dir(&stage).into_iter().flatten().flatten().map(|e| on_disk(&e.path())).sum();
            most_on_disk = most_on_disk.max(disk);
            ready = ready.max(phases.iter().filter(|p| **p == Phase::Ready).count());
            std::thread::sleep(Duration::from_millis(20));
        }
        tx.send((fewest, most_on_disk, ready)).unwrap();
    });
    d.result.unwrap();
    r.check(&f);
    let (fewest, most, ready) = rx.recv().unwrap();
    println!("{n} volumes; {fewest} used ones left at best; at most {} MB on disk; {ready} ready at once", most >> 20);
    assert!(fewest <= 1);
    assert!((8 << 20..40 << 20).contains(&most), "{most}");
    assert!(ready >= 2, "{ready}");
}

/// Parts larger than the buffer: as many download at once as were asked for,
/// not just the one being extracted.
#[test]
fn large_volumes_download_side_by_side() {
    let f = big_tree(140);
    let vols: Vec<_> = rar_stored(&f, 20 * MB).into_iter().enumerate().map(|(i, d)| (format!("g.part{}.rar", i + 1), d)).collect();
    let n = vols.len();
    let mut r = Run::new(vols, Opts { rate: Some(3 * MB / 2), ..Default::default() });
    let (tx, rx) = std::sync::mpsc::channel();
    let d = r.go_with(move |feed, _| {
        let mut seen = Vec::new();
        while feed.stopped().is_none() {
            let p: Vec<Phase> = (0..n).map(|v| feed.phase(v)).collect();
            // While there are enough left to fill every place.
            if p.iter().filter(|p| matches!(p, Phase::Waiting | Phase::Opening | Phase::Ready)).count() > 0 {
                seen.push(p.iter().filter(|p| **p == Phase::Downloading).count());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        tx.send(seen).unwrap();
    });
    d.result.unwrap();
    r.check(&f);
    let seen = rx.recv().unwrap();
    let full = seen.iter().filter(|k| **k >= 3).count();
    println!("{n} volumes; three or more at once in {full} of {} looks; peak {} MB", seen.len(), d.peak >> 20);
    assert!(full * 10 > seen.len() * 7, "{seen:?}");
    // Still not the whole archive: about as many volumes as download at once.
    assert!(d.peak < 100 << 20, "{}", d.peak);
}

/// What a file takes on the disk, holes left out.
fn on_disk(p: &Path) -> u64 {
    // Windows gives a file its space when the data is written out.
    let _ = std::fs::OpenOptions::new().write(true).open(p).and_then(|f| f.sync_all());
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let w: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
        let mut high = 0;
        // SAFETY: a terminated path and a place for the upper half.
        let low = unsafe { windows_sys::Win32::Storage::FileSystem::GetCompressedFileSizeW(w.as_ptr(), &mut high) };
        if low == u32::MAX { 0 } else { (high as u64) << 32 | low as u64 }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(p).map_or(0, |m| m.blocks() * 512)
    }
}

/// Kept volumes are the very files the server has.
#[test]
fn kept_volumes_are_whole() {
    let f = big_tree(20);
    let rar: Vec<_> = rar_stored(&f, 6 * MB).into_iter().enumerate().map(|(i, d)| (format!("g.part{}.rar", i + 1), d)).collect();
    for vols in [rar, vec![("a.zip".to_string(), zip_of(&f, None))], vec![("a.7z".to_string(), sevenz_of(&f, false, None))]] {
        let mut r = Run::new(vols.clone(), Opts::default());
        r.keep = true;
        let d = r.go();
        d.result.unwrap();
        r.check(&f);
        for (n, want) in vols {
            assert!(std::fs::read(r.stage().join(&n)).unwrap() == want, "{n}");
        }
    }
}

#[test]
fn pause_stops_the_traffic() {
    let f = big_tree(60);
    let mut r = Run::one("a.zip", zip_of(&f, None), Opts { rate: Some(8 * MB), ..Default::default() });
    let sent = r.server.counter();
    let d = r.go_with(move |feed, stats| {
        while stats.bytes.load(Ordering::Relaxed) < 10 << 20 {
            std::thread::sleep(Duration::from_millis(5));
        }
        feed.pause();
        std::thread::sleep(Duration::from_millis(700));
        let a = sent.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(700));
        assert_eq!(a, sent.load(Ordering::Relaxed));
        feed.resume();
    });
    d.result.unwrap();
    r.check(&f);
}

/// The point of it all: done about when the download is, not after it.
#[test]
fn extraction_overlaps_the_download() {
    let f = big_tree(40);
    let mut r = Run::one("a.zip", zip_of(&f, None), Opts { rate: Some(5 * MB), ..Default::default() });
    let (tx, rx) = std::sync::mpsc::channel();
    let d = r.go_with(move |feed, stats| {
        while stats.files.load(Ordering::Relaxed) == 0 && feed.stopped().is_none() {
            std::thread::sleep(Duration::from_millis(2));
        }
        // How much of the archive had arrived when the first file was whole.
        tx.send(feed.held().0).unwrap();
    });
    d.result.unwrap();
    let held = rx.recv().unwrap();
    assert!(held < 30 << 20, "{held}");
    assert!(CHUNK > 0);
}
