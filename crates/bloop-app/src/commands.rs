//! Tauri v2 IPC command handlers for the library, proxy player, exports, and capture bar.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use bloop_core::save::save_clip;
use bloop_export::fit::DEFAULT_AUDIO_BPS;
use bloop_export::{
    compute_fit, extract_clip_waveform, extract_comparison_frame_with_accel, extract_poster,
    generate_hdr_test_pattern, generate_proxy, probe_media, AudioMixOptions, ClipWaveform,
    DiscordPlan, ExportPreset, FitEstimate, MediaProbe, ScreenshotRegion, TonemapConfig,
    TonemapCurve, TrimRange, UploadCapTable,
};
use bloop_platform::{
    copy_files_to_clipboard, copy_image_to_clipboard, list_audio_app_candidates,
    list_audio_devices as platform_list_audio_devices,
    list_capturable_windows as platform_list_capturable_windows,
    list_displays as platform_list_displays, list_running_processes, normalize_exe_name,
    play_sound_cue, set_launch_at_login, supports_process_loopback, SoundCue,
};
use bloop_store::{
    poster_path, sidecar_path_for, waveform_path, ClipRecord, ColorFilter, LibraryStore,
    ProxyStatus, ScanReport, ScreenshotRecord,
};
use tauri::{AppHandle, Manager, State};

use crate::capture::CaptureCallbacks;
use crate::settings::{
    export_hotkeys_json, import_hotkeys_json, save_settings as persist_settings, AppSettings,
    CaptureTarget,
};
use crate::state::{
    unix_now_s, AppInfoDto, AppState, AudioAppCandidateDto, AudioDevicesDto, AudioProcessesDto,
    CaptureStartConfigDto, CaptureStatusDto, DisplayDto, ExportOrigin, ExportPresetKindDto,
    ExportRequestDto, JobRecord, QuotaPruneReportDto, RegionFreezeDto, RunningProcessDto,
    ScreenshotSavedPayload, SettingsSnapshotDto, StorageQuotaStatusDto, TonemapCompareDto,
    TopmostToastPayload, TrimRequestDto, WindowInfoDto,
};

#[tauri::command]
pub async fn get_app_info(state: State<'_, Arc<AppState>>) -> Result<AppInfoDto, String> {
    Ok(state.app_info())
}

#[tauri::command]
pub async fn list_displays() -> Result<Vec<DisplayDto>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        platform_list_displays()
            .iter()
            .map(DisplayDto::from)
            .collect()
    })
    .await
    .map_err(|e| format!("display probe task failed: {e}"))
}

#[tauri::command]
pub async fn list_capturable_windows() -> Result<Vec<WindowInfoDto>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        platform_list_capturable_windows()
            .iter()
            .map(WindowInfoDto::from)
            .collect()
    })
    .await
    .map_err(|e| format!("window enumeration task failed: {e}"))
}

#[tauri::command]
pub async fn set_library_root(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    path: String,
) -> Result<AppInfoDto, String> {
    let new_root = PathBuf::from(path);
    let state_clone = Arc::clone(&state);
    let app_clone = app.clone();

    tauri::async_runtime::spawn_blocking(move || {
        let layout = {
            let mut settings = state_clone.settings.lock().expect("settings lock");
            settings.storage.clip_folder = new_root.clone();
            let layout = settings.storage.resolve_layout();
            layout
                .ensure_dirs()
                .map_err(|e| format!("failed to open {}: {e}", new_root.display()))?;
            let _ = persist_settings(&state_clone.settings_path, &settings);
            layout
        };
        let new_store = LibraryStore::open(&layout.db_path)
            .map_err(|e| format!("failed to open library index: {e}"))?;
        let _ = new_store.scan_layout_full(
            &layout.clips_root,
            Some(&layout.scan_screenshots_root()),
            layout.sidecar_dir.as_deref(),
            layout.screenshot_sidecar_dir.as_deref(),
            layout.hdr_master_dir.as_deref(),
            layout.clean_mode,
        );
        if layout.clean_mode {
            let _ = crate::state::migrate_clean_media_sidecars(&layout, &new_store);
        }

        {
            let mut root_guard = state_clone.library_root.lock().expect("root lock");
            *root_guard = layout.clips_root.clone();
        }
        {
            let mut store_guard = state_clone.store.lock().expect("store lock");
            *store_guard = new_store;
        }
        let scope = app_clone.asset_protocol_scope();
        let _ = scope.allow_directory(&layout.clips_root, true);
        let _ = scope.allow_directory(&layout.data_root, true);
        let _ = scope.allow_directory(&layout.screenshots_root, true);

        let clips = {
            let store_guard = state_clone.store.lock().expect("store lock");
            store_guard
                .list_clips(ColorFilter::All)
                .map_err(|e| e.to_string())?
        };
        for clip in &clips {
            let _ = state_clone.enqueue_poster_if_missing(clip);
        }
        state_clone.emit_event("library-updated", ());

        Ok(state_clone.app_info())
    })
    .await
    .map_err(|e| format!("task failed: {e}"))?
}

#[tauri::command]
pub async fn pick_library_folder(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Option<AppInfoDto>, String> {
    let current = state.library_root.lock().expect("root lock").clone();
    let chosen = tauri::async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_directory(&current)
            .set_title("Choose bloop clips folder")
            .pick_folder()
    })
    .await
    .map_err(|e| format!("folder dialog failed: {e}"))?;

    match chosen {
        Some(dir) => {
            let info = set_library_root(app, state, dir.to_string_lossy().into_owned()).await?;
            Ok(Some(info))
        }
        None => Ok(None),
    }
}

#[tauri::command]
pub async fn scan_library(state: State<'_, Arc<AppState>>) -> Result<ScanReport, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let layout = state_clone.storage_layout();
        let report = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .scan_layout_full(
                    &layout.clips_root,
                    Some(&layout.scan_screenshots_root()),
                    layout.sidecar_dir.as_deref(),
                    layout.screenshot_sidecar_dir.as_deref(),
                    layout.hdr_master_dir.as_deref(),
                    layout.clean_mode,
                )
                .map_err(|e| e.to_string())?
        };
        let clips = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .list_clips(ColorFilter::All)
                .map_err(|e| e.to_string())?
        };
        for clip in &clips {
            let _ = state_clone.enqueue_poster_if_missing(clip);
        }
        state_clone.emit_event("library-updated", ());
        Ok(report)
    })
    .await
    .map_err(|e| format!("scan task failed: {e}"))?
}

#[tauri::command]
pub async fn list_clips(
    state: State<'_, Arc<AppState>>,
    filter: ColorFilter,
) -> Result<Vec<ClipRecord>, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let mut clips = {
            let store = state_clone.store.lock().expect("store lock");
            store.list_clips(filter).map_err(|e| e.to_string())?
        };

        for clip in &mut clips {
            if let Some(proxy) = &clip.proxy_path {
                if clip.proxy_status == ProxyStatus::Ready && !proxy.exists() {
                    let store = state_clone.store.lock().expect("store lock");
                    let _ = store.set_proxy(clip.id, ProxyStatus::Pending, None);
                    clip.proxy_status = ProxyStatus::Pending;
                    clip.proxy_path = None;
                }
            }
            if clip.poster_path.as_ref().is_none_or(|p| !p.exists()) {
                let _ = state_clone.enqueue_poster_if_missing(clip);
            }
        }
        Ok(clips)
    })
    .await
    .map_err(|e| format!("list clips task failed: {e}"))?
}

#[tauri::command]
pub async fn probe_clip(
    state: State<'_, Arc<AppState>>,
    clip_id: i64,
) -> Result<MediaProbe, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clip = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_clip(clip_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("clip {clip_id} not found"))?
        };
        probe_media(&clip.path).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("probe task failed: {e}"))?
}

#[tauri::command]
pub async fn ensure_proxy(
    state: State<'_, Arc<AppState>>,
    clip_id: i64,
) -> Result<Option<JobRecord>, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clip = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_clip(clip_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("clip {clip_id} not found"))?
        };
        Ok(state_clone.enqueue_proxy_if_needed(&clip))
    })
    .await
    .map_err(|e| format!("ensure proxy task failed: {e}"))?
}

