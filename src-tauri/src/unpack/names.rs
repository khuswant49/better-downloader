//! Which files belong to one archive, told from their names.

use once_cell::sync::Lazy;
use regex::Regex;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    /// One file, or one file cut into `.001`, `.002`, …: read end to end.
    Joined,
    /// RAR volumes, each an archive of its own.
    Rar,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SetName {
    /// Same for every part of one archive.
    pub base: String,
    /// Order of the parts. The first is 1.
    pub part: u32,
    pub style: Style,
    /// The name alone doesn't say; the first bytes will.
    pub guess: bool,
    /// The name says it is one of several.
    pub numbered: bool,
}

static PART_RAR: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^(.+)\.part(\d{1,5})\.rar$").unwrap());
static OLD_RAR: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^(.+)\.r(\d{2,3})$").unwrap());
static CUT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^(.+\.(?:7z|zip|tar|tgz|tbz2?|txz|tzst|gz|bz2|xz|zst))\.(\d{3,4})$").unwrap());
static SINGLE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^.+\.(?:7z|zip|tar|tgz|tbz2?|txz|tzst|gz|bz2|xz|zst)$").unwrap());
static ANY_EXT: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)\.[a-z][a-z0-9_-]{0,9}$|\.\d{3}$|\.7z$").unwrap());

/// The archive a file belongs to, or `None` for a file to save as it is.
pub fn set_of(name: &str) -> Option<SetName> {
    let set = |base: &str, part: &str, plus: u32, style| {
        Some(SetName { base: base.to_string(), part: part.parse::<u32>().ok()? + plus, style, guess: false, numbered: true })
    };
    let whole = |base: &str, style, guess| {
        Some(SetName { base: base.to_string(), part: 1, style, guess, numbered: false })
    };
    if let Some(m) = PART_RAR.captures(name) {
        return set(&m[1], &m[2], 0, Style::Rar);
    }
    if let Some(m) = OLD_RAR.captures(name) {
        return set(&m[1], &m[2], 2, Style::Rar);
    }
    if let Some(base) = name.len().checked_sub(4).filter(|&i| name.is_char_boundary(i)) {
        if base > 0 && name[base..].eq_ignore_ascii_case(".rar") {
            return whole(&name[..base], Style::Rar, false);
        }
    }
    if let Some(m) = CUT.captures(name) {
        return set(&m[1], &m[2], 0, Style::Joined);
    }
    if SINGLE.is_match(name) {
        return whole(name, Style::Joined, false);
    }
    // `https://host/download?id=7` says nothing about what it is.
    if !ANY_EXT.is_match(name) {
        return whole(name, Style::Joined, true);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parts_find_their_archive() {
        let of = |n: &str| set_of(n).map(|s| (s.base, s.part, s.style));
        assert_eq!(of("Game.part01.rar"), Some(("Game".into(), 1, Style::Rar)));
        assert_eq!(of("Game.part12.rar"), Some(("Game".into(), 12, Style::Rar)));
        assert_eq!(of("Old.rar"), Some(("Old".into(), 1, Style::Rar)));
        assert_eq!(of("Old.r00"), Some(("Old".into(), 2, Style::Rar)));
        assert_eq!(of("Old.r01"), Some(("Old".into(), 3, Style::Rar)));
        assert_eq!(of("x.7z.003"), Some(("x.7z".into(), 3, Style::Joined)));
        assert_eq!(of("src.tar.gz"), Some(("src.tar.gz".into(), 1, Style::Joined)));
        assert_eq!(of("a.ZIP"), Some(("a.ZIP".into(), 1, Style::Joined)));
    }

    #[test]
    fn other_files_are_left_alone() {
        for n in ["movie.mkv", "setup.exe", "report.docx", "app.jar", "a.z01", "fg-01.bin", "disc.iso", "x.rar.001"] {
            assert_eq!(set_of(n), None, "{n}");
        }
        assert!(set_of("download").unwrap().guess);
        assert!(set_of("v1.2").unwrap().guess);
        assert!(!set_of("a.zip").unwrap().guess);
    }
}
