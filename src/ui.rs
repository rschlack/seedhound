use std::{
    collections::BTreeMap,
    path::Path,
    sync::mpsc,
    time::{Duration, Instant},
};

use eframe::egui::{self, Align, Color32, CornerRadius, Frame, Layout, Margin, RichText, Stroke, Ui};
use seedhound::{
    config::{self, Config, Source, SourceKind},
    engine::{Cmd, Engine, Job, Row, View, VpnState},
    media, programs,
    release::{Filter, GB, Kind, Reject, Release, SeasonPlan, resolution},
    search::{self, Outcome},
};

const ACCENT: Color32 = Color32::from_rgb(45, 170, 150);
const GOOD: Color32 = Color32::from_rgb(80, 200, 130);
const BAD: Color32 = Color32::from_rgb(235, 100, 95);
const WARN: Color32 = Color32::from_rgb(235, 180, 80);
const MUTED: Color32 = Color32::from_rgb(150, 158, 168);
const CARD: Color32 = Color32::from_rgb(34, 38, 44);

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Search,
    Downloads,
    Settings,
}

struct Results {
    filter: Filter,
    outcome: Outcome,
    passing: Vec<Release>,
    hidden: BTreeMap<Reject, usize>,
    best: Option<Release>,
    plan: SeasonPlan,
}

impl Results {
    fn new(filter: Filter, outcome: Outcome) -> Self {
        let (passing, hidden) = filter.apply(&outcome.releases);
        Self {
            best: filter.best(&passing),
            plan: match filter.kind {
                Kind::Series => filter.plan_season(&passing, &outcome.expected),
                _ => SeasonPlan::default(),
            },
            filter,
            outcome,
            passing,
            hidden,
        }
    }
}

/// A search in progress. Dropping it stops the search and closes its connections.
struct Search {
    result: mpsc::Receiver<(Filter, Outcome)>,
    task: tokio::task::JoinHandle<()>,
    started: Instant,
}

impl Drop for Search {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct App {
    rt: tokio::runtime::Handle,
    engine: Engine,
    cfg: Config,
    saved: Config,
    tab: Tab,
    title: String,
    season: u32,
    searching: Option<Search>,
    results: Option<Results>,
    remove: Option<(Row, bool)>,
    /// The download being asked about, its programs, and when the buttons start working.
    ask: Option<(usize, Vec<String>, Instant)>,
    ip_check: Option<mpsc::Receiver<Result<String, String>>>,
    ip_result: Option<Result<String, String>>,
    show_all_adapters: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, rt: tokio::runtime::Handle) -> Self {
        style(&cc.egui_ctx);
        #[cfg(windows)]
        dark_title_bar(cc);
        let cfg: Config = config::load(&config::data_dir().join("config.json"));
        let ctx = cc.egui_ctx.clone();
        let engine = Engine::start(&rt, cfg.clone(), move || ctx.request_repaint());
        Self {
            rt,
            engine,
            saved: cfg.clone(),
            cfg,
            tab: Tab::Search,
            title: String::new(),
            season: 1,
            searching: None,
            results: None,
            remove: None,
            ask: None,
            ip_check: None,
            ip_result: None,
            show_all_adapters: false,
        }
    }

    fn filter(&self) -> Filter {
        Filter {
            kind: self.cfg.kind,
            title: self.title.trim().to_owned(),
            season: self.season,
            max_gb: self.cfg.limit_size.then_some(self.cfg.max_gb),
            resolutions: self.cfg.resolutions.iter().copied().collect(),
            formats: self.cfg.formats_for(self.cfg.kind),
            min_seeders: self.cfg.min_seeders,
        }
    }

    fn start_search(&mut self, ctx: &egui::Context) {
        let http = match self.engine.http() {
            Ok(h) => h,
            Err(e) => return self.engine.note(format!("{e:#}")),
        };
        let (tx, rx) = mpsc::channel();
        let (cfg, filter, ctx) = (self.cfg.clone(), self.filter(), ctx.clone());
        let task = self.rt.spawn(async move {
            let outcome = search::search(&http, &cfg, &filter).await;
            let _ = tx.send((filter, outcome));
            ctx.request_repaint();
        });
        // Earlier results are kept, and come back if this search is cancelled.
        self.searching = Some(Search { result: rx, task, started: Instant::now() });
    }

