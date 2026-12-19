//! Windows system helpers for startup registration, battery status, and disk space.

use std::mem::size_of;
use std::path::Path;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, ERROR_FILE_NOT_FOUND, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_SZ,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, ProcessPowerThrottling, SetProcessInformation,
    SetThreadInformation, SetThreadPriority, ThreadPowerThrottling,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, THREAD_POWER_THROTTLING_CURRENT_VERSION,
    THREAD_POWER_THROTTLING_EXECUTION_SPEED, THREAD_POWER_THROTTLING_STATE,
    THREAD_PRIORITY_ABOVE_NORMAL,
};

use crate::active_app::{
    cleaned_exe_stem, friendly_display_name, is_ignored_process, list_visible_window_pids,
};
use crate::audio_capture::active_audio_session_pids;
use crate::PlatformError;

const RUN_SUBKEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_VALUE_NAME: PCWSTR = w!("bloop");

/// Power source reported by Windows (`GetSystemPowerStatus`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSource {
    Ac,
    Battery,
    Unknown,
}

struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: opened by `RegOpenKeyExW` and closed once on drop.
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Check whether Windows reports AC mains power or battery power.
pub fn power_source() -> PowerSource {
    let mut status = SYSTEM_POWER_STATUS::default();
    // SAFETY: `status` is a valid out-pointer.
    let ok = unsafe { GetSystemPowerStatus(&mut status) };
    if ok.is_err() {
        return PowerSource::Unknown;
    }
    match status.ACLineStatus {
        0 => PowerSource::Battery,
        1 => PowerSource::Ac,
        _ => PowerSource::Unknown,
    }
}

/// Query free bytes available to the caller on the volume holding `path`.
pub fn free_disk_bytes(path: &Path) -> Result<u64, PlatformError> {
    let mut probe = path;
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        probe = parent;
    }

    let mut wide: Vec<u16> = probe
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .collect();
    wide.push(0);

    let mut free_available = 0u64;
    // SAFETY: `wide` is NUL-terminated UTF-16 and `free_available` is valid.
    unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(wide.as_ptr()),
            Some(&mut free_available),
            None,
            None,
        )
        .map_err(PlatformError::Win)?;
    }
    Ok(free_available)
}

/// Format the quoted command string written into `HKCU\...\Run`.
pub fn format_run_command(exe_path: &Path) -> String {
    format!("\"{}\"", exe_path.display())
}

/// Query whether `bloop` is currently registered under `HKCU\...\Run`.
pub fn get_launch_at_login() -> Result<bool, PlatformError> {
    let mut key = HKEY::default();
    // SAFETY: static subkey literal, valid out-parameter.
    let open = unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, KEY_QUERY_VALUE, &mut key) };
    if open == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    open.ok().map_err(PlatformError::Win)?;
    let _guard = RegKeyGuard(key);

    let mut size = 0u32;
    // SAFETY: queries existence/size of `"bloop"` value without reading data.
    let query = unsafe { RegQueryValueExW(key, RUN_VALUE_NAME, None, None, None, Some(&mut size)) };
    if query == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    query.ok().map_err(PlatformError::Win)?;
    Ok(size > 0)
}

/// Enable or disable `bloop` launch at Windows user login via `HKCU\...\Run`.
pub fn set_launch_at_login(enabled: bool, exe_path: &Path) -> Result<(), PlatformError> {
    let mut key = HKEY::default();
    // SAFETY: static subkey literal, valid out-parameter.
    unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, 0, KEY_SET_VALUE, &mut key) }
        .ok()
        .map_err(PlatformError::Win)?;
    let _guard = RegKeyGuard(key);

    if enabled {
        let cmd = format_run_command(exe_path);
        let mut wide: Vec<u16> = cmd.encode_utf16().collect();
        wide.push(0);
        // SAFETY: `wide` is NUL-terminated UTF-16 and `bytes` spans its exact allocation.
        let bytes = unsafe {
            std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), std::mem::size_of_val(&wide[..]))
        };
        // SAFETY: `key` is opened with `KEY_SET_VALUE` and `bytes` holds valid `REG_SZ` data.
        unsafe { RegSetValueExW(key, RUN_VALUE_NAME, 0, REG_SZ, Some(bytes)) }
            .ok()
            .map_err(PlatformError::Win)?;
    } else {
        // SAFETY: `key` is opened with `KEY_SET_VALUE`.
        let res = unsafe { RegDeleteValueW(key, RUN_VALUE_NAME) };
        if res != ERROR_FILE_NOT_FOUND {
            res.ok().map_err(PlatformError::Win)?;
        }
    }

    Ok(())
}

