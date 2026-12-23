//! Small helpers shared by the extractors and the download engine.

use percent_encoding::percent_decode_str;
use url::Url;

pub const FUCKINGFAST_HOST: &str = "fuckingfast.co";
pub const DATANODES_HOST: &str = "datanodes.to";

pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/141.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Host {
    Fuckingfast,
    Datanodes,
    /// Any other site: the link is the file.
    Direct,
}

impl Host {
    pub fn of(url: &str) -> Host {
        let host = Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
            .unwrap_or_default();
        let base = host.strip_prefix("www.").unwrap_or(&host);
        if base == FUCKINGFAST_HOST || base.ends_with(".fuckingfast.co") {
            Host::Fuckingfast
        } else if base == DATANODES_HOST || base.ends_with(".datanodes.to") {
            Host::Datanodes
        } else {
            Host::Direct
        }
    }
}

/// Pull every http(s) URL out of free text: one per line, but tolerant of
/// pasted HTML, bullets, quotes and several links on one line. A line without
/// one that starts with an address (`example.com/file.zip`) gets its `https://`.
pub fn parse_links(text: &str) -> Vec<String> {
    let full = regex::Regex::new(r#"(?i)https?://[^\s"'<>\]\)]+"#).unwrap();
    // The slash is what tells an address from a file name: "Game.part01.rar"
    // and "setup.zip" are shaped like site names too.
    let bare = regex::Regex::new(
        r#"(?i)^[\s\-*•"'<>\[\(]*(?:\d+[.)]\s+)?(?://)?((?:(?:[a-z0-9-]+\.)+[a-z]{2,}|localhost|\d{1,3}(?:\.\d{1,3}){3})(?::\d+)?/[^\s"'<>\]\)]+)"#,
    )
    .unwrap();
    let mut out: Vec<String> = Vec::new();
    let mut add = |u: &str| {
        let u = u.trim_end_matches([',', ';', '.']).to_string();
        if !out.contains(&u) {
            out.push(u);
        }
    };
    for line in text.lines() {
        let mut found = full.find_iter(line).peekable();
        if found.peek().is_some() {
            found.for_each(|m| add(m.as_str()));
        } else if let Some(m) = bare.captures(line) {
            let address = &m[1];
            let host = address.split(['/', ':']).next().unwrap_or_default();
            // Machines on the local network rarely have a certificate.
            let local = host.eq_ignore_ascii_case("localhost") || host.parse::<std::net::Ipv4Addr>().is_ok();
            add(&format!("{}://{address}", if local { "http" } else { "https" }));
        }
    }
    out
}

/// Lines that are only the name of a file, with no address to get it from.
/// That is what copying clickable names off a page gives.
pub fn names_only(text: &str) -> usize {
    let name = regex::Regex::new(r"(?i)^[^/\\]{1,250}\.(?:rar|r\d\d|zip|z\d\d|7z|tar|t?gz|t?bz2|t?xz|t?zst|\d{3}|exe|msi|iso|bin|mp4|mkv|pdf)$").unwrap();
    text.lines().filter(|l| name.is_match(l.trim())).count()
}

/// What a Google Drive file is called until Drive says its name: the link
/// doesn't carry it.
pub const DRIVE_NAME: &str = "Google Drive file";

/// The download address behind a Google Drive share link. The link itself
/// opens a page that shows the file.
pub fn drive_download(url: &str) -> Option<String> {
    let u = Url::parse(url).ok()?;
    let host = u.host_str()?.to_ascii_lowercase();
    let query = |key: &str| u.query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned());
    let path: Vec<&str> = u.path_segments()?.filter(|p| !p.is_empty()).collect();
    let id = match (host.as_str(), path.as_slice()) {
        // Work and school accounts have `/a/<domain>/` in front.
        ("drive.google.com", [.., "file", "d", id] | [.., "file", "d", id, _]) => id.to_string(),
        ("drive.google.com", [.., "open" | "uc"]) | ("drive.usercontent.google.com", ["download"]) => query("id")?,
        #[cfg(test)]
        ("127.0.0.1", ["file", "d", id, "view"]) => return u.join(&format!("/{id}")).ok().map(String::from),
        _ => return None,
    };
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    // Links to some older files only work together with this key.
    let key = query("resourcekey").map(|k| format!("&resourcekey={}", percent_encoding::utf8_percent_encode(&k, percent_encoding::NON_ALPHANUMERIC)));
    Some(format!("https://drive.usercontent.google.com/download?id={id}&export=download{}", key.unwrap_or_default()))
}

