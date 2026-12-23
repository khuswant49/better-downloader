//! A small HTTP server for the tests, with the faults real ones have.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct Opts {
    pub ranges: bool,
    /// Whether the size is sent.
    pub length: bool,
    /// Close each connection after this many bytes of a body.
    pub drop_after: Option<usize>,
    /// Answer every n-th request with 503.
    pub busy_every: Option<usize>,
    /// Answer everything with this.
    pub status: Option<u16>,
    /// Bytes per second and connection.
    pub rate: Option<usize>,
    /// Sent as the file's name.
    pub disposition: Option<String>,
    /// The same, by path.
    pub names: HashMap<String, String>,
}

impl Default for Opts {
    fn default() -> Self {
        Self { ranges: true, length: true, drop_after: None, busy_every: None, status: None, rate: None, disposition: None, names: HashMap::new() }
    }
}

struct Shared {
    files: HashMap<String, Vec<u8>>,
    opts: Opts,
    sent: Arc<AtomicU64>,
    requests: AtomicUsize,
}

pub struct Server {
    port: u16,
    shared: Arc<Shared>,
}

impl Server {
    pub fn start(files: Vec<(String, Vec<u8>)>, opts: Opts) -> Self {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let shared = Arc::new(Shared {
            files: files.into_iter().collect(),
            opts,
            sent: Default::default(),
            requests: AtomicUsize::new(0),
        });
        let s = shared.clone();
        std::thread::spawn(move || {
            for c in l.incoming().flatten() {
                let s = s.clone();
                std::thread::spawn(move || serve(&s, c));
            }
        });
        Self { port, shared }
    }
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    /// Body bytes sent so far.
    pub fn sent(&self) -> u64 {
        self.shared.sent.load(Ordering::Relaxed)
    }
    pub fn counter(&self) -> Arc<AtomicU64> {
        self.shared.sent.clone()
    }
}

fn serve(s: &Shared, c: TcpStream) -> Option<()> {
    let mut r = BufReader::new(c.try_clone().ok()?);
    let mut w = c;
    loop {
        let mut line = String::new();
        if r.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let path = line.split(' ').nth(1)?.trim_start_matches('/').split('?').next()?.to_string();
        let mut range = None;
        loop {
            let mut h = String::new();
            r.read_line(&mut h).ok()?;
            if h.trim().is_empty() {
                break;
            }
            if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
                let (a, b) = v.trim().split_once('-')?;
                range = Some((a.parse::<usize>().ok()?, b.parse::<usize>().unwrap_or(usize::MAX)));
            }
        }
        let n = s.requests.fetch_add(1, Ordering::Relaxed) + 1;
        let busy = s.opts.busy_every.is_some_and(|k| n % k == 0);
        let name = percent_encoding::percent_decode_str(&path).decode_utf8_lossy().into_owned();
        let data = s.files.get(&name);
        if let (Some(status), _) | (None, Some(status)) =
            (s.opts.status, if busy { Some(503) } else { data.is_none().then_some(404) })
        {
            write!(w, "HTTP/1.1 {status} No\r\nRetry-After: 0\r\nContent-Length: 0\r\n\r\n").ok()?;
            continue;
        }
        let data = data?;
        let mut head = String::new();
        if let Some(d) = s.opts.names.get(&name).or(s.opts.disposition.as_ref()) {
            head += &format!("Content-Disposition: attachment; filename=\"{d}\"\r\n");
        }
        let body = match range.filter(|_| s.opts.ranges) {
            Some((a, b)) => {
                let b = b.min(data.len() - 1);
                head = format!("HTTP/1.1 206 Partial\r\nContent-Range: bytes {a}-{b}/{}\r\n{head}", data.len());
                &data[a..=b]
            }
            None => {
                head = format!("HTTP/1.1 200 OK\r\n{head}");
                &data[..]
            }
        };
        head += "Content-Type: application/octet-stream\r\nETag: \"x\"\r\n";
        head += &if s.opts.length { format!("Content-Length: {}\r\n", body.len()) } else { "Connection: close\r\n".into() };
        w.write_all((head + "\r\n").as_bytes()).ok()?;
        let end = s.opts.drop_after.map_or(body.len(), |d| d.min(body.len()));
        let (t, mut at) = (Instant::now(), 0);
        while at < end {
            let n = (64 << 10).min(end - at);
            w.write_all(&body[at..at + n]).ok()?;
            s.sent.fetch_add(n as u64, Ordering::Relaxed);
            at += n;
            if let Some(rate) = s.opts.rate {
                let due = Duration::from_secs_f64(at as f64 / rate as f64);
                std::thread::sleep(due.saturating_sub(t.elapsed()));
            }
        }
        if end < body.len() || !s.opts.length {
            return None;
        }
    }
}