    fn poll(&mut self) {
        if let Some(s) = &self.searching {
            match s.result.try_recv() {
                Ok((f, o)) => {
                    self.results = Some(Results::new(f, o));
                    self.searching = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => self.searching = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(r) = self.ip_check.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.ip_result = Some(r);
            self.ip_check = None;
        }
        // Size, resolution, format and seeder changes apply to the results already on screen.
        let now = self.filter();
        if let Some(r) = &mut self.results {
            let old = &r.filter;
            // The kind selected now may differ from the kind that was searched for.
            let formats = self.cfg.formats_for(old.kind);
            if old.max_gb != now.max_gb
                || old.resolutions != now.resolutions
                || old.formats != formats
                || old.min_seeders != now.min_seeders
            {
                let filter = Filter { kind: old.kind, title: old.title.clone(), season: old.season, formats, ..now };
                *r = Results::new(filter, std::mem::take(&mut r.outcome));
            }
        }
    }

    fn save_config(&mut self) {
        if self.cfg == self.saved {
            return;
        }
        if let Err(e) = config::save(&config::data_dir().join("config.json"), &self.cfg) {
            self.engine.note(format!("{e:#}"));
        }
        self.saved = self.cfg.clone();
        self.engine.send(Cmd::Configure(Box::new(self.cfg.clone())));
    }

    fn download(&mut self, jobs: Vec<Job>) {
        self.engine.send(Cmd::Add(jobs));
        self.tab = Tab::Downloads;
    }

    // ---- Search ----

    fn search_tab(&mut self, ui: &mut Ui, view: &View) {
        let protected = matches!(view.vpn, VpnState::Protected { .. });
        let mut go = false;
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                for (k, name) in [
                    (Kind::Movie, "Movie"),
                    (Kind::Series, "TV season"),
                    (Kind::Ebook, "Ebook"),
                    (Kind::Audiobook, "Audiobook"),
                    (Kind::Music, "Music"),
                    (Kind::Anything, "Anything"),
                ] {
                    ui.selectable_value(&mut self.cfg.kind, k, name);
                }
            });
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let series = self.cfg.kind == Kind::Series;
                let width = ui.available_width() - if series { 230.0 } else { 110.0 };
                let hint = match self.cfg.kind {
                    Kind::Movie => "Movie title, with the year if you know it",
                    Kind::Series => "Show title",
                    Kind::Ebook | Kind::Audiobook => "Book title, with the author if you know it",
                    Kind::Music => "Artist and album",
                    Kind::Anything => "What are you looking for?",
                };
                let edit = egui::TextEdit::singleline(&mut self.title)
                    .hint_text(hint)
                    .desired_width(width)
                    .margin(Margin::symmetric(10, 8));
                let r = ui.add(edit);
                go |= r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if series {
                    ui.label("Season");
                    ui.add(egui::DragValue::new(&mut self.season).range(1..=99));
                }
                let ready = protected && self.searching.is_none() && !self.title.trim().is_empty();
                go &= ready;
                if let Some(s) = &self.searching {
                    // The second click of a double-click on Search lands here.
                    if ui.button("Cancel").clicked() && s.started.elapsed() > Duration::from_millis(500) {
                        self.searching = None;
                    }
                } else {
                    go |= ui.add_enabled(ready, primary("Search")).clicked();
                }
            });
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                let what = if self.cfg.kind == Kind::Series { "Max size, whole season" } else { "Max size" };
                ui.checkbox(&mut self.cfg.limit_size, what);
                ui.add_enabled(
                    self.cfg.limit_size,
                    egui::DragValue::new(&mut self.cfg.max_gb).range(0.1..=2000.0).speed(0.1).suffix(" GB"),
                );
                ui.separator();
                let any = if media::is_media(self.cfg.kind) {
                    ui.label("Format");
                    let kind = self.cfg.kind;
                    for f in media::choices(kind) {
                        toggle(ui, &mut self.cfg.formats, (kind, *f), f.label());
                    }
                    self.cfg.formats_for(kind).is_empty()
                } else {
                    ui.label("Resolution");
                    for (r, name) in [(480, "480p"), (720, "720p"), (1080, "1080p"), (2160, "4K")] {
                        toggle(ui, &mut self.cfg.resolutions, r, name);
                    }
                    self.cfg.resolutions.is_empty()
                };
                if any {
                    ui.label(RichText::new("any").color(MUTED));
                }
                ui.separator();
                ui.label("At least");
                ui.add(egui::DragValue::new(&mut self.cfg.min_seeders).range(0..=100_000));
                ui.label("seeders");
            });
        });
        if go {
            self.start_search(ui.ctx());
        }
        ui.add_space(8.0);

        if self.searching.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label("Searching your sources…");
            });
            return;
        }
        let Some(res) = self.results.take() else {
            self.welcome(ui, protected);
            return;
        };
        let mut grab = None;
        for e in &res.outcome.errors {
            ui.label(RichText::new(e).color(WARN));
        }
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            if res.filter.kind == Kind::Series {
                grab = season_card(ui, &res);
            } else if let Some(best) = &res.best {
                best_card(ui, best, &mut grab, &res.filter);
            }
            let hidden: Vec<String> = res.hidden.iter().map(|(why, n)| format!("{n} {}", why.label())).collect();
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("{} results", res.passing.len())).strong());
                if !hidden.is_empty() {
                    ui.label(RichText::new(format!("Hidden: {}", hidden.join(", "))).color(MUTED));
                }
            });
            if res.passing.is_empty() && !res.hidden.is_empty() {
                let what = if media::is_media(res.filter.kind) { "format" } else { "resolution" };
                ui.label(format!("Nothing passed your filters. Try fewer seeders, a larger size or another {what}."));
            }
            for r in res.passing.iter().take(200) {
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Download").clicked() {
                                grab = Some(vec![Job::single(r.clone(), &res.filter)]);
                            }
                            ui.vertical(|ui| {
                                ui.add(egui::Label::new(&r.title).truncate());
                                facts(ui, r);
                            });
                        });
                    });
                });
            }
        });
        self.results = Some(res);
        if let Some(jobs) = grab {
            self.download(jobs);
        }
    }

    fn welcome(&mut self, ui: &mut Ui, protected: bool) {
        card(ui, |ui| {
            ui.set_width(ui.available_width());
            if !protected {
                ui.label(RichText::new("Connect your VPN to start").heading());
                ui.label("Seedhound sends nothing until a VPN is connected. It will notice by itself.");
            } else if self.cfg.sources.is_empty() {
                ui.label(RichText::new("Ready to search the Internet Archive").heading());
                ui.label(
                    "It has public-domain films, books and recordings. To search more places, connect Prowlarr or Jackett.",
                );
                if ui.button("Add sources").clicked() {
                    self.tab = Tab::Settings;
                }
            } else {
                ui.label(RichText::new("Ready to search").heading());
            }
        });
    }

    // ---- Downloads ----

    fn downloads_tab(&mut self, ui: &mut Ui, view: &View) {
        if view.rows.is_empty() && view.jobs.is_empty() {
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("No downloads yet").heading());
                ui.label(match view.vpn {
                    VpnState::Protected { .. } => "Search for something and press Download.",
                    _ => "Existing downloads appear here once your VPN is connected.",
                });
            });
            return;
        }
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (i, j) in view.jobs.iter().enumerate() {
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Remove").clicked() {
                                self.engine.send(Cmd::Discard(i));
                            }
                            if j.error.is_some() && ui.button("Try again").clicked() {
                                self.engine.send(Cmd::Retry(i));
                            }
                            ui.vertical(|ui| {
                                ui.add(egui::Label::new(RichText::new(&j.release.title).strong()).truncate());
                                match &j.error {
                                    Some(e) => ui.label(RichText::new(format!("Not started: {e}")).color(BAD)),
                                    None => ui.label(RichText::new("Getting the file list…").color(MUTED)),
                                };
                            });
                        });
                    });
                });
            }
            for r in &view.rows {
                card(ui, |ui| self.download_row(ui, r));
            }
        });
    }

    fn download_row(&mut self, ui: &mut Ui, r: &Row) {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Remove").clicked() {
                    self.remove = Some((r.clone(), false));
                }
                if ui.button("Open folder").clicked() {
                    open_folder(&r.folder);
                }
                if !r.programs.is_empty() {
                    // The question on screen decides what happens next.
                } else if r.paused {
                    if ui.button(if r.finished { "Seed" } else { "Resume" }).clicked() {
                        self.engine.send(Cmd::Resume(r.id));
                    }
                } else if ui.button("Pause").clicked() {
                    self.engine.send(Cmd::Pause(r.id));
                }
                ui.vertical(|ui| {
                    ui.add(egui::Label::new(RichText::new(&r.name).strong()).truncate());
                });
            });
        });
        let part = if r.total == 0 { 0.0 } else { (r.done as f64 / r.total as f64) as f32 };
        let color = if r.finished { GOOD } else { ACCENT };
        ui.add(egui::ProgressBar::new(part).fill(color).desired_height(6.0));
        ui.horizontal_wrapped(|ui| {
            let color = match r.state {
                "Error" => BAD,
                "Done" | "Seeding" => GOOD,
                _ if !r.programs.is_empty() => WARN,
                _ => MUTED,
            };
            ui.label(RichText::new(r.state).color(color));
            ui.label(RichText::new(format!("{:.1}%", part * 100.0)).color(MUTED));
            ui.label(RichText::new(format!("{} of {}", size(r.done), size(r.total))).color(MUTED));
            if !r.paused {
                ui.label(RichText::new(format!("{:.1} MB/s down", r.down_mibps * 1.048_576)).color(MUTED));
                ui.label(RichText::new(format!("{:.1} MB/s up", r.up_mibps * 1.048_576)).color(MUTED));
                ui.label(RichText::new(format!("{} peers", r.peers)).color(MUTED));
                if let Some(eta) = r.eta.as_ref().filter(|_| !r.finished) {
                    ui.label(RichText::new(format!("{eta} left")).color(MUTED));
                }
            }
            if let Some(e) = &r.error {
                ui.label(RichText::new(e).color(BAD));
            }
        });
    }

    /// Asks about the first held download. Returns true while a question is open. It can only
    /// be closed by answering it.
    fn program_dialog(&mut self, ctx: &egui::Context, view: &View) -> bool {
        let Some(row) = view.rows.iter().find(|r| !r.programs.is_empty()) else {
            self.ask = None;
            return false;
        };
        let now = Instant::now();
        let ready_at = match &self.ask {
            Some((id, programs, at)) if *id == row.id && *programs == row.programs => *at,
            _ => {
                ctx.send_viewport_cmd(egui::ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Informational,
                ));
                // The question may open under a click meant for something else.
                let at = now + Duration::from_millis(700);
                self.ask = Some((row.id, row.programs.clone(), at));
                at
            }
        };
        let (mut yes, mut no) = (false, false);
        egui::Modal::new(egui::Id::unique("programs")).show(ctx, |ui| {
            ui.set_width(460.0);
            ui.heading(RichText::new("This torrent contains executable files").color(WARN));
            ui.add(egui::Label::new(RichText::new(&row.name).strong()).truncate());
            ui.add_space(6.0);
            ui.label(
                "Windows can run these files, and they could harm your PC. In a film, book or music torrent they \
                 often mean that it is fake. The download is paused.",
            );
            egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                for p in &row.programs {
                    ui.label(RichText::new(programs::shown(p)).monospace());
                }
            });
            if row.programs.iter().any(|p| p.ends_with(programs::SKIPPED)) {
                ui.label(RichText::new("If you continue, skipped files are left out.").color(MUTED));
            }
            ui.add_space(6.0);
            ui.label("Do you want to continue? If you choose No, the torrent and all its files are deleted.");
            ui.add_space(10.0);
            ui.add_enabled_ui(now >= ready_at, |ui| {
                ui.horizontal(|ui| {
                    no = ui.add(primary("No, delete it")).clicked();
                    yes = ui.button("Yes, continue").clicked();
                });
            });
        });
        if now < ready_at {
            ctx.request_repaint_after(ready_at - now);
        }
        if yes {
            self.engine.send(Cmd::Allow { id: row.id, programs: row.programs.clone() });
        } else if no {
            self.engine.send(Cmd::Remove { id: row.id, delete_files: true });
        }
        if yes || no {
            // Off until the engine has acted. If that fails, the question can be answered again.
            self.ask = Some((row.id, row.programs.clone(), now + Duration::from_secs(5)));
        }
        true
    }

    fn remove_dialog(&mut self, ctx: &egui::Context) {
        let Some((row, delete)) = &mut self.remove else { return };
        let (mut close, mut confirm) = (false, false);
        let modal = egui::Modal::new(egui::Id::unique("remove")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Remove this download?");
            ui.label(&row.name);
            ui.add_space(6.0);
            ui.checkbox(delete, "Also delete the downloaded files. This cannot be undone.");
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                confirm = ui.add(primary(if *delete { "Remove and delete files" } else { "Remove" })).clicked();
                close = ui.button("Cancel").clicked();
            });
        });
        if confirm {
            self.engine.send(Cmd::Remove { id: row.id, delete_files: *delete });
        }
        if confirm || close || modal.should_close() {
            self.remove = None;
        }
    }

    // ---- Settings ----

    fn settings_tab(&mut self, ui: &mut Ui, view: &View) {
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            card(ui, |ui| self.vpn_settings(ui, view));
            card(ui, |ui| self.source_settings(ui));
            card(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.heading("Downloads");
                ui.horizontal(|ui| {
                    ui.label("Folder");
                    ui.label(RichText::new(self.cfg.download_dir.display().to_string()).strong());
                    if ui.button("Change").clicked()
                        && let Some(dir) = rfd::FileDialog::new().set_directory(&self.cfg.download_dir).pick_folder()
                    {
                        self.cfg.download_dir = dir;
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Stop seeding after sharing");
                    ui.add(egui::DragValue::new(&mut self.cfg.seed_ratio).range(0.0..=100.0).speed(0.05).suffix("×"));
                    ui.label(RichText::new("the download size. 0 stops as soon as it finishes.").color(MUTED));
                });
                ui.horizontal(|ui| {
                    ui.label("Incoming port");
                    ui.add(egui::DragValue::new(&mut self.cfg.listen_port).range(0..=65535));
                    ui.label(
                        RichText::new("0 is automatic. Use your VPN's forwarded port if it has one.").color(MUTED),
                    );
                });
            });
        });
    }

    fn vpn_settings(&mut self, ui: &mut Ui, view: &View) {
        ui.set_width(ui.available_width());
        ui.heading("VPN");
        ui.horizontal(|ui| {
            ui.label("Use");
            let shown = self.cfg.vpn_adapter.clone().unwrap_or_else(|| "Automatic (any connected VPN)".into());
            egui::ComboBox::from_id_salt("vpn").selected_text(shown).width(300.0).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.cfg.vpn_adapter, None, "Automatic (any connected VPN)");
                for a in view.adapters.iter().filter(|a| a.is_vpn || self.show_all_adapters) {
                    let state = if a.connected() { "" } else { " (not connected)" };
                    let kind = if a.is_vpn { "" } else { " — NOT A VPN" };
                    ui.selectable_value(
                        &mut self.cfg.vpn_adapter,
                        Some(a.name.clone()),
                        format!("{} · {}{state}{kind}", a.name, a.description),
                    );
                }
            });
            ui.checkbox(&mut self.show_all_adapters, "My VPN is not listed");
        });
        let pinned = view.adapters.iter().find(|a| Some(&a.name) == self.cfg.vpn_adapter.as_ref());
        if pinned.is_some_and(|a| !a.is_vpn) {
            ui.label(
                RichText::new(
                    "This does not look like a VPN. If it isn't one, other people will see your real IP address.",
                )
                .color(BAD),
            );
        }
        ui.horizontal(|ui| {
            let protected = matches!(view.vpn, VpnState::Protected { .. });
            let idle = protected && self.ip_check.is_none();
            if ui.add_enabled(idle, egui::Button::new("Check my public address")).clicked() {
                self.check_ip(ui.ctx());
            }
            match &self.ip_result {
                _ if self.ip_check.is_some() => drop(ui.spinner()),
                Some(Ok(t)) => drop(ui.label(RichText::new(t).color(GOOD))),
                Some(Err(t)) => drop(ui.label(RichText::new(t).color(BAD))),
                None => {
                    ui.label(
                        RichText::new("Asks ifconfig.co what others see. It should name your VPN, not your ISP.")
                            .color(MUTED),
                    );
                }
            }
        });
    }

    fn check_ip(&mut self, ctx: &egui::Context) {
        let Ok(http) = self.engine.http() else { return };
        let (tx, rx) = mpsc::channel();
        let ctx = ctx.clone();
        self.ip_check = Some(rx);
        self.rt.spawn(async move {
            let r = async {
                let b = http.body("https://ifconfig.co/json", Default::default(), false).await?;
                let v: serde_json::Value = serde_json::from_slice(&b)?;
                let get = |k: &str| v[k].as_str().unwrap_or("unknown").to_owned();
                anyhow::Ok(format!("Others see {} · {} · {}", get("ip"), get("asn_org"), get("country")))
            };
            let _ = tx.send(r.await.map_err(|e| format!("{e:#}")));
            ctx.request_repaint();
        });
    }

    fn source_settings(&mut self, ui: &mut Ui) {
        ui.set_width(ui.available_width());
        ui.heading("Search sources");
        ui.checkbox(&mut self.cfg.internet_archive, "Internet Archive (public-domain and freely shared media)");
        let mut drop_at = None;
        for (i, s) in self.cfg.sources.iter_mut().enumerate() {
            ui.push_id(i, |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(&mut s.enabled, "");
                    egui::ComboBox::from_id_salt("kind").width(90.0).selected_text(format!("{:?}", s.kind)).show_ui(
                        ui,
                        |ui| {
                            for k in [SourceKind::Prowlarr, SourceKind::Jackett, SourceKind::Torznab] {
                                ui.selectable_value(&mut s.kind, k, format!("{k:?}"));
                            }
                        },
                    );
                    ui.add(egui::TextEdit::singleline(&mut s.name).hint_text("Name").desired_width(100.0));
                    ui.add(
                        egui::TextEdit::singleline(&mut s.url).hint_text("http://127.0.0.1:9696").desired_width(230.0),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut s.api_key)
                            .password(true)
                            .hint_text("API key")
                            .desired_width(160.0),
                    );
                    if ui.button("Remove").clicked() {
                        drop_at = Some(i);
                    }
                });
            });
        }
        if let Some(i) = drop_at {
            self.cfg.sources.remove(i);
        }
        ui.horizontal(|ui| {
            if ui.button("Find Prowlarr or Jackett on this PC").clicked() {
                let found = config::detect_sources();
                if found.is_empty() {
                    self.engine.note("Neither Prowlarr nor Jackett was found on this PC.".into());
                }
                for s in found {
                    match self.cfg.sources.iter_mut().find(|x| x.url == s.url) {
                        Some(old) => *old = s,
                        None => self.cfg.sources.push(s),
                    }
                }
            }
            if ui.button("Add manually").clicked() {
                self.cfg.sources.push(Source {
                    kind: SourceKind::Torznab,
                    name: "Indexer".into(),
                    url: String::new(),
                    api_key: String::new(),
                    enabled: true,
                });
            }
        });
        ui.label(
            RichText::new(
                "Prowlarr and Jackett are free programs that search the sites you choose. They connect to those sites \
                 themselves, so your VPN must cover them too. Only download what you have the right to.",
            )
            .color(MUTED),
        );
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.poll();
        let view = self.engine.view();
        egui::Panel::top("top").frame(Frame::new().fill(CARD).inner_margin(Margin::symmetric(14, 10))).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Seedhound").size(20.0).strong());
                ui.add_space(12.0);
                let active = view.jobs.len() + view.rows.iter().filter(|r| !r.finished).count();
                let downloads = if active == 0 { "Downloads".into() } else { format!("Downloads ({active})") };
                ui.selectable_value(&mut self.tab, Tab::Search, "Search");
                ui.selectable_value(&mut self.tab, Tab::Downloads, downloads);
                ui.selectable_value(&mut self.tab, Tab::Settings, "Settings");
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| vpn_badge(ui, &view.vpn));
            });
        });
        egui::CentralPanel::default().show(ui, |ui| {
            if !view.notes.is_empty() {
                card(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.button("Dismiss").clicked() {
                                self.engine.clear_notes();
                            }
                            ui.vertical(|ui| {
                                for n in &view.notes {
                                    ui.label(RichText::new(n).color(WARN));
                                }
                            });
                        });
                    });
                });
            }
            match self.tab {
                Tab::Search => self.search_tab(ui, &view),
                Tab::Downloads => self.downloads_tab(ui, &view),
                Tab::Settings => self.settings_tab(ui, &view),
            }
        });
        let ctx = ui.ctx().clone();
        if !self.program_dialog(&ctx, &view) {
            self.remove_dialog(&ctx);
        }
        // Not while dragging a number or typing: changing the folder restarts the session.
        if !ctx.input(|i| i.pointer.any_down()) && ctx.memory(|m| m.focused()).is_none() {
            self.save_config();
        }
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_config();
        self.engine.shutdown();
    }
}

