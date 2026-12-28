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
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerMode, ListenerOptions, ManagedTorrent,
    Session, SessionOptions, SessionPersistenceConfig, TorrentStatsState, api::TorrentIdOrHash,
    dht::DhtPersistenceConfig, storage::StorageFactoryExt,
};
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{
    config::{self, Config},
    net::{self, Adapter, Fetched, Http},
    programs::{SKIPPED, is_program, label},
    release::{Filter, Kind, Link, Release, SeasonPlan, Select, select_files},
    storage::{self, Allowed, unblock},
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
    /// Files Windows can run that the user has not been asked about. The download is held until
    /// they answer.
    pub programs: Vec<String>,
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
    /// Continue a held download. Only the listed programs are agreed to.
    Allow {
        id: usize,
        programs: Vec<String>,
    },
    Remove {
        id: usize,
        delete_files: bool,
    },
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
            allowed: Arc::new(Mutex::new(config::load(&allowed_path()))),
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
    /// Programs the user agreed to download, by torrent.
    allowed: Arc<Mutex<Allowed>>,
    retry_at: Instant,
    changed: Box<dyn Fn() + Send + Sync>,
}

fn job_key(j: &Job) -> String {
    format!("{:?}|{:?}", j.release.link, j.select)
}

fn jobs_path() -> PathBuf {
    config::data_dir().join("pending.json")
}

fn allowed_path() -> PathBuf {
    config::data_dir().join("allowed_programs.json")
}

/// The programs in a torrent that the user has not been asked about, including those that
/// are not wanted: a program in a film's torrent is a reason to distrust the film.
fn new_programs(h: &ManagedTorrent, allowed: &Allowed) -> Vec<String> {
    let chosen = h.only_files();
    let ok = allowed.get(&h.info_hash().as_string());
    h.with_metadata(|m| {
        let names = m.file_infos.iter().map(|f| f.relative_filename.to_string_lossy().replace('\\', "/"));
        names
            .enumerate()
            .filter(|(_, n)| is_program(n))
            .map(|(i, n)| label(&n, chosen.as_ref().is_none_or(|c| c.contains(&i))))
            .filter(|n| !ok.is_some_and(|ok| ok.contains(n)))
            .collect()
    })
    .unwrap_or_default()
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
                default_storage_factory: Some(storage::Factory(self.allowed.clone()).boxed()),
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
            Cmd::Resume(id) => {
                let h = find(id)?;
                if !h.stats().finished && !new_programs(&h, &lock(&self.allowed)).is_empty() {
                    bail!("This download contains programs. Choose whether to continue first.");
                }
                session.unpause(&h).await
            }
            Cmd::Allow { id, programs } => {
                let h = find(id)?;
                let (saved, ready) = {
                    let mut allowed = lock(&self.allowed);
                    allowed.entry(h.info_hash().as_string()).or_default().extend(programs.iter().cloned());
                    (config::save(&allowed_path(), &*allowed), new_programs(&h, &allowed).is_empty())
                };
                for p in programs.iter().filter(|p| !p.ends_with(SKIPPED)) {
                    unblock(&h.output_folder().join(p)).with_context(|| format!("could not rename {p}.blocked"))?;
                }
                if h.is_paused() && ready {
                    session.unpause(&h).await?;
                }
                saved
            }
            Cmd::Remove { id, delete_files } => {
                let h = find(id)?;
                // Ask again if the same torrent is added later.
                {
                    let mut allowed = lock(&self.allowed);
                    if allowed.remove(&h.info_hash().as_string()).is_some()
                        && let Err(e) = config::save(&allowed_path(), &*allowed)
                    {
                        // Not a reason to keep the download: a full disk is why some are removed.
                        tracing::warn!("{e:#}");
                    }
                }
                let programs = new_programs(&h, &Allowed::new());
                let programs = programs.iter().map(|p| h.output_folder().join(p.trim_end_matches(SKIPPED)));
                session.delete(TorrentIdOrHash::Id(id), delete_files).await?;
                // The engine only logs files it could not delete. A program left behind matters.
                let left: Vec<_> = programs.filter(|p| p.exists()).collect();
                if delete_files && let Some(p) = left.first() {
                    bail!("Could not delete {}. Delete it yourself and do not open it.", p.display());
                }
                Ok(())
            }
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
                    let (s, h, a) = (running.session.clone(), running.http.clone(), self.allowed.clone());
                    self.fetching.insert(key, tokio::spawn(async move { fetch(&s, &h, &job, &a).await }));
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
            // While files are being checked it is not known whether the download is complete.
            let programs = match s.state {
                TorrentStatsState::Initializing { .. } => vec![],
                _ if s.finished => vec![],
                _ => new_programs(&h, &lock(&self.allowed)),
            };
            // New downloads with programs are added paused. This catches older ones.
            if !programs.is_empty()
                && !h.is_paused()
                && let Err(e) = r.session.pause(&h).await
            {
                tracing::warn!("could not hold a download with programs: {e:#}");
            }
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
                    _ if !programs.is_empty() => "Waiting for your answer",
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
                programs,
            });
        }
        rows.sort_by_key(|r| std::cmp::Reverse(r.id));
        lock(&self.engine.view).rows = rows;
    }
}

/// Gets the file list, checks it against what was asked for, then starts the download.
/// Returns extra jobs for episodes the torrent turned out not to contain.
async fn fetch(session: &Arc<Session>, http: &Http, job: &Job, allowed: &Mutex<Allowed>) -> Result<Vec<Job>> {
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
        // Nothing is downloaded until the user has been asked about programs.
        paused: files.iter().any(|f| is_program(&f.0)),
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
        let asks = {
            let allowed = lock(allowed);
            let ok = allowed.get(&h.info_hash().as_string());
            files
                .iter()
                .enumerate()
                .any(|(i, f)| is_program(&f.0) && !ok.is_some_and(|ok| ok.contains(&label(&f.0, all.contains(&i)))))
        };
        let held = asks && !h.is_paused() && session.pause(h).await.is_ok();
        if let Err(e) = session.update_only_files(h, &all).await {
            if held {
                session.unpause(h).await?;
            }
            return Err(e);
        }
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