#[tauri::command]
pub async fn compute_discord_fit(
    state: State<'_, Arc<AppState>>,
    clip_id: i64,
    plan: DiscordPlan,
    audio_bps: Option<u64>,
    custom_caps: Option<UploadCapTable>,
    range: Option<TrimRange>,
) -> Result<FitEstimate, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clip = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_clip(clip_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("clip {clip_id} not found"))?
        };
        let total_duration_s = if clip.duration_ns > 0 {
            (clip.duration_ns as f64) / 1_000_000_000.0
        } else {
            probe_media(&clip.path).map(|p| p.duration_s).unwrap_or(0.1)
        };
        let duration_s = match range {
            Some(r) => r
                .clamped_to(total_duration_s)
                .map_err(|e| e.to_string())?
                .duration_s(),
            None => total_duration_s,
        };
        let caps = custom_caps.unwrap_or_else(|| {
            state_clone
                .settings
                .lock()
                .expect("settings lock")
                .exports
                .upload_caps
        });
        let cap_bytes = caps.cap_for(&plan);
        Ok(compute_fit(
            duration_s,
            cap_bytes,
            audio_bps.unwrap_or(DEFAULT_AUDIO_BPS),
        ))
    })
    .await
    .map_err(|e| format!("fit calculation failed: {e}"))?
}

#[tauri::command]
pub async fn start_export(
    state: State<'_, Arc<AppState>>,
    request: ExportRequestDto,
) -> Result<JobRecord, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clip = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_clip(request.clip_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("clip {} not found", request.clip_id))?
        };

        let total_duration_s = if clip.duration_ns > 0 {
            (clip.duration_ns as f64) / 1_000_000_000.0
        } else {
            probe_media(&clip.path).map_or(0.1, |p| p.duration_s)
        };
        let range = match request.range {
            Some(r) => Some(r.clamped_to(total_duration_s).map_err(|e| e.to_string())?),
            None => None,
        };
        let effective_duration_s = range.map_or(total_duration_s, |r| r.duration_s());

        let tonemap = TonemapConfig {
            peak_nits: clip.peak_nits.unwrap_or(1000.0),
            sdr_white_nits: request
                .sdr_white_nits
                .or(clip.sdr_white_nits)
                .unwrap_or(203.0),
            desat: 0.0,
            curve: request.tonemap_curve.unwrap_or_default(),
        };
        let audio = AudioMixOptions {
            stem_gains: request.stem_gains,
            preserve_stems: request.preserve_stems,
            audio_bitrate_bps: DEFAULT_AUDIO_BPS,
        };

        let (preset, default_suffix, label) = match request.preset {
            ExportPresetKindDto::Discord => {
                let mut plan = request.discord_plan.unwrap_or(DiscordPlan::Free);
                if let Some(mib) = request.custom_cap_mib {
                    plan = DiscordPlan::Custom(mib.max(1) * 1024 * 1024);
                }
                let caps = state_clone
                    .settings
                    .lock()
                    .expect("settings lock")
                    .exports
                    .upload_caps;
                let fit = compute_fit(effective_duration_s, caps.cap_for(&plan), DEFAULT_AUDIO_BPS);
                if !fit.fits_whole_clip {
                    return Err(format!(
                        "Selected window ({:.1}s) exceeds the Discord upload limit (max {:.1}s at quality floor). Narrow the In/Out window or pick a larger plan.",
                        fit.clip_duration_s, fit.floor_fit_s
                    ));
                }
                (
                    ExportPreset::Discord {
                        plan,
                        caps,
                        tonemap,
                        audio,
                    },
                    "discord",
                    "Discord MP4".to_string(),
                )
            }
            ExportPresetKindDto::YouTube => {
                let passthrough_hdr = request.passthrough_hdr.unwrap_or(clip.is_hdr);
                (
                    ExportPreset::YouTube {
                        passthrough_hdr,
                        tonemap,
                        audio,
                    },
                    "youtube",
                    if passthrough_hdr && clip.is_hdr {
                        "YouTube HDR MP4".to_string()
                    } else {
                        "YouTube SDR MP4".to_string()
                    },
                )
            }
            ExportPresetKindDto::TikTok => {
                let default_reframe = state_clone
                    .settings
                    .lock()
                    .expect("settings lock")
                    .exports
                    .tiktok_reframe;
                let reframe = request.tiktok_reframe.unwrap_or(default_reframe);
                (
                    ExportPreset::TikTok {
                        reframe,
                        tonemap,
                        audio,
                    },
                    "tiktok",
                    "TikTok Vertical MP4".to_string(),
                )
            }
            ExportPresetKindDto::Custom => {
                let bitrate_mbps = request.video_bitrate_mbps.unwrap_or(16.0).clamp(0.5, 200.0);
                let video_bitrate_bps = (bitrate_mbps * 1_000_000.0).round() as u64;
                let hdr_passthrough = request.passthrough_hdr.unwrap_or(false);
                if hdr_passthrough && request.max_height.is_some() {
                    return Err(
                        "Custom HDR passthrough requires Source resolution (cannot resize without re-encoding)"
                            .to_string(),
                    );
                }
                (
                    ExportPreset::Custom {
                        max_height: request.max_height,
                        video_bitrate_bps,
                        hdr_passthrough,
                        tonemap,
                        audio,
                    },
                    "custom",
                    "Custom MP4".to_string(),
                )
            }
        };

        let layout = state_clone.storage_layout();
        let output_path = request
            .output_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| layout.default_export_path(&clip.path, default_suffix));

        let export_origin = if request.preset == ExportPresetKindDto::Discord {
            ExportOrigin::ManualDiscord
        } else {
            ExportOrigin::Other
        };
        Ok(state_clone.enqueue_export(&clip, output_path, preset, range, label, export_origin))
    })
    .await
    .map_err(|e| format!("export start failed: {e}"))?
}

#[tauri::command]
pub async fn trim_clip(
    state: State<'_, Arc<AppState>>,
    request: TrimRequestDto,
) -> Result<JobRecord, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clip = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_clip(request.clip_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("clip {} not found", request.clip_id))?
        };
        let total_duration_s = if clip.duration_ns > 0 {
            (clip.duration_ns as f64) / 1_000_000_000.0
        } else {
            probe_media(&clip.path).map_or(0.0, |p| p.duration_s)
        };
        let range = TrimRange::new(request.start_s, request.end_s)
            .and_then(|r| r.clamped_to(total_duration_s))
            .map_err(|e| e.to_string())?;
        let layout = state_clone.storage_layout();
        let output_path = request
            .output_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| layout.default_trimmed_path(&clip.path));
        if output_path == clip.path {
            return Err("trimmed output path must differ from the original master".to_string());
        }
        Ok(state_clone.enqueue_trim(&clip, output_path, range, request.mode))
    })
    .await
    .map_err(|e| format!("trim start failed: {e}"))?
}

#[tauri::command]
pub async fn pick_export_path(
    default_dir: Option<String>,
    default_name: String,
) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new()
            .add_filter("MP4 Video", &["mp4"])
            .set_file_name(&default_name);
        if let Some(dir) = default_dir {
            let p = Path::new(&dir);
            if p.exists() {
                dialog = dialog.set_directory(p);
            }
        }
        dialog.save_file().map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("save dialog failed: {e}"))
}

#[tauri::command]
pub async fn list_jobs(state: State<'_, Arc<AppState>>) -> Result<Vec<JobRecord>, String> {
    Ok(state.jobs_snapshot())
}

#[tauri::command]
pub async fn set_allow_while_buffering(
    state: State<'_, Arc<AppState>>,
    allow: bool,
) -> Result<bool, String> {
    state.queue.set_allow_while_buffering(allow);
    Ok(state.queue.allow_while_buffering())
}

fn collect_clip_trash_paths(clip: &ClipRecord, sidecar_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = vec![clip.path.clone()];
    let sibling_sidecar = clip.path.with_extension("bloop.json");
    paths.push(sibling_sidecar.clone());
    if let Some(dir) = sidecar_dir {
        let meta_sidecar = sidecar_path_for(&clip.path, Some(dir));
        if meta_sidecar != sibling_sidecar {
            paths.push(meta_sidecar);
        }
    }
    paths
}

fn collect_clip_cache_paths(clip: &ClipRecord) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(poster) = &clip.poster_path {
        paths.push(poster.clone());
    }
    if let Some(proxy) = &clip.proxy_path {
        paths.push(proxy.clone());
    }
    paths
}

