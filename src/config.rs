use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{media::Format, release::Kind};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
    Prowlarr,
    Jackett,
    Torznab,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Source {
    pub kind: SourceKind,
    pub name: String,
    pub url: String,
    pub api_key: String,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Set once the legal notice has been accepted, so it is shown only once.
    pub legal_accepted: bool,
    pub download_dir: PathBuf,
    /// Adapter name. `None` means use whichever VPN is connected.
    pub vpn_adapter: Option<String>,
    /// 0 picks a random port. Set this when the VPN gives you a forwarded port.
    pub listen_port: u16,
    /// Stop seeding once uploaded / size reaches this. 0 stops when the download is done.
    pub seed_ratio: f64,
    pub internet_archive: bool,
    pub sources: Vec<Source>,
    // Last used search options.
    pub kind: Kind,
    pub max_gb: f64,
    pub limit_size: bool,
    pub resolutions: Vec<u32>,
    /// Chosen formats, remembered separately for each kind.
    pub formats: Vec<(Kind, Format)>,
    pub min_seeders: u32,
}

impl Config {
    pub fn formats_for(&self, kind: Kind) -> BTreeSet<Format> {
        self.formats.iter().filter(|f| f.0 == kind).map(|f| f.1).collect()
    }
}

impl Default for Config {
    fn default() -> Self {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
        Self {
            legal_accepted: false,
            download_dir: PathBuf::from(home.unwrap_or_default()).join("Downloads").join("Seedhound"),
            vpn_adapter: None,
            listen_port: 0,
            seed_ratio: 1.0,
            internet_archive: true,
            sources: vec![],
            kind: Kind::Movie,
            max_gb: 10.0,
            limit_size: true,
            resolutions: vec![1080],
            formats: vec![],
            min_seeders: 10,
        }
    }
}

/// Settings and session state live here. SEEDHOUND_DATA overrides it for portable use.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SEEDHOUND_DATA") {
        return dir.into();
    }
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("Seedhound")
}

/// Reads a JSON file. A damaged file is kept as `.bad` instead of being overwritten.
pub fn load<T: DeserializeOwned + Default>(path: &Path) -> T {
    let Ok(bytes) = std::fs::read(path) else {
        return T::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_else(|e| {
        tracing::warn!("{} is damaged: {e}", path.display());
        let _ = std::fs::rename(path, path.with_extension("bad"));
        T::default()
    })
}

pub fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Write then rename, so a crash cannot leave half a file.
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    std::fs::rename(&tmp, path).with_context(|| format!("could not save {}", path.display()))
}

/// Looks for Prowlarr and Jackett installed on this PC and reads their local API keys.
pub fn detect_sources() -> Vec<Source> {
    let base = PathBuf::from(std::env::var_os("ProgramData").unwrap_or_default());
    let mut out = Vec::new();
    if let Ok(xml) = std::fs::read_to_string(base.join("Prowlarr").join("config.xml")) {
        out.extend(prowlarr_from_config(&xml));
    }
    if let Ok(json) = std::fs::read_to_string(base.join("Jackett").join("ServerConfig.json")) {
        out.extend(jackett_from_config(&json));
    }
    out
}

fn prowlarr_from_config(xml: &str) -> Option<Source> {
    let doc = roxmltree::Document::parse(xml.trim_start_matches('\u{feff}')).ok()?;
    let get = |tag| doc.descendants().find(|n| n.has_tag_name(tag)).and_then(|n| n.text());
    let base = get("UrlBase").unwrap_or("").trim_matches('/');
    Some(Source {
        kind: SourceKind::Prowlarr,
        name: "Prowlarr".into(),
        url: format!("http://127.0.0.1:{}/{base}", get("Port").unwrap_or("9696")).trim_end_matches('/').into(),
        api_key: get("ApiKey")?.into(),
        enabled: true,
    })
}

fn jackett_from_config(json: &str) -> Option<Source> {
    let v: serde_json::Value = serde_json::from_str(json.trim_start_matches('\u{feff}')).ok()?;
    let base = v["BasePathOverride"].as_str().unwrap_or("").trim_matches('/');
    Some(Source {
        kind: SourceKind::Jackett,
        name: "Jackett".into(),
        url: format!("http://127.0.0.1:{}/{base}", v["Port"].as_u64().unwrap_or(9117)).trim_end_matches('/').into(),
        api_key: v["APIKey"].as_str()?.into(),
        enabled: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_settings_from_before_formats_existed() {
        let old = r#"{"kind":"Series","resolutions":[720],"min_seeders":3}"#;
        let mut c: Config = serde_json::from_str(old).unwrap();
        assert_eq!((c.kind, c.min_seeders, c.formats.len()), (Kind::Series, 3, 0));
        assert!(!c.legal_accepted);
        c.formats = vec![(Kind::Music, Format::Mp3)];
        let c: Config = serde_json::from_slice(&serde_json::to_vec(&c).unwrap()).unwrap();
        assert_eq!(c.formats_for(Kind::Music), [Format::Mp3].into());
        assert!(c.formats_for(Kind::Audiobook).is_empty());
    }

    #[test]
    fn reads_indexer_configs() {
        let p = prowlarr_from_config("<Config><Port>9697</Port><UrlBase></UrlBase><ApiKey>k</ApiKey></Config>");
        assert_eq!(p.unwrap().url, "http://127.0.0.1:9697");
        let j = jackett_from_config(r#"{"Port":9117,"APIKey":"z","BasePathOverride":"/jackett"}"#).unwrap();
        assert_eq!((j.url.as_str(), j.api_key.as_str()), ("http://127.0.0.1:9117/jackett", "z"));
    }
}
