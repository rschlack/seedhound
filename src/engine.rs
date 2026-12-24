//! Runs the torrent session on the VPN adapter and shuts it down the moment that adapter
//! goes away or changes address.
//!
//! Two layers protect the user's address. Every socket is bound to the VPN adapter, so
//! Windows itself refuses to send through another one. On top of that, a check every
//! second stops the session when the VPN drops and starts a new one when it returns.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    net::Ipv4Addr,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerMode, ListenerOptions, Session,
    SessionOptions, SessionPersistenceConfig, TorrentStatsState, api::TorrentIdOrHash, dht::DhtPersistenceConfig,
};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    config::{self, Config},
    net::{self, Adapter, Fetched, Http},
    release::{Filter, Kind, Link, Release, SeasonPlan, Select, select_files},
};

const METADATA_TIMEOUT: Duration = Duration::from_secs(180);

#[derive(Clone, Debug, Default, PartialEq)]
pub enum VpnState {
    #[default]
    Starting,
    Protected {
        adapter: String,
        ip: Ipv4Addr,
    },
    /// Nothing is sent in this state. The text says why.
    Blocked(String),
}

/// A torrent waiting for its file list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub release: Release,
    pub select: Select,
    pub max_bytes: Option<u64>,
    /// Single episodes to fetch if a season pack turns out to lack them.
    #[serde(default)]
    pub fill: Vec<(u32, Release)>,
    #[serde(default)]
    pub error: Option<String>,
}

impl Job {
    pub fn single(release: Release, f: &Filter) -> Self {
        let select = match f.kind {
            Kind::Movie => Select::Movie,
            Kind::Anything => Select::All,
            Kind::Ebook | Kind::Audiobook | Kind::Music => Select::Media { kind: f.kind, formats: f.formats.clone() },
            Kind::Series => Select::Season { season: f.season, expected: BTreeSet::new() },
        };
        Self { release, select, max_bytes: f.max_bytes(), fill: vec![], error: None }
    }

