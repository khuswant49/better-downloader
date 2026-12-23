//! The queue with archives in it, against a local server.

use super::*;
use crate::testnet::{Opts, Server};
use std::io::Write;
use tempfile::TempDir;

struct Rig {
    tmp: TempDir,
    eng: Arc<Engine>,
}

fn noise(len: usize, mut x: u64) -> Vec<u8> {
    (0..len)
        .map(|_| {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (x >> 56) as u8
        })
        .collect()
}

fn zip_of(files: &[(&str, Vec<u8>)], password: Option<&str>) -> Vec<u8> {
    let mut z = ::zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (n, d) in files {
        let mut o = ::zip::write::SimpleFileOptions::default().compression_method(::zip::CompressionMethod::Stored);
        if let Some(p) = password {
            o = o.with_aes_encryption(::zip::AesMode::Aes256, p);
        }
        z.start_file(*n, o).unwrap();
        z.write_all(d).unwrap();
    }
    z.finish().unwrap().into_inner()
}

fn rar(set: &str) -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rar").join(set);
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (e.file_name().to_string_lossy().into_owned(), std::fs::read(e.path()).unwrap())
        })
        .collect()
}

impl Rig {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let eng = Self::engine(&tmp);
        Self { tmp, eng }
    }
    fn engine(tmp: &TempDir) -> Arc<Engine> {
        let s = Settings { out_dir: tmp.path().join("dl").to_string_lossy().into_owned(), buffer_mb: 64, retries: 1, ..Default::default() };
        let eng = Engine::open(s, tmp.path().join("queue.json"));
        eng.spawn_scheduler();
        eng
    }
    fn dl(&self) -> PathBuf {
        self.tmp.path().join("dl")
    }
    fn add(&self, s: &Server, names: &[&str]) {
        let text: String = names.iter().map(|n| format!("{}/{n}\n", s.url())).collect();
        self.eng.add_links(&text, None, true, None);
    }
    fn view(&self) -> serde_json::Value {
        serde_json::to_value(self.eng.snapshot(0)).unwrap()
    }
    fn states(&self) -> Vec<String> {
        self.view()["jobs"].as_array().unwrap().iter().map(|j| j["state"].as_str().unwrap().to_string()).collect()
    }
    fn ids(&self) -> Vec<u64> {
        self.view()["jobs"].as_array().unwrap().iter().map(|j| j["id"].as_u64().unwrap()).collect()
    }
    fn wait(&self, what: &str, mut ok: impl FnMut(&serde_json::Value) -> bool) {
        let t = Instant::now();
        loop {
            let v = self.view();
            if ok(&v) {
                return;
            }
            assert!(t.elapsed() < Duration::from_secs(30), "{what}: {}\n{}", v["jobs"], v["log"]);
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    fn wait_all(&self, state: &str) {
        self.wait(state, |v| v["jobs"].as_array().unwrap().iter().all(|j| j["state"] == state));
    }
    /// Everything under the download folder, sorted.
    fn tree(&self) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(root, &p, out);
                } else {
                    out.push(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"));
                }
            }
        }
        let mut v = vec![];
        walk(&self.dl(), &self.dl(), &mut v);
        v.sort();
        v
    }
}

#[test]
fn a_mixed_list() {
    let mut files = rar("rar5");
    files.push(("tool.zip".into(), zip_of(&[("a.txt", b"hi".to_vec()), ("b/c.txt", b"ho".to_vec())], None)));
    files.push(("movie.mkv".into(), noise(100_000, 1)));
    files.push(("fake.zip".into(), b"not a zip at all".to_vec()));
    let s = Server::start(files, Opts::default());
    let r = Rig::new();
    let parts: Vec<String> = (1..=7).rev().map(|i| format!("set.part{i}.rar")).collect();
    let mut names: Vec<&str> = parts.iter().map(String::as_str).collect();
    names.extend(["tool.zip", "movie.mkv", "fake.zip"]);
    r.add(&s, &names);
    r.wait_all("done");
    let t = r.tree();
    for f in ["set/game/a.pak", "set/game/many/file03.txt", "tool/a.txt", "tool/b/c.txt", "movie/movie.mkv", "fake/fake.zip"] {
        assert!(t.contains(&f.to_string()), "{f} in {t:?}");
    }
    assert!(!t.iter().any(|f| f.ends_with(".rar") || f.contains("bdpart") || f.contains("tool.zip")), "{t:?}");
    let v = r.view();
    let j = &v["jobs"][0];
    assert_eq!(j["extracted"], true);
    assert!(j["note"].as_str().unwrap().starts_with("Extracted "), "{j}");
    assert_eq!(v["sets"].as_array().unwrap().len(), 0);
}

