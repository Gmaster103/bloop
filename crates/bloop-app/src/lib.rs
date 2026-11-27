//! Tauri v2 desktop application shell, system tray, and library/export UI.

mod capture;
mod commands;
mod hotkeys;
mod settings;
mod state;

use std::path::PathBuf;
use std::sync::Arc;

use bloop_platform::{power_source, PowerSource};
use bloop_store::ColorFilter;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WindowEvent};

use crate::settings::AppSettings;
use crate::state::{unix_now_s, AppState, ScreenshotFailedPayload};

/// Launch the `bloop` Tauri v2 desktop application.
pub fn run(initial_root: PathBuf) {
    let state = Arc::new(AppState::new(initial_root).expect("initialize bloop application state"));

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .manage(Arc::clone(&state))
        .setup(move |app| {
            let handle = app.handle().clone();
            let root = state.library_root.lock().expect("root lock").clone();
            app.asset_protocol_scope().allow_directory(&root, true)?;

            state.attach_app_handle(handle.clone());

            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_content_protected(true);
            }

            let startup_settings = state.settings.lock().expect("settings lock").clone();
            if let Some(shot_dir) = &startup_settings.storage.screenshot_folder {
                if !shot_dir.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(shot_dir);
                    let _ = app.asset_protocol_scope().allow_directory(shot_dir, true);
                }
            }
            if let Some(days) = startup_settings.storage.proxy_retention_days {
                let store = state.store.lock().expect("store lock");
                let _ = store.prune_proxies(i64::from(days) * 86_400, unix_now_s());
            }

            // Queue missing poster thumbnails in the background for already-indexed clips.
            {
                let store = state.store.lock().expect("store lock");
                if let Ok(clips) = store.list_clips(ColorFilter::All) {
                    drop(store);
                    for clip in &clips {
                        let _ = state.enqueue_poster_if_missing(clip);
                    }
                }
            }

            {
                let mut hk = state.hotkeys.lock().expect("hotkeys lock");
                let _ = hk.reload(&startup_settings.hotkeys, Arc::clone(&state));
            }

            build_tray(&handle, &startup_settings)?;

            state.prewarm_windows();

            if startup_settings.startup.start_minimized_to_tray {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.hide();
                }
            }

            if startup_settings.startup.start_buffering_on_launch
                && !(startup_settings.startup.pause_on_battery
                    && power_source() == PowerSource::Battery)
            {
                let state_bg = Arc::clone(&state);
                std::thread::spawn(move || {
                    let _ = state_bg.start_active_profile_capture();
                });
            } else {
                let display_id = startup_settings.active_profile().display_id;
                std::thread::spawn(move || {
                    bloop_platform::warm_one_shot_capture(display_id);
                });
            }

            Ok(())
        })
        .on_window_event(|window, event| match event {
            WindowEvent::CloseRequested { api, .. } if window.label() == "main" => {
                api.prevent_close();
                let _ = window.hide();
            }
            WindowEvent::CloseRequested { api, .. } if window.label() == "region-selector" => {
                api.prevent_close();
                let _ = window.hide();
                let state = window.app_handle().state::<Arc<AppState>>();
                state.clear_pending_region();
            }
            WindowEvent::Destroyed if window.label() == "region-selector" => {
                let state = window.app_handle().state::<Arc<AppState>>();
                state.clear_pending_region();
            }
            WindowEvent::CloseRequested { api, .. } if window.label() == "bloop-toast" => {
                api.prevent_close();
                let _ = window.hide();
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_info,
            commands::list_displays,
            commands::set_library_root,
            commands::pick_library_folder,
            commands::scan_library,
            commands::list_clips,
            commands::list_screenshots,
            commands::probe_clip,
            commands::ensure_proxy,
            commands::compute_discord_fit,
            commands::start_export,
            commands::trim_clip,
            commands::pick_export_path,
            commands::list_jobs,
            commands::set_allow_while_buffering,
            commands::delete_clip,
            commands::delete_screenshot,
            commands::reveal_in_explorer,
            commands::capture_start,
            commands::capture_stop,
            commands::capture_save_clip,
            commands::capture_toggle_recording,
            commands::get_capture_status,
            commands::take_screenshot_full,
            commands::start_region_screenshot,
            commands::get_region_freeze,
            commands::show_region_selector,
            commands::commit_region_screenshot,
            commands::cancel_region_screenshot,
            commands::copy_screenshot_to_clipboard,
            commands::get_settings,
            commands::save_settings,
            commands::set_active_profile,
            commands::prune_proxies_now,
            commands::export_hotkeys_file,
            commands::import_hotkeys_file,
            commands::pick_folder,
            commands::list_audio_processes,
            commands::set_live_preview,
            commands::peek_buffer,
            commands::render_tonemap_compare,
            commands::generate_test_pattern_clip,
            commands::get_latest_toast,
            commands::hide_toast_window,
        ])
        .run(tauri::generate_context!())
        .expect("error while running bloop desktop application");
}