fn collect_screenshot_trash_paths(
    shot: &ScreenshotRecord,
    screenshot_sidecar_dir: Option<&Path>,
) -> Vec<PathBuf> {
    let mut paths = vec![shot.path.clone()];
    if let Some(hdr) = &shot.hdr_master_path {
        paths.push(hdr.clone());
    }
    let sibling_sc = shot.path.with_extension("bloop.json");
    if let Some(dir) = screenshot_sidecar_dir {
        let clean_sc = bloop_store::screenshot_sidecar_path_for(&shot.path, Some(dir));
        paths.push(clean_sc.clone());
        if clean_sc != sibling_sc && sibling_sc.exists() {
            paths.push(sibling_sc);
        }
    } else {
        paths.push(sibling_sc);
    }
    paths
}

fn remove_cache_paths(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

#[tauri::command]
pub async fn rename_clip(
    state: State<'_, Arc<AppState>>,
    clip_id: i64,
    new_name: String,
) -> Result<ClipRecord, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || state_clone.rename_clip(clip_id, &new_name))
        .await
        .map_err(|e| format!("rename clip task failed: {e}"))?
}

#[tauri::command]
pub async fn set_clip_favorite(
    state: State<'_, Arc<AppState>>,
    clip_id: i64,
    favorite: bool,
) -> Result<ClipRecord, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || state_clone.set_clip_favorite(clip_id, favorite))
        .await
        .map_err(|e| format!("set clip favorite task failed: {e}"))?
}

#[tauri::command]
pub async fn set_clips_favorite(
    state: State<'_, Arc<AppState>>,
    clip_ids: Vec<i64>,
    favorite: bool,
) -> Result<Vec<ClipRecord>, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || state_clone.set_clips_favorite(&clip_ids, favorite))
        .await
        .map_err(|e| format!("set clips favorite task failed: {e}"))?
}

#[tauri::command]
pub async fn set_clip_game(
    state: State<'_, Arc<AppState>>,
    clip_id: i64,
    game: Option<String>,
    remember_alias: bool,
    apply_to_all_exe: bool,
) -> Result<ClipRecord, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        state_clone.set_clip_game(clip_id, game.as_deref(), remember_alias, apply_to_all_exe)
    })
    .await
    .map_err(|e| format!("set clip game task failed: {e}"))?
}

#[tauri::command]
pub async fn set_clips_game(
    state: State<'_, Arc<AppState>>,
    clip_ids: Vec<i64>,
    game: Option<String>,
) -> Result<Vec<ClipRecord>, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        state_clone.set_clips_game(&clip_ids, game.as_deref())
    })
    .await
    .map_err(|e| format!("set clips game task failed: {e}"))?
}

#[tauri::command]
pub async fn set_screenshot_favorite(
    state: State<'_, Arc<AppState>>,
    screenshot_id: i64,
    favorite: bool,
) -> Result<ScreenshotRecord, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        state_clone.set_screenshot_favorite(screenshot_id, favorite)
    })
    .await
    .map_err(|e| format!("set screenshot favorite task failed: {e}"))?
}

#[tauri::command]
pub async fn set_screenshots_favorite(
    state: State<'_, Arc<AppState>>,
    screenshot_ids: Vec<i64>,
    favorite: bool,
) -> Result<Vec<ScreenshotRecord>, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        state_clone.set_screenshots_favorite(&screenshot_ids, favorite)
    })
    .await
    .map_err(|e| format!("set screenshots favorite task failed: {e}"))?
}

#[tauri::command]
pub async fn set_screenshot_game(
    state: State<'_, Arc<AppState>>,
    screenshot_id: i64,
    game: Option<String>,
    remember_alias: bool,
    apply_to_all_exe: bool,
) -> Result<ScreenshotRecord, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        state_clone.set_screenshot_game(
            screenshot_id,
            game.as_deref(),
            remember_alias,
            apply_to_all_exe,
        )
    })
    .await
    .map_err(|e| format!("set screenshot game task failed: {e}"))?
}

#[tauri::command]
pub async fn set_screenshots_game(
    state: State<'_, Arc<AppState>>,
    screenshot_ids: Vec<i64>,
    game: Option<String>,
) -> Result<Vec<ScreenshotRecord>, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        state_clone.set_screenshots_game(&screenshot_ids, game.as_deref())
    })
    .await
    .map_err(|e| format!("set screenshots game task failed: {e}"))?
}

#[tauri::command]
pub async fn delete_clip(state: State<'_, Arc<AppState>>, clip_id: i64) -> Result<(), String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clip = {
            let store = state_clone.store.lock().expect("store lock");
            store.get_clip(clip_id).map_err(|e| e.to_string())?
        };
        let Some(clip) = clip else {
            return Ok(());
        };
        let sidecar_dir = state_clone.storage_layout().sidecar_dir;
        let trash_paths = collect_clip_trash_paths(&clip, sidecar_dir.as_deref());
        bloop_platform::trash_files(&trash_paths)
            .map_err(|e| format!("Failed to move files to Recycle Bin: {e}"))?;
        let mut cache_paths = collect_clip_cache_paths(&clip);
        cache_paths.push(waveform_path(&state_clone.cache_dir(), clip.id));
        remove_cache_paths(&cache_paths);
        {
            let store = state_clone.store.lock().expect("store lock");
            let _ = store.delete_clip(clip_id).map_err(|e| e.to_string())?;
        }
        state_clone.emit_event("library-updated", ());
        Ok(())
    })
    .await
    .map_err(|e| format!("delete clip task failed: {e}"))?
}

#[tauri::command]
pub async fn delete_clips(
    state: State<'_, Arc<AppState>>,
    clip_ids: Vec<i64>,
) -> Result<usize, String> {
    if clip_ids.is_empty() {
        return Ok(0);
    }
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let targets: Vec<ClipRecord> = {
            let store = state_clone.store.lock().expect("store lock");
            let mut out = Vec::with_capacity(clip_ids.len());
            for id in &clip_ids {
                if let Some(clip) = store.get_clip(*id).map_err(|e| e.to_string())? {
                    out.push(clip);
                }
            }
            out
        };
        if targets.is_empty() {
            return Ok(0);
        }
        let sidecar_dir = state_clone.storage_layout().sidecar_dir;
        let mut trash_paths = Vec::new();
        let mut cache_paths = Vec::new();
        let cache_dir = state_clone.cache_dir();
        for clip in &targets {
            trash_paths.extend(collect_clip_trash_paths(clip, sidecar_dir.as_deref()));
            cache_paths.extend(collect_clip_cache_paths(clip));
            cache_paths.push(waveform_path(&cache_dir, clip.id));
        }
        bloop_platform::trash_files(&trash_paths)
            .map_err(|e| format!("Failed to move files to Recycle Bin: {e}"))?;
        remove_cache_paths(&cache_paths);
        let removed = {
            let store = state_clone.store.lock().expect("store lock");
            store.delete_clips(&clip_ids).map_err(|e| e.to_string())?
        };
        if !removed.is_empty() {
            state_clone.emit_event("library-updated", ());
        }
        Ok(removed.len())
    })
    .await
    .map_err(|e| format!("delete clips task failed: {e}"))?
}

