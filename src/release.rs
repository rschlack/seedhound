//! Understands torrent names: resolution, season, episodes. Filters results and works out
//! how to get a complete season.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::media::{self, Format};

pub const GB: f64 = 1_000_000_000.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Link {
    Magnet(String),
    /// `local` is set when it came from an indexer running on the user's own network.
    Torrent {
        url: String,
        local: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Release {
    pub title: String,
    pub size: u64,
    /// `None` when the source could not tell us.
    pub seeders: Option<u32>,
    pub source: String,
    pub link: Link,
    pub info_hash: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Movie,
    Series,
    Anything,
    Ebook,
    Audiobook,
    Music,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tag {
    /// Season, first and last episode.
    Episodes(u32, u32, u32),
    /// First and last season.
    Seasons(u32, u32),
    CompleteSeries,
}

pub(crate) fn re(s: &str) -> Regex {
    Regex::new(&format!("(?i){s}")).expect("valid regex")
}

static EPISODE: LazyLock<Regex> =
    LazyLock::new(|| re(r"\bS(\d{1,2})[ ._-]?E(\d{1,3})(?:[ ._]?-[ ._]?E?(\d{1,3})\b|E(\d{1,3})\b)?"));
static EPISODE_X: LazyLock<Regex> = LazyLock::new(|| re(r"\b(\d{1,2})x(\d{2,3})\b"));
static SEASONS: LazyLock<Regex> =
    LazyLock::new(|| re(r"\bS(?:easons?[ ._]?)?(\d{1,2})[ ._]?(?:-|to|thru)[ ._]?(?:S(?:eason[ ._]?)?)?(\d{1,2})\b"));
static SEASON: LazyLock<Regex> = LazyLock::new(|| re(r"\bS(?:eason[ ._]?)?(\d{1,2})\b"));
static COMPLETE: LazyLock<Regex> = LazyLock::new(|| re(r"\bcomplete[ ._](?:tv[ ._])?series\b"));
static RES: LazyLock<Regex> =
    LazyLock::new(|| re(r"\b(?:(2160|1440|1080|720|576|540|480)[pi]|(4k|uhd)|(dvdrip|dvd)|(full[ ._]?hd|fhd))\b"));
pub(crate) static YEAR: LazyLock<Regex> = LazyLock::new(|| re(r"\b(?:19\d\d|20[0-3]\d)\b"));

/// `None` when the name does not say. Values are 480, 720, 1080 or 2160.
pub fn resolution(title: &str) -> Option<u32> {
    let title = title.replace('_', " ");
    let c = RES.captures(&title)?;
    if c.get(2).is_some() {
        return Some(2160);
    }
    if c.get(3).is_some() {
        return Some(480);
    }
    if c.get(4).is_some() {
        return Some(1080);
    }
    Some(match c[1].parse().ok()? {
        2160 => 2160,
        1440 | 1080 => 1080,
        720 => 720,
        _ => 480,
    })
}

fn find_tag(title: &str) -> Option<(usize, Tag)> {
    let n = |m: Option<regex::Match>| m.and_then(|m| m.as_str().parse::<u32>().ok());
    if let Some(c) = EPISODE.captures(title) {
        let (s, a) = (n(c.get(1))?, n(c.get(2))?);
        let b = n(c.get(3)).or(n(c.get(4))).filter(|&b| b >= a).unwrap_or(a);
        return Some((c.get(0)?.start(), Tag::Episodes(s, a, b)));
    }
    if let Some(c) = SEASONS.captures(title) {
        let (a, b) = (n(c.get(1))?, n(c.get(2))?);
        if a < b {
            return Some((c.get(0)?.start(), Tag::Seasons(a, b)));
        }
    }
    if let Some(c) = SEASON.captures(title) {
        let s = n(c.get(1))?;
        return Some((c.get(0)?.start(), Tag::Seasons(s, s)));
    }
    if let Some(c) = EPISODE_X.captures(title) {
        let (s, e) = (n(c.get(1))?, n(c.get(2))?);
        return Some((c.get(0)?.start(), Tag::Episodes(s, e, e)));
    }
    COMPLETE.find(title).map(|m| (m.start(), Tag::CompleteSeries))
}

pub fn tag(title: &str) -> Option<Tag> {
    find_tag(&title.replace('_', " ")).map(|t| t.1)
}

pub(crate) fn words(s: &str) -> Vec<String> {
    s.to_lowercase()
        .replace(['\'', '’'], "")
        .replace('&', " and ")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TitleMatch {
    No,
    /// Contains every word. Shown in the list but never picked automatically.
    Loose,
    /// The name is this title and nothing else.
    Exact,
}

pub fn title_match(query: &str, title: &str) -> TitleMatch {
    let mut want = words(query);
    // "Dune 2021" means the 2021 film. A title that is only a year ("1917") stays a title.
    let want_year = match want.last() {
        Some(w) if want.len() > 1 && YEAR.is_match(w) => want.pop(),
        _ => None,
    };
    if want.is_empty() {
        return TitleMatch::No;
    }
    let title = title.replace('_', " ");
    let all = words(&title);
    if !want.iter().chain(want_year.iter()).all(|w| all.contains(w)) {
        return TitleMatch::No;
    }
    // Drop a leading "[Group]" and everything from the season or quality marker onwards.
    let body = match title.trim_start().strip_prefix('[').and_then(|t| t.split_once(']')) {
        Some((_, t)) if !t.trim().is_empty() => t,
        _ => &title,
    };
    let end = [find_tag(body).map(|t| t.0), RES.find(body).map(|m| m.start())]
        .into_iter()
        .flatten()
        .min()
        .unwrap_or(body.len());
    let mut name = words(&body[..end]);
    // The year ends the name, except when it is part of the title that was asked for.
    if let Some(i) = name.iter().enumerate().skip(1).position(|(i, w)| YEAR.is_match(w) && want.get(i) != Some(w)) {
        name.truncate(i + 1);
    }
    while name.len() > want.len() && matches!(name.last().map(String::as_str), Some("us" | "uk" | "complete" | "the")) {
        name.pop();
    }
    if name == want { TitleMatch::Exact } else { TitleMatch::Loose }
}

#[derive(Clone, Debug)]
pub struct Filter {
    pub kind: Kind,
    pub title: String,
    pub season: u32,
    /// For a series this is the limit for the whole season.
    pub max_gb: Option<f64>,
    /// Empty means any.
    pub resolutions: BTreeSet<u32>,
    /// For books and audio, instead of a resolution. Empty means any.
    pub formats: BTreeSet<Format>,
    pub min_seeders: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reject {
    Title,
    Season,
    Media,
    Seeders,
    Resolution,
    Format,
    Size,
}

impl Reject {
    pub fn label(self) -> &'static str {
        match self {
            Self::Title => "different title",
            Self::Season => "other season",
            Self::Media => "another kind of media",
            Self::Seeders => "too few seeders",
            Self::Resolution => "wrong resolution",
            Self::Format => "other or unknown format",
            Self::Size => "too large",
        }
    }
}

impl Filter {
    pub fn max_bytes(&self) -> Option<u64> {
        self.max_gb.map(|g| (g * GB) as u64)
    }

    pub fn check(&self, r: &Release) -> Result<(), Reject> {
        if self.title_match(&r.title) == TitleMatch::No {
            return Err(Reject::Title);
        }
        if media::is_other_kind(self.kind, &r.title) {
            return Err(Reject::Media);
        }
        let tag = tag(&r.title);
        let mut size = r.size;
        match self.kind {
            Kind::Series => match tag {
                Some(Tag::Episodes(s, ..)) if s == self.season => {}
                Some(Tag::Seasons(a, b)) if (a..=b).contains(&self.season) => {
                    // Only the wanted season is downloaded from a multi-season pack, so
                    // estimate. The exact size is checked again before downloading.
                    size /= u64::from(b - a + 1);
                }
                _ => return Err(Reject::Season),
            },
            Kind::Movie if tag.is_some() => return Err(Reject::Title),
            _ => {}
        }
        if self.min_seeders > 0 && r.seeders.unwrap_or(0) < self.min_seeders {
            return Err(Reject::Seeders);
        }
        if media::is_media(self.kind) {
            if !self.formats.is_empty() && self.formats.is_disjoint(&media::formats(&r.title)) {
                return Err(Reject::Format);
            }
        } else if !self.resolutions.is_empty() && !resolution(&r.title).is_some_and(|x| self.resolutions.contains(&x)) {
            return Err(Reject::Resolution);
        }
        // An unknown size cannot be shown to fit, so it is rejected when a limit is set.
        if self.max_bytes().is_some_and(|max| size == 0 || size > max) {
            return Err(Reject::Size);
        }
        Ok(())
    }

    /// Splits results into those that pass (most seeders first) and counts of the rest.
    pub fn apply(&self, all: &[Release]) -> (Vec<Release>, BTreeMap<Reject, usize>) {
        let (mut ok, mut hidden) = (Vec::new(), BTreeMap::new());
        for r in all {
            match self.check(r) {
                Ok(()) => ok.push(r.clone()),
                Err(why) => *hidden.entry(why).or_default() += 1,
            }
        }
        ok.sort_by_key(|r| std::cmp::Reverse(r.seeders));
        (ok, hidden)
    }

    /// The most shared result whose name is exactly what was asked for.
    pub fn best(&self, passing: &[Release]) -> Option<Release> {
        passing.iter().find(|r| self.exact(r)).cloned()
    }

    fn exact(&self, r: &Release) -> bool {
        self.title_match(&r.title) == TitleMatch::Exact
    }

    fn title_match(&self, title: &str) -> TitleMatch {
        match media::is_media(self.kind) {
            true => media::media_match(&self.title, title),
            false => title_match(&self.title, title),
        }
    }

    /// `passing` must come from [`Filter::apply`]. `expected` is every aired episode, or
    /// empty if unknown.
    pub fn plan_season(&self, passing: &[Release], expected: &BTreeSet<u32>) -> SeasonPlan {
        let mut options: BTreeMap<u32, Vec<&Release>> = BTreeMap::new();
        let mut pack = None;
        for r in passing.iter().filter(|r| self.exact(r)) {
            match tag(&r.title) {
                Some(Tag::Seasons(..)) => pack = pack.or(Some(r)),
                Some(Tag::Episodes(_, a, b)) if a == b => options.entry(a).or_default().push(r),
                Some(Tag::Episodes(_, a, b))
                    if !expected.is_empty() && expected.iter().all(|e| (a..=b).contains(e)) =>
                {
                    pack = pack.or(Some(r));
                }
                _ => {}
            }
        }
        // Most shared option for each episode first.
        let mut picks: BTreeMap<u32, &Release> = options.iter().map(|(e, v)| (*e, v[0])).collect();
        if pack.is_none()
            && let Some(max) = self.max_bytes()
        {
            // Over the limit: swap in smaller versions, giving up the fewest seeders per
            // byte saved, until it fits.
            while picks.values().map(|r| r.size).sum::<u64>() > max {
                let swap = picks
                    .iter()
                    .flat_map(|(e, cur)| options[e].iter().map(move |alt| (*e, *cur, *alt)))
                    .filter(|(_, cur, alt)| alt.size < cur.size)
                    .min_by(|x, y| {
                        let cost = |(_, cur, alt): &(u32, &Release, &Release)| {
                            let lost = cur.seeders.unwrap_or(0).saturating_sub(alt.seeders.unwrap_or(0));
                            f64::from(lost) / (cur.size - alt.size) as f64
                        };
                        cost(x).total_cmp(&cost(y))
                    });
                match swap {
                    Some((e, _, alt)) => drop(picks.insert(e, alt)),
                    None => break,
                }
            }
        }
        let missing = match pack {
            Some(_) => BTreeSet::new(),
            None => expected.iter().copied().filter(|e| !picks.contains_key(e)).collect(),
        };
        let size = match pack {
            Some(p) => p.size,
            None => picks.values().map(|r| r.size).sum(),
        };
        SeasonPlan {
            over_limit: pack.is_none() && self.max_bytes().is_some_and(|m| size > m),
            pack: pack.cloned(),
            episodes: picks.into_iter().map(|(e, r)| (e, r.clone())).collect(),
            expected: expected.clone(),
            missing,
            size,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SeasonPlan {
    /// One torrent with the whole season. When set, `episodes` only fills its gaps.
    pub pack: Option<Release>,
    pub episodes: BTreeMap<u32, Release>,
    pub expected: BTreeSet<u32>,
    pub missing: BTreeSet<u32>,
    pub size: u64,
    pub over_limit: bool,
}

// ---- Choosing files inside a torrent ----

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Select {
    All,
    Movie,
    Season {
        season: u32,
        expected: BTreeSet<u32>,
    },
    /// Books or audio. No formats means any.
    Media {
        kind: Kind,
        formats: BTreeSet<Format>,
    },
}

#[derive(Debug, Default, PartialEq)]
pub struct Selection {
    pub files: Vec<usize>,
    pub bytes: u64,
    /// Expected episodes that this torrent does not contain.
    pub missing: BTreeSet<u32>,
}

const VIDEO: &[&str] =
    &["mkv", "mp4", "avi", "m4v", "mov", "wmv", "mpg", "mpeg", "ts", "m2ts", "webm", "ogv", "flv", "vob"];
const SUBTITLE: &[&str] = &["srt", "sub", "idx", "ass", "ssa", "vtt", "sup"];

static LEADING_EP: LazyLock<Regex> = LazyLock::new(|| re(r"(?:^|\bE|\bEp(?:isode)?[ ._]?)(\d{1,3})\b"));
static SAMPLE: LazyLock<Regex> = LazyLock::new(|| re(r"\bsample\b"));

/// `files` are (path with '/' separators, length). Except for `Select::All`, only files of
/// the wanted kind are chosen, so programs hidden in a fake movie are never downloaded.
pub fn select_files(files: &[(String, u64)], select: &Select) -> Result<Selection, String> {
    let is = |path: &str, list: &[&str]| {
        path.rsplit_once('.').is_some_and(|(_, e)| list.contains(&e.to_lowercase().as_str()))
    };
    let mut out = Selection::default();
    let mut found = BTreeSet::new();
    let (mut videos, mut unnamed) = (0, 0);
    match select {
        Select::Media { kind, formats } => return media::select_media(files, *kind, formats),
        Select::All => out.files = (0..files.len()).collect(),
        Select::Movie => {
            // The Internet Archive stores the same film in several formats: keep the largest.
            let mut by_stem: BTreeMap<String, usize> = BTreeMap::new();
            for (i, (path, len)) in files.iter().enumerate() {
                if is(path, SUBTITLE) {
                    out.files.push(i);
                } else if is(path, VIDEO) && !SAMPLE.is_match(path) {
                    let stem = path.rsplit_once('.').map_or(path.as_str(), |p| p.0).to_lowercase();
                    let stem = stem.trim_end_matches(".ia").trim_end_matches("_512kb").to_owned();
                    let slot = by_stem.entry(stem).or_insert(i);
                    if *len > files[*slot].1 {
                        *slot = i;
                    }
                }
            }
            videos = by_stem.len();
            out.files.extend(by_stem.into_values());
            out.files.sort_unstable();
        }
        Select::Season { season, expected } => {
            let seasons_seen: BTreeSet<u32> = files
                .iter()
                .filter_map(|(p, _)| match tag(p) {
                    Some(Tag::Episodes(s, ..)) => Some(s),
                    Some(Tag::Seasons(a, b)) if a == b => Some(a),
                    _ => None,
                })
                .collect();
            for (i, (path, _)) in files.iter().enumerate() {
                let video = is(path, VIDEO) && !SAMPLE.is_match(path);
                if !video && !is(path, SUBTITLE) {
                    continue;
                }
                let name = path.rsplit('/').next().unwrap_or(path);
                let (in_season, eps) = match tag(name) {
                    Some(Tag::Episodes(s, a, b)) => (s == *season, Some((a, b))),
                    _ => {
                        let in_season = match path.rsplit_once('/').and_then(|(dir, _)| tag(dir)) {
                            Some(Tag::Seasons(a, b)) if a == b => a == *season,
                            // No season in the path: fine if nothing suggests another one.
                            _ => seasons_seen.iter().all(|s| s == season),
                        };
                        let ep = LEADING_EP.captures(name).and_then(|c| c[1].parse().ok());
                        (in_season, ep.map(|e| (e, e)))
                    }
                };
                if !in_season {
                    continue;
                }
                out.files.push(i);
                if video {
                    videos += 1;
                    match eps {
                        Some((a, b)) => found.extend(a..=b),
                        None => unnamed += 1,
                    }
                }
            }
            // With unnumbered files we cannot say what is missing; trust the count instead.
            if videos < expected.len() || unnamed == 0 {
                out.missing = expected.difference(&found).copied().collect();
            }
        }
    }
    if *select != Select::All && videos == 0 {
        return Err("this torrent has no matching video files, so it is probably fake or packed".into());
    }
    out.bytes = out.files.iter().map(|&i| files[i].1).sum();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(title: &str, gb: f64, seeders: u32) -> Release {
        Release {
            title: title.into(),
            size: (gb * GB) as u64,
            seeders: Some(seeders),
            source: "test".into(),
            link: Link::Magnet(String::new()),
            info_hash: None,
        }
    }

    fn filter(kind: Kind, title: &str) -> Filter {
        Filter {
            kind,
            title: title.into(),
            season: 2,
            max_gb: None,
            resolutions: BTreeSet::new(),
            formats: BTreeSet::new(),
            min_seeders: 0,
        }
    }

    #[test]
    fn reads_tags() {
        for (t, want) in [
            ("Show.S02E05.1080p.WEB", Some(Tag::Episodes(2, 5, 5))),
            ("Show S02E01-E10 720p", Some(Tag::Episodes(2, 1, 10))),
            ("Show S02E01-10", Some(Tag::Episodes(2, 1, 10))),
            ("Show.S02E01E02.mkv", Some(Tag::Episodes(2, 1, 2))),
            ("Show S01E01-720p", Some(Tag::Episodes(1, 1, 1))),
            ("Show S01E01-1080p", Some(Tag::Episodes(1, 1, 1))),
            ("Show 2x05", Some(Tag::Episodes(2, 5, 5))),
            ("Show_S02E05_x264", Some(Tag::Episodes(2, 5, 5))),
            ("Show.S02.COMPLETE.1080p", Some(Tag::Seasons(2, 2))),
            ("Show Season 2 1080p", Some(Tag::Seasons(2, 2))),
            ("Show S01-S05 1080p", Some(Tag::Seasons(1, 5))),
            ("Show Seasons 1-5", Some(Tag::Seasons(1, 5))),
            ("Show Season 1 to 3", Some(Tag::Seasons(1, 3))),
            ("Show The Complete Series", Some(Tag::CompleteSeries)),
            ("Some Movie 2020 1920x1080 x264", None),
        ] {
            assert_eq!(tag(t), want, "{t}");
        }
    }

    #[test]
    fn reads_resolution() {
        for (t, want) in [
            ("A.2160p.x", Some(2160)),
            ("A 4K HDR", Some(2160)),
            ("Night.Of.The.Living.Dead_1080p", Some(1080)),
            ("A 720p", Some(720)),
            ("A DVDRip", Some(480)),
            ("A (1968) English FULL HD", Some(1080)),
            ("A 1080", None),
        ] {
            assert_eq!(resolution(t), want, "{t}");
        }
    }

    #[test]
    fn matches_titles() {
        use TitleMatch::*;
        for (q, t, want) in [
            ("The Office", "The.Office.US.S02.1080p", Exact),
            ("The Office", "[Grp] The Office (2005) S02", Exact),
            ("The Office", "The.Office.Tour.S02", Loose),
            ("The Office", "Officer S02", No),
            ("Dune 2021", "Dune.2021.1080p.BluRay", Exact),
            ("Dune 2021", "Dune.1984.1080p.BluRay", No),
            ("Dune", "Dune.Part.Two.2024.1080p", Loose),
            ("Blade Runner 2049", "Blade.Runner.2049.2017.2160p", Exact),
            ("1917", "1917.2019.1080p", Exact),
            ("2001 A Space Odyssey", "2001.A.Space.Odyssey.1968.1080p", Exact),
            ("Schitt's Creek", "Schitts.Creek.S02", Exact),
        ] {
            assert_eq!(title_match(q, t), want, "{q} / {t}");
        }
    }

    #[test]
    fn filters_and_ranks() {
        let mut f = filter(Kind::Movie, "Dune 2021");
        f.max_gb = Some(10.0);
        f.min_seeders = 50;
        f.resolutions = [1080].into();
        let mut unknown = rel("Dune 2021 1080p u", 5.0, 0);
        unknown.seeders = None;
        let (ok, hidden) = f.apply(&[
            rel("Dune 2021 1080p a", 8.0, 60),
            rel("Dune 2021 1080p b", 9.0, 900),
            rel("Dune 2021 1080p c", 11.0, 9000),
            rel("Dune 2021 2160p", 9.0, 900),
            rel("Dune 2021 1080p d", 5.0, 49),
            rel("Dune 2021 1080p e", 0.0, 500),
            unknown,
        ]);
        assert_eq!(ok.iter().map(|r| r.seeders.unwrap()).collect::<Vec<_>>(), [900, 60]);
        assert_eq!(hidden[&Reject::Size], 2);
        assert_eq!(hidden[&Reject::Seeders], 2);
        assert_eq!(hidden[&Reject::Resolution], 1);
    }

    #[test]
    fn filters_books_by_format_not_resolution() {
        let mut f = filter(Kind::Ebook, "Dune");
        f.resolutions = [1080].into();
        f.formats = [Format::Epub].into();
        let (ok, hidden) = f.apply(&[
            rel("Frank Herbert - Dune Messiah [EPUB]", 0.1, 900),
            rel("Frank Herbert - Dune [EPUB]", 0.1, 60),
            rel("Frank Herbert - Dune [PDF]", 0.1, 60),
            rel("Frank Herbert - Dune", 0.1, 60),
            rel("Frank Herbert - Dune Audiobook MP3", 0.1, 60),
        ]);
        assert_eq!(ok.len(), 2);
        assert_eq!((hidden[&Reject::Format], hidden[&Reject::Media]), (2, 1));
        assert_eq!(f.best(&ok).unwrap().title, "Frank Herbert - Dune [EPUB]");
    }

    #[test]
    fn prefers_a_season_pack() {
        let f = filter(Kind::Series, "Show");
        let expected: BTreeSet<u32> = (1..=3).collect();
        let (ok, _) = f.apply(&[
            rel("Show S02E01 1080p", 1.0, 999),
            rel("Show S02 1080p", 9.0, 80),
            rel("Show Tour S02 1080p", 9.0, 5000),
            rel("Show S03 1080p", 9.0, 5000),
        ]);
        let p = f.plan_season(&ok, &expected);
        assert_eq!(p.pack.unwrap().title, "Show S02 1080p");
    }

    #[test]
    fn builds_a_season_from_episodes_within_the_limit() {
        let mut f = filter(Kind::Series, "Show");
        f.max_gb = Some(6.0);
        let all = [
            rel("Show S02E01 a", 4.0, 900),
            rel("Show S02E01 b", 1.0, 100),
            rel("Show S02E02 a", 3.0, 500),
            rel("Show S02E02 b", 2.0, 490),
            rel("Show S02E04 a", 1.0, 50),
        ];
        let (ok, _) = f.apply(&all);
        let p = f.plan_season(&ok, &(1..=4).collect());
        assert!(!p.over_limit && p.size <= f.max_bytes().unwrap(), "{p:?}");
        assert_eq!(p.missing, [3].into());
        assert_eq!(p.episodes.len(), 3);
        f.max_gb = Some(4.0);
        let (ok, _) = f.apply(&all);
        assert!(!f.plan_season(&ok, &BTreeSet::new()).over_limit);
        f.max_gb = Some(3.5);
        let (ok, _) = f.apply(&all);
        assert!(f.plan_season(&ok, &BTreeSet::new()).over_limit);
    }

    fn files(names: &[&str]) -> Vec<(String, u64)> {
        names.iter().map(|n| (n.to_string(), 10)).collect()
    }

    #[test]
    fn picks_one_season_from_a_multi_season_pack() {
        let f = files(&[
            "S01/Show.S01E01.mkv",
            "S02/Show.S02E01.mkv",
            "S02/Show.S02E01.en.srt",
            "S02/Show.S02E03.mkv",
            "S02/codec.exe",
            "Season 2/04 - Finale.mkv",
        ]);
        let sel = Select::Season { season: 2, expected: (1..=4).collect() };
        let s = select_files(&f, &sel).unwrap();
        assert_eq!(s.files, [1, 2, 3, 5]);
        assert_eq!(s.missing, [2].into());
        assert_eq!(s.bytes, 40);
    }

    #[test]
    fn movie_files_exclude_programs_and_duplicates() {
        let mut f = files(&["film.mp4", "film_512kb.mp4", "film.ogv", "film.srt", "setup.exe", "Sample/sample.mkv"]);
        f[2].1 = 99;
        assert_eq!(select_files(&f, &Select::Movie).unwrap().files, [2, 3]);
        assert!(select_files(&files(&["movie.exe", "readme.txt"]), &Select::Movie).is_err());
    }
}
