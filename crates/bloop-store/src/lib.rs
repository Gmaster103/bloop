//! SQLite library index, `.bloop.json` sidecar ingestion, folder scanning,
//! and proxy retention management for saved `bloop` clips.

use std::collections::HashSet;
use std::error::Error as StdError;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS clips (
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
    proxy_status TEXT NOT NULL DEFAULT 'pending',
    game TEXT,
    exe_name TEXT,
    favorite INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_clips_created ON clips(created_at_s DESC, id DESC);
CREATE TABLE IF NOT EXISTS screenshots (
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
    is_region INTEGER NOT NULL DEFAULT 0,
    game TEXT,
    exe_name TEXT,
    favorite INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_screenshots_created ON screenshots(created_at_s DESC, id DESC);
"#;

/// Status of a clip's 720p SDR WebView2 preview proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyStatus {
    Pending,
    Ready,
    Failed,
}

impl ProxyStatus {
    fn as_str(self) -> &'static str {
        match self {
            ProxyStatus::Pending => "pending",
            ProxyStatus::Ready => "ready",
            ProxyStatus::Failed => "failed",
        }
    }

    fn parse(raw: &str) -> Self {
        match raw {
            "ready" => ProxyStatus::Ready,
            "failed" => ProxyStatus::Failed,
            _ => ProxyStatus::Pending,
        }
    }
}

/// Filter applied when listing indexed clips.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorFilter {
    All,
    Hdr,
    Sdr,
}

/// One indexed master clip record stored in SQLite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipRecord {
    pub id: i64,
    pub path: PathBuf,
    pub title: String,
    pub created_at_s: i64,
    pub start_ns: i64,
    pub duration_ns: i64,
    pub bytes: u64,
    pub is_hdr: bool,
    pub peak_nits: Option<f32>,
    pub sdr_white_nits: Option<f32>,
    pub truncated: bool,
    pub poster_path: Option<PathBuf>,
    pub proxy_path: Option<PathBuf>,
    pub proxy_status: ProxyStatus,
    pub game: Option<String>,
    pub exe_name: Option<String>,
    pub favorite: bool,
}

/// Input metadata used to insert or refresh a clip row.
#[derive(Debug, Clone)]
pub struct NewClip {
    pub path: PathBuf,
    pub title: String,
    pub created_at_s: i64,
    pub start_ns: i64,
    pub duration_ns: i64,
    pub bytes: u64,
    pub is_hdr: bool,
    pub peak_nits: Option<f32>,
    pub sdr_white_nits: Option<f32>,
    pub truncated: bool,
    pub game: Option<String>,
    pub exe_name: Option<String>,
    pub favorite: bool,
}

/// One indexed screenshot record stored in SQLite.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScreenshotRecord {
    pub id: i64,
    pub path: PathBuf,
    pub hdr_master_path: Option<PathBuf>,
    pub title: String,
    pub created_at_s: i64,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub hdr_bytes: Option<u64>,
    pub is_hdr: bool,
    pub peak_nits: Option<f32>,
    pub sdr_white_nits: Option<f32>,
    pub is_region: bool,
    pub game: Option<String>,
    pub exe_name: Option<String>,
    pub favorite: bool,
}

/// Input metadata used to insert or refresh a screenshot row.
#[derive(Debug, Clone)]
pub struct NewScreenshot {
    pub path: PathBuf,
    pub hdr_master_path: Option<PathBuf>,
    pub title: String,
    pub created_at_s: i64,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub hdr_bytes: Option<u64>,
    pub is_hdr: bool,
    pub peak_nits: Option<f32>,
    pub sdr_white_nits: Option<f32>,
    pub is_region: bool,
    pub game: Option<String>,
    pub exe_name: Option<String>,
    pub favorite: bool,
}

/// Summary returned by [`LibraryStore::scan_dir`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScanReport {
    pub added: usize,
    pub removed: usize,
}

/// Errors produced by [`LibraryStore`].
#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    Io(io::Error),
    Sidecar(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::Sqlite(err) => write!(formatter, "database error: {err}"),
            StoreError::Io(err) => write!(formatter, "filesystem error: {err}"),
            StoreError::Sidecar(msg) => write!(formatter, "invalid sidecar metadata: {msg}"),
        }
    }
}

impl StdError for StoreError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            StoreError::Sqlite(err) => Some(err),
            StoreError::Io(err) => Some(err),
            StoreError::Sidecar(_) => None,
        }
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(err: rusqlite::Error) -> Self {
        StoreError::Sqlite(err)
    }
}

impl From<io::Error> for StoreError {
    fn from(err: io::Error) -> Self {
        StoreError::Io(err)
    }
}

#[derive(Debug, Deserialize)]
struct SidecarColor {
    transfer: String,
    peak_nits: Option<f32>,
}

#[derive(Debug, Deserialize)]
struct SidecarJson {
    color: SidecarColor,
    start_ns: i64,
    duration_ns: i64,
    truncated: bool,
    #[serde(default)]
    sdr_white_nits: Option<f32>,
    #[serde(default)]
    game: Option<String>,
    #[serde(default)]
    exe_name: Option<String>,
    #[serde(default)]
    favorite: bool,
}

#[derive(Debug, Deserialize)]
struct ScreenshotSidecarJson {
    #[serde(default)]
    width: u32,
    #[serde(default)]
    height: u32,
    #[serde(default)]
    is_hdr: bool,
    #[serde(default)]
    peak_nits: Option<f32>,
    #[serde(default)]
    sdr_white_nits: Option<f32>,
    #[serde(default)]
    hdr_master_file: Option<String>,
    #[serde(default)]
    region: Option<serde_json::Value>,
    #[serde(default)]
    game: Option<String>,
    #[serde(default)]
    exe_name: Option<String>,
    #[serde(default)]
    favorite: bool,
}

/// SQLite-backed clip library index.
pub struct LibraryStore {
    conn: Connection,
}

/// Disk usage summary across indexed clips for quota reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QuotaUsage {
    pub total_clip_bytes: u64,
    pub protected_favorite_bytes: u64,
    pub prunable_clip_bytes: u64,
    pub total_clips: usize,
    pub favorite_clips: usize,
}

