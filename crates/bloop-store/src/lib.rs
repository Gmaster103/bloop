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
    proxy_status TEXT NOT NULL DEFAULT 'pending'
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
    is_region INTEGER NOT NULL DEFAULT 0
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
}

/// SQLite-backed clip library index.
pub struct LibraryStore {
    conn: Connection,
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
        Ok(Self { conn })
    }

    /// Open an isolated in-memory index (useful for tests).
    pub fn open_in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA_SQL)?;
        Ok(Self { conn })
    }

    /// Insert or refresh a clip row keyed by its unique file path, preserving
    /// any existing poster or proxy state on conflict.
    pub fn upsert_clip(&self, clip: &NewClip) -> Result<ClipRecord, StoreError> {
        let path_str = path_to_string(&clip.path);
        let bytes = i64::try_from(clip.bytes).unwrap_or(i64::MAX);
        self.conn.execute(
            r#"
            INSERT INTO clips (
                path, title, created_at_s, start_ns, duration_ns, bytes,
                is_hdr, peak_nits, sdr_white_nits, truncated
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(path) DO UPDATE SET
                title = excluded.title,
                created_at_s = excluded.created_at_s,
                start_ns = excluded.start_ns,
                duration_ns = excluded.duration_ns,
                bytes = excluded.bytes,
                is_hdr = excluded.is_hdr,
                peak_nits = excluded.peak_nits,
                sdr_white_nits = excluded.sdr_white_nits,
                truncated = excluded.truncated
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

        let (is_hdr, peak_nits, sdr_white_nits, start_ns, duration_ns, truncated) =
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
                )
            } else {
                (false, None, None, 0, 0, false)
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

        let mut existing_shots: Vec<(i64, String)> = Vec::new();
        {
            let mut stmt = self.conn.prepare("SELECT id, path FROM screenshots")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                existing_shots.push(row?);
            }
        }

        let mut existing_shot_paths = HashSet::with_capacity(existing_shots.len());
        for (id, path_str) in existing_shots {
            let p = Path::new(&path_str);
            let out_of_scope = prune_outside_roots
                && screenshots_root.is_some_and(|sroot| !path_is_within(p, sroot));
            if !p.exists() || out_of_scope {
                self.conn
                    .execute("DELETE FROM screenshots WHERE id = ?1", params![id])?;
                removed += 1;
            } else {
                existing_shot_paths.insert(path_str);
            }
        }

        for path in disk_pngs {
            let key = path_to_string(&path);
            if !existing_shot_paths.contains(&key) {
                self.ingest_screenshot(&path)?;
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
             is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status \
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
                 is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status \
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
                     is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status \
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
        self.conn.execute(
            r#"
            INSERT INTO screenshots (
                path, hdr_master_path, title, created_at_s, width, height,
                bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region
            )
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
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
                is_region = excluded.is_region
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
            ],
        )?;

        self.get_screenshot_by_path(&path_str)?
            .ok_or_else(|| StoreError::Sidecar("upserted screenshot missing from index".to_string()))
    }

    /// Read file metadata, sibling `.bloop.json` sidecar, and optional `.hdr.png`
    /// master for `png_path`, then upsert into the `screenshots` table.
    pub fn ingest_screenshot(&self, png_path: &Path) -> Result<ScreenshotRecord, StoreError> {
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
        let sidecar_path = png_path.with_extension("bloop.json");
        let parsed: Option<ScreenshotSidecarJson> = if sidecar_path.exists() {
            let raw = fs::read_to_string(&sidecar_path)?;
            Some(
                serde_json::from_str(&raw).map_err(|err| {
                    StoreError::Sidecar(format!("{}: {err}", sidecar_path.display()))
                })?,
            )
        } else {
            None
        };

        let mut hdr_master_path = parsed
            .as_ref()
            .and_then(|s| s.hdr_master_file.as_deref())
            .and_then(|name| png_path.parent().map(|p| p.join(name)))
            .filter(|p| p.exists());
        if hdr_master_path.is_none() {
            let fallback_hdr = png_path.with_extension("hdr.png");
            if fallback_hdr.exists() {
                hdr_master_path = Some(fallback_hdr);
            }
        }
        let hdr_bytes = hdr_master_path
            .as_ref()
            .and_then(|p| fs::metadata(p).ok().map(|m| m.len()));

        let (width, height, is_hdr, peak_nits, sdr_white_nits, is_region) = match parsed {
            Some(s) => (
                if s.width > 0 { s.width } else { ihdr_w },
                if s.height > 0 { s.height } else { ihdr_h },
                s.is_hdr || hdr_master_path.is_some(),
                s.peak_nits,
                s.sdr_white_nits,
                s.region.is_some(),
            ),
            None => (
                ihdr_w,
                ihdr_h,
                hdr_master_path.is_some(),
                None,
                None,
                false,
            ),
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
             bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region \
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
                 bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region \
                 FROM screenshots WHERE id = ?1",
                params![id],
                row_to_screenshot_record,
            )
            .optional()
            .map_err(StoreError::from)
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
                     bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region \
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

    fn get_by_path(&self, path: &str) -> Result<Option<ClipRecord>, StoreError> {
        self.conn
            .query_row(
                "SELECT id, path, title, created_at_s, start_ns, duration_ns, bytes, \
                 is_hdr, peak_nits, sdr_white_nits, truncated, poster_path, proxy_path, proxy_status \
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
                 bytes, hdr_bytes, is_hdr, peak_nits, sdr_white_nits, is_region \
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
