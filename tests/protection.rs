//! End-to-end checks of the VPN protection, using adapters every Windows PC has.
//! The loopback adapter stands in for a VPN: it is up and has an address, but no route to
//! the internet, so anything that reaches the internet while bound to it is a leak.
#![cfg(windows)]

use std::{
    collections::BTreeSet,
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    time::{Duration, Instant},
};

use librqbit::{AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use librqbit_dualstack_sockets::{BindDevice, BindOpts, ConnectOpts, UdpSocket, dns, tcp_connect};
use seedhound::{
    config::Config,
    engine::{Cmd, Engine, Job, View, VpnState},
    net,
    release::{Link, Release, Select},
};

fn loopback() -> net::Adapter {
    let all = net::adapters().unwrap();
    all.into_iter().find(|a| a.ipv4 == Some(Ipv4Addr::LOCALHOST)).expect("loopback adapter")
}

/// The policy is process-wide, so tests that set it take turns.
static DNS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn bound_sockets_cannot_use_another_adapter() {
    let _g = DNS_LOCK.lock().await;
    let device = BindDevice::new_from_name(&loopback().name).unwrap();
    let internet: SocketAddr = ([1, 1, 1, 1], 443).into();
    let connect = |bind_device| {
        tokio::time::timeout(
            Duration::from_secs(4),
            tcp_connect(internet, ConnectOpts { source_port: None, bind_device }),
        )
    };
    // Only meaningful if this PC can reach the internet normally.
    let online = matches!(connect(None).await, Ok(Ok(_)));
    eprintln!("internet reachable without binding: {online}");
    assert!(!matches!(connect(Some(&device)).await, Ok(Ok(_))), "TCP left through another adapter");

    let v6: SocketAddr = "[2606:4700:4700::1111]:443".parse().unwrap();
    let opts = ConnectOpts { source_port: None, bind_device: Some(&device) };
    assert!(tcp_connect(v6, opts).await.is_err(), "IPv6 must be refused");

    // A wildcard bind, including the dual-stack one trackers and DHT use, is pinned.
    for any in ["[::]:0", "0.0.0.0:0"] {
        let opts = BindOpts { device: Some(&device), ..Default::default() };
        let s = UdpSocket::bind_udp(any.parse().unwrap(), opts).unwrap();
        assert_eq!(s.bind_addr().ip(), Ipv4Addr::LOCALHOST, "{any}");
        // A DNS question to a public server must get no answer.
        let q = b"\x00\x01\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07example\x03com\x00\x00\x01\x00\x01";
        let _ = s.send_to(q, ([1, 1, 1, 1], 53).into()).await;
        let mut buf = [0; 512];
        let got = tokio::time::timeout(Duration::from_secs(2), s.recv_from(&mut buf)).await;
        assert!(!matches!(got, Ok(Ok(_))), "UDP left through another adapter");
    }

    net::apply_dns_policy(None).unwrap();
    assert!(dns::lookup_host("example.com", 80).await.is_err(), "lookups must stop without a VPN");
}

#[tokio::test]
async fn http_is_pinned_to_the_adapter() {
    let _g = DNS_LOCK.lock().await;
    let http = net::Http::new(Some(&loopback())).unwrap();
    let r =
        tokio::time::timeout(Duration::from_secs(12), http.body("https://1.1.1.1/", Default::default(), false)).await;
    assert!(!matches!(r, Ok(Ok(_))), "HTTP left through another adapter");
}

/// Answers every request with the torrent file or, for /announce, the seeder's address.
fn serve(torrent: Vec<u8>, listener: TcpListener, peer: SocketAddr) {
    for conn in listener.incoming() {
        let Ok(mut c) = conn else { continue };
        let mut buf = [0u8; 4096];
        let n = c.read(&mut buf).unwrap_or(0);
        let body = if buf[..n].starts_with(b"GET /announce") {
            let SocketAddr::V4(p) = peer else { unreachable!() };
            let mut b = b"d8:intervali5e5:peers6:".to_vec();
            b.extend(p.ip().octets());
            b.extend(p.port().to_be_bytes());
            b.push(b'e');
            b
        } else {
            torrent.clone()
        };
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        let _ = c.write_all(head.as_bytes());
        let _ = c.write_all(&body);
    }
}

async fn wait(engine: &Engine, what: &str, ok: impl Fn(&View) -> bool) -> View {
    let start = Instant::now();
    loop {
        let v = engine.view();
        if ok(&v) {
            return v;
        }
        assert!(start.elapsed() < Duration::from_secs(25), "timed out waiting for: {what}\n{v:#?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn downloads_a_season_and_obeys_the_kill_switch() {
    let _g = DNS_LOCK.lock().await;
    let root = std::env::temp_dir().join(format!("seedhound-test-{}", std::process::id()));
    let (src, out, data) = (root.join("src/Show Pack"), root.join("out"), root.join("data"));
    std::fs::create_dir_all(&src).unwrap();
    // SAFETY: set before the engine reads it; no other test in this file touches it.
    unsafe { std::env::set_var("SEEDHOUND_DATA", &data) };
    let content = |n: u32| (0..700_000u32).map(|i| (i.wrapping_mul(n + 7) >> 3) as u8).collect::<Vec<_>>();
    for (n, name) in ["Show.S01E01.mkv", "Show.S02E01.mkv", "Show.S02E02.mkv", "player.exe"].iter().enumerate() {
        std::fs::write(src.join(name), content(n as u32)).unwrap();
    }

    let web = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = web.local_addr().unwrap();
    let opts = CreateTorrentOptions {
        name: Some("Show Pack"),
        piece_length: Some(65_536),
        trackers: vec![format!("http://{addr}/announce")],
    };
    let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
    let torrent = librqbit::create_torrent(&src, opts, &spawner).await.unwrap().as_bytes().unwrap();
    let seeder = Session::new_with_opts(
        root.join("src"),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            ipv4_only: true,
            listen: Some(ListenerOptions {
                listen_addr: (Ipv4Addr::LOCALHOST, 0).into(),
                ipv4_only: true,
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let seed = AddTorrentOptions {
        output_folder: Some(src.to_string_lossy().into_owned()),
        overwrite: true,
        ..Default::default()
    };
    let h = seeder.add_torrent(AddTorrent::from_bytes(torrent.clone()), Some(seed)).await.unwrap();
    h.into_handle().unwrap().wait_until_completed().await.unwrap();
    let peer = seeder.listen_addr().unwrap();
    std::thread::spawn(move || serve(torrent.to_vec(), web, peer));

    let mut cfg = Config {
        download_dir: out.clone(),
        vpn_adapter: Some("no such adapter".into()),
        seed_ratio: 0.0,
        ..Default::default()
    };
    let engine = Engine::start(&tokio::runtime::Handle::current(), cfg.clone(), || {});
    let release = Release {
        title: "Show S01-S02".into(),
        size: 0,
        seeders: Some(1),
        source: "test".into(),
        link: Link::Torrent { url: format!("http://{addr}/show.torrent"), local: true },
        info_hash: None,
    };
    let job = Job {
        release: release.clone(),
        select: Select::Season { season: 2, expected: BTreeSet::from([1, 2]) },
        max_bytes: Some(2_000_000),
        fill: vec![],
        error: None,
    };
    let too_big = Job { max_bytes: Some(1_000_000), ..job.clone() };

    // No VPN: the job waits and nothing starts.
    engine.send(Cmd::Add(vec![job]));
    wait(&engine, "blocked state", |v| matches!(v.vpn, VpnState::Blocked(_)) && v.jobs.len() == 1).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(engine.view().rows.is_empty() && !out.exists());

    // VPN comes up: only season 2 is downloaded, and never the program.
    cfg.vpn_adapter = Some(loopback().name);
    engine.send(Cmd::Configure(Box::new(cfg.clone())));
    let v = wait(&engine, "download to finish", |v| v.rows.first().is_some_and(|r| r.finished)).await;
    assert_eq!(v.vpn, VpnState::Protected { adapter: loopback().name, ip: Ipv4Addr::LOCALHOST });
    let dir = &v.rows[0].folder;
    assert_eq!(std::fs::read(dir.join("Show.S02E01.mkv")).unwrap(), content(1));
    assert_eq!(std::fs::read(dir.join("Show.S02E02.mkv")).unwrap(), content(2));
    assert!(!dir.join("player.exe").exists() || std::fs::read(dir.join("player.exe")).unwrap() != content(3));

    // The size in the listing was unknown; the real size is what counts.
    engine.send(Cmd::Add(vec![too_big]));
    let v = wait(&engine, "size check", |v| v.jobs.first().is_some_and(|j| j.error.is_some())).await;
    assert!(v.jobs[0].error.as_ref().unwrap().contains("over your"), "{:?}", v.jobs[0].error);

    // VPN drops: session gone, searches refused.
    cfg.vpn_adapter = Some("no such adapter".into());
    engine.send(Cmd::Configure(Box::new(cfg.clone())));
    wait(&engine, "kill switch", |v| matches!(v.vpn, VpnState::Blocked(_)) && v.rows.is_empty()).await;
    let r = engine.http().unwrap().body("https://1.1.1.1/", Default::default(), true).await;
    assert!(r.unwrap_err().to_string().contains("VPN is not connected"));

    // VPN returns: the download is remembered.
    cfg.vpn_adapter = Some(loopback().name);
    engine.send(Cmd::Configure(Box::new(cfg)));
    wait(&engine, "session to return", |v| v.rows.first().is_some_and(|r| r.finished)).await;
    engine.shutdown();
    seeder.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}