#[tauri::command]
pub async fn reveal_in_explorer(path: String) -> Result<(), String> {
    let target = PathBuf::from(&path);
    if !target.exists() {
        return Err(format!("file does not exist: {}", target.display()));
    }
    tauri::async_runtime::spawn_blocking(move || {
        bloop_platform::reveal_in_explorer(&target).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("reveal task failed: {e}"))?
}

#[tauri::command]
pub async fn capture_start(
    state: State<'_, Arc<AppState>>,
    config: CaptureStartConfigDto,
) -> Result<CaptureStatusDto, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let layout = state_clone.storage_layout();
        let queue = Arc::clone(&state_clone.queue);
        let weak_for_save = Arc::downgrade(&state_clone);
        let weak_for_status = Arc::downgrade(&state_clone);
        let weak_for_notice = Arc::downgrade(&state_clone);
        let weak_for_preview = Arc::downgrade(&state_clone);
        let weak_for_cue = Arc::downgrade(&state_clone);
        let weak_for_ctx = Arc::downgrade(&state_clone);
        let callbacks = CaptureCallbacks {
            on_saved: Arc::new(move |saved, sdr_white_nits| {
                if let Some(st) = weak_for_save.upgrade() {
                    st.ingest_saved_clip(saved, sdr_white_nits);
                }
            }),
            on_status: Arc::new(move |status| {
                if let Some(st) = weak_for_status.upgrade() {
                    st.emit_event("capture-status", status);
                }
            }),
            on_notice: Arc::new(move |title, msg, is_error| {
                if let Some(st) = weak_for_notice.upgrade() {
                    st.emit_pipeline_notice(&title, &msg, is_error);
                }
            }),
            on_preview: Arc::new(move |frame| {
                if let Some(st) = weak_for_preview.upgrade() {
                    st.emit_event("live-preview-frame", frame);
                }
            }),
            on_sound_cue: Arc::new(move |cue| {
                if let Some(st) = weak_for_cue.upgrade() {
                    st.play_cue_if_enabled(cue);
                }
            }),
            resolve_save_context: Arc::new(move || {
                if let Some(st) = weak_for_ctx.upgrade() {
                    let s = st.settings.lock().expect("settings lock");
                    (
                        s.storage.resolve_layout(),
                        s.storage.detect_active_app,
                        s.game_aliases.clone(),
                    )
                } else {
                    (
                        crate::settings::StorageSettings::default().resolve_layout(),
                        false,
                        std::collections::BTreeMap::new(),
                    )
                }
            }),
        };

        let mut capture = state_clone.capture.lock().expect("capture lock");
        capture.start(config, layout, queue, callbacks)
    })
    .await
    .map_err(|e| format!("capture start failed: {e}"))?
}

#[tauri::command]
pub async fn capture_stop(state: State<'_, Arc<AppState>>) -> Result<CaptureStatusDto, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let mut capture = state_clone.capture.lock().expect("capture lock");
        capture.stop();
        let status = capture.status();
        state_clone.emit_event("capture-status", status.clone());
        Ok(status)
    })
    .await
    .map_err(|e| format!("capture stop failed: {e}"))?
}

#[tauri::command]
pub async fn capture_save_clip(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let capture = state.capture.lock().expect("capture lock");
    capture.save_clip()
}

#[tauri::command]
pub async fn capture_toggle_recording(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let capture = state.capture.lock().expect("capture lock");
    capture.toggle_recording()
}

#[tauri::command]
pub async fn get_capture_status(
    state: State<'_, Arc<AppState>>,
) -> Result<CaptureStatusDto, String> {
    let capture = state.capture.lock().expect("capture lock");
    Ok(capture.status())
}

#[tauri::command]
pub async fn list_screenshots(
    state: State<'_, Arc<AppState>>,
    filter: ColorFilter,
) -> Result<Vec<ScreenshotRecord>, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let store = state_clone.store.lock().expect("store lock");
        store.list_screenshots(filter).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("list screenshots task failed: {e}"))?
}

#[tauri::command]
pub async fn take_screenshot_full(
    state: State<'_, Arc<AppState>>,
    display_id: u32,
) -> Result<ScreenshotSavedPayload, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let detected = state_clone.detect_app_for_display(display_id);
        let (still, _) = state_clone.grab_still_for_display(display_id)?;
        let (screenshot, clipboard_ok) =
            state_clone.finalize_screenshot(still, None, None, detected)?;
        Ok(ScreenshotSavedPayload {
            screenshot,
            clipboard_ok,
        })
    })
    .await
    .map_err(|e| format!("screenshot task failed: {e}"))?
}

#[tauri::command]
pub async fn start_region_screenshot(
    state: State<'_, Arc<AppState>>,
    display_id: u32,
) -> Result<(), String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let detected = state_clone.detect_app_for_display(display_id);
        let (still, display) = state_clone.grab_still_for_display(display_id)?;
        state_clone.begin_region_screenshot(still, display, detected)
    })
    .await
    .map_err(|e| format!("region screenshot start failed: {e}"))?
}

#[tauri::command]
pub async fn get_region_freeze(
    state: State<'_, Arc<AppState>>,
) -> Result<Option<RegionFreezeDto>, String> {
    let slot = state.pending_region.lock().expect("pending_region lock");
    Ok(slot.as_ref().map(|pending| RegionFreezeDto {
        preview_path: pending.preview_path.to_string_lossy().into_owned(),
        width: pending.still.width,
        height: pending.still.height,
        is_hdr: pending.still.color.is_hdr(),
        display_id: pending.display.id,
    }))
}

#[tauri::command]
pub async fn show_region_selector(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let display = {
        let slot = state.pending_region.lock().expect("pending_region lock");
        slot.as_ref().map(|p| p.display.clone())
    };
    let Some(display) = display else {
        return Ok(());
    };
    if let Some(win) = app.get_webview_window("region-selector") {
        let _ = win.set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            display.left,
            display.top,
        )));
        let _ = win.set_size(tauri::Size::Physical(tauri::PhysicalSize::new(
            display.width,
            display.height,
        )));
        let _ = win.show();
        let _ = win.set_focus();
    }
    Ok(())
}

#[tauri::command]
pub async fn commit_region_screenshot(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    region: ScreenshotRegion,
) -> Result<ScreenshotSavedPayload, String> {
    if let Some(win) = app.get_webview_window("region-selector") {
        let _ = win.hide();
    }
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let pending = state_clone
            .pending_region
            .lock()
            .expect("pending_region lock")
            .take()
            .ok_or_else(|| "no pending region capture".to_string())?;
        let _ = fs::remove_file(&pending.preview_path);
        let (screenshot, clipboard_ok) = state_clone.finalize_screenshot(
            pending.still,
            Some(region.into()),
            Some(&pending.cached_sdr),
            pending.detected,
        )?;
        Ok(ScreenshotSavedPayload {
            screenshot,
            clipboard_ok,
        })
    })
    .await
    .map_err(|e| format!("region commit failed: {e}"))?
}

#[tauri::command]
pub async fn cancel_region_screenshot(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("region-selector") {
        let _ = win.hide();
    }
    state.clear_pending_region();
    Ok(())
}

#[tauri::command]
pub async fn copy_screenshot_to_clipboard(
    state: State<'_, Arc<AppState>>,
    screenshot_id: i64,
) -> Result<(), String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let shot = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_screenshot(screenshot_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("screenshot {screenshot_id} not found"))?
        };
        let png_bytes = fs::read(&shot.path)
            .map_err(|e| format!("failed to read {}: {e}", shot.path.display()))?;
        let decoder = png::Decoder::new(std::io::Cursor::new(&png_bytes));
        let mut reader = decoder
            .read_info()
            .map_err(|e| format!("failed to decode PNG header: {e}"))?;
        let mut buf = vec![
            0u8;
            reader
                .output_buffer_size()
                .ok_or_else(|| "invalid PNG buffer size".to_string())?
        ];
        let info = reader
            .next_frame(&mut buf)
            .map_err(|e| format!("failed to decode PNG frame: {e}"))?;
        let data = &buf[..info.buffer_size()];
        let rgba = match info.color_type {
            png::ColorType::Rgba => data.to_vec(),
            png::ColorType::Rgb => {
                let mut out = Vec::with_capacity((info.width * info.height * 4) as usize);
                for rgb in data.as_chunks::<3>().0 {
                    out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
                }
                out
            }
            other => {
                return Err(format!(
                    "unsupported PNG colour type for clipboard copy: {other:?}"
                ));
            }
        };
        copy_image_to_clipboard(info.width, info.height, &rgba, &png_bytes)
            .map_err(|e| format!("clipboard copy failed: {e}"))
    })
    .await
    .map_err(|e| format!("clipboard task failed: {e}"))?
}

#[tauri::command]
pub async fn delete_screenshot(
    state: State<'_, Arc<AppState>>,
    screenshot_id: i64,
) -> Result<(), String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let shot = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_screenshot(screenshot_id)
                .map_err(|e| e.to_string())?
        };
        let Some(shot) = shot else {
            return Ok(());
        };
        let sc_dir = state_clone.storage_layout().screenshot_sidecar_dir;
        let trash_paths = collect_screenshot_trash_paths(&shot, sc_dir.as_deref());
        bloop_platform::trash_files(&trash_paths)
            .map_err(|e| format!("Failed to move files to Recycle Bin: {e}"))?;
        {
            let store = state_clone.store.lock().expect("store lock");
            let _ = store
                .delete_screenshot(screenshot_id)
                .map_err(|e| e.to_string())?;
        }
        state_clone.emit_event("library-updated", ());
        Ok(())
    })
    .await
    .map_err(|e| format!("delete screenshot task failed: {e}"))?
}

