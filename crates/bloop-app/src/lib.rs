//! Tauri v2 desktop application shell, system tray, and library/export UI.

mod capture;
mod commands;
mod state;

use std::path::PathBuf;
use std::sync::Arc;

use bloop_platform::list_displays;
use bloop_store::ColorFilter;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, WindowEvent};

use crate::state::{CaptureStartConfigDto, AppState};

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

            build_tray(&handle)?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_app_info,
            commands::list_displays,
            commands::set_library_root,
            commands::pick_library_folder,
            commands::scan_library,
            commands::list_clips,
            commands::probe_clip,
            commands::ensure_proxy,
            commands::compute_discord_fit,
            commands::start_export,
            commands::trim_clip,
            commands::pick_export_path,
            commands::list_jobs,
            commands::set_allow_while_buffering,
            commands::delete_clip,
            commands::reveal_in_explorer,
            commands::capture_start,
            commands::capture_stop,
            commands::capture_save_clip,
            commands::capture_toggle_recording,
            commands::get_capture_status,
        ])
        .run(tauri::generate_context!())
        .expect("error while running bloop desktop application");
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let open_item = MenuItem::with_id(app, "open_library", "Open Library", true, None::<&str>)?;
    let toggle_buf_item =
        MenuItem::with_id(app, "toggle_buffer", "Toggle Buffering", true, None::<&str>)?;
    let save_item = MenuItem::with_id(app, "save_clip", "Save Clip (F13)", true, None::<&str>)?;
    let rec_item =
        MenuItem::with_id(app, "toggle_rec", "Toggle Recording (F14)", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit bloop", true, None::<&str>)?;

    let menu = Menu::with_items(
        app,
        &[
            &open_item,
            &toggle_buf_item,
            &save_item,
            &rec_item,
            &sep,
            &quit_item,
        ],
    )?;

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
                        let display_id = list_displays().first().map_or(0, |d| d.id);
                        let root = state.library_root.lock().expect("root lock").clone();
                        let queue = Arc::clone(&state.queue);
                        let weak_save = Arc::downgrade(&state);
                        let weak_status = Arc::downgrade(&state);
                        let mut capture = state.capture.lock().expect("capture lock");
                        let _ = capture.start(
                            CaptureStartConfigDto {
                                display_id,
                                replay_s: 45,
                                cap_fps: None,
                                audio_system: true,
                                audio_mic: false,
                            },
                            root,
                            queue,
                            move |saved, sdr_white| {
                                if let Some(st) = weak_save.upgrade() {
                                    st.ingest_saved_clip(saved, sdr_white);
                                }
                            },
                            move |status| {
                                if let Some(st) = weak_status.upgrade() {
                                    st.emit_event("capture-status", status);
                                }
                            },
                        );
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
            "quit" => {
                let state = app.state::<Arc<AppState>>();
                {
                    let mut capture = state.capture.lock().expect("capture lock");
                    capture.stop();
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
