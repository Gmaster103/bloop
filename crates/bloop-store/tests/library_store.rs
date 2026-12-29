//! Integration tests for SQLite library index, `.bloop.json` sidecar ingestion,
//! directory scanning, and proxy retention pruning.

use std::fs;
use std::path::{Path, PathBuf};

use bloop_store::{
    dated_screenshot_dir, poster_path, proxy_path, ColorFilter, LibraryStore, NewClip,
    NewScreenshot, ProxyStatus,
};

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
            game: None,
            exe_name: None,
            favorite: false,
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
            game: None,
            exe_name: None,
            favorite: false,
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

#[test]
fn upserts_scans_filters_and_deletes_screenshots() {
    let dir = temp_dir("screenshots");
    let db = dir.join("library.db");
    let shot_dir = dated_screenshot_dir(&dir, 1_795_737_600);
    assert_eq!(
        shot_dir,
        dir.join("screenshots").join("2026-11-27")
    );
    fs::create_dir_all(&shot_dir).unwrap();

    // Fake minimal valid 24-byte PNG headers so IHDR dimensions can be parsed.
    let mut fake_png = Vec::from(*b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");
    fake_png.extend_from_slice(&1920u32.to_be_bytes());
    fake_png.extend_from_slice(&1080u32.to_be_bytes());

    let hdr_sdr = shot_dir.join("shot-hdr.png");
    let hdr_master = shot_dir.join("shot-hdr.hdr.png");
    fs::write(&hdr_sdr, &fake_png).unwrap();
    fs::write(&hdr_master, &fake_png).unwrap();
    fs::write(
        hdr_sdr.with_extension("bloop.json"),
        r#"{"kind":"screenshot","width":800,"height":450,"is_hdr":true,"peak_nits":1000.0,"sdr_white_nits":203.0,"hdr_master_file":"shot-hdr.hdr.png","region":{"x":10,"y":20,"width":800,"height":450}}"#,
    )
    .unwrap();

    let sdr_png = shot_dir.join("shot-sdr.png");
    fs::write(&sdr_png, &fake_png).unwrap();

    let store = LibraryStore::open(&db).expect("open store");
    let report = store.scan_dir(&dir).expect("scan screenshots");
    // `.hdr.png` must be linked to `shot-hdr.png`, not indexed as a duplicate row.
    assert_eq!(report.added, 2);
    assert_eq!(report.removed, 0);

    let all = store.list_screenshots(ColorFilter::All).unwrap();
    assert_eq!(all.len(), 2);

    let hdr_only = store.list_screenshots(ColorFilter::Hdr).unwrap();
    assert_eq!(hdr_only.len(), 1);
    assert_eq!(hdr_only[0].width, 800);
    assert_eq!(hdr_only[0].height, 450);
    assert!(hdr_only[0].is_region);
    assert_eq!(hdr_only[0].hdr_master_path.as_ref(), Some(&hdr_master));

    let sdr_only = store.list_screenshots(ColorFilter::Sdr).unwrap();
    assert_eq!(sdr_only.len(), 1);
    assert_eq!(sdr_only[0].width, 1920);
    assert_eq!(sdr_only[0].height, 1080);
    assert!(!sdr_only[0].is_region);

    // Direct upsert + delete check.
    let manual = store
        .upsert_screenshot(&NewScreenshot {
            path: shot_dir.join("manual.png"),
            hdr_master_path: None,
            title: "manual".to_string(),
            created_at_s: 300,
            width: 640,
            height: 360,
            bytes: 42,
            hdr_bytes: None,
            is_hdr: false,
            peak_nits: None,
            sdr_white_nits: None,
            is_region: false,
            game: None,
            exe_name: None,
            favorite: false,
        })
        .unwrap();
    assert!(store.delete_screenshot(manual.id).unwrap().is_some());

    // Remove SDR file from disk -> pruned on rescan.
    fs::remove_file(&sdr_png).unwrap();
    let rescan = store.scan_dir(&dir).unwrap();
    assert_eq!(rescan.removed, 1);
    assert_eq!(store.list_screenshots(ColorFilter::All).unwrap().len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn scans_clean_layout_with_separate_metadata_and_prunes_on_folder_switch() {
    let dir = temp_dir("clean-layout");
    let clips_a = dir.join("clips_a");
    let clips_b = dir.join("clips_b");
    let data = dir.join("data");
    let meta = data.join("metadata");
    let shots = data.join("screenshots");
    fs::create_dir_all(&clips_a).unwrap();
    fs::create_dir_all(&clips_b).unwrap();
    fs::create_dir_all(&meta).unwrap();
    fs::create_dir_all(&shots).unwrap();

    // Clean clip in clips_a with metadata only in `data/metadata/`.
    let clean_mkv = clips_a.join("clean.mkv");
    fs::write(&clean_mkv, b"fake-clean-mkv").unwrap();
    fs::write(
        meta.join("clean.bloop.json"),
        r#"{"color":{"primaries":"bt2020","transfer":"pq","matrix":"bt2020nc","range":"limited","peak_nits":1000},"start_ns":0,"duration_ns":12000000000,"truncated":false}"#,
    )
    .unwrap();

    // Legacy clip in clips_a with sibling sidecar fallback.
    let legacy_mkv = clips_a.join("legacy.mkv");
    fs::write(&legacy_mkv, b"fake-legacy-mkv").unwrap();
    fs::write(
        legacy_mkv.with_extension("bloop.json"),
        r#"{"color":{"primaries":"bt709","transfer":"srgb","matrix":"bt709","range":"limited","peak_nits":null},"start_ns":0,"duration_ns":4000000000,"truncated":true}"#,
    )
    .unwrap();

    // Screenshot in data/screenshots.
    let mut fake_png = Vec::from(*b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");
    fake_png.extend_from_slice(&1280u32.to_be_bytes());
    fake_png.extend_from_slice(&720u32.to_be_bytes());
    fs::write(shots.join("shot.png"), &fake_png).unwrap();

    let store = LibraryStore::open(&data.join("library.db")).expect("open sqlite store");
    let report_a = store
        .scan_layout(&clips_a, Some(&shots), Some(&meta), true)
        .expect("scan clips_a");
    assert_eq!(report_a.added, 3);
    assert_eq!(report_a.removed, 0);

    let items_a = store.list_clips(ColorFilter::All).unwrap();
    assert_eq!(items_a.len(), 2);
    let clean = items_a.iter().find(|c| c.title == "clean").unwrap();
    assert!(clean.is_hdr);
    assert_eq!(clean.peak_nits, Some(1000.0));
    assert_eq!(clean.duration_ns, 12_000_000_000);
    let legacy = items_a.iter().find(|c| c.title == "legacy").unwrap();
    assert!(!legacy.is_hdr);
    assert!(legacy.truncated);

    // Switch to clips_b: clips_a rows are pruned even though files still exist on disk.
    let clip_b = clips_b.join("second.mkv");
    fs::write(&clip_b, b"fake-b-mkv").unwrap();
    let report_b = store
        .scan_layout(&clips_b, Some(&shots), Some(&meta), true)
        .expect("scan clips_b");
    assert_eq!(report_b.added, 1);
    assert_eq!(report_b.removed, 2);
    let items_b = store.list_clips(ColorFilter::All).unwrap();
    assert_eq!(items_b.len(), 1);
    assert_eq!(items_b[0].title, "second");
    assert_eq!(store.list_screenshots(ColorFilter::All).unwrap().len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn batch_deletes_multiple_clips_and_screenshots() {
    let store = LibraryStore::open_in_memory().expect("in-memory store opens");

    let make_clip = |name: &str, created_at_s: i64| NewClip {
        path: PathBuf::from(format!("D:\\clips\\{name}.mkv")),
        title: name.to_string(),
        created_at_s,
        start_ns: 0,
        duration_ns: 5_000_000_000,
        bytes: 1_000_000,
        is_hdr: false,
        peak_nits: None,
        sdr_white_nits: None,
        truncated: false,
        game: None,
        exe_name: None,
        favorite: false,
    };
    let c1 = store.upsert_clip(&make_clip("c1", 100)).unwrap();
    let c2 = store.upsert_clip(&make_clip("c2", 200)).unwrap();
    let c3 = store.upsert_clip(&make_clip("c3", 300)).unwrap();

    assert!(store.delete_clips(&[]).unwrap().is_empty());

    let removed_clips = store
        .delete_clips(&[c1.id, c3.id, c1.id, 999_999])
        .expect("batch delete clips");
    assert_eq!(removed_clips.len(), 2);
    let removed_clip_ids: Vec<i64> = removed_clips.iter().map(|c| c.id).collect();
    assert!(removed_clip_ids.contains(&c1.id));
    assert!(removed_clip_ids.contains(&c3.id));

    let remaining_clips = store.list_clips(ColorFilter::All).unwrap();
    assert_eq!(remaining_clips.len(), 1);
    assert_eq!(remaining_clips[0].id, c2.id);

    let make_shot = |name: &str, created_at_s: i64| NewScreenshot {
        path: PathBuf::from(format!("D:\\shots\\{name}.png")),
        hdr_master_path: None,
        title: name.to_string(),
        created_at_s,
        width: 1920,
        height: 1080,
        bytes: 100_000,
        hdr_bytes: None,
        is_hdr: false,
        peak_nits: None,
        sdr_white_nits: None,
        is_region: false,
        game: None,
        exe_name: None,
        favorite: false,
    };
    let s1 = store.upsert_screenshot(&make_shot("s1", 100)).unwrap();
    let s2 = store.upsert_screenshot(&make_shot("s2", 200)).unwrap();
    let s3 = store.upsert_screenshot(&make_shot("s3", 300)).unwrap();

    assert!(store.delete_screenshots(&[]).unwrap().is_empty());

    let removed_shots = store
        .delete_screenshots(&[s1.id, s2.id, s2.id, 999_999])
        .expect("batch delete screenshots");
    assert_eq!(removed_shots.len(), 2);
    let removed_shot_ids: Vec<i64> = removed_shots.iter().map(|s| s.id).collect();
    assert!(removed_shot_ids.contains(&s1.id));
    assert!(removed_shot_ids.contains(&s2.id));

    let remaining_shots = store.list_screenshots(ColorFilter::All).unwrap();
    assert_eq!(remaining_shots.len(), 1);
    assert_eq!(remaining_shots[0].id, s3.id);
}

#[test]
fn renames_clip_preserving_id_poster_and_proxy_and_checks_path_collisions() {
    let store = LibraryStore::open_in_memory().expect("in-memory store opens");

    let c1 = store
        .upsert_clip(&NewClip {
            path: PathBuf::from("D:\\clips\\Original.mkv"),
            title: "Original".to_string(),
            created_at_s: 200,
            start_ns: 0,
            duration_ns: 10_000_000_000,
            bytes: 40_000_000,
            is_hdr: true,
            peak_nits: Some(1000.0),
            sdr_white_nits: Some(203.0),
            truncated: false,
            game: Some("Elden Ring".to_string()),
            exe_name: Some("eldenring.exe".to_string()),
            favorite: true,
        })
        .expect("insert c1");
    let c2 = store
        .upsert_clip(&NewClip {
            path: PathBuf::from("D:\\clips\\Other.mkv"),
            title: "Other".to_string(),
            created_at_s: 100,
            start_ns: 0,
            duration_ns: 5_000_000_000,
            bytes: 12_000_000,
            is_hdr: false,
            peak_nits: None,
            sdr_white_nits: None,
            truncated: false,
            game: None,
            exe_name: None,
            favorite: false,
        })
        .expect("insert c2");

    let poster = PathBuf::from("D:\\clips\\.cache\\posters\\clip-1.jpg");
    let proxy = PathBuf::from("D:\\clips\\.cache\\proxies\\clip-1.mp4");
    store.set_poster(c1.id, &poster).unwrap();
    store
        .set_proxy(c1.id, ProxyStatus::Ready, Some(&proxy))
        .unwrap();

    // Case-insensitive collision detection against c2, but not against c1 itself.
    assert!(store
        .has_clip_at_path_except(Path::new("D:\\clips\\other.mkv"), c1.id)
        .unwrap());
    assert!(!store
        .has_clip_at_path_except(Path::new("D:\\clips\\original.mkv"), c1.id)
        .unwrap());

    let renamed = store
        .rename_clip(c1.id, Path::new("D:\\clips\\Renamed.mkv"), "Renamed")
        .expect("rename c1")
        .expect("c1 exists");
    assert_eq!(renamed.id, c1.id);
    assert_eq!(renamed.path, PathBuf::from("D:\\clips\\Renamed.mkv"));
    assert_eq!(renamed.title, "Renamed");
    assert_eq!(renamed.poster_path, Some(poster));
    assert_eq!(renamed.proxy_path, Some(proxy));
    assert_eq!(renamed.proxy_status, ProxyStatus::Ready);
    assert_eq!(renamed.game.as_deref(), Some("Elden Ring"));
    assert_eq!(renamed.exe_name.as_deref(), Some("eldenring.exe"));
    assert!(renamed.favorite);

    assert!(store
        .rename_clip(999_999, Path::new("D:\\clips\\Missing.mkv"), "Missing")
        .unwrap()
        .is_none());
    let _ = c2;
}

#[test]
fn migrates_legacy_v023_schema_without_losing_rows() {
    let dir = temp_dir("legacy-migration");
    let db_path = dir.join("library.db");

    {
        let conn = rusqlite::Connection::open(&db_path).expect("create legacy db");
        conn.execute_batch(
            r#"
            CREATE TABLE clips (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL,
                created_at_s INTEGER NOT NULL,
                start_ns INTEGER NOT NULL,
                duration_ns INTEGER NOT NULL,
                bytes INTEGER NOT NULL,
                is_hdr INTEGER NOT NULL,
                peak_nits REAL,
                sdr_white_nits REAL,
                truncated INTEGER NOT NULL,
                poster_path TEXT,
                proxy_path TEXT,
                proxy_status TEXT NOT NULL DEFAULT 'pending'
            );
            INSERT INTO clips (path, title, created_at_s, start_ns, duration_ns, bytes, is_hdr, truncated)
            VALUES ('D:\\clips\\old.mkv', 'old', 123, 0, 5000000000, 999, 1, 0);
            CREATE TABLE screenshots (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                path TEXT NOT NULL UNIQUE,
                hdr_master_path TEXT,
                title TEXT NOT NULL,
                created_at_s INTEGER NOT NULL,
                width INTEGER NOT NULL,
                height INTEGER NOT NULL,
                bytes INTEGER NOT NULL,
                hdr_bytes INTEGER,
                is_hdr INTEGER NOT NULL,
                peak_nits REAL,
                sdr_white_nits REAL,
                is_region INTEGER NOT NULL DEFAULT 0
            );
            INSERT INTO screenshots (path, title, created_at_s, width, height, bytes, is_hdr, is_region)
            VALUES ('D:\\shots\\old.png', 'old-shot', 456, 1920, 1080, 555, 0, 0);
            "#,
        )
        .unwrap();
    }

    let store = LibraryStore::open(&db_path).expect("migrate legacy db");
    let clips = store.list_clips(ColorFilter::All).unwrap();
    assert_eq!(clips.len(), 1);
    assert_eq!(clips[0].title, "old");
    assert_eq!(clips[0].game, None);
    assert_eq!(clips[0].exe_name, None);
    assert!(!clips[0].favorite);

    let shots = store.list_screenshots(ColorFilter::All).unwrap();
    assert_eq!(shots.len(), 1);
    assert_eq!(shots[0].title, "old-shot");
    assert_eq!(shots[0].game, None);
    assert!(!shots[0].favorite);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn persists_game_and_favorite_across_sidecar_patch_and_rescan() {
    let dir = temp_dir("game-fav-roundtrip");
    let db = dir.join("library.db");
    let clips_dir = dir.join("clips");
    let shots_dir = dir.join("screenshots");
    fs::create_dir_all(&clips_dir).unwrap();
    fs::create_dir_all(&shots_dir).unwrap();

    let clip_path = clips_dir.join("Elden Ring 2026-12-04 18-30-12.mkv");
    fs::write(&clip_path, b"mkv").unwrap();
    fs::write(
        clip_path.with_extension("bloop.json"),
        r#"{"color":{"primaries":"bt2020","transfer":"pq","matrix":"bt2020nc","range":"limited","peak_nits":1000},"start_ns":0,"duration_ns":8000000000,"truncated":false,"game":"ELDEN RING","exe_name":"eldenring.exe","favorite":false}"#,
    )
    .unwrap();

    let mut fake_png = Vec::from(*b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR");
    fake_png.extend_from_slice(&1280u32.to_be_bytes());
    fake_png.extend_from_slice(&720u32.to_be_bytes());
    let shot_path = shots_dir.join("Elden Ring 2026-12-04 18-30-15.png");
    fs::write(&shot_path, &fake_png).unwrap();
    fs::write(
        shot_path.with_extension("bloop.json"),
        r#"{"kind":"screenshot","width":1280,"height":720,"is_hdr":false,"game":"ELDEN RING","exe_name":"eldenring.exe","favorite":false}"#,
    )
    .unwrap();

    let store = LibraryStore::open(&db).unwrap();
    store.scan_dir(&dir).unwrap();

    let clip = store.list_clips(ColorFilter::All).unwrap()[0].clone();
    assert_eq!(clip.game.as_deref(), Some("ELDEN RING"));
    assert_eq!(clip.exe_name.as_deref(), Some("eldenring.exe"));
    assert!(!clip.favorite);

    // Toggle favorite and update game via exe batch, then patch sidecars.
    let fav_clip = store.set_clip_favorite(clip.id, true).unwrap().unwrap();
    bloop_store::patch_clip_sidecar_metadata(
        &fav_clip.path,
        None,
        None,
        None,
        Some(true),
        &fav_clip,
    )
    .unwrap();

    let (upd_clips, upd_shots) = store
        .set_game_for_exe("ELDENRING.EXE", Some("Elden Ring"))
        .unwrap();
    assert_eq!(upd_clips.len(), 1);
    assert_eq!(upd_shots.len(), 1);
    bloop_store::patch_clip_sidecar_metadata(
        &upd_clips[0].path,
        None,
        Some(Some("Elden Ring")),
        None,
        None,
        &upd_clips[0],
    )
    .unwrap();
    bloop_store::patch_screenshot_sidecar_metadata(
        &upd_shots[0].path,
        Some(Some("Elden Ring")),
        None,
        Some(true),
        &upd_shots[0],
    )
    .unwrap();

    // Re-ingest into a fresh DB from disk sidecars only.
    let fresh = LibraryStore::open_in_memory().unwrap();
    fresh.scan_dir(&dir).unwrap();
    let fresh_clip = fresh.list_clips(ColorFilter::All).unwrap()[0].clone();
    let fresh_shot = fresh.list_screenshots(ColorFilter::All).unwrap()[0].clone();
    assert_eq!(fresh_clip.game.as_deref(), Some("Elden Ring"));
    assert_eq!(fresh_clip.exe_name.as_deref(), Some("eldenring.exe"));
    assert!(fresh_clip.favorite);
    assert_eq!(fresh_shot.game.as_deref(), Some("Elden Ring"));
    assert!(fresh_shot.favorite);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn quota_usage_and_prune_selection_protect_favorites_and_latest_clip() {
    let store = LibraryStore::open_in_memory().unwrap();
    let make = |name: &str, created_at_s: i64, bytes: u64, favorite: bool| NewClip {
        path: PathBuf::from(format!("D:\\clips\\{name}.mkv")),
        title: name.to_string(),
        created_at_s,
        start_ns: 0,
        duration_ns: 5_000_000_000,
        bytes,
        is_hdr: false,
        peak_nits: None,
        sdr_white_nits: None,
        truncated: false,
        game: None,
        exe_name: None,
        favorite,
    };

    let fav = store.upsert_clip(&make("fav-old", 10, 400, true)).unwrap();
    let c1 = store.upsert_clip(&make("old-1", 20, 300, false)).unwrap();
    let c2 = store.upsert_clip(&make("old-2", 30, 300, false)).unwrap();
    let latest = store.upsert_clip(&make("latest", 40, 300, false)).unwrap();

    // Total = 1300, favorites = 400, prunable = 900.
    let usage = store.clip_quota_usage().unwrap();
    assert_eq!(usage.total_clip_bytes, 1300);
    assert_eq!(usage.protected_favorite_bytes, 400);
    assert_eq!(usage.prunable_clip_bytes, 900);
    assert_eq!(usage.total_clips, 4);
    assert_eq!(usage.favorite_clips, 1);

    // Under quota -> empty.
    assert!(store.select_clips_to_prune_for_quota(1300, None).unwrap().is_empty());

    // Quota 800 requires pruning 500 bytes -> picks old-1 (300) and old-2 (300), skips fav & latest.
    let selected = store
        .select_clips_to_prune_for_quota(800, Some(latest.id))
        .unwrap();
    let ids: Vec<i64> = selected.iter().map(|c| c.id).collect();
    assert_eq!(ids, vec![c1.id, c2.id]);
    assert!(!ids.contains(&fav.id));
    assert!(!ids.contains(&latest.id));

    // Even if quota is below favorites alone, favorites and protect_clip_id are never selected.
    let extreme = store
        .select_clips_to_prune_for_quota(100, Some(latest.id))
        .unwrap();
    let extreme_ids: Vec<i64> = extreme.iter().map(|c| c.id).collect();
    assert_eq!(extreme_ids, vec![c1.id, c2.id]);
}
