//! Ebooks, audiobooks and music: file formats, matching names that usually include the
//! author or artist, and choosing which files of a torrent to download.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::release::{Kind, Selection, TitleMatch, YEAR, re, words};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Format {
    Epub,
    Kindle,
    Pdf,
    Comic,
    M4b,
    Mp3,
    Lossless,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Self::Epub => "EPUB",
            Self::Kindle => "Kindle",
            Self::Pdf => "PDF",
            Self::Comic => "Comic",
            Self::M4b => "M4B",
            Self::Mp3 => "MP3",
            Self::Lossless => "Lossless",
        }
    }

    fn is_book(self) -> bool {
        matches!(self, Self::Epub | Self::Kindle | Self::Pdf | Self::Comic)
    }

    fn of_file(ext: &str) -> Option<Self> {
        Some(match ext {
            "epub" => Self::Epub,
            "mobi" | "azw" | "azw3" | "kfx" => Self::Kindle,
            "pdf" => Self::Pdf,
            "cbz" | "cbr" | "cb7" => Self::Comic,
            "m4b" => Self::M4b,
            "mp3" => Self::Mp3,
            "flac" | "alac" | "wav" | "aif" | "aiff" | "ape" | "wv" | "shn" | "dsf" | "dff" => Self::Lossless,
            _ => return None,
        })
    }
}

/// The formats that can be asked for. Empty for films and TV, which use resolutions.
pub fn choices(kind: Kind) -> &'static [Format] {
    match kind {
        Kind::Ebook => &[Format::Epub, Format::Kindle, Format::Pdf, Format::Comic],
        Kind::Audiobook => &[Format::M4b, Format::Mp3],
        Kind::Music => &[Format::Lossless, Format::Mp3],
        Kind::Movie | Kind::Series | Kind::Anything => &[],
    }
}

/// Kinds handled by this module.
pub fn is_media(kind: Kind) -> bool {
    !choices(kind).is_empty()
}

static FORMATS: LazyLock<Vec<(Format, Regex)>> = LazyLock::new(|| {
    vec![
        (Format::Epub, re(r"\bepub\b")),
        (Format::Kindle, re(r"\b(?:mobi|azw3?|kfx|kindle)\b")),
        (Format::Pdf, re(r"\bpdf\b")),
        (Format::Comic, re(r"\b(?:cbz|cbr|cb7)\b")),
        (Format::M4b, re(r"\bm4b\b")),
        (Format::Mp3, re(r"\b(?:mp3|320 ?k(?:bps)?)\b")),
        (Format::Lossless, re(r"\b(?:flac|alac|lossless)\b")),
    ]
});
static AUDIOBOOK: LazyLock<Regex> = LazyLock::new(|| re(r"\b(?:audio ?books?|unabridged|m4b)\b"));
/// Where the name ends and the technical details start.
static DETAILS: LazyLock<Regex> = LazyLock::new(|| {
    re(
        r"\b(?:epub|mobi|azw3?|kfx|kindle|pdf|cbz|cbr|cb7|m4b|mp3|flac|alac|lossless|audio ?books?|(?:un)?abridged|e-?books?|retail|\d{2,3} ?k(?:bps)?|\d{2} ?bit)\b",
    )
});
static BRACKETS: LazyLock<Regex> = LazyLock::new(|| re(r"\([^)]*\)|\[[^\]]*\]|\{[^}]*\}"));
static DASH: LazyLock<Regex> = LazyLock::new(|| re(r"\s[-–—|]+(?:\s|$)"));
static BY: LazyLock<Regex> = LazyLock::new(|| re(r"\sby\s"));

/// The formats a release name mentions.
pub fn formats(title: &str) -> BTreeSet<Format> {
    let title = title.replace('_', " ");
    FORMATS.iter().filter(|(_, r)| r.is_match(&title)).map(|(f, _)| *f).collect()
}

