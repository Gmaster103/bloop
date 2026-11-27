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

        let sidecar_path = mkv_path.with_extension("bloop.json");
        let (is_hdr, peak_nits, sdr_white_nits, start_ns, duration_ns, truncated) = if sidecar_path
            .exists()
        {
            let raw = fs::read_to_string(&sidecar_path)?;
            let parsed: SidecarJson = serde_json::from_str(&raw)
                .map_err(|err| StoreError::Sidecar(format!("{}: {err}", sidecar_path.display())))?;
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

    /// Recursively scan `root` for `.mkv` clips (ignoring `buffer/` and
    /// `.cache/`), ingesting new files and pruning rows whose files vanished.
    pub fn scan_dir(&self, root: &Path) -> Result<ScanReport, StoreError> {
        let mut disk_files = Vec::new();
        if root.exists() {
            collect_mkvs(root, &mut disk_files)?;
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
            if !Path::new(&path_str).exists() {
                self.conn
                    .execute("DELETE FROM clips WHERE id = ?1", params![id])?;
                removed += 1;
            } else {
                existing_paths.insert(path_str);
            }
        }

        let mut added = 0usize;
        for path in disk_files {
            let key = path_to_string(&path);
            if !existing_paths.contains(&key) {
                self.ingest_clip(&path)?;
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
}

/// Directory for clips saved at `unix_s`: `<root>/clips/YYYY-MM-DD`.
pub fn dated_clip_dir(root: &Path, unix_s: i64) -> PathBuf {
    let (year, month, day) = utc_date_from_unix_s(unix_s);
    root.join("clips")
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

fn collect_mkvs(dir: &Path, out: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name == "buffer" || name == ".cache" {
                continue;
            }
            collect_mkvs(&path, out)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("mkv") {
            out.push(path);
        }
    }
    Ok(())
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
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