/// Filename for a share link. FitGirl-style links carry it as a URL fragment
/// (`https://fuckingfast.co/abc123#Game.part01.rar`); datanodes as the last path
/// segment (`/code/Game.part01.rar`).
pub fn filename_for(url: &str) -> String {
    if drive_download(url).is_some() {
        return DRIVE_NAME.into();
    }
    let raw = match Url::parse(url) {
        Ok(u) => {
            // Elsewhere a fragment is a place in a page, not a name.
            let named = Host::of(url) != Host::Direct;
            if let Some(f) = u.fragment().filter(|f| named && !f.is_empty()) {
                f.to_string()
            } else {
                u.path_segments()
                    .and_then(|s| s.filter(|p| !p.is_empty()).last().map(str::to_string))
                    .unwrap_or_default()
            }
        }
        Err(_) => String::new(),
    };
    let decoded = percent_decode_str(&raw).decode_utf8_lossy().to_string();
    sanitize_filename(if decoded.is_empty() { "download" } else { &decoded })
}

/// An archive entry's name as Windows can store it. Unlike
/// [`sanitize_filename`] it changes nothing that doesn't have to change.
pub fn windows_name(name: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 0x20 { '_' } else { c })
        .collect();
    let kept = s.trim_end_matches(['.', ' ']).len();
    s.truncate(kept);
    if s.is_empty() || is_device_name(&s) {
        s.insert(0, '_');
    }
    s
}

/// CON, NUL.rar, COM1.part1.rar, …: created through \\?\ paths but unopenable
/// and undeletable in Explorer and most tools.
fn is_device_name(s: &str) -> bool {
    let stem = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.chars().count() == 4
            && stem.chars().nth(3).is_some_and(|d| d.is_ascii_digit() || "¹²³".contains(d)))
}

/// Longest name we produce, in UTF-16 units. NTFS allows 255; this leaves room
/// for `.bmdpart.json` and an `.old2` tag.
const MAX_NAME: usize = 200;

/// Text-direction controls (e.g. U+202E) let `Game<U+202E>rar.exe` display as `Gameexe.rar`.
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// A name Windows (and Explorer) will treat as an ordinary file: no reserved
/// characters, no direction tricks, no device names, no over-long names.
pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !is_bidi_control(*c))
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    let mut s = cleaned.trim_matches(|c| c == '.' || c == ' ').to_string();
    if s.is_empty() {
        s = "download".into();
    }

    if is_device_name(&s) {
        s.insert(0, '_');
    }

    // Shorten the stem, never the extension (`.part01.rar` counts as one).
    if s.encode_utf16().count() > MAX_NAME {
        let ext_re = regex::Regex::new(r"(?i)(\.part\d+)?\.[a-z0-9]{1,8}$").unwrap();
        let ext = ext_re.find(&s).map(|m| m.as_str().to_string()).unwrap_or_default();
        let mut stem: String = s[..s.len() - ext.len()].to_string();
        while stem.encode_utf16().count() + ext.encode_utf16().count() > MAX_NAME {
            stem.pop();
        }
        s = format!("{}{ext}", stem.trim_end_matches(['.', ' ']));
    }
    s
}

/// The release a part belongs to, used as the group and its subfolder name.
/// `ExampleGame_--_fitgirl-repacks.site_--_.part1.rar` → `ExampleGame`,
/// `Some.Game.v1.2.part03.rar` → `Some Game v1.2`, `Movie.2024.mkv` → `Movie 2024`.
pub fn release_name(filename: &str) -> String {
    use regex::Regex;
    let mut s = filename.to_string();
    // Peel archive/part suffixes: .part01.rar, .r00, .7z.001, .zip, .z01, ...
    let suffix = Regex::new(
        r"(?i)(\.part\d+)?\.(rar|zip|7z|r\d{2,3}|z\d{2}|\d{3}|bin|iso|tar|gz|xz|exe|mkv|mp4|avi)$",
    )
    .unwrap();
    for _ in 0..3 {
        let next = suffix.replace(&s, "").to_string();
        if next == s {
            break;
        }
        s = next;
    }
    // Uploader tags like `_--_fitgirl-repacks.site_--_` carry no meaning.
    let tag = Regex::new(r"(?i)[\s._-]*--[\s._-]*[a-z0-9-]+\.(site|com|net|org|to|cc)[\s._-]*--[\s._-]*").unwrap();
    s = tag.replace_all(&s, " ").to_string();
    // Dots and underscores are word separators, except a dot between two
    // digits (version numbers like 1.2).
    let chars: Vec<char> = s.chars().collect();
    let out: String = chars
        .iter()
        .enumerate()
        .map(|(i, &c)| {
            let between_digits = i > 0
                && chars[i - 1].is_ascii_digit()
                && chars.get(i + 1).is_some_and(|n| n.is_ascii_digit());
            match c {
                '_' => ' ',
                '.' if !between_digits => ' ',
                c => c,
            }
        })
        .collect();
    let out = out.split_whitespace().collect::<Vec<_>>().join(" ");
    let out = out.trim_matches(|c: char| c == '-' || c == ' ').to_string();
    sanitize_filename(if out.is_empty() { filename } else { &out })
}

