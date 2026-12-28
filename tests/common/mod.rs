//! A torrent swarm on this PC, for tests that download real files without the internet.

use std::{
    io::{Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use librqbit::{AddTorrent, AddTorrentOptions, CreateTorrentOptions, ListenerOptions, Session, SessionOptions};
use seedhound::{
    engine::{Engine, View},
    net,
};

pub fn loopback() -> net::Adapter {
    let all = net::adapters().unwrap();
    all.into_iter().find(|a| a.ipv4 == Some(Ipv4Addr::LOCALHOST)).expect("loopback adapter")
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

pub async fn wait(engine: &Engine, what: &str, ok: impl Fn(&View) -> bool) -> View {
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

/// Shares the files in `src`. Any path at the returned address gives the torrent file.
pub async fn swarm(src: &Path, name: &str) -> (SocketAddr, Arc<Session>) {
    let web = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = web.local_addr().unwrap();
    let opts = CreateTorrentOptions {
        name: Some(name),
        piece_length: Some(65_536),
        trackers: vec![format!("http://{addr}/announce")],
    };
    let spawner = librqbit::spawn_utils::BlockingSpawner::new(1);
    let torrent = librqbit::create_torrent(src, opts, &spawner).await.unwrap().as_bytes().unwrap();
    let seeder = Session::new_with_opts(
        src.parent().unwrap().to_owned(),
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
    (addr, seeder)
}
