//! Search sources: the Internet Archive (built in) and any Prowlarr, Jackett or Torznab
//! indexer the user adds.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use futures::{StreamExt, stream};
use percent_encoding::{NON_ALPHANUMERIC, percent_encode};
use reqwest::header::{HeaderMap, HeaderValue};
use serde::Deserialize;

use crate::{
    config::{Config, Source, SourceKind},
    media,
    net::{Http, is_local},
    release::{Filter, Kind, Link, Release, Tag, tag},
};

#[derive(Clone, Debug, Default)]
pub struct Outcome {
    pub releases: Vec<Release>,
    pub errors: Vec<String>,
    /// Aired episodes of the wanted season, when known.
    pub expected: BTreeSet<u32>,
}

pub async fn search(http: &Http, cfg: &Config, f: &Filter) -> Outcome {
    let title = f.title.trim();
    let queries = match f.kind {
        Kind::Series => vec![format!("{title} S{:02}", f.season), format!("{title} Season {}", f.season)],
        _ => vec![title.to_owned()],
    };
    let sources: Vec<&Source> = cfg.sources.iter().filter(|s| s.enabled).collect();
    let mut out = Outcome::default();

    let archive = async {
        match cfg.internet_archive {
            true => Some(internet_archive(http, f).await.context("Internet Archive")),
            false => None,
        }
    };
    let expected = async {
        match f.kind {
            Kind::Series => aired_episodes(http, title, f.season).await.unwrap_or_else(|e| {
                tracing::info!("episode list unavailable: {e:#}");
                BTreeSet::new()
            }),
            _ => BTreeSet::new(),
        }
    };
    let (archive, expected, indexers) = tokio::join!(archive, expected, query_all(http, &sources, &queries, f.kind));
    out.expected = expected;
    for r in archive.into_iter().chain(indexers) {
        out.add(r);
    }

    // No season pack that passes the filters: look for each episode by name.
    if f.kind == Kind::Series && !sources.is_empty() {
        let (passing, _) = f.apply(&out.releases);
        if f.plan_season(&passing, &out.expected).pack.is_none() {
            let last = out.expected.last().copied().or(highest_episode(&passing, f.season)).unwrap_or(0);
            let queries: Vec<String> = (1..=last.min(60)).map(|e| format!("{title} S{:02}E{e:02}", f.season)).collect();
            for r in query_all(http, &sources, &queries, f.kind).await {
                out.add(r);
            }
        }
    }
    out.dedupe();
    out
}

impl Outcome {
    fn add(&mut self, r: Result<Vec<Release>>) {
        match r {
            Ok(v) => self.releases.extend(v),
            Err(e) => {
                let e = format!("{e:#}");
                if !self.errors.contains(&e) {
                    self.errors.push(e);
                }
            }
        }
    }

    fn dedupe(&mut self) {
        self.releases.sort_by_key(|r| std::cmp::Reverse(r.seeders));
        let mut seen = HashSet::new();
        self.releases.retain(|r| {
            seen.insert(match &r.info_hash {
                Some(h) => h.to_lowercase(),
                None => format!("{}|{}|{}", r.source, r.title, r.size),
            })
        });
    }
}

async fn query_all(http: &Http, sources: &[&Source], queries: &[String], kind: Kind) -> Vec<Result<Vec<Release>>> {
    let mut jobs: Vec<(Source, String)> = Vec::new();
    for s in sources {
        jobs.extend(queries.iter().map(|q| ((*s).clone(), q.clone())));
    }
    stream::iter(jobs)
        .map(|(s, q)| async move { query(http, &s, &q, kind).await.with_context(|| s.name.clone()) })
        .buffer_unordered(4)
        .collect()
        .await
}

fn enc(s: &str) -> String {
    percent_encode(s.as_bytes(), NON_ALPHANUMERIC).to_string()
}