#[tauri::command]
pub async fn delete_screenshots(
    state: State<'_, Arc<AppState>>,
    screenshot_ids: Vec<i64>,
) -> Result<usize, String> {
    if screenshot_ids.is_empty() {
        return Ok(0);
    }
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let targets: Vec<ScreenshotRecord> = {
            let store = state_clone.store.lock().expect("store lock");
            let mut out = Vec::with_capacity(screenshot_ids.len());
            for id in &screenshot_ids {
                if let Some(shot) = store.get_screenshot(*id).map_err(|e| e.to_string())? {
                    out.push(shot);
                }
            }
            out
        };
        if targets.is_empty() {
            return Ok(0);
        }
        let sc_dir = state_clone.storage_layout().screenshot_sidecar_dir;
        let mut trash_paths = Vec::new();
        for shot in &targets {
            trash_paths.extend(collect_screenshot_trash_paths(shot, sc_dir.as_deref()));
        }
        bloop_platform::trash_files(&trash_paths)
            .map_err(|e| format!("Failed to move files to Recycle Bin: {e}"))?;
        let removed = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .delete_screenshots(&screenshot_ids)
                .map_err(|e| e.to_string())?
        };
        if !removed.is_empty() {
            state_clone.emit_event("library-updated", ());
        }
        Ok(removed.len())
    })
    .await
    .map_err(|e| format!("delete screenshots task failed: {e}"))?
}

#[tauri::command]
pub async fn get_settings(state: State<'_, Arc<AppState>>) -> Result<SettingsSnapshotDto, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let conflicts = state_clone
            .settings
            .lock()
            .expect("settings lock")
            .hotkeys
            .normalize_all()
            .unwrap_or_default();
        Ok(state_clone.settings_snapshot(conflicts))
    })
    .await
    .map_err(|e| format!("get settings failed: {e}"))?
}

#[tauri::command]
pub async fn save_settings(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    settings: AppSettings,
) -> Result<SettingsSnapshotDto, String> {
    let state_clone = Arc::clone(&state);
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        apply_settings_update(&app_clone, &state_clone, settings)
    })
    .await
    .map_err(|e| format!("save settings task failed: {e}"))?
}

#[tauri::command]
pub async fn set_active_profile(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    profile_id: String,
) -> Result<SettingsSnapshotDto, String> {
    let state_clone = Arc::clone(&state);
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut next = state_clone.settings.lock().expect("settings lock").clone();
        if !next.profiles.iter().any(|p| p.id == profile_id) {
            return Err(format!("profile `{profile_id}` not found"));
        }
        next.active_profile_id = profile_id;
        apply_settings_update(&app_clone, &state_clone, next)
    })
    .await
    .map_err(|e| format!("switch profile task failed: {e}"))?
}

#[tauri::command]
pub async fn set_active_display(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    display_id: u32,
) -> Result<SettingsSnapshotDto, String> {
    let state_clone = Arc::clone(&state);
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut next = state_clone.settings.lock().expect("settings lock").clone();
        let prof = next.active_profile_mut();
        prof.display_id = display_id;
        prof.capture_target = Some(CaptureTarget::Display { display_id });
        apply_settings_update(&app_clone, &state_clone, next)
    })
    .await
    .map_err(|e| format!("switch display task failed: {e}"))?
}

#[tauri::command]
pub async fn set_active_capture_target(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
    target: CaptureTarget,
) -> Result<SettingsSnapshotDto, String> {
    let state_clone = Arc::clone(&state);
    let app_clone = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut next = state_clone.settings.lock().expect("settings lock").clone();
        let prof = next.active_profile_mut();
        if let CaptureTarget::Display { display_id } = &target {
            prof.display_id = *display_id;
        }
        prof.capture_target = Some(target);
        apply_settings_update(&app_clone, &state_clone, next)
    })
    .await
    .map_err(|e| format!("switch capture target task failed: {e}"))?
}

#[tauri::command]
pub async fn prune_proxies_now(
    state: State<'_, Arc<AppState>>,
    days: Option<u32>,
) -> Result<usize, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let retention_days = match days {
            Some(d) => d,
            None => state_clone
                .settings
                .lock()
                .expect("settings lock")
                .storage
                .proxy_retention_days
                .unwrap_or(0),
        };
        let max_age_s = i64::from(retention_days) * 86_400;
        let removed = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .prune_proxies(max_age_s, unix_now_s())
                .map_err(|e| e.to_string())?
        };
        if !removed.is_empty() {
            state_clone.emit_event("library-updated", ());
        }
        Ok(removed.len())
    })
    .await
    .map_err(|e| format!("prune proxies failed: {e}"))?
}

#[tauri::command]
pub async fn export_hotkeys_file(
    state: State<'_, Arc<AppState>>,
) -> Result<Option<String>, String> {
    let hotkeys = state
        .settings
        .lock()
        .expect("settings lock")
        .hotkeys
        .clone();
    let root = state.library_root.lock().expect("root lock").clone();
    let chosen = tauri::async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_directory(&root)
            .add_filter("JSON Hotkey Profile", &["json"])
            .set_file_name("bloop-hotkeys.json")
            .save_file()
    })
    .await
    .map_err(|e| format!("export hotkeys dialog failed: {e}"))?;

    let Some(path) = chosen else {
        return Ok(None);
    };
    export_hotkeys_json(&hotkeys, &path)?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[tauri::command]
pub async fn import_hotkeys_file(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<Option<SettingsSnapshotDto>, String> {
    let root = state.library_root.lock().expect("root lock").clone();
    let chosen = tauri::async_runtime::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_directory(&root)
            .add_filter("JSON Hotkey Profile", &["json"])
            .pick_file()
    })
    .await
    .map_err(|e| format!("import hotkeys dialog failed: {e}"))?;

    let Some(path) = chosen else {
        return Ok(None);
    };
    let (imported, _conflicts) = import_hotkeys_json(&path)?;
    let state_clone = Arc::clone(&state);
    let app_clone = app.clone();
    let snapshot = tauri::async_runtime::spawn_blocking(move || {
        let mut next = state_clone.settings.lock().expect("settings lock").clone();
        next.hotkeys = imported;
        apply_settings_update(&app_clone, &state_clone, next)
    })
    .await
    .map_err(|e| format!("apply imported hotkeys failed: {e}"))??;
    Ok(Some(snapshot))
}

#[tauri::command]
pub async fn pick_folder(
    default_dir: Option<String>,
    title: String,
) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let mut dialog = rfd::FileDialog::new().set_title(&title);
        if let Some(dir) = default_dir {
            let p = Path::new(&dir);
            if p.exists() {
                dialog = dialog.set_directory(p);
            }
        }
        dialog
            .pick_folder()
            .map(|p| p.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("folder dialog failed: {e}"))
}

