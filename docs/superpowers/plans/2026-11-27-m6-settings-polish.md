# M6: Settings, Profiles, Hotkey UI, TikTok Preset, Tray & Startup Plan

**Goal:** Complete the desktop experience with named capture profiles, a full consequence-explained Settings modal, interactive hotkey recording with conflict detection and JSON export/import, the vertical 9:16 TikTok preset (`CentreCrop` and `BlurredBars`), Auto-Discord on save, per-preset destinations, proxy pruning, disk-floor & battery guards, enhanced system tray menu, Windows startup toggle, and root `README.md`.

**Spec:** `docs/superpowers/specs/2026-11-18-bloop-design.md` (§7.6, §7.9, §7.11, §7.12, §7.13, §9 M6, §10).

- [x] **Task 1: TikTok Vertical Export Preset (`crates/bloop-export`, `crates/bloop-cli`)**
  - `preset.rs`: `TikTokReframe` (`CentreCrop` default, `BlurredBars`) and `ExportPreset::TikTok`.
  - `tonemap.rs`: `build_tiktok_centre_crop_filter` and `build_tiktok_blurred_bars_complex`.
  - `runner.rs`: unified `VideoFilterSpec` composing `-filter_complex` video graphs with 0, 1, or multi-stem audio mixdown.
  - `bloop-cli`: `--preset tiktok --reframe <centre-crop|blurred-bars>`.
  - Verified by unit tests in `tonemap.rs`, `bloop-cli`, and `exports_tiktok_vertical_centre_crop_and_blurred_bars_from_hdr` in `crates/bloop-export/tests/export_pipeline.rs`.

- [x] **Task 2: Hotkey Normalization & Conflict Detection (`crates/bloop-hotkeys`)**
  - `Action::all()`, `Action::id()`, `Bind::normalized()`, `Bind::format_display()`, `BindConflict`, and `detect_conflicts`.
  - Verified by `normalizes_formats_and_detects_conflicts_across_modifier_order` in `crates/bloop-hotkeys/tests/parse.rs`.

- [x] **Task 3: Windows Startup, Battery & Disk Space Helpers (`crates/bloop-platform`)**
  - `system.rs`: `power_source`, `free_disk_bytes`, `format_run_command`, `get_launch_at_login`, `set_launch_at_login`.
  - Verified by unit tests in `system.rs`.

- [x] **Task 4: Settings, Profiles, App-Wide Hotkeys, Auto-Discord & Tray (`crates/bloop-app`)**
  - `settings.rs`: `AppSettings`, `CaptureProfile`, `SETTINGS_HELP`, atomic JSON persistence, hotkey JSON export/import.
  - `hotkeys.rs`: `AppHotkeyManager` owning the single process-wide `HotkeyListener` with live reload and `OpenLibrary` support.
  - `capture.rs`: configurable `keyframe_interval_s`, `bitrate_mbps`, `health_warnings`, `free_space_floor_gib`, and `pause_on_battery` runtime checks.
  - `state.rs` / `commands.rs` / `lib.rs`: Auto-Discord on save, per-preset destinations, proxy pruning, dynamic tray menu (`rebuild_tray`), startup minimize/auto-buffer, and settings/profile IPC commands.

- [x] **Task 5: Settings UI, Hotkey Recorder, TikTok Tab & README (`crates/bloop-app/ui/`, `README.md`)**
  - Topbar profile switcher & Settings modal (5 tabs, profile CRUD, interactive key/mouse recorder, conflict banner, JSON import/export).
  - TikTok preset tab + 400 ms hover/focus consequence tooltips + root `README.md`.
  - Verified by full workspace tests, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo build --workspace`.