pub async fn query(http: &Http, s: &Source, q: &str, kind: Kind) -> Result<Vec<Release>> {
    let base = s.url.trim().trim_end_matches('/');
    let local = is_local(&base.parse().context("the address is not valid")?);
    let cat = match kind {
        Kind::Movie => "2000",
        Kind::Series => "5000",
        Kind::Anything => "",
        Kind::Ebook => "7000",
        Kind::Audiobook => "3030",
        Kind::Music => "3000",
    };
    let mut headers = HeaderMap::new();
    if s.kind == SourceKind::Prowlarr {
        let mut key = HeaderValue::from_str(s.api_key.trim()).context("the API key is not valid")?;
        key.set_sensitive(true);
        headers.insert("X-Api-Key", key);
        let cat = if cat.is_empty() { String::new() } else { format!("&categories={cat}") };
        let url = format!("{base}/api/v1/search?type=search&limit=100&query={}{cat}", enc(q));
        return parse_prowlarr(&http.body(&url, headers, true).await?, local);
    }
    let endpoint = match s.kind {
        SourceKind::Jackett => format!("{base}/api/v2.0/indexers/all/results/torznab/api"),
        _ => base.to_owned(),
    };
    let url = format!(
        "{endpoint}{}t=search&q={}&cat={cat}&apikey={}",
        if endpoint.contains('?') { '&' } else { '?' },
        enc(q),
        enc(s.api_key.trim())
    );
    let body = http.body(&url, headers, true).await?;
    parse_torznab(&String::from_utf8_lossy(&body), &s.name, local)
}

fn link_from(url: &str, local: bool) -> Option<Link> {
    if url.starts_with("magnet:") {
        Some(Link::Magnet(url.into()))
    } else if url.starts_with("http://") || url.starts_with("https://") {
        Some(Link::Torrent { url: url.into(), local })
    } else {
        None
    }
}

pub fn parse_torznab(xml: &str, name: &str, local: bool) -> Result<Vec<Release>> {
    let doc = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}').trim())
        .context("the reply was not Torznab XML (check the address and API key)")?;
    let root = doc.root_element();
    if root.has_tag_name("error") {
        bail!("{}", root.attribute("description").unwrap_or("the indexer reported an error"));
    }
    let mut out = Vec::new();
    for item in doc.descendants().filter(|n| n.has_tag_name("item")) {
        let text = |tag: &str| {
            item.children()
                .find(|n| n.tag_name().name() == tag)
                .and_then(|n| n.text())
                .map(str::trim)
                .filter(|t| !t.is_empty())
        };
        let attr = |key: &str| {
            item.children()
                .filter(|n| n.tag_name().name() == "attr")
                .find(|n| n.attribute("name").is_some_and(|v| v.eq_ignore_ascii_case(key)))
                .and_then(|n| n.attribute("value"))
        };
        let enclosure = item.children().find(|n| n.has_tag_name("enclosure"));
        let link = attr("magneturl")
            .or(enclosure.and_then(|e| e.attribute("url")))
            .or(text("link"))
            .and_then(|l| link_from(l, local));
        let (Some(title), Some(link)) = (text("title"), link) else { continue };
        let size = text("size")
            .or(attr("size"))
            .or(enclosure.and_then(|e| e.attribute("length")))
            .and_then(|s| s.parse().ok());
        out.push(Release {
            title: title.into(),
            size: size.unwrap_or(0),
            seeders: attr("seeders").and_then(|s| s.parse().ok()),
            source: text("jackettindexer").or(text("prowlarrindexer")).unwrap_or(name).into(),
            link,
            info_hash: attr("infohash").map(str::to_lowercase),
        });
    }
    Ok(out)
}

fn parse_prowlarr(body: &[u8], local: bool) -> Result<Vec<Release>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Item {
        title: String,
        #[serde(default)]
        size: i64,
        seeders: Option<i64>,
        indexer: Option<String>,
        magnet_url: Option<String>,
        download_url: Option<String>,
        info_hash: Option<String>,
        protocol: Option<String>,
    }
    let items: Vec<Item> = serde_json::from_slice(body).context("unexpected reply from Prowlarr")?;
    Ok(items
        .into_iter()
        .filter(|i| i.protocol.as_deref().unwrap_or("torrent") == "torrent")
        .filter_map(|i| {
            Some(Release {
                link: [i.magnet_url, i.download_url].into_iter().flatten().find_map(|u| link_from(&u, local))?,
                title: i.title,
                size: i.size.max(0) as u64,
                seeders: i.seeders.map(|s| s.max(0) as u32),
                source: i.indexer.unwrap_or_else(|| "Prowlarr".into()),
                info_hash: i.info_hash.filter(|h| !h.is_empty()).map(|h| h.to_lowercase()),
            })
        })
        .collect())
}