/// Indexers often file audiobooks under music or books. True when the name says it is
/// something else than `kind`.
pub fn is_other_kind(kind: Kind, title: &str) -> bool {
    let f = formats(title);
    let (book, audio) = (f.iter().any(|f| f.is_book()), f.iter().any(|f| !f.is_book()));
    let spoken = AUDIOBOOK.is_match(&title.replace('_', " "));
    match kind {
        Kind::Ebook => !book && (audio || spoken),
        Kind::Audiobook => book && !audio && !spoken,
        Kind::Music => spoken || (book && !audio),
        Kind::Movie | Kind::Series | Kind::Anything => false,
    }
}

/// Words without "by", so "Dune by Frank Herbert" equals "Frank Herbert - Dune".
fn name_words(s: &str) -> Vec<String> {
    words(s).into_iter().filter(|w| w != "by").collect()
}

/// Books and albums are named "Creator - Title", "Title by Creator" and so on. People ask
/// for the title, or for the title and creator in either order. Asking for only the creator
/// is never exact, because it does not say which work is wanted.
pub fn media_match(query: &str, title: &str) -> TitleMatch {
    let want = name_words(query);
    let all = words(title);
    if want.is_empty() || !want.iter().all(|w| all.contains(w)) {
        return TitleMatch::No;
    }
    // "Artist-Album-CD-FLAC-2001-GROUP" uses dashes without spaces.
    let title = if title.trim().contains(' ') { title.to_owned() } else { title.replace('-', " - ") };
    let title = title.replace('_', " ");
    // A year can be part of the title ("1984") or only say which edition is wanted.
    let without_year = match want.split_last() {
        Some((y, rest)) if !rest.is_empty() && YEAR.is_match(y) => Some(rest.to_vec()),
        _ => None,
    };
    let names = [BRACKETS.replace_all(&title, " ").into_owned(), title];
    let exact = names.iter().any(|n| is_named(n, &want) || without_year.as_ref().is_some_and(|w| is_named(n, w)));
    if exact { TitleMatch::Exact } else { TitleMatch::Loose }
}

fn is_named(name: &str, want: &[String]) -> bool {
    let end = DETAILS.find(name).map(|m| m.start()).filter(|&i| i > 0).unwrap_or(name.len());
    let clean = |s: &str| -> Vec<String> {
        name_words(s).into_iter().filter(|w| want.contains(w) || !YEAR.is_match(w)).collect()
    };
    let parts: Vec<(&str, Vec<String>)> = DASH
        .split(&name[..end])
        .map(|p| (p, clean(p)))
        .filter(|(_, w)| {
            !w.is_empty() && !matches!(w[..], [ref x] if ["cd", "web", "vinyl", "lp"].contains(&x.as_str()))
        })
        .collect();
    let sorted = |mut v: Vec<String>| {
        v.sort_unstable();
        v
    };
    if sorted(parts.iter().flat_map(|p| p.1.clone()).collect()) == sorted(want.to_vec()) {
        return true;
    }
    let Some((text, last)) = parts.last() else { return false };
    // Two words after "by" make a person's name; "Stand by Me" is a title.
    last == want
        || BY.splitn(text, 2).collect::<Vec<_>>()[..]
            .split_first()
            .is_some_and(|(before, after)| after.first().is_some_and(|a| clean(a).len() >= 2) && clean(before) == want)
}

const OTHER_BOOK: &[&str] = &["djvu", "fb2", "lit"];
const OTHER_AUDIO: &[&str] = &["m4a", "aac", "ogg", "oga", "opus", "wma"];
const COVER: &[&str] = &["jpg", "jpeg", "png"];

static BITRATE: LazyLock<Regex> = LazyLock::new(|| re(r"_(?:\d{2,3}kb|vbr)$"));
/// Pictures the Internet Archive generates.
static GENERATED: LazyLock<Regex> = LazyLock::new(|| re(r"(?:_spectrogram\.png|__ia_thumb\.jpg|_thumb\.jpg)$"));

/// The path without its extension and bitrate, the same for every version of a track.
fn track_stem(path: &str) -> String {
    let path = path.to_lowercase();
    let stem = path.rsplit_once('.').map_or(path.as_str(), |p| p.0);
    BITRATE.replace(stem, "").into_owned()
}