fn apply_settings_update(
    app: &AppHandle,
    state: &Arc<AppState>,
    mut next: AppSettings,
) -> Result<SettingsSnapshotDto, String> {
    let conflicts = next.validate()?;
    bloop_platform::set_capture_border_required(next.capture.show_capture_border);
    if let Some(window) = app.get_webview_window("main") {
        if let Err(err) = window.set_content_protected(next.capture.hide_from_capture) {
            tracing::warn!("failed to update content protection on main window: {err}");
        }
    }
    let (old_layout, old_launch, old_hotkeys, old_display_id) = {
        let current = state.settings.lock().expect("settings lock");
        (
            current.storage.resolve_layout(),
            current.startup.launch_at_login,
            current.hotkeys.clone(),
            current.active_profile().display_id,
        )
    };
    if next.storage.clip_folder.as_os_str().is_empty() {
        next.storage.clip_folder = old_layout.clips_root.clone();
    }
    let new_layout = next.storage.resolve_layout();

    if next.startup.launch_at_login != old_launch {
        let exe = std::env::current_exe()
            .map_err(|e| format!("could not locate bloop executable: {e}"))?;
        set_launch_at_login(next.startup.launch_at_login, &exe)
            .map_err(|e| format!("failed to update Windows startup registration: {e}"))?;
    }

    state
        .queue
        .set_allow_while_buffering(next.exports.allow_while_buffering);
    state
        .queue
        .set_acceleration(next.exports.export_acceleration);

    let mut layout_changed = false;
    if new_layout != old_layout {
        new_layout
            .ensure_dirs()
            .map_err(|e| format!("failed to prepare storage directories: {e}"))?;
        let new_store = LibraryStore::open(&new_layout.db_path)
            .map_err(|e| format!("failed to open library index: {e}"))?;
        let _ = new_store.scan_layout_full(
            &new_layout.clips_root,
            Some(&new_layout.scan_screenshots_root()),
            new_layout.sidecar_dir.as_deref(),
            new_layout.screenshot_sidecar_dir.as_deref(),
            new_layout.hdr_master_dir.as_deref(),
            new_layout.clean_mode,
        );
        if new_layout.clean_mode {
            let moved = crate::state::migrate_clean_media_sidecars(&new_layout, &new_store);
            if moved > 0 {
                tracing::info!(moved, "migrated legacy sidecars/HDR masters on layout update");
            }
        }
        {
            let mut root_guard = state.library_root.lock().expect("root lock");
            *root_guard = new_layout.clips_root.clone();
        }
        {
            let mut store_guard = state.store.lock().expect("store lock");
            *store_guard = new_store;
        }
        let scope = app.asset_protocol_scope();
        let _ = scope.allow_directory(&new_layout.clips_root, true);
        let _ = scope.allow_directory(&new_layout.data_root, true);
        let _ = scope.allow_directory(&new_layout.screenshots_root, true);
        layout_changed = true;
    }

    if let Some(shot_dir) = &next.storage.screenshot_folder {
        if !shot_dir.as_os_str().is_empty() {
            let _ = fs::create_dir_all(shot_dir);
            let _ = app.asset_protocol_scope().allow_directory(shot_dir, true);
        }
    }

    if next.hotkeys != old_hotkeys {
        let mut hk_mgr = state.hotkeys.lock().expect("hotkeys lock");
        hk_mgr.reload(&next.hotkeys, Arc::clone(state))?;
    }

    let new_display_id = next.active_profile().display_id;
    persist_settings(&state.settings_path, &next)?;
    {
        let mut slot = state.settings.lock().expect("settings lock");
        *slot = next.clone();
    }

    if new_display_id != old_display_id {
        bloop_platform::warm_one_shot_capture(new_display_id);
    }

    crate::rebuild_tray(app, &next);

    if layout_changed {
        let clips = {
            let store = state.store.lock().expect("store lock");
            store.list_clips(ColorFilter::All).unwrap_or_default()
        };
        for clip in &clips {
            let _ = state.enqueue_poster_if_missing(clip);
        }
        state.emit_event("library-updated", ());
    }

    let snapshot = state.settings_snapshot(conflicts);
    state.emit_event("settings-updated", snapshot.clone());
    Ok(snapshot)
}

#[tauri::command]
pub async fn list_audio_processes() -> Result<AudioProcessesDto, String> {
    tauri::async_runtime::spawn_blocking(|| AudioProcessesDto {
        supported: supports_process_loopback(),
        processes: list_running_processes()
            .into_iter()
            .map(RunningProcessDto::from)
            .collect(),
        apps: list_audio_app_candidates()
            .into_iter()
            .map(AudioAppCandidateDto::from)
            .collect(),
    })
    .await
    .map_err(|e| format!("process enumeration failed: {e}"))
}

#[tauri::command]
pub async fn pick_exe_file() -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(|| {
        rfd::FileDialog::new()
            .set_title("Choose application executable to exclude")
            .add_filter("Applications", &["exe"])
            .pick_file()
            .and_then(|p| normalize_exe_name(&p.to_string_lossy()))
    })
    .await
    .map_err(|e| format!("exe picker failed: {e}"))
}

#[tauri::command]
pub async fn set_live_preview(
    state: State<'_, Arc<AppState>>,
    enabled: bool,
) -> Result<(), String> {
    let capture = state.capture.lock().expect("capture lock");
    capture.set_live_preview(enabled)
}

#[tauri::command]
pub async fn peek_buffer(state: State<'_, Arc<AppState>>) -> Result<String, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let cache_dir = state_clone.cache_dir();
        fs::create_dir_all(&cache_dir).map_err(|e| format!("failed to prepare cache dir: {e}"))?;

        if let Ok(entries) = fs::read_dir(&cache_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with("peek-") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }

        let (snapshot, is_hdr, peak_nits, sdr_white_nits) = {
            let capture = state_clone.capture.lock().expect("capture lock");
            let status = capture.status();
            let snap = capture.peek_snapshot()?;
            (snap, status.is_hdr, status.peak_nits, status.sdr_white_nits)
        };

        let saved = save_clip(&snapshot.ring, snapshot.newest_ns, &snapshot.request)
            .map_err(|e| format!("buffer peek save failed: {e}"))?;
        let mp4_path = saved.path.with_extension("mp4");
        let tonemap = TonemapConfig {
            peak_nits: peak_nits.unwrap_or(1000.0),
            sdr_white_nits,
            ..TonemapConfig::default()
        };
        let res = generate_proxy(&saved.path, &mp4_path, is_hdr, &tonemap);
        let _ = fs::remove_file(&saved.path);
        let _ = fs::remove_file(saved.path.with_extension("bloop.json"));
        let out = res.map_err(|e| format!("buffer peek proxy failed: {e}"))?;
        Ok(out.to_string_lossy().into_owned())
    })
    .await
    .map_err(|e| format!("peek buffer task failed: {e}"))?
}

#[tauri::command]
pub async fn render_tonemap_compare(
    state: State<'_, Arc<AppState>>,
    clip_id: i64,
    time_s: f64,
    left_curve: TonemapCurve,
    left_sdr_white: f32,
    right_curve: TonemapCurve,
    right_sdr_white: f32,
) -> Result<TonemapCompareDto, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clip = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_clip(clip_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("clip {clip_id} not found"))?
        };
        let compare_dir = state_clone.cache_dir().join("compare");
        fs::create_dir_all(&compare_dir)
            .map_err(|e| format!("failed to prepare compare dir: {e}"))?;
        if let Ok(entries) = fs::read_dir(&compare_dir) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }

        let millis = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let left_path = compare_dir.join(format!("left-{millis}.png"));
        let right_path = compare_dir.join(format!("right-{millis}.png"));

        let peak_nits = clip.peak_nits.unwrap_or(1000.0);
        let left_tm = TonemapConfig {
            peak_nits,
            sdr_white_nits: left_sdr_white.clamp(80.0, 500.0),
            desat: 0.0,
            curve: left_curve,
        };
        let right_tm = TonemapConfig {
            peak_nits,
            sdr_white_nits: right_sdr_white.clamp(80.0, 500.0),
            desat: 0.0,
            curve: right_curve,
        };

        let accel = state_clone
            .settings
            .lock()
            .expect("settings lock")
            .exports
            .export_acceleration;

        extract_comparison_frame_with_accel(
            &clip.path,
            &left_path,
            time_s,
            clip.is_hdr,
            &left_tm,
            accel,
        )
        .map_err(|e| e.to_string())?;
        extract_comparison_frame_with_accel(
            &clip.path,
            &right_path,
            time_s,
            clip.is_hdr,
            &right_tm,
            accel,
        )
        .map_err(|e| e.to_string())?;

        Ok(TonemapCompareDto {
            left_path: left_path.to_string_lossy().into_owned(),
            right_path: right_path.to_string_lossy().into_owned(),
            is_hdr: clip.is_hdr,
            time_s: time_s.max(0.0),
        })
    })
    .await
    .map_err(|e| format!("tonemap compare task failed: {e}"))?
}