// ---- Internet Archive ----

async fn internet_archive(http: &Http, f: &Filter) -> Result<Vec<Release>> {
    let words: Vec<String> =
        f.title.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect();
    if words.is_empty() {
        return Ok(vec![]);
    }
    let media = match f.kind {
        Kind::Anything => "(movies OR audio OR software OR texts)",
        Kind::Movie | Kind::Series => "movies",
        // Books that can only be borrowed are encrypted, so they are left out.
        Kind::Ebook => "texts AND NOT access-restricted-item:true",
        Kind::Audiobook => "audio AND collection:(librivoxaudio OR audio_bookspoetry)",
        Kind::Music => "(audio OR etree) AND NOT collection:(librivoxaudio OR audio_bookspoetry)",
    };
    // Lowercase words cannot be read as search operators such as AND or NOT.
    let name = if media::is_media(f.kind) {
        // The author or artist is a separate field there.
        let each = words.iter().filter(|w| *w != "by").map(|w| format!("(title:({w}) OR creator:({w}))"));
        each.collect::<Vec<_>>().join(" AND ")
    } else {
        format!("title:({})", words.join(" AND "))
    };
    if name.is_empty() {
        return Ok(vec![]);
    }
    let q = format!("{name} AND mediatype:{media} AND btih:*");
    let url = format!(
        "https://archive.org/advancedsearch.php?q={}&fl%5B%5D=identifier&fl%5B%5D=title&fl%5B%5D=btih\
         &fl%5B%5D=creator&fl%5B%5D=format&fl%5B%5D=item_size&sort%5B%5D=downloads+desc&rows=50&output=json",
        enc(&q)
    );
    let mut releases = parse_archive(&http.body(&url, HeaderMap::new(), false).await?, f.kind)?;
    let hashes: Vec<String> = releases.iter().filter_map(|r| r.info_hash.clone()).collect();
    let counts = scrape(http, "http://bt1.archive.org:6969/scrape", &hashes).await;
    for r in &mut releases {
        r.seeders = r.info_hash.as_ref().and_then(|h| counts.get(h)).copied();
    }
    Ok(releases)
}

/// "Austen, Jane, 1775-1817" becomes "Jane Austen".
fn plain_creator(s: &str) -> String {
    let parts: Vec<&str> =
        s.split(',').map(str::trim).filter(|p| !p.is_empty() && !p.starts_with(|c: char| c.is_ascii_digit())).collect();
    match parts[..] {
        [last, first] => format!("{first} {last}"),
        _ => parts.join(" "),
    }
}

/// Names an item like other sources do: "Creator - Title [EPUB PDF]".
fn archive_name(title: &str, creator: Option<&str>, formats: &serde_json::Value) -> String {
    let mut found = BTreeSet::new();
    for f in formats.as_array().into_iter().flatten().filter_map(|f| f.as_str()) {
        let f = f.to_lowercase();
        found.extend(match f.as_str() {
            _ if f.contains("encrypted") => None,
            "audiobook" => Some("M4B"),
            "shorten" | "wave" | "aiff" => Some("Lossless"),
            _ if f.contains("flac") => Some("Lossless"),
            _ if f.contains("mp3") => Some("MP3"),
            _ if f.contains("epub") => Some("EPUB"),
            _ if f.contains("pdf") => Some("PDF"),
            _ if f.contains("mobi") || f.contains("kindle") => Some("MOBI"),
            _ if f.starts_with("comic book") => Some("CBZ"),
            _ => None,
        });
    }
    let mut name = match creator.map(plain_creator).filter(|c| !c.is_empty()) {
        Some(c) => format!("{c} - {title}"),
        None => title.to_owned(),
    };
    if !found.is_empty() {
        name += &format!(" [{}]", found.into_iter().collect::<Vec<_>>().join(" "));
    }
    name
}