    pub fn season(plan: &SeasonPlan, f: &Filter) -> Vec<Self> {
        match &plan.pack {
            Some(pack) => vec![Self {
                select: Select::Season { season: f.season, expected: plan.expected.clone() },
                fill: plan.episodes.iter().map(|(e, r)| (*e, r.clone())).collect(),
                ..Self::single(pack.clone(), f)
            }],
            None => plan.episodes.values().map(|r| Self::single(r.clone(), f)).collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Row {
    pub id: usize,
    pub name: String,
    pub folder: PathBuf,
    pub state: &'static str,
    pub error: Option<String>,
    pub done: u64,
    pub total: u64,
    pub uploaded: u64,
    pub finished: bool,
    pub paused: bool,
    pub down_mibps: f64,
    pub up_mibps: f64,
    pub peers: u32,
    pub eta: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct View {
    pub vpn: VpnState,
    pub adapters: Vec<Adapter>,
    pub rows: Vec<Row>,
    pub jobs: Vec<Job>,
    pub notes: Vec<String>,
}

pub enum Cmd {
    Configure(Box<Config>),
    Add(Vec<Job>),
    Retry(usize),
    Discard(usize),
    Pause(usize),
    Resume(usize),
    Remove { id: usize, delete_files: bool },
    Shutdown(std::sync::mpsc::Sender<()>),
}

#[derive(Clone)]
pub struct Engine {
    view: Arc<Mutex<View>>,
    http: Arc<Mutex<Option<Http>>>,
    tx: mpsc::UnboundedSender<Cmd>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Engine {
    /// `changed` is called whenever the view is updated.
    pub fn start(rt: &tokio::runtime::Handle, cfg: Config, changed: impl Fn() + Send + Sync + 'static) -> Self {
        // Refuse all lookups until a VPN has been found.
        let _ = net::apply_dns_policy(None);
        let (tx, rx) = mpsc::unbounded_channel();
        let engine = Self { view: Default::default(), http: Default::default(), tx };
        let worker = Worker {
            engine: engine.clone(),
            cfg,
            running: None,
            fetching: HashMap::new(),
            retry_at: Instant::now(),
            changed: Box::new(changed),
        };
        rt.spawn(worker.run(rx));
        engine
    }

    pub fn view(&self) -> View {
        lock(&self.view).clone()
    }

    pub fn send(&self, cmd: Cmd) {
        let _ = self.tx.send(cmd);
    }

    /// Client for searches. Internet requests fail while there is no VPN.
    pub fn http(&self) -> Result<Http> {
        match &*lock(&self.http) {
            Some(h) => Ok(h.clone()),
            None => Http::new(None),
        }
    }

    pub fn note(&self, text: String) {
        let mut v = lock(&self.view);
        v.notes.push(text);
        let extra = v.notes.len().saturating_sub(5);
        v.notes.drain(..extra);
    }

    pub fn clear_notes(&self) {
        lock(&self.view).notes.clear();
    }

    /// Stops the session cleanly so downloads resume quickly next time.
    pub fn shutdown(&self) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.send(Cmd::Shutdown(tx));
        let _ = rx.recv_timeout(Duration::from_secs(5));
    }
}

/// What the current session is tied to. Any difference means it must be rebuilt.
#[derive(Clone, PartialEq)]
struct Binding {
    adapter: String,
    index: u32,
    ip: Ipv4Addr,
    port: u16,
    folder: PathBuf,
}

struct Running {
    session: Arc<Session>,
    binding: Binding,
    http: Http,
}

struct Worker {
    engine: Engine,
    cfg: Config,
    running: Option<Running>,
    /// Jobs in progress, by release, with their tasks.
    fetching: HashMap<String, JoinHandle<Result<Vec<Job>>>>,
    retry_at: Instant,
    changed: Box<dyn Fn() + Send + Sync>,
}

fn job_key(j: &Job) -> String {
    format!("{:?}|{:?}", j.release.link, j.select)
}

fn jobs_path() -> PathBuf {
    config::data_dir().join("pending.json")
}

impl Worker {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        lock(&self.engine.view).jobs = config::load(&jobs_path());
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                cmd = rx.recv() => match cmd {
                    None => return self.stop().await,
                    Some(Cmd::Shutdown(done)) => {
                        self.stop().await;
                        let _ = done.send(());
                        return;
                    }
                    Some(cmd) => {
                        if let Err(e) = self.handle(cmd).await {
                            self.engine.note(format!("{e:#}"));
                        }
                    }
                }
            }
            self.guard().await;
            self.advance_jobs().await;
            self.publish().await;
            (self.changed)();
        }
    }

    /// The kill switch.
    async fn guard(&mut self) {
        let adapters = net::adapters().unwrap_or_else(|e| {
            tracing::error!("{e:#}");
            vec![]
        });
        // Stay on the current adapter while it is still eligible, so a second VPN coming up
        // does not interrupt anything.
        let current = self.running.as_ref().and_then(|r| {
            let same = adapters.iter().find(|a| a.name == r.binding.adapter && a.connected())?;
            net::choose(std::slice::from_ref(same), self.cfg.vpn_adapter.as_deref())
        });
        let chosen = current.or_else(|| net::choose(&adapters, self.cfg.vpn_adapter.as_deref())).cloned();
        let wanted = chosen.as_ref().and_then(|a| {
            Some(Binding {
                adapter: a.name.clone(),
                index: a.index,
                ip: a.ipv4?,
                port: self.cfg.listen_port,
                folder: self.cfg.download_dir.clone(),
            })
        });

        if self.running.is_some() && self.running.as_ref().map(|r| &r.binding) != wanted.as_ref() {
            lock(&self.engine.view).vpn = VpnState::Blocked("The VPN connection changed. Downloads stopped.".into());
            (self.changed)();
            self.stop().await;
        }

        let state = match (chosen, wanted) {
            (Some(a), Some(b)) if self.running.is_none() && Instant::now() >= self.retry_at => {
                match self.start_session(&a, b.clone()).await {
                    Ok(running) => {
                        *lock(&self.engine.http) = Some(running.http.clone());
                        self.running = Some(running);
                        VpnState::Protected { adapter: b.adapter, ip: b.ip }
                    }
                    Err(e) => {
                        let _ = net::apply_dns_policy(None);
                        self.retry_at = Instant::now() + Duration::from_secs(10);
                        VpnState::Blocked(format!("Could not start on the VPN: {e:#}"))
                    }
                }
            }
            (Some(_), Some(b)) if self.running.is_some() => VpnState::Protected { adapter: b.adapter, ip: b.ip },
            (Some(_), _) => lock(&self.engine.view).vpn.clone(),
            (None, _) => VpnState::Blocked(match &self.cfg.vpn_adapter {
                Some(name) => format!("\"{name}\" is not connected."),
                None if adapters.iter().any(|a| a.is_vpn) => "Your VPN is not connected.".into(),
                None => "No VPN was found on this PC.".into(),
            }),
        };
        let mut v = lock(&self.engine.view);
        v.vpn = state;
        v.adapters = adapters;
    }

    async fn start_session(&self, a: &Adapter, binding: Binding) -> Result<Running> {
        net::apply_dns_policy(Some(a))?;
        let http = Http::new(Some(a))?;
        std::fs::create_dir_all(&binding.folder).context("could not create the download folder")?;
        let data = config::data_dir();
        let session = Session::new_with_opts(
            binding.folder.clone(),
            SessionOptions {
                bind_device_name: Some(a.name.clone()),
                ipv4_only: true,
                // These two talk to the local network, which a VPN client has no use for.
                disable_local_service_discovery: true,
                listen: Some(ListenerOptions {
                    mode: ListenerMode::TcpOnly,
                    listen_addr: (Ipv4Addr::UNSPECIFIED, binding.port).into(),
                    enable_upnp_port_forwarding: false,
                    ipv4_only: true,
                    ..Default::default()
                }),
                dht: Some(DhtSessionConfig {
                    persistence: Some(DhtPersistenceConfig {
                        config_filename: Some(data.join("dht.json")),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                fastresume: true,
                persistence: Some(SessionPersistenceConfig::Json { folder: Some(data.join("session")) }),
                ..Default::default()
            },
        )
        .await?;
        tracing::info!(adapter = a.name, ip = %binding.ip, "session started");
        Ok(Running { session, binding, http })
    }

    async fn stop(&mut self) {
        let _ = net::apply_dns_policy(None);
        *lock(&self.engine.http) = None;
        for (_, task) in self.fetching.drain() {
            task.abort();
        }
        if let Some(r) = self.running.take() {
            r.session.stop().await;
            tracing::info!("session stopped");
        }
        lock(&self.engine.view).rows.clear();
    }

    async fn handle(&mut self, cmd: Cmd) -> Result<()> {
        match cmd {
            Cmd::Configure(cfg) => {
                self.cfg = *cfg;
                self.retry_at = Instant::now();
                return Ok(());
            }
            Cmd::Add(jobs) => {
                let mut v = lock(&self.engine.view);
                for j in jobs {
                    if !v.jobs.iter().any(|x| job_key(x) == job_key(&j)) {
                        v.jobs.push(j);
                    }
                }
                return config::save(&jobs_path(), &v.jobs);
            }
            Cmd::Retry(i) => {
                if let Some(j) = lock(&self.engine.view).jobs.get_mut(i) {
                    j.error = None;
                }
                return Ok(());
            }
            Cmd::Discard(i) => {
                let mut v = lock(&self.engine.view);
                if i < v.jobs.len() {
                    let j = v.jobs.remove(i);
                    if let Some(t) = self.fetching.remove(&job_key(&j)) {
                        t.abort();
                    }
                }
                return config::save(&jobs_path(), &v.jobs);
            }
            Cmd::Shutdown(_) => return Ok(()),
            _ => {}
        }
        let session = &self.running.as_ref().context("The VPN is not connected.")?.session;
        let find = |id: usize| session.get(TorrentIdOrHash::Id(id)).context("That download no longer exists.");
        match cmd {
            Cmd::Pause(id) => session.pause(&find(id)?).await,
            Cmd::Resume(id) => session.unpause(&find(id)?).await,
            Cmd::Remove { id, delete_files } => session.delete(TorrentIdOrHash::Id(id), delete_files).await,
            _ => Ok(()),
        }
    }

    /// Starts waiting jobs and collects finished ones.
    async fn advance_jobs(&mut self) {
        let Some(running) = &self.running else { return };
        let jobs = lock(&self.engine.view).jobs.clone();
        let mut changed = false;
        for job in jobs {
            let key = job_key(&job);
            match self.fetching.get(&key) {
                None if job.error.is_none() && self.fetching.len() < 6 => {
                    let (s, h) = (running.session.clone(), running.http.clone());
                    self.fetching.insert(key, tokio::spawn(async move { fetch(&s, &h, &job).await }));
                }
                Some(t) if t.is_finished() => {
                    let result = match self.fetching.remove(&key) {
                        Some(t) => t.await.unwrap_or_else(|e| Err(e.into())),
                        None => continue,
                    };
                    changed = true;
                    let mut v = lock(&self.engine.view);
                    let Some(i) = v.jobs.iter().position(|j| job_key(j) == key) else { continue };
                    match result {
                        Ok(more) => {
                            v.jobs.remove(i);
                            v.jobs.extend(more);
                        }
                        Err(e) => v.jobs[i].error = Some(format!("{e:#}")),
                    }
                }
                _ => {}
            }
        }
        if changed && let Err(e) = config::save(&jobs_path(), &lock(&self.engine.view).jobs.clone()) {
            self.engine.note(format!("{e:#}"));
        }
    }

    async fn publish(&self) {
        let Some(r) = &self.running else { return };
        let handles = r.session.with_torrents(|it| it.map(|(id, h)| (id, h.clone())).collect::<Vec<_>>());
        let mut rows = Vec::new();
        for (id, h) in handles {
            let s = h.stats();
            let paused = h.is_paused();
            // Everyone who downloads should give something back, but not forever.
            if s.finished
                && !paused
                && matches!(s.state, TorrentStatsState::Live)
                && s.uploaded_bytes as f64 >= self.cfg.seed_ratio * s.total_bytes as f64
                && let Err(e) = r.session.pause(&h).await
            {
                tracing::warn!("could not stop seeding: {e:#}");
            }
            let live = s.live.as_ref();
            rows.push(Row {
                id,
                name: h.name().unwrap_or_else(|| h.info_hash().as_string()),
                folder: h.output_folder().to_owned(),
                state: match (&s.state, s.finished) {
                    (TorrentStatsState::Error, _) => "Error",
                    (TorrentStatsState::Initializing { .. }, _) => "Checking files",
                    (TorrentStatsState::Live, true) => "Seeding",
                    (TorrentStatsState::Live, false) => "Downloading",
                    (TorrentStatsState::Paused, true) => "Done",
                    (TorrentStatsState::Paused, false) => "Paused",
                },
                error: s.error,
                done: s.progress_bytes,
                total: s.total_bytes,
                uploaded: s.uploaded_bytes,
                finished: s.finished,
                paused,
                down_mibps: live.map_or(0.0, |l| l.download_speed.mbps),
                up_mibps: live.map_or(0.0, |l| l.upload_speed.mbps),
                peers: live.map_or(0, |l| l.snapshot.peer_stats.live),
                eta: live.and_then(|l| l.time_remaining.as_ref()).map(|t| t.to_string()),
            });
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.id));
        lock(&self.engine.view).rows = rows;
    }
}

/// Gets the file list, checks it against what was asked for, then starts the download.
/// Returns extra jobs for episodes the torrent turned out not to contain.
async fn fetch(session: &Arc<Session>, http: &Http, job: &Job) -> Result<Vec<Job>> {
    let add = match &job.release.link {
        Link::Magnet(m) => AddTorrent::from_url(m.clone()),
        Link::Torrent { url, local } => match http.get(url, HeaderMap::new(), *local).await? {
            Fetched::Magnet(m) => AddTorrent::from_url(m),
            Fetched::Body(b) => AddTorrent::from_bytes(b),
        },
    };
    let list = AddTorrentOptions { list_only: true, ..Default::default() };
    let list = tokio::time::timeout(METADATA_TIMEOUT, session.add_torrent(add, Some(list)))
        .await
        .context("no peer answered with the file list")??;
    let AddTorrentResponse::ListOnly(list) = list else { bail!("unexpected reply from the engine") };

    let mut files = Vec::new();
    for d in list.info.iter_file_details() {
        let parts: Vec<_> = d.filename.iter_components().collect();
        // On Windows "C:" or "a.txt:x" in a name could write outside the download folder.
        if parts.iter().any(|p| p.contains([':', '/', '\\']) || p.as_ref() == "..") {
            bail!("the torrent contains an unsafe file name");
        }
        files.push((parts.join("/"), d.len));
    }
    let picked = select_files(&files, &job.select).map_err(anyhow::Error::msg)?;
    if let Some(max) = job.max_bytes.filter(|m| picked.bytes > *m) {
        bail!(
            "it is really {:.1} GB, over your {:.1} GB limit",
            picked.bytes as f64 / crate::release::GB,
            max as f64 / crate::release::GB
        );
    }

    let wanted: HashSet<usize> = picked.files.iter().copied().collect();
    let opts = AddTorrentOptions {
        only_files: Some(picked.files),
        overwrite: true, // needed to continue files that are already partly there
        initial_peers: Some(list.seen_peers),
        ..Default::default()
    };
    let added = session.add_torrent(AddTorrent::from_bytes(list.torrent_bytes), Some(opts)).await?;
    if let AddTorrentResponse::AlreadyManaged(_, h) = &added
        && let Some(have) = h.only_files()
    {
        // Another season from a pack that is already here.
        let all: HashSet<usize> = have.into_iter().chain(wanted).collect();
        session.update_only_files(h, &all).await?;
    }

    let mut left = job.max_bytes.map(|m| m - picked.bytes);
    let mut more = Vec::new();
    for (episode, release) in &job.fill {
        if !picked.missing.contains(episode) || left.is_some_and(|l| release.size > l) {
            continue;
        }
        left = left.map(|l| l - release.size);
        let Select::Season { season, .. } = job.select else { continue };
        more.push(Job {
            release: release.clone(),
            select: Select::Season { season, expected: BTreeSet::new() },
            max_bytes: job.max_bytes,
            fill: vec![],
            error: None,
        });
    }
    Ok(more)
}