/// FitGirl's optional files (`fg-selective-english.bin`, `fg-optional-bonus.bin`)
/// and the old `setup-fitgirl-01.bin` volumes are named the same in every
/// release, so the name alone says nothing about which game they belong to.
pub fn is_companion(filename: &str) -> bool {
    let n = filename.to_ascii_lowercase();
    n.starts_with("fg-selective-") || n.starts_with("fg-optional-") || n.starts_with("setup-fitgirl")
}

/// Releases for one pasted batch, in paste order. A companion file joins the
/// release listed just before it (FitGirl pages list them after the parts),
/// or the one after it when it comes first. With no named release at all in
/// the batch, the companions stay together in one group.
pub fn batch_release_names(filenames: &[String]) -> Vec<String> {
    let own: Vec<Option<String>> = filenames
        .iter()
        .map(|n| (!is_companion(n)).then(|| release_name(n)))
        .collect();
    let mut out = Vec::with_capacity(filenames.len());
    let mut prev: Option<&String> = None;
    for (i, g) in own.iter().enumerate() {
        let name = match g {
            Some(g) => {
                prev = Some(g);
                g.clone()
            }
            None => prev
                .or_else(|| own[i + 1..].iter().flatten().next())
                .cloned()
                .unwrap_or_else(|| "FitGirl setup files".to_string()),
        };
        out.push(name);
    }
    out
}