impl LibraryStore {
    /// Open or initialize the SQLite library index at `db_path` (creating
    /// parent directories if missing and enabling WAL mode).
    pub fn open(db_path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(db_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(SCHEMA_SQL)?;
        migrate_schema(&conn)?;
        Ok(Self { conn })
    }

    /// Open an isolated in-memory index (useful for tests).
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA_SQL)?;
        migrate_schema(&conn)?;
        Ok(Self { conn })
    }

    /// Insert or refresh a clip row keyed by its unique file path, preserving
    /// any existing poster or proxy state on conflict.
    pub fn upsert_clip(&self, clip: &NewClip) -> Result<ClipRecord, StoreError> {
        let path_str = path_to_string(&clip.path);
        let bytes = i64::try_from(clip.bytes).unwrap_or(i64::MAX);
        let game = normalize_opt_string(clip.game.as_deref());
        let exe_name = normalize_opt_string(clip.exe_name.as_deref()).map(|s| s.to_ascii_lowercase());
        self.conn.execute(
            r#"
            INSERT INTO clips (
                path, title, created_at_s, start_ns, duration_ns, bytes,
                is_hdr, peak_nits, sdr_white_nits, truncated, game, exe_name, favorite
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
            ON CONFLICT(path) DO UPDATE SET
                title = excluded.title,
                created_at_s = excluded.created_at_s,
                start_ns = excluded.start_ns,
                duration_ns = excluded.duration_ns,
                bytes = excluded.bytes,
                is_hdr = excluded.is_hdr,
                peak_nits = excluded.peak_nits,
                sdr_white_nits = excluded.sdr_white_nits,
                truncated = excluded.truncated,
                game = excluded.game,
                exe_name = excluded.exe_name,
                favorite = excluded.favorite
            "#,
            params![
                path_str,
                clip.title,
                clip.created_at_s,
                clip.start_ns,
                clip.duration_ns,
                bytes,
                i32::from(clip.is_hdr),
                clip.peak_nits.map(f64::from),
                clip.sdr_white_nits.map(f64::from),
                i32::from(clip.truncated),
                game,
                exe_name,
                i32::from(clip.favorite),
            ],
        )?;

        self.get_by_path(&path_str)?
            .ok_or_else(|| StoreError::Sidecar("upserted clip missing from index".to_string()))
    }

    /// Read file stats and sibling `.bloop.json` sidecar (if present) for
    /// `mkv_path`, then upsert into the library index.
    pub fn ingest_clip(&self, mkv_path: &Path) -> Result<ClipRecord, StoreError> {
        self.ingest_clip_with_sidecar_dir(mkv_path, None)
    }

    /// Read file stats and `.bloop.json` sidecar for `mkv_path` (checking
    /// `sidecar_dir` first when provided, then falling back to a sibling sidecar),
    /// then upsert into the library index.
    pub fn ingest_clip_with_sidecar_dir(
        &self,
        mkv_path: &Path,
        sidecar_dir: Option<&Path>,
    ) -> Result<ClipRecord, StoreError> {
        let meta = fs::metadata(mkv_path)?;
        let bytes = meta.len();
        let created_at_s = meta
            .modified()
            .ok()
            .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let title = mkv_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "clip".to_string());

        let sibling_sidecar = mkv_path.with_extension("bloop.json");
        let sidecar_path = if let Some(dir) = sidecar_dir {
            let candidate = sidecar_path_for(mkv_path, Some(dir));
            if candidate.exists() {
                Some(candidate)
            } else if sibling_sidecar.exists() {
                Some(sibling_sidecar)
            } else {
                None
            }
        } else if sibling_sidecar.exists() {
            Some(sibling_sidecar)
        } else {
            None
        };

        let (is_hdr, peak_nits, sdr_white_nits, start_ns, duration_ns, truncated, game, exe_name, favorite) =
            if let Some(sidecar_path) = sidecar_path {
                let raw = fs::read_to_string(&sidecar_path)?;
                let parsed: SidecarJson = serde_json::from_str(&raw).map_err(|err| {
                    StoreError::Sidecar(format!("{}: {err}", sidecar_path.display()))
                })?;
                (
                    parsed.color.transfer == "pq",
                    parsed.color.peak_nits,
                    parsed.sdr_white_nits,
                    parsed.start_ns,
                    parsed.duration_ns,
                    parsed.truncated,
                    normalize_opt_string(parsed.game.as_deref()),
                    normalize_opt_string(parsed.exe_name.as_deref())
                        .map(|s| s.to_ascii_lowercase()),
                    parsed.favorite,
                )
            } else {
                let existing = self.get_by_path(&path_to_string(mkv_path))?;
                match existing {
                    Some(prev) => (false, None, None, 0, 0, false, prev.game, prev.exe_name, prev.favorite),
                    None => (false, None, None, 0, 0, false, None, None, false),
                }
            };

        self.upsert_clip(&NewClip {
            path: mkv_path.to_path_buf(),
            title,
            created_at_s,
            start_ns,
            duration_ns,
            bytes,
            is_hdr,
            peak_nits,
            sdr_white_nits,
            truncated,
            game,
            exe_name,
            favorite,
        })
    }

    /// Recursively scan `root` for `.mkv` clips and `.png` screenshots (ignoring
    /// `buffer/` and `.cache/`, plus `.hdr.png` masters and temp files),
    /// ingesting new files and pruning rows whose files vanished.
    pub fn scan_dir(&self, root: &Path) -> Result<ScanReport, StoreError> {
        self.scan_layout(root, Some(root), None, false)
    }

    /// Scan `clips_root` for `.mkv` clips and optional `screenshots_root` for
    /// `.png` screenshots, reading sidecars from `sidecar_dir` first (with
    /// sibling fallback) and optionally pruning rows outside the active roots.
    pub fn scan_layout(
        &self,
        clips_root: &Path,
        screenshots_root: Option<&Path>,
        sidecar_dir: Option<&Path>,
        prune_outside_roots: bool,
    ) -> Result<ScanReport, StoreError> {
        let screenshot_sidecar_dir = sidecar_dir.map(|d| d.join("screenshots"));
        let hdr_master_dir = sidecar_dir
            .and_then(|d| d.parent())
            .map(|p| p.join("hdr-masters"));
        self.scan_layout_full(
            clips_root,
            screenshots_root,
            sidecar_dir,
            screenshot_sidecar_dir.as_deref(),
            hdr_master_dir.as_deref(),
            prune_outside_roots,
        )
    }

    /// Scan `clips_root` and optional `screenshots_root` using explicit sidecar
    /// and HDR master directories (with sibling fallback for legacy files).
    pub fn scan_layout_full(
        &self,
        clips_root: &Path,
        screenshots_root: Option<&Path>,
        sidecar_dir: Option<&Path>,
        screenshot_sidecar_dir: Option<&Path>,
        hdr_master_dir: Option<&Path>,
        prune_outside_roots: bool,
    ) -> Result<ScanReport, StoreError> {
        let mut disk_mkvs = Vec::new();
        let mut disk_pngs = Vec::new();
        if clips_root.exists() {
            if screenshots_root == Some(clips_root) {
                collect_media(clips_root, &mut disk_mkvs, &mut disk_pngs)?;
            } else {
                let mut ignored_pngs = Vec::new();
                collect_media(clips_root, &mut disk_mkvs, &mut ignored_pngs)?;
            }
        }
        if let Some(sroot) = screenshots_root {
            if sroot != clips_root && sroot.exists() {
                let mut ignored_mkvs = Vec::new();
                collect_media(sroot, &mut ignored_mkvs, &mut disk_pngs)?;
            }
        }

        let mut existing: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = self.conn.prepare("SELECT id, path FROM clips")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                existing.push(row?);
            }
        }

        let mut existing_paths = HashSet::with_capacity(existing.len());
        let mut removed = 0usize;
        for (id, path_str) in existing {
            let p = Path::new(&path_str);
            let out_of_scope = prune_outside_roots && !path_is_within(p, clips_root);
            if !p.exists() || out_of_scope {
                self.conn
                    .execute("DELETE FROM clips WHERE id = ?1", params![id])?;
                removed += 1;
            } else {
                existing_paths.insert(path_str);
            }
        }

        let mut added = 0usize;
        for path in disk_mkvs {
            let key = path_to_string(&path);
            if !existing_paths.contains(&key) {
                self.ingest_clip_with_sidecar_dir(&path, sidecar_dir)?;
                added += 1;
            }
        }

        let mut existing_shots: Vec<(i64, String, Option<String>)> = Vec::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT id, path, hdr_master_path FROM screenshots")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            for row in rows {
                existing_shots.push(row?);
            }
        }

        let mut existing_shot_paths = HashSet::with_capacity(existing_shots.len());
        for (id, path_str, hdr_opt) in existing_shots {
            let p = Path::new(&path_str);
            let out_of_scope = prune_outside_roots
                && screenshots_root.is_some_and(|sroot| !path_is_within(p, sroot));
            if !p.exists() || out_of_scope {
                self.conn
                    .execute("DELETE FROM screenshots WHERE id = ?1", params![id])?;
                removed += 1;
            } else {
                // Re-ingest if a previously indexed HDR master was moved or removed.
                if let Some(hdr_str) = hdr_opt {
                    if !Path::new(&hdr_str).exists() {
                        let _ = self.ingest_screenshot_with_dirs(
                            p,
                            screenshot_sidecar_dir,
                            hdr_master_dir,
                        );
                    }
                }
                existing_shot_paths.insert(path_str);
            }
        }

        for path in disk_pngs {
            let key = path_to_string(&path);
            if !existing_shot_paths.contains(&key) {
                self.ingest_screenshot_with_dirs(&path, screenshot_sidecar_dir, hdr_master_dir)?;
                added += 1;
            }
        }

        Ok(ScanReport { added, removed })
    }

    /// List indexed clips ordered newest-first, optionally filtered by colour mode.
    pub fn list_clips(&self, filter: ColorFilter) -> Result<Vec<ClipRecord>, StoreError> {
        let where_clause = match filter {
            ColorFilter::All => "",
            ColorFilter::Hdr => "WHERE is_hdr = 1",
            ColorFilter::Sdr => "WHERE is_hdr = 0",
        };
        let sql = format!(
            "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
             is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status, \
             game, exe_name, favorite \
             FROM clips {where_clause} ORDER BY created_at_s DESC, id DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_record)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Fetch a single clip by database row id.
    pub fn get_clip(&self, id: i64) -> Result<Option<ClipRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
                 is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status, \
                 game, exe_name, favorite \
                 FROM clips WHERE id = ?1",
                params![id],
                row_to_record,
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Record the generated poster thumbnail path for clip `id`.
    pub fn set_poster(&self, id: i64, path: &Path) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE clips SET poster_path = ?1 WHERE id = ?2",
            params![path_to_string(path), id],
        )?;
        Ok(())
    }

    /// Update proxy status and optional file path for clip `id`.
    pub fn set_proxy(
        &self,
        id: i64,
        status: ProxyStatus,
        path: Option<&Path>,
    ) -> Result<(), StoreError> {
        let path_str = path.map(path_to_string);
        self.conn.execute(
            "UPDATE clips SET proxy_status = ?1, proxy_path = ?2 WHERE id = ?3",
            params![status.as_str(), path_str, id],
        )?;
        Ok(())
    }

    /// Set the favorite flag on a single clip and return the updated record.
    pub fn set_clip_favorite(&self, id: i64, favorite: bool) -> Result<Option<ClipRecord>, StoreError> {
        let changed = self.conn.execute(
            "UPDATE clips SET favorite = ?1 WHERE id = ?2",
            params![i32::from(favorite), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_clip(id)
    }

    /// Set the favorite flag on multiple clips in one transaction.
    pub fn set_clips_favorite(&self, ids: &[i64], favorite: bool) -> Result<Vec<ClipRecord>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut updated = Vec::with_capacity(ids.len());
        let mut seen = HashSet::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let changed = tx.execute(
                "UPDATE clips SET favorite = ?1 WHERE id = ?2",
                params![i32::from(favorite), id],
            )?;
            if changed > 0 {
                if let Some(rec) = tx
                    .query_row(
                        "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
                         is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status, \
                         game, exe_name, favorite \
                         FROM clips WHERE id = ?1",
                        params![id],
                        row_to_record,
                    )
                    .optional()?
                {
                    updated.push(rec);
                }
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Set or clear the game label on a single clip.
    pub fn set_clip_game(&self, id: i64, game: Option<&str>) -> Result<Option<ClipRecord>, StoreError> {
        let normalized = normalize_opt_string(game);
        let changed = self.conn.execute(
            "UPDATE clips SET game = ?1 WHERE id = ?2",
            params![normalized, id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_clip(id)
    }

    /// Set or clear the game label on multiple clips in one transaction.
    pub fn set_clips_game(&self, ids: &[i64], game: Option<&str>) -> Result<Vec<ClipRecord>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let normalized = normalize_opt_string(game);
        let tx = self.conn.unchecked_transaction()?;
        let mut updated = Vec::with_capacity(ids.len());
        let mut seen = HashSet::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let changed = tx.execute(
                "UPDATE clips SET game = ?1 WHERE id = ?2",
                params![normalized, id],
            )?;
            if changed > 0 {
                if let Some(rec) = tx
                    .query_row(
                        "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
                         is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status, \
                         game, exe_name, favorite \
                         FROM clips WHERE id = ?1",
                        params![id],
                        row_to_record,
                    )
                    .optional()?
                {
                    updated.push(rec);
                }
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Set or clear the game label on every clip and screenshot matching `exe_name`
    /// (case-insensitive) and return all updated records.
    pub fn set_game_for_exe(
        &self,
        exe_name: &str,
        game: Option<&str>,
    ) -> Result<(Vec<ClipRecord>, Vec<ScreenshotRecord>), StoreError> {
        let target_exe = exe_name.trim().to_ascii_lowercase();
        if target_exe.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let normalized = normalize_opt_string(game);
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE clips SET game = ?1 WHERE LOWER(exe_name) = ?2",
            params![normalized, target_exe],
        )?;
        tx.execute(
            "UPDATE screenshots SET game = ?1 WHERE LOWER(exe_name) = ?2",
            params![normalized, target_exe],
        )?;

        let mut clips = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
                 is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status, \
                 game, exe_name, favorite \
                 FROM clips WHERE LOWER(exe_name) = ?1",
            )?;
            let rows = stmt.query_map(params![target_exe], row_to_record)?;
            for row in rows {
                clips.push(row?);
            }
        }
        let mut shots = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT id, path, hdr_master_path, title, created_at_s, width, height, \
                 bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region, \
                 game, exe_name, favorite \
                 FROM screenshots WHERE LOWER(exe_name) = ?1",
            )?;
            let rows = stmt.query_map(params![target_exe], row_to_screenshot_record)?;
            for row in rows {
                shots.push(row?);
            }
        }
        tx.commit()?;
        Ok((clips, shots))
    }

    /// Update a clip's stored path and title in place, preserving its row id,
    /// poster, proxy state, game, exe_name, and favorite flag.
    pub fn rename_clip(
        &self,
        id: i64,
        new_path: &Path,
        new_title: &str,
    ) -> Result<Option<ClipRecord>, StoreError> {
        let path_str = path_to_string(new_path);
        let changed = self.conn.execute(
            "UPDATE clips SET path = ?1, title = ?2 WHERE id = ?3",
            params![path_str, new_title, id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_clip(id)
    }

    /// Return `true` if any clip other than `exclude_id` is indexed at `path`
    /// (using normalized, case-insensitive path components).
    pub fn has_clip_at_path_except(
        &self,
        path: &Path,
        exclude_id: i64,
    ) -> Result<bool, StoreError> {
        let target_parts = normalized_components(path);
        let mut stmt = self
            .conn
            .prepare("SELECT path FROM clips WHERE id != ?1")?;
        let rows = stmt.query_map(params![exclude_id], |row| row.get::<_, String>(0))?;
        for row in rows {
            let existing = row?;
            if normalized_components(Path::new(&existing)) == target_parts {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Delete a clip row from the index and return its previous record if found.
    pub fn delete_clip(&self, id: i64) -> Result<Option<ClipRecord>, StoreError> {
        let existing = self.get_clip(id)?;
        if existing.is_some() {
            self.conn
                .execute("DELETE FROM clips WHERE id = ?1", params![id])?;
        }
        Ok(existing)
    }

    /// Delete multiple clip rows from the index in a single transaction and
    /// return the removed records.
    pub fn delete_clips(&self, ids: &[i64]) -> Result<Vec<ClipRecord>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut removed = Vec::with_capacity(ids.len());
        let mut seen = HashSet::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let existing = tx
                .query_row(
                    "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
                     is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status, \
                     game, exe_name, favorite \
                     FROM clips WHERE id = ?1",
                    params![id],
                    row_to_record,
                )
                .optional()?;
            if let Some(clip) = existing {
                tx.execute("DELETE FROM clips WHERE id = ?1", params![id])?;
                removed.push(clip);
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Insert or refresh a screenshot row keyed by its unique SDR PNG path.
    pub fn upsert_screenshot(&self, shot: &NewScreenshot) -> Result<ScreenshotRecord, StoreError> {
        let path_str = path_to_string(&shot.path);
        let hdr_str = shot.hdr_master_path.as_deref().map(path_to_string);
        let bytes = i64::try_from(shot.bytes).unwrap_or(i64::MAX);
        let hdr_bytes = shot
            .hdr_bytes
            .map(|b| i64::try_from(b).unwrap_or(i64::MAX));
        let game = normalize_opt_string(shot.game.as_deref());
        let exe_name = normalize_opt_string(shot.exe_name.as_deref()).map(|s| s.to_ascii_lowercase());
        self.conn.execute(
            r#"
            INSERT INTO screenshots (
                path, hdr_master_path, title, created_at_s, width, height,
                bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region,
                game, exe_name, favorite
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
            ON CONFLICT(path) DO UPDATE SET
                hdr_master_path = excluded.hdr_master_path,
                title = excluded.title,
                created_at_s = excluded.created_at_s,
                width = excluded.width,
                height = excluded.height,
                bytes = excluded.bytes,
                hdr_bytes = excluded.hdr_bytes,
                is_hdr = excluded.is_hdr,
                peak_nits = excluded.peak_nits,
                sdr_white_nits = excluded.sdr_white_nits,
                is_region = excluded.is_region,
                game = excluded.game,
                exe_name = excluded.exe_name,
                favorite = excluded.favorite
            "#,
            params![
                path_str,
                hdr_str,
                shot.title,
                shot.created_at_s,
                i64::from(shot.width),
                i64::from(shot.height),
                bytes,
                hdr_bytes,
                i32::from(shot.is_hdr),
                shot.peak_nits.map(f64::from),
                shot.sdr_white_nits.map(f64::from),
                i32::from(shot.is_region),
                game,
                exe_name,
                i32::from(shot.favorite),
            ],
        )?;

        self.get_screenshot_by_path(&path_str)?
            .ok_or_else(|| StoreError::Sidecar("upserted screenshot missing from index".to_string()))
    }

    /// Read file metadata, sibling `.bloop.json` sidecar, and optional `.hdr.png`
    /// master for `png_path`, then upsert into the `screenshots` table.
    pub fn ingest_screenshot(&self, png_path: &Path) -> Result<ScreenshotRecord, StoreError> {
        self.ingest_screenshot_with_dirs(png_path, None, None)
    }

    /// Read file metadata, `.bloop.json` sidecar (checking `screenshot_sidecar_dir`
    /// first, then sibling), and optional `.hdr.png` master (checking
    /// `hdr_master_dir` first, then sibling) for `png_path`.
    pub fn ingest_screenshot_with_dirs(
        &self,
        png_path: &Path,
        screenshot_sidecar_dir: Option<&Path>,
        hdr_master_dir: Option<&Path>,
    ) -> Result<ScreenshotRecord, StoreError> {
        let meta = fs::metadata(png_path)?;
        let bytes = meta.len();
        let created_at_s = meta
            .modified()
            .ok()
            .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        let title = png_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "screenshot".to_string());

        let (ihdr_w, ihdr_h) = read_png_dimensions(png_path).unwrap_or((0, 0));
        let sibling_sidecar = png_path.with_extension("bloop.json");
        let sidecar_path = if let Some(dir) = screenshot_sidecar_dir {
            let candidate = screenshot_sidecar_path_for(png_path, Some(dir));
            if candidate.exists() {
                Some(candidate)
            } else if sibling_sidecar.exists() {
                Some(sibling_sidecar)
            } else {
                None
            }
        } else if sibling_sidecar.exists() {
            Some(sibling_sidecar)
        } else {
            None
        };
        let parsed: Option<ScreenshotSidecarJson> = if let Some(sc_path) = sidecar_path {
            let raw = fs::read_to_string(&sc_path)?;
            Some(
                serde_json::from_str(&raw)
                    .map_err(|err| StoreError::Sidecar(format!("{}: {err}", sc_path.display())))?,
            )
        } else {
            None
        };

        let mut hdr_master_path: Option<PathBuf> = None;
        if let Some(dir) = hdr_master_dir {
            if let Some(name) = parsed.as_ref().and_then(|s| s.hdr_master_file.as_deref()) {
                let candidate = dir.join(name);
                if candidate.exists() {
                    hdr_master_path = Some(candidate);
                }
            }
            if hdr_master_path.is_none() {
                let candidate = screenshot_hdr_master_path_for(png_path, Some(dir));
                if candidate.exists() {
                    hdr_master_path = Some(candidate);
                }
            }
        }
        if hdr_master_path.is_none() {
            hdr_master_path = parsed
                .as_ref()
                .and_then(|s| s.hdr_master_file.as_deref())
                .and_then(|name| png_path.parent().map(|p| p.join(name)))
                .filter(|p| p.exists());
        }
        if hdr_master_path.is_none() {
            let fallback_hdr = png_path.with_extension("hdr.png");
            if fallback_hdr.exists() {
                hdr_master_path = Some(fallback_hdr);
            }
        }
        let hdr_bytes = hdr_master_path
            .as_ref()
            .and_then(|p| fs::metadata(p).ok().map(|m| m.len()));

        let (width, height, is_hdr, peak_nits, sdr_white_nits, is_region, game, exe_name, favorite) =
            match parsed {
                Some(s) => (
                    if s.width > 0 { s.width } else { ihdr_w },
                    if s.height > 0 { s.height } else { ihdr_h },
                    s.is_hdr || hdr_master_path.is_some(),
                    s.peak_nits,
                    s.sdr_white_nits,
                    s.region.is_some(),
                    normalize_opt_string(s.game.as_deref()),
                    normalize_opt_string(s.exe_name.as_deref()).map(|e| e.to_ascii_lowercase()),
                    s.favorite,
                ),
                None => {
                    let existing = self.get_screenshot_by_path(&path_to_string(png_path))?;
                    let (g, e, f) = match existing {
                        Some(prev) => (prev.game, prev.exe_name, prev.favorite),
                        None => (None, None, false),
                    };
                    (
                        ihdr_w,
                        ihdr_h,
                        hdr_master_path.is_some(),
                        None,
                        None,
                        false,
                        g,
                        e,
                        f,
                    )
                }
            };

        self.upsert_screenshot(&NewScreenshot {
            path: png_path.to_path_buf(),
            hdr_master_path,
            title,
            created_at_s,
            width,
            height,
            bytes,
            hdr_bytes,
            is_hdr,
            peak_nits,
            sdr_white_nits,
            is_region,
            game,
            exe_name,
            favorite,
        })
    }

    /// List indexed screenshots ordered newest-first, optionally filtered by colour mode.
    pub fn list_screenshots(
        &self,
        filter: ColorFilter,
    ) -> Result<Vec<ScreenshotRecord>, StoreError> {
        let where_clause = match filter {
            ColorFilter::All => "",
            ColorFilter::Hdr => "WHERE is_hdr = 1",
            ColorFilter::Sdr => "WHERE is_hdr = 0",
        };
        let sql = format!(
            "SELECT id, path, hdr_master_path, title, created_at_s, width, height, \
             bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region, \
             game, exe_name, favorite \
             FROM screenshots {where_clause} ORDER BY created_at_s DESC, id DESC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_screenshot_record)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Fetch a single screenshot by database row id.
    pub fn get_screenshot(&self, id: i64) -> Result<Option<ScreenshotRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, path, hdr_master_path, title, created_at_s, width, height, \
                 bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region, \
                 game, exe_name, favorite \
                 FROM screenshots WHERE id = ?1",
                params![id],
                row_to_screenshot_record,
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Set the favorite flag on a single screenshot and return the updated record.
    pub fn set_screenshot_favorite(
        &self,
        id: i64,
        favorite: bool,
    ) -> Result<Option<ScreenshotRecord>, StoreError> {
        let changed = self.conn.execute(
            "UPDATE screenshots SET favorite = ?1 WHERE id = ?2",
            params![i32::from(favorite), id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_screenshot(id)
    }

    /// Set the favorite flag on multiple screenshots in one transaction.
    pub fn set_screenshots_favorite(
        &self,
        ids: &[i64],
        favorite: bool,
    ) -> Result<Vec<ScreenshotRecord>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut updated = Vec::with_capacity(ids.len());
        let mut seen = HashSet::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let changed = tx.execute(
                "UPDATE screenshots SET favorite = ?1 WHERE id = ?2",
                params![i32::from(favorite), id],
            )?;
            if changed > 0 {
                if let Some(rec) = tx
                    .query_row(
                        "SELECT id, path, hdr_master_path, title, created_at_s, width, height, \
                         bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region, \
                         game, exe_name, favorite \
                         FROM screenshots WHERE id = ?1",
                        params![id],
                        row_to_screenshot_record,
                    )
                    .optional()?
                {
                    updated.push(rec);
                }
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Set or clear the game label on a single screenshot.
    pub fn set_screenshot_game(
        &self,
        id: i64,
        game: Option<&str>,
    ) -> Result<Option<ScreenshotRecord>, StoreError> {
        let normalized = normalize_opt_string(game);
        let changed = self.conn.execute(
            "UPDATE screenshots SET game = ?1 WHERE id = ?2",
            params![normalized, id],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        self.get_screenshot(id)
    }

    /// Set or clear the game label on multiple screenshots in one transaction.
    pub fn set_screenshots_game(
        &self,
        ids: &[i64],
        game: Option<&str>,
    ) -> Result<Vec<ScreenshotRecord>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let normalized = normalize_opt_string(game);
        let tx = self.conn.unchecked_transaction()?;
        let mut updated = Vec::with_capacity(ids.len());
        let mut seen = HashSet::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let changed = tx.execute(
                "UPDATE screenshots SET game = ?1 WHERE id = ?2",
                params![normalized, id],
            )?;
            if changed > 0 {
                if let Some(rec) = tx
                    .query_row(
                        "SELECT id, path, hdr_master_path, title, created_at_s, width, height, \
                         bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region, \
                         game, exe_name, favorite \
                         FROM screenshots WHERE id = ?1",
                        params![id],
                        row_to_screenshot_record,
                    )
                    .optional()?
                {
                    updated.push(rec);
                }
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    /// Delete a screenshot row from the index and return its previous record if found.
    pub fn delete_screenshot(&self, id: i64) -> Result<Option<ScreenshotRecord>, StoreError> {
        let existing = self.get_screenshot(id)?;
        if existing.is_some() {
            self.conn
                .execute("DELETE FROM screenshots WHERE id = ?1", params![id])?;
        }
        Ok(existing)
    }

    /// Delete multiple screenshot rows from the index in a single transaction
    /// and return the removed records.
    pub fn delete_screenshots(&self, ids: &[i64]) -> Result<Vec<ScreenshotRecord>, StoreError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut removed = Vec::with_capacity(ids.len());
        let mut seen = HashSet::with_capacity(ids.len());
        for &id in ids {
            if !seen.insert(id) {
                continue;
            }
            let existing = tx
                .query_row(
                    "SELECT id, path, hdr_master_path, title, created_at_s, width, height, \
                     bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region, \
                     game, exe_name, favorite \
                     FROM screenshots WHERE id = ?1",
                    params![id],
                    row_to_screenshot_record,
                )
                .optional()?;
            if let Some(shot) = existing {
                tx.execute("DELETE FROM screenshots WHERE id = ?1", params![id])?;
                removed.push(shot);
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Remove ready proxy files older than `max_age_s` relative to `now_s`,
    /// resetting those clips back to `ProxyStatus::Pending`.
    pub fn prune_proxies(&self, max_age_s: i64, now_s: i64) -> Result<Vec<PathBuf>, StoreError> {
        let cutoff = now_s.saturating_sub(max_age_s.max(0));
        let mut stale: Vec<(i64, PathBuf)> = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT id, proxy_path FROM clips \
                 WHERE proxy_status = 'ready' AND proxy_path IS NOT NULL AND created_at_s <= ?1",
            )?;
            let rows = stmt.query_map(params![cutoff], |row| {
                let id: i64 = row.get(0)?;
                let proxy: String = row.get(1)?;
                Ok((id, PathBuf::from(proxy)))
            })?;
            for row in rows {
                stale.push(row?);
            }
        }

        let mut removed = Vec::new();
        for (id, proxy_path) in stale {
            if proxy_path.exists() {
                let _ = fs::remove_file(&proxy_path);
            }
            self.set_proxy(id, ProxyStatus::Pending, None)?;
            removed.push(proxy_path);
        }
        Ok(removed)
    }

    /// Compute total, favorite-protected, and prunable bytes across all indexed clips.
    pub fn clip_quota_usage(&self) -> Result<QuotaUsage, StoreError> {
        let mut stmt = self.conn.prepare("SELECT bytes, favorite FROM clips")?;
        let mut usage = QuotaUsage::default();
        let rows = stmt.query_map([], |row| {
            let bytes_i64: i64 = row.get(0)?;
            let fav_i: i32 = row.get(1)?;
            Ok((u64::try_from(bytes_i64.max(0)).unwrap_or(0), fav_i != 0))
        })?;
        for row in rows {
            let (bytes, fav) = row?;
            usage.total_clips += 1;
            usage.total_clip_bytes = usage.total_clip_bytes.saturating_add(bytes);
            if fav {
                usage.favorite_clips += 1;
                usage.protected_favorite_bytes =
                    usage.protected_favorite_bytes.saturating_add(bytes);
            } else {
                usage.prunable_clip_bytes = usage.prunable_clip_bytes.saturating_add(bytes);
            }
        }
        Ok(usage)
    }

    /// Select the oldest non-favorite clips that must be moved to the Recycle Bin
    /// to bring total indexed clip size at or below `quota_bytes`.
    /// Never selects favorites (`favorite = 1`), screenshots, or `protect_clip_id`.
    pub fn select_clips_to_prune_for_quota(
        &self,
        quota_bytes: u64,
        protect_clip_id: Option<i64>,
    ) -> Result<Vec<ClipRecord>, StoreError> {
        let usage = self.clip_quota_usage()?;
        if usage.total_clip_bytes <= quota_bytes {
            return Ok(Vec::new());
        }

        let mut stmt = self.conn.prepare(
            "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
             is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status, \
             game, exe_name, favorite \
             FROM clips \
             WHERE favorite = 0 \
             ORDER BY created_at_s ASC, id ASC",
        )?;
        let rows = stmt.query_map([], row_to_record)?;

        let mut remaining = usage.total_clip_bytes;
        let mut selected = Vec::new();
        for row in rows {
            if remaining <= quota_bytes {
                break;
            }
            let rec = row?;
            if protect_clip_id == Some(rec.id) {
                continue;
            }
            remaining = remaining.saturating_sub(rec.bytes);
            selected.push(rec);
        }
        Ok(selected)
    }

    fn get_by_path(&self, path: &str) -> Result<Option<ClipRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
                 is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status, \
                 game, exe_name, favorite \
                 FROM clips WHERE path = ?1",
                params![path],
                row_to_record,
            )
            .optional()
            .map_err(StoreError::from)
    }

    fn get_screenshot_by_path(&self, path: &str) -> Result<Option<ScreenshotRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, path, hdr_master_path, title, created_at_s, width, height, \
                 bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region, \
                 game, exe_name, favorite \
                 FROM screenshots WHERE path = ?1",
                params![path],
                row_to_screenshot_record,
            )
            .optional()
            .map_err(StoreError::from)
    }
}

/// Sidecar `.bloop.json` path for `mkv_path`, either inside `sidecar_dir` or
/// as a sibling next to `mkv_path` when `sidecar_dir` is `None`.
pub fn sidecar_path_for(mkv_path: &Path, sidecar_dir: Option<&Path>) -> PathBuf {
    match sidecar_dir {
        Some(dir) => {
            let stem = mkv_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("clip");
            dir.join(format!("{stem}.bloop.json"))
        }
        None => mkv_path.with_extension("bloop.json"),
    }
}

/// Sidecar `.bloop.json` path for a screenshot `png_path`, inside
/// `screenshot_sidecar_dir` when Clean mode is enabled or sibling otherwise.
pub fn screenshot_sidecar_path_for(
    png_path: &Path,
    screenshot_sidecar_dir: Option<&Path>,
) -> PathBuf {
    match screenshot_sidecar_dir {
        Some(dir) => {
            let stem = png_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("screenshot");
            dir.join(format!("{stem}.bloop.json"))
        }
        None => png_path.with_extension("bloop.json"),
    }
}

/// 16-bit HDR PNG master path for a screenshot `png_path`, inside
/// `hdr_master_dir` when Clean mode is enabled or sibling otherwise.
pub fn screenshot_hdr_master_path_for(
    png_path: &Path,
    hdr_master_dir: Option<&Path>,
) -> PathBuf {
    match hdr_master_dir {
        Some(dir) => {
            let stem = png_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("screenshot");
            dir.join(format!("{stem}.hdr.png"))
        }
        None => png_path.with_extension("hdr.png"),
    }
}

/// Directory for clips saved at `unix_s`: `<root>/clips/YYYY-MM-DD`.
pub fn dated_clip_dir(root: &Path, unix_s: i64) -> PathBuf {
    let (year, month, day) = utc_date_from_unix_s(unix_s);
    root.join("clips")
        .join(format!("{year:04}-{month:02}-{day:02}"))
}

/// Directory for screenshots saved at `unix_s`: `<root>/screenshots/YYYY-MM-DD`.
pub fn dated_screenshot_dir(root: &Path, unix_s: i64) -> PathBuf {
    let (year, month, day) = utc_date_from_unix_s(unix_s);
    root.join("screenshots")
        .join(format!("{year:04}-{month:02}-{day:02}"))
}

/// Directory for clips organized by game: `<root>/<game>` in clean mode, or
/// `<root>/clips/<game>` in standard mode.
pub fn game_clip_dir(root: &Path, clean_mode: bool, game: &str) -> PathBuf {
    if clean_mode {
        root.join(game)
    } else {
        root.join("clips").join(game)
    }
}

/// Directory for screenshots organized by game: `<base_root>/<game>` when using
/// a custom screenshot folder, or `<base_root>/screenshots/<game>` otherwise.
pub fn game_screenshot_dir(base_root: &Path, is_custom_dir: bool, game: &str) -> PathBuf {
    if is_custom_dir {
        base_root.join(game)
    } else {
        base_root.join("screenshots").join(game)
    }
}

/// Atomically patch metadata fields (`game`, `exe_name`, `favorite`) inside a
/// clip's `.bloop.json` sidecar (creating a minimal sidecar if none exists).
/// Respects `sidecar_dir` (clean mode) and also updates any existing sibling sidecar.
pub fn patch_clip_sidecar_metadata(
    mkv_path: &Path,
    sidecar_dir: Option<&Path>,
    game: Option<Option<&str>>,
    exe_name: Option<Option<&str>>,
    favorite: Option<bool>,
    fallback_clip: &ClipRecord,
) -> Result<(), StoreError> {
    let primary_path = sidecar_path_for(mkv_path, sidecar_dir);
    let sibling_path = mkv_path.with_extension("bloop.json");
    let seed = if primary_path.exists() {
        Some(primary_path.as_path())
    } else if sidecar_dir.is_some() && sibling_path.exists() {
        Some(sibling_path.as_path())
    } else {
        None
    };

    let mut obj = seed
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| minimal_clip_sidecar_map(fallback_clip));

    apply_metadata_patch(&mut obj, game, exe_name, favorite);
    write_json_atomic(&primary_path, &serde_json::Value::Object(obj.clone()))?;

    if sidecar_dir.is_some() && sibling_path != primary_path && sibling_path.exists() {
        let mut sib_obj = fs::read_to_string(&sibling_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or(obj);
        apply_metadata_patch(&mut sib_obj, game, exe_name, favorite);
        write_json_atomic(&sibling_path, &serde_json::Value::Object(sib_obj))?;
    }
    Ok(())
}

/// Atomically patch metadata fields (`game`, `exe_name`, `favorite`) inside a
/// screenshot's `.bloop.json` sidecar (creating a minimal one if missing).
pub fn patch_screenshot_sidecar_metadata(
    png_path: &Path,
    game: Option<Option<&str>>,
    exe_name: Option<Option<&str>>,
    favorite: Option<bool>,
    fallback_shot: &ScreenshotRecord,
) -> Result<(), StoreError> {
    patch_screenshot_sidecar_metadata_with_dir(png_path, None, game, exe_name, favorite, fallback_shot)
}

/// Atomically patch metadata fields inside a screenshot's `.bloop.json` sidecar
/// respecting `screenshot_sidecar_dir` (and also patching any sibling if present).
pub fn patch_screenshot_sidecar_metadata_with_dir(
    png_path: &Path,
    screenshot_sidecar_dir: Option<&Path>,
    game: Option<Option<&str>>,
    exe_name: Option<Option<&str>>,
    favorite: Option<bool>,
    fallback_shot: &ScreenshotRecord,
) -> Result<(), StoreError> {
    let primary_path = screenshot_sidecar_path_for(png_path, screenshot_sidecar_dir);
    let sibling_path = png_path.with_extension("bloop.json");
    let seed = fs::read_to_string(&primary_path)
        .ok()
        .or_else(|| fs::read_to_string(&sibling_path).ok());
    let mut obj = seed
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_else(|| minimal_screenshot_sidecar_map(fallback_shot));

    apply_metadata_patch(&mut obj, game, exe_name, favorite);
    write_json_atomic(&primary_path, &serde_json::Value::Object(obj))?;

    if screenshot_sidecar_dir.is_some() && sibling_path != primary_path && sibling_path.exists() {
        let mut sib_obj = fs::read_to_string(&sibling_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_else(|| minimal_screenshot_sidecar_map(fallback_shot));
        apply_metadata_patch(&mut sib_obj, game, exe_name, favorite);
        write_json_atomic(&sibling_path, &serde_json::Value::Object(sib_obj))?;
    }
    Ok(())
}

fn minimal_clip_sidecar_map(clip: &ClipRecord) -> serde_json::Map<String, serde_json::Value> {
    let color = if clip.is_hdr {
        serde_json::json!({
            "primaries": "bt2020",
            "transfer": "pq",
            "matrix": "bt2020nc",
            "range": "limited",
            "peak_nits": clip.peak_nits,
        })
    } else {
        serde_json::json!({
            "primaries": "bt709",
            "transfer": "srgb",
            "matrix": "bt709",
            "range": "limited",
            "peak_nits": null,
        })
    };
    let mut map = serde_json::Map::new();
    map.insert("color".to_string(), color);
    map.insert("start_ns".to_string(), serde_json::json!(clip.start_ns));
    map.insert("duration_ns".to_string(), serde_json::json!(clip.duration_ns));
    map.insert("truncated".to_string(), serde_json::json!(clip.truncated));
    if let Some(nits) = clip.sdr_white_nits {
        map.insert("sdr_white_nits".to_string(), serde_json::json!(nits));
    }
    if let Some(game) = clip.game.as_deref() {
        map.insert("game".to_string(), serde_json::json!(game));
    }
    if let Some(exe) = clip.exe_name.as_deref() {
        map.insert("exe_name".to_string(), serde_json::json!(exe));
    }
    map.insert("favorite".to_string(), serde_json::json!(clip.favorite));
    map
}

fn minimal_screenshot_sidecar_map(
    shot: &ScreenshotRecord,
) -> serde_json::Map<String, serde_json::Value> {
    let mut map = serde_json::Map::new();
    map.insert("kind".to_string(), serde_json::json!("screenshot"));
    map.insert("width".to_string(), serde_json::json!(shot.width));
    map.insert("height".to_string(), serde_json::json!(shot.height));
    map.insert("is_hdr".to_string(), serde_json::json!(shot.is_hdr));
    if let Some(peak) = shot.peak_nits {
        map.insert("peak_nits".to_string(), serde_json::json!(peak));
    }
    if let Some(nits) = shot.sdr_white_nits {
        map.insert("sdr_white_nits".to_string(), serde_json::json!(nits));
    }
    if let Some(hdr) = shot
        .hdr_master_path
        .as_ref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
    {
        map.insert("hdr_master_file".to_string(), serde_json::json!(hdr));
    }
    if let Some(game) = shot.game.as_deref() {
        map.insert("game".to_string(), serde_json::json!(game));
    }
    if let Some(exe) = shot.exe_name.as_deref() {
        map.insert("exe_name".to_string(), serde_json::json!(exe));
    }
    map.insert("favorite".to_string(), serde_json::json!(shot.favorite));
    map
}

fn apply_metadata_patch(
    obj: &mut serde_json::Map<String, serde_json::Value>,
    game: Option<Option<&str>>,
    exe_name: Option<Option<&str>>,
    favorite: Option<bool>,
) {
    if let Some(game_patch) = game {
        match normalize_opt_string(game_patch) {
            Some(val) => {
                obj.insert("game".to_string(), serde_json::Value::String(val));
            }
            None => {
                obj.remove("game");
            }
        }
    }
    if let Some(exe_patch) = exe_name {
        match normalize_opt_string(exe_patch).map(|s| s.to_ascii_lowercase()) {
            Some(val) => {
                obj.insert("exe_name".to_string(), serde_json::Value::String(val));
            }
            None => {
                obj.remove("exe_name");
            }
        }
    }
    if let Some(fav) = favorite {
        obj.insert("favorite".to_string(), serde_json::Value::Bool(fav));
    }
}

fn write_json_atomic(path: &Path, value: &serde_json::Value) -> Result<(), StoreError> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| StoreError::Sidecar(format!("sidecar serialize failed: {err}")))?;
    let tmp_name = format!(
        ".{}.bloop-tmp",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("sidecar.json")
    );
    let tmp_path = path.with_file_name(tmp_name);
    fs::write(&tmp_path, bytes)?;
    if let Err(err) = fs::rename(&tmp_path, path) {
        if path.exists() {
            let _ = fs::remove_file(path);
            if let Err(retry_err) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(StoreError::Io(retry_err));
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
            return Err(StoreError::Io(err));
        }
    }
    Ok(())
}

fn normalize_opt_string(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>, StoreError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut cols = HashSet::new();
    for row in rows {
        cols.insert(row?.to_ascii_lowercase());
    }
    Ok(cols)
}

fn migrate_schema(conn: &Connection) -> Result<(), StoreError> {
    for table in ["clips", "screenshots"] {
        let cols = table_columns(conn, table)?;
        if !cols.contains("game") {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN game TEXT"), [])?;
        }
        if !cols.contains("exe_name") {
            conn.execute(&format!("ALTER TABLE {table} ADD COLUMN exe_name TEXT"), [])?;
        }
        if !cols.contains("favorite") {
            conn.execute(
                &format!("ALTER TABLE {table} ADD COLUMN favorite INTEGER NOT NULL DEFAULT 0"),
                [],
            )?;
        }
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_clips_game ON clips(game);
         CREATE INDEX IF NOT EXISTS idx_clips_favorite ON clips(favorite);
         CREATE INDEX IF NOT EXISTS idx_screenshots_game ON screenshots(game);
         CREATE INDEX IF NOT EXISTS idx_screenshots_favorite ON screenshots(favorite);",
    )?;
    Ok(())
}

/// Canonical poster thumbnail location inside `cache_dir`.
pub fn poster_path(cache_dir: &Path, clip_id: i64) -> PathBuf {
    cache_dir
        .join("posters")
        .join(format!("clip-{clip_id}.jpg"))
}

/// Canonical 720p SDR proxy location inside `cache_dir`.
pub fn proxy_path(cache_dir: &Path, clip_id: i64) -> PathBuf {
    cache_dir
        .join("proxies")
        .join(format!("clip-{clip_id}.mp4"))
}

/// Canonical cached waveform JSON location inside `cache_dir`.
pub fn waveform_path(cache_dir: &Path, clip_id: i64) -> PathBuf {
    cache_dir
        .join("waveforms")
        .join(format!("waveform-{clip_id}.json"))
}

fn row_to_record(row: &Row<'_>) -> rusqlite::Result<ClipRecord> {
    let path: String = row.get(1)?;
    let bytes_i64: i64 = row.get(6)?;
    let is_hdr_i: i32 = row.get(7)?;
    let peak: Option<f64> = row.get(8)?;
    let sdr_white: Option<f64> = row.get(9)?;
    let truncated_i: i32 = row.get(10)?;
    let poster: Option<String> = row.get(11)?;
    let proxy: Option<String> = row.get(12)?;
    let status: String = row.get(13)?;

    let game: Option<String> = row.get(14)?;
    let exe_name: Option<String> = row.get(15)?;
    let favorite_i: i32 = row.get(16)?;

    Ok(ClipRecord {
        id: row.get(0)?,
        path: PathBuf::from(path),
        title: row.get(2)?,
        created_at_s: row.get(3)?,
        start_ns: row.get(4)?,
        duration_ns: row.get(5)?,
        bytes: u64::try_from(bytes_i64).unwrap_or(0),
        is_hdr: is_hdr_i != 0,
        peak_nits: peak.map(|v| v as f32),
        sdr_white_nits: sdr_white.map(|v| v as f32),
        truncated: truncated_i != 0,
        poster_path: poster.map(PathBuf::from),
        proxy_path: proxy.map(PathBuf::from),
        proxy_status: ProxyStatus::parse(&status),
        game,
        exe_name,
        favorite: favorite_i != 0,
    })
}

fn row_to_screenshot_record(row: &Row<'_>) -> rusqlite::Result<ScreenshotRecord> {
    let path: String = row.get(1)?;
    let hdr_path: Option<String> = row.get(2)?;
    let width_i64: i64 = row.get(5)?;
    let height_i64: i64 = row.get(6)?;
    let bytes_i64: i64 = row.get(7)?;
    let hdr_bytes_i64: Option<i64> = row.get(8)?;
    let is_hdr_i: i32 = row.get(9)?;
    let peak: Option<f64> = row.get(10)?;
    let sdr_white: Option<f64> = row.get(11)?;
    let is_region_i: i32 = row.get(12)?;
    let game: Option<String> = row.get(13)?;
    let exe_name: Option<String> = row.get(14)?;
    let favorite_i: i32 = row.get(15)?;

    Ok(ScreenshotRecord {
        id: row.get(0)?,
        path: PathBuf::from(path),
        hdr_master_path: hdr_path.map(PathBuf::from),
        title: row.get(3)?,
        created_at_s: row.get(4)?,
        width: u32::try_from(width_i64).unwrap_or(0),
        height: u32::try_from(height_i64).unwrap_or(0),
        bytes: u64::try_from(bytes_i64).unwrap_or(0),
        hdr_bytes: hdr_bytes_i64.and_then(|v| u64::try_from(v).ok()),
        is_hdr: is_hdr_i != 0,
        peak_nits: peak.map(|v| v as f32),
        sdr_white_nits: sdr_white.map(|v| v as f32),
        is_region: is_region_i != 0,
        game,
        exe_name,
        favorite: favorite_i != 0,
    })
}

fn read_png_dimensions(path: &Path) -> Option<(u32, u32)> {
    use std::io::Read;
    let mut file = fs::File::open(path).ok()?;
    let mut header = [0u8; 24];
    file.read_exact(&mut header).ok()?;
    if &header[0..8] != b"\x89PNG\r\n\x1a\n" || &header[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(header[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(header[20..24].try_into().ok()?);
    Some((width, height))
}

fn collect_media(
    dir: &Path,
    mkvs: &mut Vec<PathBuf>,
    pngs: &mut Vec<PathBuf>,
) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if matches!(
                name,
                "buffer" | ".cache" | "cache" | "metadata" | "exports"
            ) {
                continue;
            }
            collect_media(&path, mkvs, pngs)?;
        } else {
            let ext = path.extension().and_then(|e| e.to_str());
            if ext == Some("mkv") {
                mkvs.push(path);
            } else if ext == Some("png") {
                let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
                if !name.ends_with(".hdr.png") && !name.ends_with(".bloop-tmp.png") {
                    pngs.push(path);
                }
            }
        }
    }
    Ok(())
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn normalized_components(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::CurDir => None,
            other => Some(other.as_os_str().to_string_lossy().to_ascii_lowercase()),
        })
        .collect()
}

fn path_is_within(path: &Path, root: &Path) -> bool {
    let root_parts = normalized_components(root);
    let path_parts = normalized_components(path);
    !root_parts.is_empty()
        && path_parts.len() >= root_parts.len()
        && path_parts[..root_parts.len()] == root_parts[..]
}

/// Convert Unix seconds to `(year, month, day)` in UTC using Howard Hinnant's
/// civil-from-days algorithm.
fn utc_date_from_unix_s(unix_s: i64) -> (i64, u32, u32) {
    let days = unix_s.div_euclid(86_400) + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = days - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dated_clip_dir_formats_utc_date() {
        // 2026-11-27 00:00:00 UTC
        let dir = dated_clip_dir(Path::new("clips_root"), 1_795_737_600);
        assert_eq!(
            dir,
            PathBuf::from("clips_root").join("clips").join("2026-11-27")
        );
    }
}