// ---- Pieces ----

/// Makes the title bar match the window. The window library asks for dark colours in a way
/// that can leave white buttons on a white bar when Windows itself is in light mode.
#[cfg(windows)]
fn dark_title_bar(cc: &eframe::CreationContext<'_>) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::Graphics::Dwm::{
        DWMWA_CAPTION_COLOR, DWMWA_TEXT_COLOR, DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute,
    };
    let Ok(RawWindowHandle::Win32(window)) = cc.window_handle().map(|h| h.as_raw()) else { return };
    let color = |c: Color32| u32::from_le_bytes([c.r(), c.g(), c.b(), 0]);
    // Windows 10 knows only the first of these and ignores the others.
    for (attribute, value) in [
        (DWMWA_USE_IMMERSIVE_DARK_MODE, 1),
        (DWMWA_CAPTION_COLOR, color(CARD)),
        (DWMWA_TEXT_COLOR, color(Color32::from_rgb(228, 232, 236))),
    ] {
        // SAFETY: the window is alive, and every value is the four bytes Windows expects.
        let r =
            unsafe { DwmSetWindowAttribute(window.hwnd.get() as _, attribute as u32, (&raw const value).cast(), 4) };
        if r < 0 {
            tracing::debug!("title bar attribute {attribute} is not supported: {r:#x}");
        }
    }
}