#[test]
fn the_server_names_the_file() {
    let z = zip_of(&[("a.txt", b"hi".to_vec())], None);
    let s = Server::start(vec![("download".into(), z)], Opts { disposition: Some("Real.Name.zip".into()), ..Default::default() });
    let r = Rig::new();
    r.add(&s, &["download?id=1", "download?id=2"]);
    r.wait_all("done");
    // Two links, two files, though both say the same.
    let v = r.view();
    let mut names: Vec<&str> = v["jobs"].as_array().unwrap().iter().map(|j| j["name"].as_str().unwrap()).collect();
    names.sort();
    assert_eq!(names, ["Real.Name (2).zip", "Real.Name.zip"]);
    assert!(r.tree().iter().any(|f| f == "Real Name/a.txt"), "{:?}", r.tree());
}

#[test]
fn extraction_can_be_switched_off() {
    let z = zip_of(&[("a.txt", b"hi".to_vec())], None);
    let s = Server::start(vec![("t.zip".into(), z)], Opts::default());
    let r = Rig::new();
    r.eng.add_links(&format!("{}/t.zip", s.url()), None, true, Some(false));
    r.wait_all("done");
    assert_eq!(r.tree(), ["t/t.zip"]);
}

#[test]
fn a_password_is_asked_for() {
    let z = zip_of(&[("a.txt", b"hi".to_vec())], Some("pw"));
    let s = Server::start(vec![("t.zip".into(), z)], Opts::default());
    let r = Rig::new();
    r.add(&s, &["t.zip"]);
    r.wait("needs a password", |v| v["jobs"][0]["needsPassword"] == true);
    r.eng.set_password(&r.ids(), "no");
    r.wait("a wrong one", |v| v["jobs"][0]["error"].as_str().is_some_and(|e| e.contains("wrong")));
    r.eng.set_password(&r.ids(), "pw");
    r.wait_all("done");
    assert_eq!(r.tree(), ["t/a.txt"]);
    r.eng.save_now();
    let saved = std::fs::read_to_string(r.tmp.path().join("queue.json")).unwrap();
    assert!(!saved.contains("\"pw\"") && !saved.contains("password\":\""), "{saved}");
}

#[test]
fn a_missing_part_can_be_added() {
    let s = Server::start(rar("rar5"), Opts::default());
    let r = Rig::new();
    let names: Vec<String> = [1, 2, 3, 5, 6, 7].iter().map(|i| format!("set.part{i}.rar")).collect();
    r.add(&s, &names.iter().map(String::as_str).collect::<Vec<_>>());
    r.wait_all("failed");
    assert!(r.view()["jobs"][0]["error"].as_str().unwrap().contains("set.part4.rar is missing"));
    r.add(&s, &["set.part4.rar"]);
    r.eng.retry_failed();
    r.wait_all("done");
    assert!(r.tree().contains(&"set/game/c.pak".to_string()));
}

