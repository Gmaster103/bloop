//! Integration tests for SQLite library index, `.bloop.json` sidecar ingestion,
//! directory scanning, and proxy retention pruning.

use std::fs;
use std::path::PathBuf;

use bloop_store::{poster_path, proxy_path, ColorFilter, LibraryStore, NewClip, ProxyStatus};

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bloop-store-{}-{name}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    dir
}

#[test]
fn upserts_filters_and_deletes_clips() {
    let store = LibraryStore::open_in_memory().expect("in-memory store opens");

    let hdr = store
        .upsert_clip(&NewClip {
            path: PathBuf::from("D:\\clips\\clip-hdr.mkv"),
            title: "clip-hdr".to_string(),
            created_at_s: 200,
            start_ns: 0,
            duration_ns: 10_000_000_000,
            bytes: 40_000_000,
            is_hdr: true,
            peak_nits: Some(1000.0),
            sdr_white_nits: Some(200.0),
            truncated: false,
        })
        .expect("insert hdr");

    let sdr = store
        .upsert_clip(&NewClip {
            path: PathBuf::from("D:\\clips\\clip-sdr.mkv"),
            title: "clip-sdr".to_string(),
            created_at_s: 100,
            start_ns: 0,
            duration_ns: 5_000_000_000,
            bytes: 12_000_000,
            is_hdr: false,
            peak_nits: None,
            sdr_white_nits: None,
            truncated: true,
        })
        .expect("insert sdr");

    let all = store.list_clips(ColorFilter::All).expect("list all");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].id, hdr.id);
    assert_eq!(all[1].id, sdr.id);

    let hdr_only = store.list_clips(ColorFilter::Hdr).expect("list hdr");
    assert_eq!(hdr_only.len(), 1);
    assert_eq!(hdr_only[0].peak_nits, Some(1000.0));

    let sdr_only = store.list_clips(ColorFilter::Sdr).expect("list sdr");
    assert_eq!(sdr_only.len(), 1);
    assert!(sdr_only[0].truncated);

    let deleted = store.delete_clip(hdr.id).expect("delete hdr");
    assert!(deleted.is_some());
    assert_eq!(store.list_clips(ColorFilter::All).unwrap().len(), 1);
}

#[test]
fn ingests_sidecars_scans_folders_and_prunes_stale_entries() {
    let dir = temp_dir("scan");
    let db = dir.join("library.db");
    let clips_dir = dir.join("clips").join("2026-11-27");
    let buffer_dir = dir.join("buffer");
    let cache_dir = dir.join(".cache");
    fs::create_dir_all(&clips_dir).unwrap();
    fs::create_dir_all(&buffer_dir).unwrap();
    fs::create_dir_all(&cache_dir).unwrap();

    // Buffer segments and cached MP4s must be ignored by `scan_dir`.
    fs::write(buffer_dir.join("seg-000001.mkv"), b"seg").unwrap();

    let hdr_mkv = clips_dir.join("clutch.mkv");
    fs::write(&hdr_mkv, b"fake-hdr-mkv").unwrap();
    fs::write(
        hdr_mkv.with_extension("bloop.json"),
        r#"{"color":{"primaries":"bt2020","transfer":"pq","matrix":"bt2020nc","range":"limited","peak_nits":1000},"start_ns":1000000000,"duration_ns":12000000000,"truncated":false}"#,
    )
    .unwrap();

    let sdr_mkv = clips_dir.join("desktop.mkv");
    fs::write(&sdr_mkv, b"fake-sdr-mkv").unwrap();
    fs::write(
        sdr_mkv.with_extension("bloop.json"),
        r#"{"color":{"primaries":"bt709","transfer":"srgb","matrix":"bt709","range":"limited","peak_nits":null},"start_ns":0,"duration_ns":5000000000,"truncated":true}"#,
    )
    .unwrap();

    let store = LibraryStore::open(&db).expect("open sqlite store");
    let report = store.scan_dir(&dir).expect("initial scan");
    assert_eq!(report.added, 2);
    assert_eq!(report.removed, 0);

    let items = store.list_clips(ColorFilter::All).unwrap();
    assert_eq!(items.len(), 2);
    let clutch = items.iter().find(|c| c.title == "clutch").unwrap();
    assert!(clutch.is_hdr);
    assert_eq!(clutch.peak_nits, Some(1000.0));
    assert_eq!(clutch.duration_ns, 12_000_000_000);

    // Attach poster and proxy, then verify proxy pruning by age.
    let poster = poster_path(&cache_dir, clutch.id);
    let proxy = proxy_path(&cache_dir, clutch.id);
    fs::create_dir_all(poster.parent().unwrap()).unwrap();
    fs::create_dir_all(proxy.parent().unwrap()).unwrap();
    fs::write(&poster, b"jpg").unwrap();
    fs::write(&proxy, b"mp4").unwrap();
    store.set_poster(clutch.id, &poster).unwrap();
    store
        .set_proxy(clutch.id, ProxyStatus::Ready, Some(&proxy))
        .unwrap();

    let updated = store.get_clip(clutch.id).unwrap().unwrap();
    assert_eq!(updated.proxy_status, ProxyStatus::Ready);
    assert_eq!(updated.poster_path, Some(poster));

    let pruned = store
        .prune_proxies(3600, updated.created_at_s + 7200)
        .expect("prune old proxy");
    assert_eq!(pruned, vec![proxy.clone()]);
    assert!(!proxy.exists());

    let after_prune = store.get_clip(clutch.id).unwrap().unwrap();
    assert_eq!(after_prune.proxy_status, ProxyStatus::Pending);
    assert_eq!(after_prune.proxy_path, None);

    // Remove one clip from disk and re-scan.
    fs::remove_file(&sdr_mkv).unwrap();
    let rescan = store.scan_dir(&dir).expect("rescan");
    assert_eq!(rescan.added, 0);
    assert_eq!(rescan.removed, 1);
    assert_eq!(store.list_clips(ColorFilter::All).unwrap().len(), 1);
}