/// Only files that are books or audio, with covers for audio. Programs are never included.
pub fn select_media(files: &[(String, u64)], kind: Kind, wanted: &BTreeSet<Format>) -> Result<Selection, String> {
    let is_book = kind == Kind::Ebook;
    let ext = |path: &str| path.rsplit_once('.').map(|(_, e)| e.to_lowercase()).unwrap_or_default();
    let is_main = |e: &str| match Format::of_file(e) {
        Some(f) => f.is_book() == is_book,
        None => if is_book { OTHER_BOOK } else { OTHER_AUDIO }.contains(&e),
    };
    let mut main: Vec<usize> = (0..files.len()).filter(|&i| is_main(&ext(&files[i].0))).collect();
    if main.is_empty() {
        let what = if is_book { "book" } else { "audio" };
        return Err(format!("this torrent has no {what} files, so it is probably fake or packed"));
    }
    let tracks: BTreeSet<String> = main.iter().map(|&i| track_stem(&files[i].0)).collect();
    if !wanted.is_empty() {
        main.retain(|&i| Format::of_file(&ext(&files[i].0)).is_some_and(|f| wanted.contains(&f)));
        if main.is_empty() {
            let names: Vec<_> = wanted.iter().map(|f| f.label()).collect();
            return Err(format!("this torrent has no {} files", names.join(" or ")));
        }
    }
    if !is_book {
        // LibriVox offers the whole book as M4B next to the same chapters as MP3.
        if main.iter().any(|&i| ext(&files[i].0) == "mp3") {
            main.retain(|&i| !files[i].0.to_lowercase().ends_with("_librivox.m4b"));
        }
        // The same track in several formats: keep the largest, but speech gains nothing
        // from lossless files.
        let rank = |i: usize| {
            let lossless = Format::of_file(&ext(&files[i].0)) == Some(Format::Lossless);
            (kind != Kind::Audiobook || !lossless, files[i].1)
        };
        let mut by_stem: BTreeMap<String, usize> = BTreeMap::new();
        for i in main {
            let slot = by_stem.entry(track_stem(&files[i].0)).or_insert(i);
            if rank(i) > rank(*slot) {
                *slot = i;
            }
        }
        main = by_stem.into_values().collect();
        main.extend((0..files.len()).filter(|&i| {
            let (path, e) = (&files[i].0, ext(&files[i].0));
            // The Archive also draws a waveform for every track, named like the track.
            let waveform = e == "png" && tracks.len() > 1 && tracks.contains(&track_stem(path));
            (COVER.contains(&e.as_str()) && !GENERATED.is_match(path) && !waveform) || e == "cue"
        }));
        main.sort_unstable();
    }
    let bytes = main.iter().map(|&i| files[i].1).sum();
    Ok(Selection { files: main, bytes, missing: BTreeSet::new() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_formats() {
        use Format::*;
        for (t, want) in [
            ("Frank Herbert - Dune (1965) [EPUB, MOBI]", vec![Epub, Kindle]),
            ("Dune_azw3", vec![Kindle]),
            ("Artist - Album (2001) [FLAC]", vec![Lossless]),
            ("Artist - Album 320kbps", vec![Mp3]),
            ("Dune Unabridged M4B", vec![M4b]),
            ("Dune 2021 1080p", vec![]),
        ] {
            assert_eq!(formats(t), want.into_iter().collect(), "{t}");
        }
    }

    #[test]
    fn matches_creators_and_titles() {
        use TitleMatch::*;
        for (q, t, want) in [
            ("Dune", "Frank Herbert - Dune (1965) [EPUB]", Exact),
            ("Frank Herbert Dune", "Frank Herbert - Dune (1965) [EPUB]", Exact),
            ("Dune by Frank Herbert", "Frank Herbert - Dune epub", Exact),
            ("Dune", "Dune by Frank Herbert EPUB", Exact),
            ("Dune 1965", "Frank Herbert - Dune (1965) [EPUB]", Exact),
            ("Dune", "Frank Herbert - Dune Messiah [EPUB]", Loose),
            ("Dune", "Dune - Messiah", Loose),
            ("Frank Herbert", "Frank Herbert - Dune [EPUB]", Loose),
            ("Dune", "Frank Herbert - Foundation", No),
            ("1984", "George Orwell - 1984 (1949) [EPUB]", Exact),
            ("George Orwell 1984", "George Orwell - 1984", Exact),
            ("Discovery", "Daft_Punk-Discovery-CD-FLAC-2001-GRP", Exact),
            ("Daft Punk Discovery", "Daft Punk - 2001 - Discovery (Deluxe) [FLAC]", Exact),
            ("Daft Punk", "Daft Punk - Discography [FLAC]", Loose),
            ("What's the Story Morning Glory", "Oasis - (What's the Story) Morning Glory (1995) [FLAC]", Exact),
            ("Stand", "Ben E King - Stand by Me [MP3]", Loose),
            ("Stand by Me", "Ben E King - Stand by Me [MP3]", Exact),
            ("Charlotte", "Charlotte's Web epub", No),
        ] {
            assert_eq!(media_match(q, t), want, "{q} / {t}");
        }
    }

    #[test]
    fn tells_kinds_apart() {
        assert!(is_other_kind(Kind::Music, "Frank Herbert - Dune (Unabridged) MP3"));
        assert!(is_other_kind(Kind::Ebook, "Frank Herbert - Dune Audiobook"));
        assert!(is_other_kind(Kind::Audiobook, "Frank Herbert - Dune EPUB"));
        assert!(!is_other_kind(Kind::Ebook, "Dune EPUB + Audiobook"));
        assert!(!is_other_kind(Kind::Audiobook, "Dune MP3"));
        assert!(!is_other_kind(Kind::Music, "Daft Punk - Discovery"));
    }

    fn pick(names: &[(&str, u64)], kind: Kind, wanted: &[Format]) -> Result<Vec<usize>, String> {
        let files: Vec<_> = names.iter().map(|(n, s)| (n.to_string(), *s)).collect();
        select_media(&files, kind, &wanted.iter().copied().collect()).map(|s| s.files)
    }

    #[test]
    fn book_files() {
        let f = [("Dune.epub", 1), ("Dune.mobi", 2), ("Dune.exe", 3), ("Dune.mp3", 4), ("readme.txt", 5)];
        assert_eq!(pick(&f, Kind::Ebook, &[]).unwrap(), [0, 1]);
        assert_eq!(pick(&f, Kind::Ebook, &[Format::Epub]).unwrap(), [0]);
        assert!(pick(&f, Kind::Ebook, &[Format::Pdf]).unwrap_err().contains("PDF"));
        assert!(pick(&[("Dune.epub.exe", 1), ("Dune.zip", 1)], Kind::Ebook, &[]).is_err());
    }

    #[test]
    fn audio_files_exclude_programs_and_duplicates() {
        let f = [
            ("A/01 One.flac", 90),
            ("A/01 One.mp3", 9),
            ("A/02 Two.mp3", 9),
            ("A/cover.jpg", 1),
            ("A/01 One_spectrogram.png", 1),
            ("A/player.exe", 5),
            ("B/01 One.mp3", 9),
        ];
        assert_eq!(pick(&f, Kind::Music, &[]).unwrap(), [0, 2, 3, 6]);
        assert_eq!(pick(&f, Kind::Music, &[Format::Mp3]).unwrap(), [1, 2, 3, 6]);
        assert_eq!(pick(&f, Kind::Audiobook, &[]).unwrap(), [1, 2, 3, 6]);
        assert!(pick(&[("setup.exe", 1), ("cover.jpg", 1)], Kind::Music, &[]).is_err());
        let librivox =
            [("ch_01_64kb.mp3", 1), ("ch_01.mp3", 2), ("ch_01.ogg", 1), ("Book_librivox.m4b", 9), ("ch_01.png", 1)];
        assert_eq!(pick(&librivox, Kind::Audiobook, &[]).unwrap(), [1]);
        assert_eq!(pick(&librivox, Kind::Audiobook, &[Format::M4b]).unwrap(), [3]);
    }
}