fn parse_archive(body: &[u8], kind: Kind) -> Result<Vec<Release>> {
    let v: serde_json::Value = serde_json::from_slice(body).context("unexpected reply")?;
    let docs = v["response"]["docs"].as_array().context("unexpected reply")?;
    Ok(docs
        .iter()
        .filter_map(|d| {
            // Multi-valued fields come back as arrays.
            let get = |k: &str| match &d[k] {
                serde_json::Value::Array(a) => a.first().and_then(|x| x.as_str()),
                x => x.as_str(),
            };
            let (id, title, hash) = (get("identifier")?, get("title")?, get("btih")?);
            let safe = |c: char| c.is_ascii_alphanumeric() || "._-".contains(c);
            if !id.chars().all(safe) || hash.len() != 40 {
                return None;
            }
            // The quality is often only in the identifier.
            let title = match (crate::release::resolution(title), crate::release::resolution(id)) {
                _ if media::is_media(kind) => archive_name(title, get("creator"), &d["format"]),
                (None, Some(r)) => format!("{title} {r}p"),
                _ => title.to_owned(),
            };
            Some(Release {
                title,
                size: d["item_size"].as_u64().unwrap_or(0),
                seeders: None,
                source: "Internet Archive".into(),
                link: Link::Torrent {
                    url: format!("https://archive.org/download/{id}/{id}_archive.torrent"),
                    local: false,
                },
                info_hash: Some(hash.to_lowercase()),
            })
        })
        .collect())
}

fn unhex(h: &str) -> Option<Vec<u8>> {
    (0..h.len()).step_by(2).map(|i| u8::from_str_radix(h.get(i..i + 2)?, 16).ok()).collect()
}

/// Asks a tracker how many seeders each torrent has. Hashes it does not answer for are
/// left out.
async fn scrape(http: &Http, tracker: &str, hashes: &[String]) -> HashMap<String, u32> {
    stream::iter(hashes.to_vec())
        .map(|h| async move {
            let raw = unhex(&h)?;
            let url = format!("{tracker}?info_hash={}", percent_encode(&raw, NON_ALPHANUMERIC));
            let body = http.body(&url, HeaderMap::new(), false).await.ok()?;
            Some((h, scraped_seeders(&body, &raw)?))
        })
        .buffer_unordered(8)
        .filter_map(|x| async { x })
        .collect()
        .await
}

fn scraped_seeders(body: &[u8], hash: &[u8]) -> Option<u32> {
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    let entry = &body[find(body, hash)? + hash.len()..];
    let key = b"8:completei";
    let digits = &entry[find(entry, key)? + key.len()..];
    let end = digits.iter().position(|b| *b == b'e')?;
    std::str::from_utf8(&digits[..end]).ok()?.parse().ok()
}

// ---- Episode list ----

/// Which episodes of a season have aired, from TVmaze. This is how gaps are noticed.
async fn aired_episodes(http: &Http, title: &str, season: u32) -> Result<BTreeSet<u32>> {
    let url = format!("https://api.tvmaze.com/singlesearch/shows?q={}&embed=episodes", enc(title));
    let body = http.body(&url, HeaderMap::new(), false).await?;
    parse_tvmaze(&body, title, season, &today())
}

fn parse_tvmaze(body: &[u8], title: &str, season: u32, today: &str) -> Result<BTreeSet<u32>> {
    let v: serde_json::Value = serde_json::from_slice(body)?;
    let name = v["name"].as_str().unwrap_or("");
    if crate::release::title_match(title, name) != crate::release::TitleMatch::Exact {
        bail!("closest match was \"{name}\"");
    }
    Ok(v["_embedded"]["episodes"]
        .as_array()
        .context("no episode list")?
        .iter()
        .filter(|e| e["season"].as_u64() == Some(season.into()))
        .filter(|e| e["airdate"].as_str().is_some_and(|d| !d.is_empty() && d <= today))
        .filter_map(|e| e["number"].as_u64().map(|n| n as u32))
        .collect())
}

/// Today's UTC date as YYYY-MM-DD.
fn today() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    date_from_days((secs / 86_400) as i64)
}

/// Howard Hinnant's days-to-civil algorithm.
fn date_from_days(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, m) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    format!("{:04}-{m:02}-{d:02}", yoe + era * 400 + i64::from(m <= 2))
}