fn style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(12.0, 6.0);
        s.spacing.interact_size.y = 28.0;
        for (style, font) in &mut s.text_styles {
            font.size = match style {
                egui::TextStyle::Heading => 18.0,
                egui::TextStyle::Small => 12.0,
                _ => 14.5,
            };
        }
        let v = &mut s.visuals;
        v.panel_fill = Color32::from_rgb(24, 27, 31);
        v.selection.bg_fill = ACCENT.gamma_multiply(0.55);
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);
        v.override_text_color = Some(Color32::from_rgb(228, 232, 236));
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active, &mut v.widgets.open] {
            w.corner_radius = CornerRadius::same(6);
        }
    });
}

fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    Frame::new().fill(CARD).corner_radius(8).inner_margin(Margin::symmetric(14, 10)).show(ui, add).inner
}

/// A button that adds `item` to the list or takes it out.
fn toggle<T: PartialEq>(ui: &mut Ui, list: &mut Vec<T>, item: T, name: &str) {
    let mut on = list.contains(&item);
    if ui.toggle_value(&mut on, name).changed() {
        list.retain(|x| *x != item);
        if on {
            list.push(item);
        }
    }
}

fn primary(text: &str) -> egui::Button<'_> {
    egui::Button::new(RichText::new(text).strong().color(Color32::WHITE)).fill(ACCENT.gamma_multiply(0.75))
}