#[tauri::command]
pub async fn generate_test_pattern_clip(
    state: State<'_, Arc<AppState>>,
) -> Result<ClipRecord, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let layout = state_clone.storage_layout();
        let out_path = layout.clips_root.join("hdr-test-pattern.mkv");
        generate_hdr_test_pattern(&out_path).map_err(|e| e.to_string())?;
        let sidecar_path = sidecar_path_for(&out_path, layout.sidecar_dir.as_deref());
        if let Some(parent) = sidecar_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(
            &sidecar_path,
            r#"{"color":{"primaries":"bt2020","transfer":"pq","matrix":"bt2020nc","range":"limited","peak_nits":1000.0},"start_ns":0,"duration_ns":1000000000,"truncated":false}"#,
        );
        let mut record = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .ingest_clip_with_sidecar_dir(&out_path, layout.sidecar_dir.as_deref())
                .map_err(|e| e.to_string())?
        };
        let poster = poster_path(&state_clone.cache_dir(), record.id);
        let tonemap = TonemapConfig::default();
        if extract_poster(&out_path, &poster, true, &tonemap).is_ok() {
            let store = state_clone.store.lock().expect("store lock");
            if store.set_poster(record.id, &poster).is_ok() {
                record.poster_path = Some(poster);
            }
        }
        let _ = state_clone.enqueue_proxy_if_needed(&record);
        state_clone.emit_event("library-updated", ());
        Ok(record)
    })
    .await
    .map_err(|e| format!("test pattern generation failed: {e}"))?
}

#[tauri::command]
pub async fn get_latest_toast(
    state: State<'_, Arc<AppState>>,
) -> Result<Option<TopmostToastPayload>, String> {
    Ok(state
        .latest_toast
        .lock()
        .expect("latest_toast lock")
        .clone())
}

#[tauri::command]
pub async fn copy_file_to_clipboard(path: String) -> Result<(), String> {
    let target = PathBuf::from(path.trim());
    if !target.exists() {
        return Err(format!("file does not exist: {}", target.display()));
    }
    tauri::async_runtime::spawn_blocking(move || {
        copy_files_to_clipboard(&[target]).map_err(|e| format!("clipboard copy failed: {e}"))
    })
    .await
    .map_err(|e| format!("clipboard copy task failed: {e}"))?
}

#[tauri::command]
pub async fn list_audio_devices() -> Result<AudioDevicesDto, String> {
    tauri::async_runtime::spawn_blocking(|| {
        AudioDevicesDto::from_list(platform_list_audio_devices(), supports_process_loopback())
    })
    .await
    .map_err(|e| format!("audio device enumeration failed: {e}"))
}

#[tauri::command]
pub async fn start_audio_meter(
    state: State<'_, Arc<AppState>>,
    output_device_id: Option<String>,
    input_device_id: Option<String>,
    monitor_output: bool,
    monitor_input: bool,
) -> Result<(), String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        state_clone.start_audio_meter(
            output_device_id,
            input_device_id,
            monitor_output,
            monitor_input,
        );
    })
    .await
    .map_err(|e| format!("audio meter start failed: {e}"))
}

#[tauri::command]
pub async fn stop_audio_meter(state: State<'_, Arc<AppState>>) -> Result<(), String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        state_clone.stop_audio_meter();
    })
    .await
    .map_err(|e| format!("audio meter stop failed: {e}"))
}

#[tauri::command]
pub async fn test_sound_cue(cue: Option<String>, volume: f32) -> Result<(), String> {
    let parsed = cue
        .as_deref()
        .map(SoundCue::from_id)
        .unwrap_or(SoundCue::SaveClip);
    let safe_vol = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        0.4
    };
    play_sound_cue(parsed, safe_vol);
    Ok(())
}

#[tauri::command]
pub async fn hide_toast_window(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("bloop-toast") {
        let _ = win.hide();
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct UpdateCheckResultDto {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    pub notes: String,
    pub installer_name: Option<String>,
    pub installer_url: Option<String>,
    pub sha256_url: Option<String>,
    pub installer_size_bytes: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct VerifiedUpdateDto {
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
}

fn sanitize_installer_filename(raw: &str) -> Result<String, String> {
    let name = raw.trim();
    if name.is_empty()
        || name.len() > 160
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(|c| c.is_control())
        || !name.to_ascii_lowercase().ends_with(".exe")
    {
        return Err("Invalid installer filename from release metadata.".to_string());
    }
    Ok(name.to_string())
}

fn truncate_release_notes(body: &str, max_chars: usize) -> String {
    let trimmed = body.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

pub fn check_for_updates_blocking() -> Result<UpdateCheckResultDto, String> {
    let raw = bloop_platform::winhttp_get_bytes(
        bloop_platform::GITHUB_RELEASES_API_URL,
        Some("application/vnd.github+json"),
        bloop_platform::MAX_API_BYTES,
    )
    .map_err(|e| format!("Update check failed: {e}"))?;

    let payload: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|e| format!("Invalid JSON from GitHub Releases API: {e}"))?;

    let current_version = env!("CARGO_PKG_VERSION").to_string();
    let latest_version = payload
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "GitHub release response is missing tag_name.".to_string())?
        .to_string();

    let release_url_raw = payload
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("https://github.com/Gmaster103/bloop/releases/latest");
    let release_url = if bloop_platform::is_allowed_repo_url(release_url_raw) {
        release_url_raw.to_string()
    } else {
        "https://github.com/Gmaster103/bloop/releases/latest".to_string()
    };

    let notes = payload
        .get("body")
        .and_then(|v| v.as_str())
        .map(|b| truncate_release_notes(b, 1200))
        .unwrap_or_default();

    let mut installer_name = None;
    let mut installer_url = None;
    let mut sha256_url = None;
    let mut installer_size_bytes = None;

    if let Some(assets) = payload.get("assets").and_then(|v| v.as_array()) {
        let mut chosen: Option<(&str, &str, Option<u64>)> = None;
        for asset in assets {
            let Some(name) = asset.get("name").and_then(|v| v.as_str()) else {
                continue;
            };
            let Some(dl) = asset.get("browser_download_url").and_then(|v| v.as_str()) else {
                continue;
            };
            if !bloop_platform::is_allowed_asset_url(dl) {
                continue;
            }
            let lower = name.to_ascii_lowercase();
            if lower.ends_with("-setup.exe") || lower.ends_with("_setup.exe") {
                let size = asset.get("size").and_then(|v| v.as_u64());
                let is_win64 = lower.contains("win64") || lower.contains("x64");
                if chosen.is_none() || is_win64 {
                    chosen = Some((name, dl, size));
                }
            }
        }
        if let Some((name, dl, size)) = chosen {
            let expected_sha_name = format!("{name}.sha256");
            for asset in assets {
                let Some(a_name) = asset.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                if a_name.eq_ignore_ascii_case(&expected_sha_name) {
                    if let Some(a_url) = asset.get("browser_download_url").and_then(|v| v.as_str())
                    {
                        if bloop_platform::is_allowed_asset_url(a_url) {
                            sha256_url = Some(a_url.to_string());
                        }
                    }
                    break;
                }
            }
            installer_name = Some(name.to_string());
            installer_url = Some(dl.to_string());
            installer_size_bytes = size;
        }
    }

    let update_available = bloop_platform::is_newer_version(&current_version, &latest_version);

    Ok(UpdateCheckResultDto {
        current_version,
        latest_version,
        update_available,
        release_url,
        notes,
        installer_name,
        installer_url,
        sha256_url,
        installer_size_bytes,
    })
}

#[tauri::command]
pub async fn check_for_updates() -> Result<UpdateCheckResultDto, String> {
    tauri::async_runtime::spawn_blocking(check_for_updates_blocking)
        .await
        .map_err(|e| format!("update check task failed: {e}"))?
}

#[tauri::command]
pub async fn download_and_verify_update(
    state: State<'_, Arc<AppState>>,
    installer_name: String,
    installer_url: String,
    sha256_url: String,
) -> Result<VerifiedUpdateDto, String> {
    let safe_name = sanitize_installer_filename(&installer_name)?;
    if !bloop_platform::is_allowed_asset_url(&installer_url) {
        return Err("Refusing to download installer from untrusted URL.".to_string());
    }
    if !bloop_platform::is_allowed_asset_url(&sha256_url) {
        return Err("Refusing to download checksum from untrusted URL.".to_string());
    }

    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        // Clear any previously staged installer before starting a new verification.
        {
            let mut slot = state_clone
                .staged_update_installer
                .lock()
                .expect("staged_update_installer lock");
            *slot = None;
        }

        let sha_bytes = bloop_platform::winhttp_get_bytes(
            &sha256_url,
            None,
            bloop_platform::MAX_SHA256_BYTES,
        )
        .map_err(|e| format!("Failed to fetch SHA-256 checksum: {e}"))?;
        let sha_text = String::from_utf8_lossy(&sha_bytes);
        let expected_sha = bloop_platform::parse_sha256_file(&sha_text)
            .ok_or_else(|| "Release .sha256 file did not contain a valid SHA-256 digest.".to_string())?;

        let stage_dir = std::env::temp_dir().join("bloop-update");
        let temp_path = stage_dir.join(format!("{safe_name}.part"));
        let dest_path = stage_dir.join(&safe_name);

        let bytes = bloop_platform::winhttp_download_to_file(
            &installer_url,
            &temp_path,
            bloop_platform::MAX_INSTALLER_BYTES,
        )
        .map_err(|e| format!("Failed to download installer: {e}"))?;

        let verified_sha =
            bloop_platform::verify_and_stage_installer(&temp_path, &expected_sha, &dest_path)
                .map_err(|e| format!("Installer verification failed: {e}"))?;

        {
            let mut slot = state_clone
                .staged_update_installer
                .lock()
                .expect("staged_update_installer lock");
            *slot = Some((dest_path.clone(), verified_sha.clone()));
        }

        Ok(VerifiedUpdateDto {
            path: dest_path.to_string_lossy().into_owned(),
            sha256: verified_sha,
            bytes,
        })
    })
    .await
    .map_err(|e| format!("update download task failed: {e}"))?
}

