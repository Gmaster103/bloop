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
    FileOperation, IFileOperation, IShellItem, SHCreateItemFromParsingName, FOFX_RECYCLEONDELETE,
    FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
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

    let raw = abs.to_string_lossy();
    if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        abs
    }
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
