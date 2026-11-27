# M7: Spec Audit & Hardening Implementation Plan

**Goal:** Close every remaining gap between the M0–M6 codebase and `docs/superpowers/specs/2026-11-18-bloop-design.md` across capture resiliency, audio mixer modes, live preview & buffer peek, tonemap comparison, and non-focus-stealing topmost notifications.

## Tasks Implemented

1. **`bloop-core` (`encode.rs`, `pipeline.rs`, `tests/pipeline_rebuild.rs`)**
   - Added `EncoderPreference` (`Auto`, `Hevc`, `Av1`, `H264`) and `probe_encoder_with_preference`, preserving the HDR 10-bit invariant across all preferences.
   - Added `PipelineConfig::record_preroll` so manual recordings optionally keep the preceding replay buffer (`§7.3`).
   - Added automatic mid-buffer encoder recovery (`TickOutcome::Recovered`, `MAX_ENCODER_RECOVERY_ATTEMPTS = 3`), surfacing `PipelineNotice::EncoderRestarted` and `PipelineNotice::Suspended` (`§7.13`).
   - Added `Pipeline::snapshot_buffer_readonly` for non-mutating ring buffer peeking (`§7.7`), `Pipeline::active_color`, `FrameSource::preview_frame`, and stale `seg-*.mkv` cleanup at startup.

2. **`bloop-platform` (`Cargo.toml`, `system.rs`, `convert.rs`, `source.rs`, `lib.rs`)**
   - Enabled `Win32_System_Diagnostics_ToolHelp` and implemented `list_running_processes()` returning `RunningProcessInfo` sorted by name.
   - Added lazy GPU `480×270` `Preview` compute shader in `Converter::sample_preview` (with ST.2084 → BT.709 Reinhard + gamma tonemapping when `hdr != 0`) wired through `CaptureSource::preview_frame`.

3. **`bloop-export` (`runner.rs`, `lib.rs`, `tests/export_pipeline.rs`)**
   - Added `extract_comparison_frame` for 720p single-frame side-by-side curve comparison and `generate_hdr_test_pattern` producing a 10-bit PQ BT.2020 SMPTE HDR test MKV.

4. **`bloop-app` (`capabilities/default.json`, `settings.rs`, `capture.rs`, `state.rs`, `commands.rs`, `lib.rs`, `ui/*`)**
   - Wired `CodecPreference`, `AudioMixerMode::Advanced` (`PROCESS_LOOPBACK` per-app stems), `record_preroll`, `live_preview`, buffer peek (`peek_buffer`), live pipeline/audio notices, state banner, and side-by-side tonemap comparison modal.
   - Added `toast.html` / `toast.css` / `toast.js` topmost `WDA_EXCLUDEFROMCAPTURE` notification window triggered when main window is hidden or unfocused.
   - Fixed `Mouse3` capture in the hotkey recorder and honored per-preset `dont_ask` export destination flags.
