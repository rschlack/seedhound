//! Downloads that contain programs wait for the user, and are deleted if the answer is no.
#![cfg(windows)]

mod common;

use std::{net::SocketAddr, path::Path, time::Duration};

use common::{loopback, swarm, wait};
use seedhound::{
    config::Config,
    engine::{Cmd, Engine, Job},
    release::{Link, Release, Select},
};

const PROGRAMS: [&str; 2] = ["app.exe", "tools/run.bat"];

fn job(addr: SocketAddr, select: Select) -> Job {
    let release = Release {
        title: "Film and tools".into(),
        size: 0,
        seeders: Some(1),
        source: "test".into(),
        link: Link::Torrent { url: format!("http://{addr}/a.torrent"), local: true },
        info_hash: None,
    };
    Job { release, select, max_bytes: None, fill: vec![], error: None }
}

fn content(n: u32) -> Vec<u8> {
    (0..300_000u32).map(|i| (i.wrapping_mul(n + 7) >> 3) as u8).collect()
}

/// No program may be on disk under a name that Windows runs.
fn no_programs(out: &Path) -> bool {
    PROGRAMS.iter().all(|p| !out.join("Film").join(p).exists())
}

fn is_empty(dir: &Path) -> bool {
    std::fs::read_dir(dir).unwrap().next().is_none()
}

#[tokio::test(flavor = "multi_thread")]
async fn asks_before_downloading_programs() {
    let root = std::env::temp_dir().join(format!("seedhound-programs-{}", std::process::id()));
    let (src, out, data) = (root.join("src/Film"), root.join("out"), root.join("data"));
    std::fs::create_dir_all(src.join("tools")).unwrap();
    // SAFETY: set before the engine reads it; this is the only test in this file.
    unsafe { std::env::set_var("SEEDHOUND_DATA", &data) };
    std::fs::write(src.join("film.mkv"), content(0)).unwrap();
    std::fs::write(src.join(PROGRAMS[0]), content(1)).unwrap();
    // So small that it arrives whole with the data next to it, wanted or not.
    std::fs::write(src.join(PROGRAMS[1]), &content(2)[..500]).unwrap();
    let (addr, seeder) = swarm(&src, "Film").await;
    let cfg =
        Config { download_dir: out.clone(), vpn_adapter: Some(loopback().name), seed_ratio: 0.0, ..Default::default() };
    let start = || Engine::start(&tokio::runtime::Handle::current(), cfg.clone(), || {});
    let asks_about = |v: &seedhound::engine::View, names: [&str; 2]| {
        v.rows.first().is_some_and(|r| {
            let mut p = r.programs.clone();
            p.sort();
            p == names && r.paused && !r.finished
        })
    };
    let asks = |v: &seedhound::engine::View| asks_about(v, PROGRAMS);
    let skipped = ["app.exe (skipped)", "tools/run.bat (skipped)"];

    // Held before any data arrives, and Resume cannot get around the question.
    let engine = start();
    engine.send(Cmd::Add(vec![job(addr, Select::All)]));
    let id = wait(&engine, "the question", asks).await.rows[0].id;
    engine.send(Cmd::Resume(id));
    wait(&engine, "the refusal", |v| v.notes.iter().any(|n| n.contains("contains programs"))).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let v = engine.view();
    assert!(asks(&v) && v.rows[0].done == 0, "{v:#?}");
    assert!(no_programs(&out));

    // Still asked after a restart. No: the torrent and every file are gone.
    engine.shutdown();
    let engine = start();
    let id = wait(&engine, "the question after a restart", asks).await.rows[0].id;
    engine.send(Cmd::Remove { id, delete_files: true });
    wait(&engine, "removal", |v| v.rows.is_empty()).await;
    assert!(is_empty(&out), "files were left behind");

    // An unfinished download from a version without this check is held too. The seeder is
    // paused so that it cannot finish first.
    engine.send(Cmd::Add(vec![job(addr, Select::All)]));
    wait(&engine, "the question again", asks).await;
    engine.shutdown();
    let session = data.join("session").join("session.json");
    let text = std::fs::read_to_string(&session).unwrap();
    let old = text
        .replace("\"is_paused\":true", "\"is_paused\":false")
        .replace("\"is_paused\": true", "\"is_paused\": false");
    assert_ne!(text, old, "{text}");
    std::fs::write(&session, old).unwrap();
    for p in PROGRAMS {
        let p = out.join("Film").join(p);
        std::fs::rename(seedhound::storage::blocked_path(&p), &p).unwrap();
    }
    let shared = seeder.with_torrents(|it| it.map(|(_, h)| h.clone()).next().unwrap());
    seeder.pause(&shared).await.unwrap();
    let engine = start();
    let id = wait(&engine, "an older download to be held", asks).await.rows[0].id;
    seeder.unpause(&shared).await.unwrap();

    // Yes: everything is downloaded, and it is not asked again.
    engine.send(Cmd::Allow { id, programs: PROGRAMS.map(String::from).to_vec() });
    let v = wait(&engine, "the download", |v| v.rows.first().is_some_and(|r| r.finished)).await;
    assert!(v.rows[0].programs.is_empty());
    assert_eq!(std::fs::read(out.join("Film/app.exe")).unwrap(), content(1));
    assert_eq!(std::fs::read(out.join("Film/tools/run.bat")).unwrap(), &content(2)[..500]);
    engine.send(Cmd::Remove { id, delete_files: true });
    wait(&engine, "removal", |v| v.rows.is_empty()).await;
    assert!(is_empty(&out), "files were left behind");

    // A film search does not want the programs, but asks because the torrent has them.
    engine.send(Cmd::Add(vec![job(addr, Select::Movie)]));
    let v = wait(&engine, "the question about a film", |v| asks_about(v, skipped)).await;
    assert!(v.rows[0].done == 0 && no_programs(&out));
    engine.send(Cmd::Allow { id: v.rows[0].id, programs: v.rows[0].programs.clone() });
    wait(&engine, "the film", |v| v.rows.first().is_some_and(|r| r.finished)).await;
    assert_eq!(std::fs::read(out.join("Film/film.mkv")).unwrap(), content(0));
    assert!(no_programs(&out), "a skipped program was saved");

    // Wanting the programs after all is a new question. Yes gives them their real names, and
    // the download is still complete after a restart.
    engine.send(Cmd::Add(vec![job(addr, Select::All)]));
    let v = wait(&engine, "the question for the rest", asks).await;
    assert!(no_programs(&out));
    engine.send(Cmd::Allow { id: v.rows[0].id, programs: v.rows[0].programs.clone() });
    wait(&engine, "the rest", |v| v.rows.first().is_some_and(|r| r.finished)).await;
    engine.shutdown();
    let engine = start();
    let id = wait(&engine, "the restart", |v| v.rows.first().is_some_and(|r| r.finished)).await.rows[0].id;
    assert_eq!(std::fs::read(out.join("Film/app.exe")).unwrap(), content(1));
    engine.send(Cmd::Remove { id, delete_files: true });
    wait(&engine, "removal", |v| v.rows.is_empty()).await;
    assert!(is_empty(&out), "files were left behind");

    // No to a film's question deletes everything.
    engine.send(Cmd::Add(vec![job(addr, Select::Movie)]));
    let id = wait(&engine, "the last question", |v| asks_about(v, skipped)).await.rows[0].id;
    engine.send(Cmd::Remove { id, delete_files: true });
    wait(&engine, "removal", |v| v.rows.is_empty()).await;
    assert!(is_empty(&out), "files were left behind");

    engine.shutdown();
    seeder.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}
