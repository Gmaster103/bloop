//! Safe Windows Recycle Bin deletion via `IFileOperation` + `FOFX_RECYCLEONDELETE`.
//!
//! Unlike `SHFileOperationW`, `IFileOperation` with `FOFX_RECYCLEONDELETE` fails
//! cleanly instead of silently permanently deleting files on volumes or network
//! shares that do not support the Recycle Bin.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::thread;

use windows::core::PCWSTR;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
    COINIT_DISABLE_OLE1DDE,
};
use windows::Win32::UI::Shell::{
    FileOperation, IFileOperation, ILCreateFromPathW, ILFree, IShellItem,
    SHCreateItemFromParsingName, SHOpenFolderAndSelectItems, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO,
    FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
};

use crate::PlatformError;

/// Strip Windows verbatim path prefixes (`\\?\` and `\\?\UNC\`) so Shell APIs
/// and `CF_HDROP` consumers receive standard absolute paths.
pub fn normalize_shell_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };

    let raw = abs.to_string_lossy().replace('/', "\\");
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        PathBuf::from(raw)
    }
}

/// Format an `explorer.exe` raw `/select,"<path>"` argument so quotes appear
/// strictly after `/select,` (avoiding Explorer's fallback to Documents when
/// paths contain spaces or commas).
pub fn format_explorer_select_raw_arg(path: &Path) -> String {
    let norm = normalize_shell_path(path);
    let sanitized = norm.to_string_lossy().replace('"', "");
    format!("/select,\"{sanitized}\"")
}

/// Reveal `path` in Windows File Explorer with the item selected.
///
/// Uses the native `SHOpenFolderAndSelectItems` Shell API on a dedicated STA
/// thread (immune to spaces, commas, Unicode, and quote parsing quirks) and
/// falls back to `explorer.exe /select,"<path>"` if the Shell call fails.
pub fn reveal_in_explorer(path: &Path) -> Result<(), PlatformError> {
    if path.as_os_str().is_empty() || !path.exists() {
        return Err(PlatformError::InvalidInput(format!(
            "file does not exist: {}",
            path.display()
        )));
    }

    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let norm = normalize_shell_path(&resolved);
    let norm_for_shell = norm.clone();

    let shell_res = thread::Builder::new()
        .name("bloop-reveal".to_string())
        .spawn(move || reveal_in_explorer_sta(&norm_for_shell))
        .map_err(|e| PlatformError::InvalidInput(format!("failed to spawn shell thread: {e}")))
        .and_then(|handle| {
            handle.join().map_err(|_| {
                PlatformError::InvalidInput("Explorer reveal shell thread panicked".to_string())
            })?
        });

    if shell_res.is_ok() {
        return Ok(());
    }

    use std::os::windows::process::CommandExt;
    std::process::Command::new("explorer.exe")
        .raw_arg(format_explorer_select_raw_arg(&norm))
        .spawn()
        .map_err(|e| PlatformError::InvalidInput(format!("failed to launch Explorer: {e}")))?;
    Ok(())
}

fn reveal_in_explorer_sta(path: &Path) -> Result<(), PlatformError> {
    // SAFETY: initializes COM STA on this dedicated thread; balanced with CoUninitialize.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let com_owned = hr.is_ok();
    if hr.is_err() {
        return Err(PlatformError::InvalidInput(format!(
            "COM STA initialization failed: {hr:?}"
        )));
    }

    let result = (|| -> Result<(), PlatformError> {
        let mut wide: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .collect();
        wide.push(0);
        // SAFETY: `wide` is NUL-terminated UTF-16 pointing to a normalized existing path.
        let pidl = unsafe { ILCreateFromPathW(PCWSTR(wide.as_ptr())) };
        if pidl.is_null() {
            return Err(PlatformError::InvalidInput(format!(
                "ILCreateFromPathW returned null for '{}'",
                path.display()
            )));
        }
        // SAFETY: `pidl` is a valid absolute item ID list; freed unconditionally right after.
        let open_res = unsafe { SHOpenFolderAndSelectItems(pidl, None, 0) };
        unsafe { ILFree(Some(pidl)) };
        open_res.map_err(PlatformError::Win)
    })();

    if com_owned {
        // SAFETY: balanced with `CoInitializeEx` on this exact thread.
        unsafe { CoUninitialize() };
    }

    result
}

/// Filter `paths` down to normalized, unique entries that currently exist on disk.
pub fn filter_existing_paths(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        if path.as_os_str().is_empty() || !path.exists() {
            continue;
        }
        let norm = normalize_shell_path(path);
        let key = norm.to_string_lossy().to_ascii_lowercase();
        if seen.insert(key) {
            out.push(norm);
        }
    }
    out
}