/// Running user-space process summary for per-process WASAPI audio stem selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningProcessInfo {
    pub pid: u32,
    pub name: String,
}

struct SnapshotHandleGuard(HANDLE);

impl Drop for SnapshotHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: snapshot handle created by `CreateToolhelp32Snapshot`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

/// Enumerate active running Windows processes sorted case-insensitively by stem name.
pub fn list_running_processes() -> Vec<RunningProcessInfo> {
    // SAFETY: captures a read-only process snapshot for the current host.
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    if snap == INVALID_HANDLE_VALUE || snap.is_invalid() {
        return Vec::new();
    }
    let _guard = SnapshotHandleGuard(snap);

    let self_pid = std::process::id();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut out = Vec::new();
    // SAFETY: `entry.dwSize` equals `size_of::<PROCESSENTRY32W>()`.
    if unsafe { Process32FirstW(snap, &mut entry) }.is_err() {
        return out;
    }

    loop {
        let pid = entry.th32ProcessID;
        if pid != 0 && pid != 4 && pid != self_pid {
            let nul = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let raw_name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            let stem = raw_name
                .strip_suffix(".exe")
                .or_else(|| raw_name.strip_suffix(".EXE"))
                .unwrap_or(&raw_name)
                .trim()
                .to_string();
            if !stem.is_empty() {
                out.push(RunningProcessInfo { pid, name: stem });
            }
        }

        // SAFETY: `entry.dwSize` remains valid across `Process32NextW`.
        if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
            break;
        }
    }

    out.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.pid.cmp(&b.pid))
    });
    out
}

/// Normalize an executable name to lowercase with `.exe` suffix for PID lookup.
fn canonical_exe_match(raw: &str) -> Option<String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.ends_with(".exe") {
        Some(trimmed)
    } else {
        Some(format!("{trimmed}.exe"))
    }
}

/// Given `(pid, parent_pid, exe_file_name)` tuples, select the root PID of the
/// matching process tree (a matching process whose parent is NOT itself a match).
/// Ties break on lowest PID so multi-process apps like Spotify/Discord/Chrome
/// resolve to their main parent process rather than a renderer child.
pub fn select_root_process_pid(entries: &[(u32, u32, String)], target_exe: &str) -> Option<u32> {
    let want = canonical_exe_match(target_exe)?;
    let matches: Vec<(u32, u32)> = entries
        .iter()
        .filter(|(pid, _, exe)| {
            *pid != 0 && *pid != 4 && canonical_exe_match(exe).as_deref() == Some(want.as_str())
        })
        .map(|(pid, ppid, _)| (*pid, *ppid))
        .collect();
    if matches.is_empty() {
        return None;
    }
    let matched_pids: std::collections::HashSet<u32> = matches.iter().map(|(pid, _)| *pid).collect();
    matches
        .iter()
        .filter(|(_, ppid)| !matched_pids.contains(ppid))
        .map(|(pid, _)| *pid)
        .min()
        .or_else(|| matches.iter().map(|(pid, _)| *pid).min())
}