fn build_tray_menu(app: &AppHandle, settings: &AppSettings) -> tauri::Result<Menu<tauri::Wry>> {
    let profile_label = format!("Profile: {}", settings.active_profile().name);
    let profile_item = MenuItem::with_id(app, "profile_info", profile_label, false, None::<&str>)?;
    let open_item = MenuItem::with_id(
        app,
        "open_library",
        format!("Open Library ({})", settings.hotkeys.open_library),
        true,
        None::<&str>,
    )?;
    let settings_item = MenuItem::with_id(app, "open_settings", "Settings…", true, None::<&str>)?;
    let toggle_buf_item =
        MenuItem::with_id(app, "toggle_buffer", "Toggle Buffering", true, None::<&str>)?;
    let save_item = MenuItem::with_id(
        app,
        "save_clip",
        format!("Save Clip ({})", settings.hotkeys.save_clip),
        true,
        None::<&str>,
    )?;
    let rec_item = MenuItem::with_id(
        app,
        "toggle_rec",
        format!("Toggle Recording ({})", settings.hotkeys.toggle_recording),
        true,
        None::<&str>,
    )?;
    let shot_full_item = MenuItem::with_id(
        app,
        "screenshot_full",
        format!("Screenshot Full ({})", settings.hotkeys.screenshot_full),
        true,
        None::<&str>,
    )?;
    let shot_region_item = MenuItem::with_id(
        app,
        "screenshot_region",
        format!("Screenshot Region ({})", settings.hotkeys.screenshot_region),
        true,
        None::<&str>,
    )?;
    let sep1 = PredefinedMenuItem::separator(app)?;
    let sep2 = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit bloop", true, None::<&str>)?;

    Menu::with_items(
        app,
        &[
            &profile_item,
            &sep1,
            &open_item,
            &settings_item,
            &toggle_buf_item,
            &save_item,
            &rec_item,
            &shot_full_item,
            &shot_region_item,
            &sep2,
            &quit_item,
        ],
    )
}

pub fn rebuild_tray(app: &AppHandle, settings: &AppSettings) {
    if let Some(tray) = app.tray_by_id("bloop-tray") {
        if let Ok(menu) = build_tray_menu(app, settings) {
            let _ = tray.set_menu(Some(menu));
        }
    }
}

fn build_tray(app: &AppHandle, settings: &AppSettings) -> tauri::Result<()> {
    let menu = build_tray_menu(app, settings)?;

    let icon = tauri::image::Image::from_bytes(include_bytes!("../icons/32x32.png"))?;

    TrayIconBuilder::with_id("bloop-tray")
        .icon(icon)
        .tooltip("bloop — HDR/SDR replay buffer & library")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open_library" => show_main_window(app),
            "open_settings" => {
                show_main_window(app);
                let state = app.state::<Arc<AppState>>();
                state.emit_event("open-settings", ());
            }
            "toggle_buffer" => {
                let state = Arc::clone(&app.state::<Arc<AppState>>());
                std::thread::spawn(move || {
                    let active = {
                        let mut capture = state.capture.lock().expect("capture lock");
                        if capture.is_active() {
                            capture.stop();
                            let status = capture.status();
                            state.emit_event("capture-status", status);
                            true
                        } else {
                            false
                        }
                    };
                    if !active {
                        let _ = state.start_active_profile_capture();
                    }
                });
            }
            "save_clip" => {
                let state = app.state::<Arc<AppState>>();
                let capture = state.capture.lock().expect("capture lock");
                let _ = capture.save_clip();
            }
            "toggle_rec" => {
                let state = app.state::<Arc<AppState>>();
                let capture = state.capture.lock().expect("capture lock");
                let _ = capture.toggle_recording();
            }
            "screenshot_full" => {
                let state = Arc::clone(&app.state::<Arc<AppState>>());
                std::thread::spawn(move || {
                    let display_id = state
                        .settings
                        .lock()
                        .expect("settings lock")
                        .active_profile()
                        .display_id;
                    match state.grab_still_for_display(display_id) {
                        Ok((still, _)) => {
                            if let Err(err) = state.finalize_screenshot(still, None, None) {
                                state.emit_event(
                                    "screenshot-failed",
                                    ScreenshotFailedPayload { error: err },
                                );
                            }
                        }
                        Err(err) => {
                            state.emit_event(
                                "screenshot-failed",
                                ScreenshotFailedPayload { error: err },
                            );
                        }
                    }
                });
            }
            "screenshot_region" => {
                let state = Arc::clone(&app.state::<Arc<AppState>>());
                std::thread::spawn(move || {
                    let display_id = state
                        .settings
                        .lock()
                        .expect("settings lock")
                        .active_profile()
                        .display_id;
                    match state.grab_still_for_display(display_id) {
                        Ok((still, display)) => {
                            if let Err(err) = state.begin_region_screenshot(still, display) {
                                state.emit_event(
                                    "screenshot-failed",
                                    ScreenshotFailedPayload { error: err },
                                );
                            }
                        }
                        Err(err) => {
                            state.emit_event(
                                "screenshot-failed",
                                ScreenshotFailedPayload { error: err },
                            );
                        }
                    }
                });
            }
            "quit" => {
                if let Some(toast_win) = app.get_webview_window("bloop-toast") {
                    let _ = toast_win.close();
                }
                let state = app.state::<Arc<AppState>>();
                {
                    let mut capture = state.capture.lock().expect("capture lock");
                    capture.stop();
                }
                {
                    let mut hk = state.hotkeys.lock().expect("hotkeys lock");
                    hk.stop();
                }
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;

    Ok(())
}

fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}