/// Highest episode seen in search results, for shows with no known episode list.
fn highest_episode(releases: &[Release], season: u32) -> Option<u32> {
    releases
        .iter()
        .filter_map(|r| match tag(&r.title) {
            Some(Tag::Episodes(s, _, b)) if s == season => Some(b),
            _ => None,
        })
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_torznab() {
        let xml = r#"<?xml version="1.0"?><rss xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>
          <item><title>A S01</title><size>5</size><link>http://127.0.0.1/dl</link><jackettindexer id="x">X</jackettindexer>
            <torznab:attr name="seeders" value="12"/><torznab:attr name="magneturl" value="magnet:?xt=urn:btih:aa"/></item>
          <item><title>B</title><enclosure url="http://127.0.0.1/b.torrent" length="7"/></item>
          <item><title>no link</title></item></channel></rss>"#;
        let r = parse_torznab(xml, "Mine", true).unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].seeders, r[0].size, r[0].source.as_str()), (Some(12), 5, "X"));
        assert!(matches!(r[0].link, Link::Magnet(_)));
        assert_eq!((r[1].seeders, r[1].size), (None, 7));
        let e = parse_torznab(r#"<error code="100" description="Invalid API Key"/>"#, "M", true);
        assert!(e.unwrap_err().to_string().contains("Invalid API Key"));
    }

    #[test]
    fn parses_prowlarr() {
        let j = br#"[{"title":"A","size":9,"seeders":3,"indexer":"I","downloadUrl":"http://localhost/x","protocol":"torrent"},
                     {"title":"nzb","size":9,"downloadUrl":"http://localhost/y","protocol":"usenet"}]"#;
        let r = parse_prowlarr(j, true).unwrap();
        assert_eq!((r.len(), r[0].seeders), (1, Some(3)));
    }

    #[test]
    fn names_archive_books_like_other_sources() {
        let j = format!(
            r#"{{"response":{{"docs":[{{"identifier":"x","title":"Pride and prejudice","btih":"{}","item_size":5,
            "creator":["Austen, Jane, 1775-1817","Thomson, Hugh"],"format":["EPUB","Text PDF","ACS Encrypted EPUB","JPEG"]}},
            {{"identifier":"y","title":"Pride and Prejudice","btih":"{0}","creator":"Jane Austen",
            "format":["Audiobook","64Kbps MP3"]}}]}}}}"#,
            "a".repeat(40)
        );
        let r = parse_archive(j.as_bytes(), Kind::Ebook).unwrap();
        assert_eq!(r[0].title, "Jane Austen - Pride and prejudice [EPUB PDF]");
        assert_eq!(r[1].title, "Jane Austen - Pride and Prejudice [M4B MP3]");
        assert_eq!(parse_archive(j.as_bytes(), Kind::Movie).unwrap()[0].title, "Pride and prejudice");
    }

    #[test]
    fn reads_scrape_reply() {
        let hash = [7u8; 20];
        let mut b = b"d5:filesd20:".to_vec();
        b.extend(hash);
        b.extend(b"d8:completei42e10:downloadedi0e10:incompletei8eeee");
        assert_eq!(scraped_seeders(&b, &hash), Some(42));
        assert_eq!(scraped_seeders(&b, &[8u8; 20]), None);
    }

    #[test]
    fn counts_only_aired_episodes() {
        let j = br#"{"name":"Show","_embedded":{"episodes":[
            {"season":2,"number":1,"airdate":"2020-01-01"},{"season":2,"number":2,"airdate":"2099-01-01"},
            {"season":2,"number":null,"airdate":"2020-01-01"},{"season":1,"number":9,"airdate":"2019-01-01"}]}}"#;
        assert_eq!(parse_tvmaze(j, "show", 2, "2026-01-01").unwrap(), [1].into());
        assert!(parse_tvmaze(j, "another", 2, "2026-01-01").is_err());
    }

    #[test]
    fn dates() {
        assert_eq!(date_from_days(0), "1970-01-01");
        assert_eq!(date_from_days(11_016), "2000-02-29");
        assert_eq!(date_from_days(20_810), "2026-12-23");
    }
}