/// Larger than what the connections fetch at once, so it can be caught halfway.
fn big() -> (Vec<(&'static str, Vec<u8>)>, Vec<u8>) {
    let names = ["g/1.bin", "g/2.bin", "g/3.bin", "g/4.bin", "g/5.bin", "g/6.bin"];
    let f: Vec<_> = names.into_iter().zip(1..).map(|(n, i)| (n, noise(10 << 20, i))).collect();
    let z = zip_of(&f, None);
    (f, z)
}

fn slow() -> Opts {
    Opts { rate: Some(4 << 20), ..Default::default() }
}

fn first_file(v: &serde_json::Value) -> bool {
    v["sets"][0]["files"].as_u64().is_some_and(|n| n >= 1)
}

#[test]
fn pause_resume_and_restart() {
    let (f, z) = big();
    let s = Server::start(vec![("t.zip".into(), z)], slow());
    let mut r = Rig::new();
    r.add(&s, &["t.zip"]);
    r.wait("the first file", first_file);
    r.eng.pause(&r.ids());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(r.states(), ["paused"]);
    let sent = s.sent();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(sent, s.sent());
    r.eng.resume(&r.ids());
    r.wait("running again", |v| v["jobs"][0]["state"] == "downloading");

    // Quit in the middle, start again.
    let t = Instant::now();
    tauri::async_runtime::block_on(r.eng.shutdown());
    assert!(t.elapsed() < Duration::from_secs(4), "{:?}", t.elapsed());
    r.eng = Rig::engine(&r.tmp);
    r.wait_all("done");
    for (n, d) in &f {
        assert!(std::fs::read(r.dl().join("t").join(n)).unwrap() == *d, "{n}");
    }
    assert_eq!(r.tree().len(), 6, "{:?}", r.tree());
    assert!(s.sent() < (60 + 24) << 20, "{}", s.sent());

    // What a later "delete" may touch.
    let g = r.eng.inner.lock().unwrap();
    assert_eq!(g.jobs[0].rec.roots, ["g"]);
}

#[test]
fn removing_a_running_one_cleans_up() {
    let (_, z) = big();
    let s = Server::start(vec![("t.zip".into(), z)], slow());
    let r = Rig::new();
    r.add(&s, &["t.zip"]);
    r.wait("some data", |v| v["jobs"][0]["done"].as_u64().unwrap() > 2 << 20);
    r.eng.remove(&r.ids(), true);
    r.wait("an empty list", |v| v["jobs"].as_array().unwrap().is_empty());
    let t = Instant::now();
    while r.dl().join("t").exists() {
        assert!(t.elapsed() < Duration::from_secs(10), "{:?}", r.tree());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// UnRAR takes one archive at a time; a paused one must not block the rest.
#[test]
fn rar_archives_take_turns() {
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for (n, set) in [("one", "rar4"), ("two", "rar4")] {
        files.extend(rar(set).into_iter().map(|(f, d)| (f.replace("set", n), d)));
    }
    let one: Vec<String> = files.iter().map(|f| f.0.clone()).filter(|n| n.starts_with("one")).collect();
    let two: Vec<String> = files.iter().map(|f| f.0.clone()).filter(|n| n.starts_with("two")).collect();
    let s = Server::start(files, Opts { rate: Some(20_000), ..Default::default() });
    let r = Rig::new();
    r.add(&s, &one.iter().map(String::as_str).collect::<Vec<_>>());
    r.wait("the first to run", |v| !v["sets"].as_array().unwrap().is_empty());
    let first = r.ids();
    r.eng.pause(&first);
    r.add(&s, &two.iter().map(String::as_str).collect::<Vec<_>>());
    r.wait("the second", |v| v["jobs"].as_array().unwrap()[first.len()..].iter().all(|j| j["state"] == "done"));
    assert!(r.states()[..first.len()].iter().all(|s| s == "paused"), "{:?}", r.states());
    r.eng.resume(&first);
    r.wait_all("done");
    assert_eq!(r.tree().iter().filter(|f| f.ends_with("c.pak")).count(), 2);
}

#[test]
fn an_unreachable_link_fails_with_a_reason() {
    let s = Server::start(vec![], Opts::default());
    let r = Rig::new();
    r.add(&s, &["gone.zip", "x.part1.rar", "x.part2.rar", "gone.iso"]);
    r.wait_all("failed");
    for j in r.view()["jobs"].as_array().unwrap() {
        assert!(j["error"].as_str().unwrap().contains("404"), "{j}");
    }
    assert!(!r.tree().iter().any(|f| f.ends_with(".zip")));
}

/// Drive links say nothing about the file: the parts of an archive are only
/// recognised once the server names them, and all of them are waited for.
#[test]
fn parts_from_google_drive() {
    let z = zip_of(&[("a.bin", noise(900_000, 1)), ("b.bin", noise(900_000, 2))], None);
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut names = std::collections::HashMap::new();
    for (i, c) in z.chunks(z.len() / 12 + 1).enumerate() {
        // Ids in no useful order.
        let id = format!("id{}", (i * 7 + 3) % 12);
        names.insert(id.clone(), format!("Pack.zip.{:03}", i + 1));
        files.push((id, c.to_vec()));
    }
    files.push(("solo".into(), noise(50_000, 3)));
    names.insert("solo".into(), "clip.mp4".into());
    for max_active in [1, 4] {
        let s = Server::start(files.clone(), Opts { names: names.clone(), busy_every: Some(9), ..Default::default() });
        let r = Rig::new();
        r.eng.settings.write().unwrap().max_active = max_active;
        let links: Vec<String> = (0..12).map(|i| format!("file/d/id{i}/view?usp=sharing")).chain(["file/d/solo/view".into()]).collect();
        r.add(&s, &links.iter().map(String::as_str).collect::<Vec<_>>());
        r.wait_all("done");
        assert_eq!(r.tree(), ["Pack/a.bin", "Pack/b.bin", "clip/clip.mp4"], "{}", r.view()["log"]);
        assert_eq!(std::fs::read(r.dl().join("Pack/b.bin")).unwrap(), noise(900_000, 2));
    }
}

/// A part that can't be had is named, rather than the archive called damaged.
#[test]
fn a_drive_part_that_is_not_shared() {
    let z = zip_of(&[("a.bin", noise(300_000, 1))], None);
    let cut = z.len() / 2;
    let names = [("x".to_string(), "P.zip.001".to_string())].into();
    let s = Server::start(vec![("x".into(), z[..cut].to_vec())], Opts { names, ..Default::default() });
    let r = Rig::new();
    r.add(&s, &["file/d/x/view", "file/d/gone/view"]);
    r.wait_all("failed");
    let v = r.view();
    assert!(v["jobs"][1]["error"].as_str().unwrap().contains("Google Drive"), "{}", v["jobs"]);
    // What arrived is kept for another try.
    assert!(!r.tree().iter().any(|f| f.ends_with("a.bin")), "{:?}", r.tree());
}

/// With deleting switched off the parts stay, and the user is asked.
#[test]
fn parts_are_kept_until_the_user_says() {
    for delete in [true, false] {
        let s = Server::start(rar("rar5"), Opts::default());
        let r = Rig::new();
        r.eng.settings.write().unwrap().delete_parts = false;
        let names: Vec<String> = (1..=7).map(|i| format!("set.part{i}.rar")).collect();
        r.add(&s, &names.iter().map(String::as_str).collect::<Vec<_>>());
        r.wait_all("done");
        let rars = || r.tree().iter().filter(|f| f.ends_with(".rar")).count();
        let v = r.view();
        assert!(v["jobs"].as_array().unwrap().iter().all(|j| j["askDelete"] == true && j["kept"] == true), "{}", v["jobs"]);
        assert_eq!(rars(), 7);
        assert!(r.tree().contains(&"set/game/a.pak".to_string()));
        for (n, d) in rar("rar5") {
            assert!(std::fs::read(r.dl().join("set").join(&n)).unwrap() == d, "{n}");
        }
        assert_eq!(r.eng.settle_parts(&r.ids(), delete), 0);
        assert_eq!(rars(), if delete { 0 } else { 7 });
        let v = r.view();
        assert!(v["jobs"].as_array().unwrap().iter().all(|j| j["askDelete"] == false && j["kept"] == !delete), "{}", v["jobs"]);
        assert!(r.tree().contains(&"set/game/a.pak".to_string()));
    }
}