/// Find the root PID of a running Windows application by executable name
/// (case-insensitive, with or without `.exe`).
pub fn find_root_process_pid(exe_name: &str) -> Option<u32> {
    canonical_exe_match(exe_name)?;
    // SAFETY: read-only process snapshot for the current host.
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.ok()?;
    if snap == INVALID_HANDLE_VALUE || snap.is_invalid() {
        return None;
    }
    let _guard = SnapshotHandleGuard(snap);

    let self_pid = std::process::id();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut entries = Vec::new();
    // SAFETY: `entry.dwSize` equals `size_of::<PROCESSENTRY32W>()`.
    if unsafe { Process32FirstW(snap, &mut entry) }.is_err() {
        return None;
    }

    loop {
        let pid = entry.th32ProcessID;
        if pid != 0 && pid != 4 && pid != self_pid {
            let nul = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let raw_name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            entries.push((pid, entry.th32ParentProcessID, raw_name));
        }

        // SAFETY: `entry.dwSize` remains valid across `Process32NextW`.
        if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
            break;
        }
    }

    select_root_process_pid(&entries, exe_name)
}

/// Friendly summary of an application candidate for `Exclude 1 App` selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioAppCandidate {
    pub exe_name: String,
    pub display_name: String,
    pub pid: u32,
    pub has_audio_session: bool,
    pub has_window: bool,
}

fn sort_audio_app_candidates(candidates: &mut [AudioAppCandidate]) {
    candidates.sort_by(|a, b| {
        b.has_audio_session
            .cmp(&a.has_audio_session)
            .then_with(|| b.has_window.cmp(&a.has_window))
            .then_with(|| {
                a.display_name
                    .to_ascii_lowercase()
                    .cmp(&b.display_name.to_ascii_lowercase())
            })
            .then_with(|| a.exe_name.cmp(&b.exe_name))
    });
}

/// Enumerate unique running apps enriched with active audio session (Volume Mixer),
/// visible-window status, root PID, and friendly PE display names.
pub fn list_audio_app_candidates() -> Vec<AudioAppCandidate> {
    let audio_pids = active_audio_session_pids();
    let window_pids = list_visible_window_pids();

    // SAFETY: captures a read-only process snapshot for the current host.
    let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    if snap == INVALID_HANDLE_VALUE || snap.is_invalid() {
        return Vec::new();
    }
    let _guard = SnapshotHandleGuard(snap);

    let self_pid = std::process::id();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    // Group `(pid, ppid, exe_name)` by canonical lowercase `exe_name`.
    let mut groups: std::collections::HashMap<String, Vec<(u32, u32, String)>> =
        std::collections::HashMap::new();
    // SAFETY: `entry.dwSize` equals `size_of::<PROCESSENTRY32W>()`.
    if unsafe { Process32FirstW(snap, &mut entry) }.is_err() {
        return Vec::new();
    }

    loop {
        let pid = entry.th32ProcessID;
        if pid != 0 && pid != 4 && pid != self_pid {
            let nul = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            let raw_name = String::from_utf16_lossy(&entry.szExeFile[..nul]);
            if let Some(exe) = canonical_exe_match(&raw_name) {
                if !is_ignored_process(&exe) {
                    groups
                        .entry(exe.clone())
                        .or_default()
                        .push((pid, entry.th32ParentProcessID, exe));
                }
            }
        }

        // SAFETY: `entry.dwSize` remains valid across `Process32NextW`.
        if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
            break;
        }
    }

    let mut out = Vec::with_capacity(groups.len());
    for (exe_name, procs) in groups {
        let has_audio_session = procs.iter().any(|(pid, _, _)| audio_pids.contains(pid));
        let has_window = procs.iter().any(|(pid, _, _)| window_pids.contains(pid));
        let Some(root_pid) = select_root_process_pid(&procs, &exe_name) else {
            continue;
        };
        let display_name = if has_audio_session || has_window {
            // Prefer a PID that owns the visible window or audio session for PE metadata.
            let meta_pid = procs
                .iter()
                .find(|(pid, _, _)| window_pids.contains(pid))
                .or_else(|| procs.iter().find(|(pid, _, _)| audio_pids.contains(pid)))
                .map(|(pid, _, _)| *pid)
                .unwrap_or(root_pid);
            friendly_display_name(&exe_name, meta_pid)
        } else {
            cleaned_exe_stem(&exe_name).unwrap_or_else(|| exe_name.clone())
        };
        out.push(AudioAppCandidate {
            exe_name,
            display_name,
            pid: root_pid,
            has_audio_session,
            has_window,
        });
    }

    sort_audio_app_candidates(&mut out);
    out
}

