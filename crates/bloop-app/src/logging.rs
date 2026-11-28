//! Persistent file logging and panic crash reporting for the desktop app.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

const LOG_RETENTION_DAYS: usize = 7;
const CRASH_RETENTION_FILES: usize = 10;

/// Return the directory where `bloop-app` writes daily logs and crash reports.
pub fn log_dir() -> PathBuf {
    log_dir_from(
        std::env::var_os("LOCALAPPDATA"),
        std::env::var_os("APPDATA"),
    )
}

fn log_dir_from(local: Option<OsString>, roaming: Option<OsString>) -> PathBuf {
    let base = local
        .filter(|v| !v.is_empty())
        .or_else(|| roaming.filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("bloop").join("logs")
}

/// Initialize global `tracing` file logging and install the panic crash hook.
pub fn init() {
    let dir = log_dir();
    let filter = EnvFilter::try_from_env("BLOOP_LOG").unwrap_or_else(|_| EnvFilter::new("info"));

    let appender = match std::fs::create_dir_all(&dir) {
        Ok(()) => RollingFileAppender::builder()
            .rotation(Rotation::DAILY)
            .filename_prefix("bloop-app")
            .filename_suffix("log")
            .max_log_files(LOG_RETENTION_DAYS)
            .build(&dir)
            .map_err(|e| format!("failed to create rolling log appender: {e}")),
        Err(e) => Err(format!(
            "failed to create log directory {}: {e}",
            dir.display()
        )),
    };

    match appender {
        Ok(file_appender) => {
            let file_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_thread_names(true)
                .with_target(true)
                .with_writer(file_appender);

            #[cfg(debug_assertions)]
            {
                let stderr_layer = tracing_subscriber::fmt::layer()
                    .with_writer(std::io::stderr)
                    .with_thread_names(true)
                    .with_target(true);
                let _ = tracing_subscriber::registry()
                    .with(filter)
                    .with(file_layer)
                    .with(stderr_layer)
                    .try_init();
            }

            #[cfg(not(debug_assertions))]
            {
                let _ = tracing_subscriber::registry()
                    .with(filter)
                    .with(file_layer)
                    .try_init();
            }
        }
        Err(err) => {
            eprintln!("bloop: {err}");
            let stderr_layer = tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_thread_names(true)
                .with_target(true);
            let _ = tracing_subscriber::registry()
                .with(filter)
                .with(stderr_layer)
                .try_init();
        }
    }

    install_panic_hook(dir.clone());
    prune_crash_files(&dir, CRASH_RETENTION_FILES);

    let exe = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "<unknown>".to_string());
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        pid = std::process::id(),
        exe = %exe,
        log_dir = %dir.display(),
        "bloop starting"
    );
}

fn install_panic_hook(dir: PathBuf) {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "<non-string panic payload>".to_string()
        };

        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_string());

        let current = std::thread::current();
        let thread = current.name().unwrap_or("<unnamed>");
        let backtrace = std::backtrace::Backtrace::force_capture();

        tracing::error!(
            target: "panic",
            thread,
            %location,
            "PANIC: {msg}\n{backtrace}"
        );

        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let report = format!(
            "bloop version: {}\ntimestamp_unix_s: {secs}\nthread: {thread}\nlocation: {location}\nmessage: {msg}\n\nbacktrace:\n{backtrace}\n",
            env!("CARGO_PKG_VERSION"),
        );
        let _ = std::fs::write(dir.join(format!("crash-{secs}.txt")), report);

        prev(info);
    }));
}

fn prune_crash_files(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };

    let mut crashes: Vec<(u64, String, PathBuf)> = entries
        .filter_map(|entry| entry.ok())
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let ts_str = name.strip_prefix("crash-")?.strip_suffix(".txt")?;
            let ts = ts_str.parse::<u64>().unwrap_or(0);
            Some((ts, name, entry.path()))
        })
        .collect();

    if crashes.len() <= keep {
        return;
    }

    crashes.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let to_remove = crashes.len() - keep;
    for (_, _, path) in &crashes[..to_remove] {
        let _ = std::fs::remove_file(path);
    }
}

/// Open the logs folder in Windows Explorer.
pub fn open_log_dir() {
    let dir = log_dir();
    if let Err(err) = std::fs::create_dir_all(&dir) {
        tracing::warn!(path = %dir.display(), "failed to create log directory: {err}");
    }
    if let Err(err) = std::process::Command::new("explorer").arg(&dir).spawn() {
        tracing::warn!(path = %dir.display(), "failed to open logs folder: {err}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_dir_from_prefers_local_then_roaming_then_temp() {
        let local = Some(OsString::from("C:\\Users\\test\\AppData\\Local"));
        let roaming = Some(OsString::from("C:\\Users\\test\\AppData\\Roaming"));

        assert_eq!(
            log_dir_from(local.clone(), roaming.clone()),
            PathBuf::from("C:\\Users\\test\\AppData\\Local")
                .join("bloop")
                .join("logs")
        );
        assert_eq!(
            log_dir_from(None, roaming.clone()),
            PathBuf::from("C:\\Users\\test\\AppData\\Roaming")
                .join("bloop")
                .join("logs")
        );
        assert_eq!(
            log_dir_from(Some(OsString::new()), roaming),
            PathBuf::from("C:\\Users\\test\\AppData\\Roaming")
                .join("bloop")
                .join("logs")
        );
        assert_eq!(
            log_dir_from(Some(OsString::new()), Some(OsString::new())),
            std::env::temp_dir().join("bloop").join("logs")
        );
        assert_eq!(
            log_dir_from(None, None),
            std::env::temp_dir().join("bloop").join("logs")
        );
    }

    #[test]
    fn prune_crash_files_keeps_newest_n() {
        let unique = format!(
            "bloop-log-prune-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir).expect("create test dir");

        for ts in 1000..=1011 {
            std::fs::write(dir.join(format!("crash-{ts}.txt")), b"crash").expect("write dummy");
        }
        // Unrelated file must not be touched.
        std::fs::write(dir.join("bloop-app.2026-11-27.log"), b"log").expect("write unrelated");

        prune_crash_files(&dir, 10);

        for ts in 1000..=1001 {
            assert!(
                !dir.join(format!("crash-{ts}.txt")).exists(),
                "expected crash-{ts}.txt to be pruned"
            );
        }
        for ts in 1002..=1011 {
            assert!(
                dir.join(format!("crash-{ts}.txt")).exists(),
                "expected crash-{ts}.txt to remain"
            );
        }
        assert!(dir.join("bloop-app.2026-11-27.log").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
