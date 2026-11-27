# M5: Full-Display & Drag-a-Region HDR/SDR Screenshots Plan

**Goal:** Support full-display and drag-a-region screenshots from the running WGC session (with one-shot WGC fallback when idle), producing a colour-managed 8-bit sRGB PNG (copied to the Windows clipboard) plus a 16-bit PQ BT.2020 HDR master PNG on HDR displays, a topmost frozen-frame region selector overlay with live pixel-count readout, SQLite indexing, CLI support, global hotkeys (`F15` full, `F16` region), and library UI integration.

**Spec:** `docs/superpowers/specs/2026-11-18-bloop-design.md` (§6.4, §7.10, §7.11, §7.12, §9 M5).

- [x] **Task 1: Core Still Types & `FrameSource::capture_still` (`crates/bloop-core`)**
  - `screenshot.rs`: `StillPixelFormat` (`Bgra8Srgb`, `Rgba16FloatScrgb`), `CropRect` validation/clamping, `CapturedStill`, and `StillError`.
  - `pipeline.rs`: `FrameSource::capture_still` and `Pipeline::capture_still`.
  - Verified by unit tests in `crates/bloop-core/src/screenshot.rs`.

- [x] **Task 2: GPU Still Readback, Display Bounds, One-Shot WGC & Windows Clipboard (`crates/bloop-platform`)**
  - `display.rs`: `left`/`top` virtual-desktop coordinates on `DisplayInfo`.
  - `screenshot.rs`: `readback_still` (`CopySubresourceRegion` bounded to `ContentSize`) and `capture_one_shot_still`.
  - `source.rs`: `CaptureSource` implements `capture_still` from the held WGC frame without interrupting capture.
  - `clipboard.rs`: `build_dib_v3_from_rgba` (bottom-up 32-bit `CF_DIB`) and `copy_image_to_clipboard` (`CF_DIB` + `"PNG"`).
  - Verified by unit tests in `bloop-platform`.

- [x] **Task 3: HDR/SDR PNG Encoding & Tonemapping (`crates/bloop-export`)**
  - `screenshot.rs`: `f16_to_f32`, `scrgb_to_hdr_pq_rgb16`, `scrgb_to_srgb8`, `render_sdr_image` (`sRGB` chunk), `encode_hdr_pq_png` (16-bit big-endian PQ BT.2020 with `cICP` `[9, 16, 0, 1]` and `cLLI`), `save_screenshot` (atomic writes + `.bloop.json` sidecar), and `write_preview_png`.
  - Verified by unit tests in `screenshot.rs` and `saved_sdr_and_hdr_pngs_decode_cleanly_in_ffmpeg` in `crates/bloop-export/tests/export_pipeline.rs`.

- [x] **Task 4: SQLite Screenshot Index & Scanner (`crates/bloop-store`)**
  - `screenshots` table, `dated_screenshot_dir`, `upsert_screenshot`, `ingest_screenshot`, `list_screenshots`, `get_screenshot`, `delete_screenshot`, and `scan_dir` support (ignoring `.hdr.png` masters and temp files).
  - Verified by `upserts_scans_filters_and_deletes_screenshots` in `crates/bloop-store/tests/library_store.rs`.

- [x] **Task 5: CLI Support (`crates/bloop-cli`)**
  - `bloop screenshot [--display <id>] [--out <dir>] [--region <x,y,w,h>] [--no-clipboard] [--sdr-white <nits>]`.
  - `F15` (`Action::ScreenshotFull`) wired into `bloop --headless`.
  - Verified by `bloop-cli` argument parsing unit tests.

- [x] **Task 6: Tauri Backend, Tray, Hotkeys & Region Overlay (`crates/bloop-app`)**
  - Backend: `CaptureController::capture_still`, `F15`/`F16` hotkeys, tray screenshot items, `"region-selector"` topmost `WDA_EXCLUDEFROMCAPTURE` WebView2 window positioned in physical display coordinates, and IPC commands (`list_screenshots`, `take_screenshot_full`, `start_region_screenshot`, `get_region_freeze`, `commit_region_screenshot`, `cancel_region_screenshot`, `copy_screenshot_to_clipboard`, `delete_screenshot`).
  - Frontend: `region.html`/`region.js`/`region.css` frozen dimmed drag-a-region overlay with live physical-pixel readout; Clips/Screenshots view switcher, screenshot cards/inspector, clipboard copy, HDR master reveal, and bottom transport screenshot buttons.
  - Verified by `bloop-core --lib`, `bloop-platform --lib`, `bloop-store`, `bloop-export`, `bloop-hotkeys`, `bloop-cli --bin bloop`, `bloop-app` tests, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo build --workspace`.