/// Move all existing `paths` to the Windows Recycle Bin in a single Shell batch.
///
/// Missing paths are ignored so library cleanup stays consistent. If the target
/// volume does not support the Recycle Bin or the shell refuses/aborts the
/// operation, an error is returned without permanently deleting files.
pub fn trash_files(paths: &[PathBuf]) -> Result<(), PlatformError> {
    let targets = filter_existing_paths(paths);
    if targets.is_empty() {
        return Ok(());
    }

    // Run `IFileOperation` on a dedicated STA thread so it never conflicts with
    // MTA worker pools such as Tokio's blocking threads.
    let handle = thread::Builder::new()
        .name("bloop-trash".to_string())
        .spawn(move || trash_files_sta(&targets))
        .map_err(|e| PlatformError::TrashFailed(format!("failed to spawn shell thread: {e}")))?;

    match handle.join() {
        Ok(res) => res,
        Err(_) => Err(PlatformError::TrashFailed(
            "Recycle Bin shell thread panicked".to_string(),
        )),
    }
}

fn trash_files_sta(targets: &[PathBuf]) -> Result<(), PlatformError> {
    // SAFETY: initializes COM STA on this dedicated thread; balanced with CoUninitialize.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
    let com_owned = hr.is_ok();
    if hr.is_err() {
        return Err(PlatformError::TrashFailed(format!(
            "COM STA initialization failed: {hr:?}"
        )));
    }

    let result = (|| -> Result<(), PlatformError> {
        // SAFETY: COM STA is initialized on this thread.
        let op: IFileOperation = unsafe { CoCreateInstance(&FileOperation, None, CLSCTX_ALL) }
            .map_err(|e| PlatformError::TrashFailed(format!("IFileOperation unavailable: {e}")))?;

        let flags =
            FOFX_RECYCLEONDELETE | FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI;
        // SAFETY: valid flag combination requesting Recycle Bin deletion without UI prompts.
        unsafe { op.SetOperationFlags(flags) }.map_err(|e| {
            PlatformError::TrashFailed(format!("failed to configure Recycle Bin operation: {e}"))
        })?;

        for path in targets {
            let mut wide: Vec<u16> = path
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .collect();
            wide.push(0);
            // SAFETY: `wide` is NUL-terminated UTF-16 pointing to a normalized existing path.
            let item: IShellItem =
                unsafe { SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None) }.map_err(
                    |e| {
                        PlatformError::TrashFailed(format!(
                            "cannot resolve '{}' for Recycle Bin: {e}",
                            path.display()
                        ))
                    },
                )?;
            // SAFETY: `item` is a valid `IShellItem` queued for deletion in this batch.
            unsafe { op.DeleteItem(&item, None) }.map_err(|e| {
                PlatformError::TrashFailed(format!(
                    "cannot queue '{}' for Recycle Bin: {e}",
                    path.display()
                ))
            })?;
        }

        // SAFETY: performs all queued Recycle Bin operations in a single batch.
        unsafe { op.PerformOperations() }.map_err(|e| {
            PlatformError::TrashFailed(format!("Recycle Bin operation failed: {e}"))
        })?;

        // SAFETY: checks whether any queued operation was aborted (e.g. unsupported volume).
        let aborted = unsafe { op.GetAnyOperationsAborted() }
            .map_err(|e| PlatformError::TrashFailed(format!("cannot verify Recycle Bin result: {e}")))?;
        if aborted.as_bool() {
            return Err(PlatformError::TrashFailed(
                "Windows aborted moving files to the Recycle Bin (the volume or network share may not support the Recycle Bin)".to_string(),
            ));
        }

        Ok(())
    })();

    if com_owned {
        // SAFETY: balanced with `CoInitializeEx` on this exact thread.
        unsafe { CoUninitialize() };
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn normalizes_verbatim_and_unc_prefixes() {
        assert_eq!(
            normalize_shell_path(Path::new(r"\\?\C:\Clips\test.mkv")),
            PathBuf::from(r"C:\Clips\test.mkv")
        );
        assert_eq!(
            normalize_shell_path(Path::new(r"\\?\UNC\server\share\test.mkv")),
            PathBuf::from(r"\\server\share\test.mkv")
        );
        assert_eq!(
            normalize_shell_path(Path::new(r"D:/Videos/My Clips/test.mkv")),
            PathBuf::from(r"D:\Videos\My Clips\test.mkv")
        );
    }

    #[test]
    fn format_explorer_select_raw_arg_quotes_only_path() {
        assert_eq!(
            format_explorer_select_raw_arg(Path::new(
                r"\\?\D:\My Clips\Elden Ring, Shadow 2026-12-19 18-30-12.mkv"
            )),
            r#"/select,"D:\My Clips\Elden Ring, Shadow 2026-12-19 18-30-12.mkv""#
        );
        assert_eq!(
            format_explorer_select_raw_arg(Path::new(r"D:/Clips/Test Clip.mkv")),
            r#"/select,"D:\Clips\Test Clip.mkv""#
        );
    }

    #[test]
    fn filters_missing_and_duplicate_paths() {
        let dir = std::env::temp_dir().join(format!("bloop-trash-filter-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clip.mkv");
        fs::write(&file, b"ok").unwrap();
        let missing = dir.join("missing.mkv");

        let filtered = filter_existing_paths(&[file.clone(), missing, file.clone()]);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0], normalize_shell_path(&file));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn trash_files_ignores_empty_and_missing_inputs() {
        trash_files(&[]).expect("empty batch succeeds");
        trash_files(&[PathBuf::from(r"C:\__bloop_nonexistent_file_123456__.mkv")])
            .expect("missing-only batch succeeds");
    }
}
