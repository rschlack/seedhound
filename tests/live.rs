//! Checks the real search services. Ignored by default because it needs the internet:
//! `SEEDHOUND_TEST_ADAPTER="Adapter name" cargo test --test live -- --ignored --nocapture`
//! `live_search` only searches and never joins a swarm.
#![cfg(windows)]

use std::collections::BTreeSet;

use seedhound::{
    config::Config,
    net,
    release::{Filter, Kind},
    search,
};

#[tokio::test]
#[ignore]
async fn live_search() {
    let name = std::env::var("SEEDHOUND_TEST_ADAPTER").expect("set SEEDHOUND_TEST_ADAPTER");
    let all = net::adapters().unwrap();
    let a = all.iter().find(|a| a.name == name && a.connected()).expect("adapter is connected");
    net::apply_dns_policy(Some(a)).unwrap();
    let http = net::Http::new(Some(a)).unwrap();
    let mut f = Filter {
        kind: Kind::Movie,
        title: "Night of the Living Dead".into(),
        season: 1,
        max_gb: Some(10.0),
        resolutions: BTreeSet::new(),
        formats: BTreeSet::new(),
        min_seeders: 1,
    };
    let o = search::search(&http, &Config::default(), &f).await;
    let (ok, hidden) = f.apply(&o.releases);
    println!("{} found, {} pass, hidden {hidden:?}, errors {:?}", o.releases.len(), ok.len(), o.errors);
    for r in ok.iter().take(5) {
        println!("{:?} {} {}", r.seeders, r.size, r.title);
    }
    println!("best: {:?}", f.best(&ok));
    assert!(o.errors.is_empty() && !ok.is_empty());

    f.kind = Kind::Series;
    f.title = "The Beverly Hillbillies".into();
    let o = search::search(&http, &Config::default(), &f).await;
    println!("season 1 aired: {:?}", o.expected);
    assert_eq!(o.expected.len(), 36);

    f.min_seeders = 0;
    for (kind, title) in [
        (Kind::Ebook, "Pride and Prejudice Jane Austen"),
        (Kind::Audiobook, "Pride and Prejudice Jane Austen"),
        (Kind::Music, "Grateful Dead"),
    ] {
        (f.kind, f.title) = (kind, title.into());
        let o = search::search(&http, &Config::default(), &f).await;
        let (ok, hidden) = f.apply(&o.releases);
        println!("{kind:?}: {} pass, hidden {hidden:?}, errors {:?}, first {:?}", ok.len(), o.errors, ok.first());
        assert!(o.errors.is_empty() && !ok.is_empty());
    }
}

/// Downloads part of the official Debian image over the connected VPN and asks Windows
/// which local address each socket of this process uses.
/// `cargo test --test live real_vpn -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn real_vpn_download_does_not_leak() {
    use seedhound::{
        engine::{Cmd, Engine, Job, VpnState},
        release::{Link, Release, Select},
    };
    use std::time::Duration;

    let root = std::env::temp_dir().join(format!("seedhound-live-{}", std::process::id()));
    // SAFETY: set before the engine starts. Run this test on its own.
    unsafe { std::env::set_var("SEEDHOUND_DATA", root.join("data")) };
    let cfg = Config { download_dir: root.join("dl"), ..Default::default() };
    let engine = Engine::start(&tokio::runtime::Handle::current(), cfg, || {});
    let mut ip = None;
    for _ in 0..100 {
        if let VpnState::Protected { adapter, ip: found } = engine.view().vpn {
            println!("detected {adapter} {found}");
            ip = Some(found);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let ip = ip.expect("connect a VPN first");

    let http = engine.http().unwrap();
    let base = "https://cdimage.debian.org/debian-cd/current/amd64/bt-cd/";
    let page = String::from_utf8(http.body(base, Default::default(), false).await.unwrap()).unwrap();
    let name = page.split('"').find(|s| s.starts_with("debian-1") && s.ends_with("netinst.iso.torrent"));
    let release = Release {
        title: "Debian".into(),
        size: 0,
        seeders: None,
        source: "debian.org".into(),
        link: Link::Torrent { url: format!("{base}{}", name.unwrap()), local: false },
        info_hash: None,
    };
    engine.send(Cmd::Add(vec![Job { release, select: Select::All, max_bytes: None, fill: vec![], error: None }]));

    let script = format!(
        "Get-NetTCPConnection -OwningProcess {0} -EA 0 | % {{ \"TCP $($_.LocalAddress) $($_.State)\" }}; \
         Get-NetUDPEndpoint -OwningProcess {0} -EA 0 | % {{ \"UDP $($_.LocalAddress)\" }}",
        std::process::id()
    );
    let (mut checked, mut most) = (0, 0);
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            assert_eq!(line.split(' ').nth(1), Some(ip.to_string().as_str()), "LEAK: {line}");
            checked += 1;
        }
        let view = engine.view();
        assert!(view.jobs.iter().all(|j| j.error.is_none()), "{:?}", view.jobs);
        if let Some(r) = view.rows.first() {
            most = most.max(r.done);
            println!("{} {} MB, {} peers, {checked} sockets checked", r.state, r.done / 1_000_000, r.peers);
            if most > 50_000_000 && checked > 100 {
                break;
            }
        }
    }
    engine.shutdown();
    let _ = std::fs::remove_dir_all(&root);
    assert!(checked > 0 && most > 0, "nothing was downloaded, so nothing was proven");
}