fn size(bytes: u64) -> String {
    match bytes as f64 {
        b if b >= GB => format!("{:.1} GB", b / GB),
        b if b >= 1e7 => format!("{:.0} MB", b / 1e6),
        b => format!("{:.1} MB", b / 1e6),
    }
}

fn vpn_badge(ui: &mut Ui, vpn: &VpnState) {
    let (color, text) = match vpn {
        VpnState::Starting => (WARN, "Looking for your VPN…".to_owned()),
        VpnState::Protected { adapter, ip } => (GOOD, format!("Protected by {adapter} · {ip}")),
        VpnState::Blocked(why) => (BAD, format!("Traffic blocked. {why}")),
    };
    ui.add(egui::Label::new(RichText::new(text).color(color)).truncate());
}

fn facts(ui: &mut Ui, r: &Release) {
    ui.horizontal(|ui| {
        let seeders = r.seeders.map_or("seeders unknown".into(), |s| format!("{s} seeders"));
        ui.label(RichText::new(seeders).color(GOOD));
        let bytes = if r.size == 0 { "size unknown".into() } else { size(r.size) };
        ui.label(RichText::new(bytes).color(MUTED));
        if let Some(x) = resolution(&r.title) {
            ui.label(RichText::new(if x == 2160 { "4K".into() } else { format!("{x}p") }).color(MUTED));
        }
        for f in media::formats(&r.title) {
            ui.label(RichText::new(f.label()).color(MUTED));
        }
        ui.label(RichText::new(&r.source).color(MUTED));
    });
}