#[tauri::command]
pub async fn install_staged_update(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), String> {
    let (installer_path, expected_sha) = {
        let slot = state
            .staged_update_installer
            .lock()
            .expect("staged_update_installer lock");
        slot.clone().ok_or_else(|| {
            "No verified installer is staged. Download and verify an update first.".to_string()
        })?
    };

    let actual_sha = bloop_platform::compute_file_sha256(&installer_path)
        .map_err(|e| format!("Failed to re-verify staged installer: {e}"))?;
    if !actual_sha.eq_ignore_ascii_case(&expected_sha) {
        let mut slot = state
            .staged_update_installer
            .lock()
            .expect("staged_update_installer lock");
        *slot = None;
        let _ = fs::remove_file(&installer_path);
        return Err("Staged installer checksum changed; download cancelled for safety.".to_string());
    }

    // Stop active capture and audio meter before exiting to run the installer.
    if let Ok(mut capture) = state.capture.lock() {
        capture.stop();
    }
    state.stop_audio_meter();

    bloop_platform::launch_installer_and_detach(&installer_path)
        .map_err(|e| format!("Failed to launch verified installer: {e}"))?;

    app.exit(0);
    Ok(())
}

#[tauri::command]
pub async fn open_external_url(url: String) -> Result<(), String> {
    bloop_platform::open_external_url(&url).map_err(|e| e.to_string())
}

#[derive(serde::Serialize, serde::Deserialize)]
struct CachedWaveform {
    bytes: u64,
    modified_s: i64,
    waveform: ClipWaveform,
}

#[tauri::command]
pub async fn get_clip_waveform(
    state: State<'_, Arc<AppState>>,
    clip_id: i64,
) -> Result<ClipWaveform, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || {
        let clip = {
            let store = state_clone.store.lock().expect("store lock");
            store
                .get_clip(clip_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("clip {clip_id} not found"))?
        };
        let meta = fs::metadata(&clip.path).map_err(|e| format!("cannot read clip: {e}"))?;
        let bytes = meta.len();
        let modified_s = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);

        let wf_path = waveform_path(&state_clone.cache_dir(), clip_id);
        if let Ok(raw) = fs::read_to_string(&wf_path) {
            if let Ok(cached) = serde_json::from_str::<CachedWaveform>(&raw) {
                if cached.bytes == bytes && cached.modified_s == modified_s {
                    return Ok(cached.waveform);
                }
            }
        }

        let waveform = extract_clip_waveform(&clip.path, 280)
            .map_err(|e| format!("waveform extraction failed: {e}"))?;
        if let Some(parent) = wf_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let cached = CachedWaveform {
            bytes,
            modified_s,
            waveform: waveform.clone(),
        };
        if let Ok(json) = serde_json::to_string(&cached) {
            let tmp = wf_path.with_extension("json.tmp");
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &wf_path);
            }
        }
        Ok(waveform)
    })
    .await
    .map_err(|e| format!("waveform task failed: {e}"))?
}

#[tauri::command]
pub async fn toggle_mic_mute(state: State<'_, Arc<AppState>>) -> Result<CaptureStatusDto, String> {
    let (status, muted) = {
        let capture = state.capture.lock().expect("capture lock");
        capture.toggle_mic_mute()?
    };
    state.play_cue_if_enabled(if muted {
        SoundCue::MicMute
    } else {
        SoundCue::MicUnmute
    });
    state.emit_event("capture-status", status.clone());
    Ok(status)
}

#[tauri::command]
pub async fn get_storage_quota_status(
    state: State<'_, Arc<AppState>>,
) -> Result<StorageQuotaStatusDto, String> {
    state.storage_quota_status()
}

#[tauri::command]
pub async fn prune_clips_to_quota_now(
    state: State<'_, Arc<AppState>>,
) -> Result<QuotaPruneReportDto, String> {
    let state_clone = Arc::clone(&state);
    tauri::async_runtime::spawn_blocking(move || state_clone.prune_clips_to_quota(None))
        .await
        .map_err(|e| format!("quota prune task failed: {e}"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delete_helpers_route_masters_and_sidecars_to_trash_and_cache_to_direct_delete() {
        let clip_path = PathBuf::from(r"D:\Clips\match.mkv");
        let sidecar_dir = PathBuf::from(r"C:\Data\metadata");
        let poster = PathBuf::from(r"C:\Data\cache\poster-1.png");
        let proxy = PathBuf::from(r"C:\Data\cache\proxy-1.mp4");
        let clip = ClipRecord {
            id: 1,
            path: clip_path.clone(),
            title: "match".to_string(),
            created_at_s: 0,
            start_ns: 0,
            duration_ns: 0,
            bytes: 0,
            is_hdr: false,
            peak_nits: None,
            sdr_white_nits: None,
            truncated: false,
            poster_path: Some(poster.clone()),
            proxy_path: Some(proxy.clone()),
            proxy_status: ProxyStatus::Ready,
            game: None,
            exe_name: None,
            favorite: false,
        };

        let trash = collect_clip_trash_paths(&clip, Some(&sidecar_dir));
        assert!(trash.contains(&clip_path));
        assert!(trash.contains(&clip_path.with_extension("bloop.json")));
        assert!(trash.contains(&sidecar_path_for(&clip_path, Some(&sidecar_dir))));
        assert!(!trash.contains(&poster));
        assert!(!trash.contains(&proxy));

        let cache = collect_clip_cache_paths(&clip);
        assert_eq!(cache, vec![poster, proxy]);

        let shot_path = PathBuf::from(r"D:\Shots\shot.png");
        let hdr_path = PathBuf::from(r"D:\Shots\shot.hdr.png");
        let shot = ScreenshotRecord {
            id: 2,
            path: shot_path.clone(),
            hdr_master_path: Some(hdr_path.clone()),
            title: "shot".to_string(),
            created_at_s: 0,
            width: 2560,
            height: 1440,
            bytes: 0,
            hdr_bytes: Some(0),
            is_hdr: true,
            peak_nits: Some(1000.0),
            sdr_white_nits: Some(203.0),
            is_region: false,
            game: None,
            exe_name: None,
            favorite: false,
        };
        let shot_trash = collect_screenshot_trash_paths(&shot, None);
        assert_eq!(
            shot_trash,
            vec![
                shot_path.clone(),
                hdr_path.clone(),
                shot_path.with_extension("bloop.json")
            ]
        );
        let clean_sc_dir = PathBuf::from(r"E:\bloop-data\metadata\screenshots");
        let clean_shot_trash = collect_screenshot_trash_paths(&shot, Some(&clean_sc_dir));
        assert_eq!(
            clean_shot_trash,
            vec![
                shot_path.clone(),
                hdr_path,
                bloop_store::screenshot_sidecar_path_for(&shot_path, Some(&clean_sc_dir))
            ]
        );
    }
}