/// The Referer each host's CDN expects for an extracted URL. A plain direct
/// link gets none.
pub fn referer_for(direct: &str) -> Option<&'static str> {
    let host = Url::parse(direct)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default();
    if host.contains("fuckingfast") {
        Some("https://fuckingfast.co/")
    } else if host.contains("datanodes") || host.ends_with("dlproxy.uk") {
        Some("https://datanodes.to/")
    } else {
        None
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_from_fragment_and_path() {
        assert_eq!(
            filename_for("https://fuckingfast.co/smeekt12mped#Game.part01.rar"),
            "Game.part01.rar"
        );
        assert_eq!(
            filename_for("https://datanodes.to/abcd1234efgh/My%20Game.part02.rar"),
            "My Game.part02.rar"
        );
        assert_eq!(sanitize_filename("a:b?.rar. "), "a_b_.rar");
    }

    #[test]
    fn a_missing_https_is_added() {
        let t = "example.com/files/a.zip\n - www.example.com/b.7z\n2) //cdn.example.org:8443/c.rar?x=1,\n\
                 fuckingfast.co/abc#Game.part01.rar\n192.168.1.5:8000/d.zip\nHTTPS://Example.com/e.zip\n\
                 http://example.com/f.zip and https://example.com/g.zip";
        assert_eq!(
            parse_links(t),
            [
                "https://example.com/files/a.zip",
                "https://www.example.com/b.7z",
                "https://cdn.example.org:8443/c.rar?x=1",
                "https://fuckingfast.co/abc#Game.part01.rar",
                "http://192.168.1.5:8000/d.zip",
                "HTTPS://Example.com/e.zip",
                "http://example.com/f.zip",
                "https://example.com/g.zip",
            ]
        );
        assert_eq!(Host::of(&parse_links(t)[3]), Host::Fuckingfast);
    }

    #[test]
    fn google_drive_links() {
        let id = "1AbC-d_9xyz";
        let want = format!("https://drive.usercontent.google.com/download?id={id}&export=download");
        // Several files selected in Drive are copied as one line.
        let t = format!("https://drive.google.com/file/d/{id}/view?usp=drive_link, https://drive.google.com/open?id={id}&usp=drive_copy, \
                         drive.google.com/uc?export=download&id={id}, ");
        let l = parse_links(&t);
        assert_eq!(l.len(), 2, "{l:?}"); // a bare address needs its own line
        for u in l.iter().map(String::as_str).chain([
            &*format!("https://drive.google.com/uc?export=download&id={id}"),
            &*format!("https://drive.google.com/a/school.edu/file/d/{id}/edit"),
            &*want,
        ]) {
            assert_eq!(drive_download(u).as_deref(), Some(&*want), "{u}");
            assert_eq!(filename_for(u), DRIVE_NAME);
        }
        let keyed = drive_download(&format!("https://drive.google.com/file/d/{id}/view?resourcekey=0-ab")).unwrap();
        assert!(keyed.ends_with("&resourcekey=0%2Dab"), "{keyed}");
        for u in ["https://drive.google.com/drive/folders/1abc", "https://drive.google.com/file/d/a%20b/view", "https://example.com/file/d/1abc/view"] {
            assert_eq!(drive_download(u), None, "{u}");
        }
    }

    #[test]
    fn a_name_is_not_an_address() {
        let t = "My_-_Holiday_–_2024_–_.part01.rar\nsetup.zip\nsee example.com/notes for more\n\
                 ftp://example.com/a.zip\nC:\\files\\a.zip\n</div>\nand/or";
        assert_eq!(parse_links(t), Vec::<String>::new());
        assert_eq!(names_only(t), 2);
        assert_eq!(names_only("https://example.com/a.zip\nexample.com/b.zip"), 0);
    }

    #[test]
    fn hostile_filenames_are_neutralised() {
        // L2: direction override would show "rar.exe" as "exe.rar".
        assert_eq!(sanitize_filename("Game\u{202E}rar.exe"), "Gamerar.exe");
        // L3: device names.
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("nul.rar"), "_nul.rar");
        assert_eq!(sanitize_filename("COM1.part1.rar"), "_COM1.part1.rar");
        assert_eq!(sanitize_filename("Console.rar"), "Console.rar");
        // L4: long names keep their extension and fit NTFS.
        let long = sanitize_filename(&format!("{}.part07.rar", "A".repeat(400)));
        assert!(long.encode_utf16().count() <= 200, "{}", long.len());
        assert!(long.ends_with(".part07.rar"));
        // Traversal and streams stay neutralised.
        assert_eq!(sanitize_filename("../../Windows/evil.dll"), "_.._Windows_evil.dll");
        assert_eq!(sanitize_filename("file.rar:hidden"), "file.rar_hidden");
    }

    #[test]
    fn release_names() {
        assert_eq!(release_name("ExampleGame_--_fitgirl-repacks.site_--_.part1.rar"), "ExampleGame");
        assert_eq!(release_name("Some.Game.v1.2.part03.rar"), "Some Game v1.2");
        assert_eq!(release_name("Elden_Ring_Deluxe.7z.001"), "Elden Ring Deluxe");
        assert_eq!(release_name("Movie.2024.mkv"), "Movie 2024");
        assert_eq!(release_name("setup-fitgirl-01.bin"), "setup-fitgirl-01");
    }

    #[test]
    fn companions_join_their_release() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // One FitGirl page: parts, then the selective language files.
        let batch = names(&[
            "ExampleGame_--_fitgirl-repacks.site_--_.part01.rar",
            "ExampleGame_--_fitgirl-repacks.site_--_.part02.rar",
            "fg-selective-english.bin",
            "fg-selective-french.bin",
            "fg-optional-bonus.bin",
        ]);
        assert!(batch_release_names(&batch).iter().all(|g| g == "ExampleGame"));
        // Two releases in one paste: each keeps its own companions.
        let two = names(&["fg-selective-german.bin", "Alpha.part1.rar", "fg-selective-german.bin", "Beta.part1.rar", "fg-selective-german.bin"]);
        assert_eq!(batch_release_names(&two), ["Alpha", "Alpha", "Alpha", "Beta", "Beta"]);
        // Old-style volumes with nothing else: one group, not one per file.
        let old = names(&["setup-fitgirl-01.bin", "setup-fitgirl-02.bin", "setup-fitgirl-selective-english.bin"]);
        let g = batch_release_names(&old);
        assert!(g.iter().all(|x| x == &g[0]));
    }

    #[test]
    fn links_parse_and_dedupe() {
        let t = "1. https://fuckingfast.co/abc#x.rar\nhttps://fuckingfast.co/abc#x.rar, <a href=\"https://datanodes.to/q/y.rar\">";
        assert_eq!(parse_links(t).len(), 2);
        assert_eq!(Host::of("https://www.datanodes.to/x"), Host::Datanodes);
        assert_eq!(Host::of("https://example.com/x"), Host::Direct);
    }
}