fn best_card(ui: &mut Ui, best: &Release, grab: &mut Option<Vec<Job>>, f: &Filter) {
    card(ui, |ui| {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(primary("Download best match")).clicked() {
                    *grab = Some(vec![Job::single(best.clone(), f)]);
                }
                ui.vertical(|ui| {
                    ui.add(egui::Label::new(RichText::new(&best.title).heading()).truncate());
                    facts(ui, best);
                });
            });
        });
    });
}

fn season_card(ui: &mut Ui, res: &Results) -> Option<Vec<Job>> {
    let (p, f) = (&res.plan, &res.filter);
    let mut grab = None;
    let list =
        |s: &std::collections::BTreeSet<u32>| s.iter().map(|e| format!("E{e:02}")).collect::<Vec<_>>().join(", ");
    card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.label(RichText::new(format!("{} · Season {}", f.title, f.season)).heading());
        if !p.expected.is_empty() {
            ui.label(RichText::new(format!("{} episodes have aired.", p.expected.len())).color(MUTED));
        }
        if p.pack.is_none() && p.episodes.is_empty() {
            ui.label("No complete season or episodes passed your filters.");
            return;
        }
        if p.over_limit {
            let need = size(p.size);
            ui.label(RichText::new(format!("The smallest set of episodes is {need}, over your limit.")).color(WARN));
            return;
        }
        match &p.pack {
            Some(pack) => {
                ui.label(format!("Full season in one torrent: {}", pack.title));
                facts(ui, pack);
                ui.label(RichText::new("Its file list is checked for every episode before it downloads.").color(MUTED));
            }
            None => {
                ui.label(format!("{} separate episodes, {} in total.", p.episodes.len(), size(p.size)));
                if !p.missing.is_empty() {
                    ui.label(RichText::new(format!("Not found: {}", list(&p.missing))).color(WARN));
                } else if p.expected.is_empty() {
                    ui.label(RichText::new("The episode list is unknown, so some may be missing.").color(WARN));
                }
            }
        }
        let text = if p.missing.is_empty() { "Download season" } else { "Download what was found" };
        if ui.add(primary(text)).clicked() {
            grab = Some(Job::season(p, f));
        }
    });
    grab
}

fn open_folder(path: &Path) {
    let _ = std::process::Command::new("explorer.exe").arg(path).spawn();
}
