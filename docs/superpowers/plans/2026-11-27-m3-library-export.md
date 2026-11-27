# M3: Library Index, HDR→SDR Export, and Desktop UI Plan

**Goal:** Index saved clips in SQLite, generate poster frames and 720p SDR WebView2 proxies off the capture path, export share-ready Discord/YouTube/Custom MP4s with colour-managed HDR→SDR tonemapping and multi-stem audio mixdown, and provide the Tauri v2 desktop window.

**Spec:** `docs/superpowers/specs/2026-11-18-bloop-design.md` (§6.2, §7.7, §7.9, §9 M3).

## Part 1: Library Store, Export Engine, and CLI

- [x] **Task 1: SQLite Library Index (`crates/bloop-store`)**
  - Schema (`clips` table + `idx_clips_created` index) with WAL mode.
  - `LibraryStore` (`open`, `open_in_memory`, `upsert_clip`, `ingest_clip`, `scan_dir`, `list_clips`, `get_clip`, `set_poster`, `set_proxy`, `delete_clip`, `prune_proxies`).
  - Path helpers (`dated_clip_dir`, `poster_path`, `proxy_path`) and `.bloop.json` sidecar ingestion.
  - Verified by `crates/bloop-store/tests/library_store.rs`.

- [x] **Task 2: Colour-Managed Export, Fit Calculator, and Queue (`crates/bloop-export`)**
  - `tonemap.rs`: `TonemapCurve` (`Hable`, `Mobius`, `Reinhard`, `Clip`), `TonemapConfig`, `build_hdr_to_sdr_filter`, `build_sdr_scale_filter`.
  - `fit.rs`: `DiscordPlan`, `UploadCapTable`, `FitEstimate`, `compute_fit` with 3% container overhead margin.
  - `preset.rs`: `AudioMixOptions`, `ExportPreset` (`Discord`, `YouTube`, `Custom`).
  - `runner.rs`: `probe_media`, `extract_poster`, `generate_proxy`, `export_clip` (atomic temp file writes, multi-stem `amix`, `-tag:v hvc1` on HEVC passthrough).
  - `queue.rs`: single-worker `ExportQueue` prioritizing `Export` over `Proxy` and pausing behind an active capture buffer unless `allow_while_buffering` is set.
  - Verified by unit tests in `fit.rs` and `crates/bloop-export/tests/export_pipeline.rs`.

- [x] **Task 3: Wire `bloop-store` and `bloop-export` into `crates/bloop-cli`**
  - Auto-ingest saved clips into `<out>/library.db` and extract posters into `<out>/.cache/posters/` during `--headless` runs.
  - Add `bloop export` and `bloop library` subcommands for CLI inspection and side-by-side tonemap verification.
  - Verified by `bloop-cli` argument parsing unit tests.

### Desktop Verification — M3 Part 1 (user-verified)

- Ran `cargo run -p bloop-cli -- export --in D:\temp\bloop-m2\clip-12001.mkv --preset discord` on the live 2-stem HDR MKV clip.
- Verified mixed multi-track audio (`System` + `Mic`) and HDR→SDR tonemapped visuals ("nella clip risultato si sentono tutte le tracce e si vede bene").

## Part 2: Tauri v2 Desktop App (`crates/bloop-app`)

- [x] **Task 4: Tauri v2 shell, tray, IPC commands, and Library/Export UI**
  - Tauri v2 shell (`crates/bloop-app`), single-instance guard, `WDA_EXCLUDEFROMCAPTURE` window protection, and system tray menu (`Open Library`, `Toggle Buffering`, `Save Clip (F13)`, `Toggle Recording (F14)`, `Quit`).
  - Typed IPC commands for library management (`get_app_info`, `set_library_root`, `pick_library_folder`, `scan_library`, `list_clips`, `probe_clip`, `ensure_proxy`, `delete_clip`, `reveal_in_explorer`), exports (`compute_discord_fit`, `start_export`, `pick_export_path`, `list_jobs`, `set_allow_while_buffering`), and live capture transport (`list_displays`, `capture_start`, `capture_stop`, `capture_save_clip`, `capture_toggle_recording`, `get_capture_status`).
  - Library grid (`All` / `HDR` / `SDR`), inline 720p SDR proxy player, Discord/YouTube/Custom export panel with pre-encode Discord fit cards, HDR→SDR tonemapping controls, per-stem audio mixdown sliders, slide-over job queue drawer, consequence tooltips on hover + focus, and bottom transport bar.
  - Verified by `bloop-store`, `bloop-export`, `bloop-app`, `bloop-hotkeys`, `bloop-core --lib` tests, `cargo clippy --workspace --all-targets`, and `cargo build -p bloop-app`.