/// Opt the capture thread and process out of Windows 11 EcoQoS / background
/// timer-resolution throttling so minimized or occluded recording stays smooth.
pub fn elevate_capture_thread() {
    // Windows 11 22H2+ `PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`.
    const IGNORE_TIMER_RESOLUTION: u32 = 0x4;

    // SAFETY: `GetCurrentThread` and `GetCurrentProcess` return valid pseudo-handles
    // and both structs carry their exact `size_of` and documented version.
    unsafe {
        let thread = GetCurrentThread();
        let _ = SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL);

        let thread_throttle = THREAD_POWER_THROTTLING_STATE {
            Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        let _ = SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            (&raw const thread_throttle).cast(),
            size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        );

        let process_throttle = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED | IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            (&raw const process_throttle).cast(),
            size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn formats_quoted_run_command() {
        assert_eq!(
            format_run_command(&PathBuf::from(r"C:\Program Files\bloop\bloop-app.exe")),
            r#""C:\Program Files\bloop\bloop-app.exe""#
        );
    }

    #[test]
    fn reports_non_zero_free_space_for_temp_dir_and_reads_power_source() {
        let free = free_disk_bytes(&std::env::temp_dir().join("nonexistent-subdir-check"))
            .expect("free disk bytes query succeeds");
        assert!(free > 0);
        let _power = power_source();
    }

    #[test]
    fn enumerates_running_processes_excluding_self_and_kernel_pids() {
        let procs = list_running_processes();
        assert!(!procs.is_empty(), "expected at least one user-space process");
        let self_pid = std::process::id();
        assert!(procs.iter().all(|p| p.pid != 0 && p.pid != 4 && p.pid != self_pid));
        assert!(procs.iter().all(|p| !p.name.is_empty()));
    }

    #[test]
    fn selects_root_process_pid_for_multi_process_trees() {
        let entries = vec![
            (50, 4, "explorer.exe".to_string()),
            (200, 100, "Spotify.exe".to_string()),
            (300, 100, "spotify.exe".to_string()),
            (100, 50, "Spotify.exe".to_string()),
            (400, 200, "spotify.exe".to_string()),
        ];
        assert_eq!(select_root_process_pid(&entries, "spotify.exe"), Some(100));
        assert_eq!(select_root_process_pid(&entries, "SPOTIFY"), Some(100));
        assert_eq!(select_root_process_pid(&entries, "missing.exe"), None);

        // Even if the parent row is missing, picks the lowest root-candidate PID.
        let disjoint = vec![
            (250, 999, "discord.exe".to_string()),
            (180, 999, "Discord.exe".to_string()),
        ];
        assert_eq!(select_root_process_pid(&disjoint, "discord"), Some(180));
    }

    #[test]
    fn sorts_audio_app_candidates_audio_then_windows_then_background() {
        let mut list = vec![
            AudioAppCandidate {
                exe_name: "svchost.exe".to_string(),
                display_name: "svchost".to_string(),
                pid: 10,
                has_audio_session: false,
                has_window: false,
            },
            AudioAppCandidate {
                exe_name: "notepad.exe".to_string(),
                display_name: "Notepad".to_string(),
                pid: 20,
                has_audio_session: false,
                has_window: true,
            },
            AudioAppCandidate {
                exe_name: "spotify.exe".to_string(),
                display_name: "Spotify".to_string(),
                pid: 30,
                has_audio_session: true,
                has_window: true,
            },
            AudioAppCandidate {
                exe_name: "discord.exe".to_string(),
                display_name: "Discord".to_string(),
                pid: 40,
                has_audio_session: true,
                has_window: false,
            },
        ];
        sort_audio_app_candidates(&mut list);
        assert_eq!(list[0].exe_name, "spotify.exe");
        assert_eq!(list[1].exe_name, "discord.exe");
        assert_eq!(list[2].exe_name, "notepad.exe");
        assert_eq!(list[3].exe_name, "svchost.exe");
    }
}
