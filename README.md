# bloop

A small, offline-first Windows 10/11 replay buffer, screen recorder, and screenshot tool built in Rust and Tauri v2 with end-to-end HDR colour fidelity. Never miss a blooper during your gaming sessions with your friends.

- **True HDR masters (MKV):** Captures the composited desktop with `Windows.Graphics.Capture` in native FP16 scRGB (HDR) or BGRA8 (SDR), converts on the GPU to 10-bit PQ BT.2020 `P010` or `NV12`, and hardware-encodes via NVENC without process injection.
- **Instant replay saves:** Disk-backed ring buffer with NTFS hardlinks + boundary remuxing (`clips/YYYY-MM-DD/`).
- **Per-source audio stems:** WASAPI system loopback or Windows 11 per-process loopback (`PROCESS_LOOPBACK`, build 20348+, mutually exclusive with system audio) + microphone written as separate Opus stems in the MKV master and rebalanced at export.
- **Colour-managed exports:** Real PQ/BT.2020 → BT.709/sRGB tonemapping (`zscale` + `tonemap`) with **Discord** upload-cap fitting, **YouTube** HDR passthrough, **TikTok** 9:16 vertical (`centre-crop` / `blurred-bars`), **Custom** MP4 presets, side-by-side tonemap comparison, live export/trim/proxy progress & ETA readouts, and a built-in 10-bit PQ HDR test pattern generator.
- **Live preview & read-only buffer peek:** Optional 480×270 GPU preview strip (off by default) with live colour space & capture counters, plus read-only replay buffer peeking without saving.
- **Resilient capture & non-intrusive notifications:** Automatic mid-buffer encoder recovery, audio device-loss silence padding and reconnect, sleep/lock suspend gap handling, stale buffer cleanup on startup, state banners, and `WDA_EXCLUDEFROMCAPTURE` topmost save toasts when minimized or unfocused.
- **Fast & Exact MKV trims:** Unified In/Out window over the 720p SDR preview proxy.
- **HDR/SDR screenshots:** Full-display and frozen drag-a-region capture saving 8-bit sRGB PNG (also placed on the clipboard as `CF_DIB` + `PNG`) plus 16-bit PQ BT.2020 PNG (`cICP` / `cLLI`) on HDR displays.
- **Offline & private:** Zero telemetry, zero accounts, zero network calls.
- **Licence:** `GPL-3.0-or-later` (the `bloop` name and logo are not GPL-licensed; forks are asked to rename).

---

## Screenshots

### Library & Live Capture Bar
![bloop library and live HDR capture bar](docs/images/library.png)

### Clip Inspector, Trim & Colour-Managed Export
![bloop clip inspector with Fast/Exact trim and Discord/YouTube/TikTok export presets](docs/images/inspector-export.png)

### Capture Profiles & Settings
![bloop capture profiles and settings modal](docs/images/settings.png)

---

## Default Global Hotkeys

All bindings use a low-level keyboard hook + `RIDEV_INPUTSINK` raw mouse input (works unfocused and supports `F13`–`F24` and `Mouse3`–`Mouse5`):

| Action | Default Binding |
|---|---|
| Save replay clip | `F13` |
| Start / finish continuous recording | `F14` |
| Full-display screenshot | `F15` |
| Drag-a-region screenshot | `F16` |
| Open library window | `Ctrl+Shift+B` |

Bindings can be edited, recorded interactively, checked for conflicts, and exported/imported as JSON in **Settings → Hotkeys**.

---

## Architecture

- `crates/bloop-core`: Capture→encode→mux pipeline, ring buffer, save boundary, clock/counters, health monitor, audio stem encoders, still contract.
- `crates/bloop-platform`: Win32/WinRT boundary — WGC capture, DXGI colour discovery, HLSL scRGB→PQ and 4:2:0 compute shaders, WASAPI audio, clipboard DIB/PNG, Windows startup (`HKCU\...\Run`), battery & disk space probes.
- `crates/bloop-hotkeys`: Binding parser, canonical normalization, conflict detection, low-level hook + raw mouse listener.
- `crates/bloop-store`: SQLite library index (`library.db`) for clips and screenshots, sidecar ingestion, proxy pruning.
- `crates/bloop-export`: FFmpeg/FFprobe runner, HDR→SDR tonemapping, Discord upload-cap fitter, TikTok vertical filters, MKV Fast/Exact trim, 8-bit/16-bit PNG encoder, single-worker priority queue.
- `crates/bloop-app`: Tauri v2 desktop app, system tray, settings & profile persistence (`%APPDATA%\bloop\settings.json`), region-selector overlay, library/export/settings UI.
- `crates/bloop-cli`: Headless `bloop` CLI (`--headless`, `export`, `trim`, `screenshot`, `library`).

---

## Building & Running

See [`docs/dev-environment.md`](docs/dev-environment.md) for FFmpeg and toolchain setup.

```powershell
# Run the desktop app
cargo run -p bloop-app

# Run headless capture
cargo run -p bloop-cli -- --headless --audio-system

# Export presets (discord | youtube | tiktok | proxy)
cargo run -p bloop-cli -- export --in clip.mkv --preset tiktok --reframe blurred-bars

# Trim MKV master (fast | exact)
cargo run -p bloop-cli -- trim --in clip.mkv --start 2.0 --end 12.5 --mode fast

# Take a screenshot
cargo run -p bloop-cli -- screenshot --display 0

# Run tests and lint
cargo test -p bloop-core -p bloop-platform --lib
cargo test -p bloop-store -p bloop-export -p bloop-hotkeys -p bloop-app
cargo clippy --workspace --all-targets -- -D warnings
```

---

## Settings Reference

These descriptions match the in-app tooltips and captions (`crates/bloop-app/src/settings.rs`):

- **Replay length (`replay_length_s`):** One setting controls buffer capacity and clip length (`15s`–`10m`); saves complete in under ~1s up to `2m` and remain bounded by boundary segment remuxing beyond that.
- **Keyframe interval (`keyframe_interval_s`):** Shorter keyframe interval: Fast trims land closer to where you click, files get slightly larger.
- **Bitrate ceiling (`bitrate_mbps`):** Higher bitrate ceiling preserves fast-motion detail and consumes proportionally more ring-buffer disk space.
- **HDR → SDR tonemap (`default_tonemap_curve`):** `Hable` preserves highlight roll-off without washing out midtones on Discord and TikTok exports.
- **Discord preset:** `Discord · up to 1080p · SDR BT.709 · sized strictly within your upload limit.`
- **YouTube preset:** `YouTube · source resolution · preserves HEVC HDR when valid, or exports high-quality SDR.`
- **TikTok preset:** `TikTok · 1080×1920 vertical · SDR BT.709 · centre-crop keeps full resolution; blurred bars preserve edges.`
- **Auto-Discord on save (`auto_discord_on_save`):** Off by default so saving stays instant; turning this on queues an automatic Discord SDR copy after each clip save (skipped with a toast if the clip exceeds the upload cap).
- **Allow export while buffering (`allow_while_buffering`):** Off by default to protect GPU encoder headroom during gameplay; turning this on runs exports concurrently.
- **Free-space floor (`free_space_floor_gib`):** Buffering stops automatically if free disk space drops below this floor so Windows and games stay safe.
- **Launch at Windows login (`launch_at_login`):** Starts `bloop` automatically when you sign in to Windows via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (no admin privileges required).
- **Pause buffering on battery (`pause_on_battery`):** Protects battery life by stopping background capture whenever AC power is disconnected.
- **Recording pre-roll (`record_preroll`):** Off by default so manual recordings begin cleanly where you pressed `Record`; turning this on retains the preceding replay buffer as pre-roll.
- **Audio mixer mode (`audio_mode`):** `Simple` captures System + Mic; `Advanced` captures chosen Windows 11 application processes + Mic instead of system loopback so voice chat is never recorded twice.
- **Live preview (`live_preview`):** Off by default to avoid periodic GPU readback; turn on to display a 480×270 HDR-tonemapped preview thumbnail and live capture counters.
- **Windows capture border (`show_capture_border`):** On by default so you always know capture is active; turn it off to hide the yellow Windows Graphics Capture border (Windows 11 / Windows 10 build 20348+). Takes effect the next time buffering starts; screenshots apply it immediately.
- **Hide window from capture (`hide_from_capture`):** Off by default so the main `bloop` window remains visible in Discord streams and screen shares; turn on to flag the main window with `WDA_EXCLUDEFROMCAPTURE` (also hides it from `bloop` recordings/Live Preview). Takes effect immediately.
- **Clean clip folder (`clean_clip_folder`):** Off by default. Turning this on keeps only flat `.mkv` clips in the Clips folder and stores `library.db`, sidecar metadata, ring buffer segments, cache, default screenshots, and default exports in the Support / Data folder (`data_folder`). Existing files are not moved.
- **Support / Data folder (`data_folder`):** Defaults to `%LOCALAPPDATA%\bloop\data`; overrideable in **Settings → Storage** to move buffer writes and metadata to another drive.
- **Auto-detect active game or app (`detect_active_app`):** On by default. Inspects the topmost window on the captured monitor offline (no hooks, no network) to name files (`<Game> YYYY-MM-DD HH-MM-SS`) and tag clips/screenshots.
- **Organize in per-game subfolders (`game_subfolders`):** Off by default. Replaces the `YYYY-MM-DD` subfolder with the detected game name for new clips, recordings, and screenshots without moving existing files.
- **Game Aliases (`game_aliases`):** Local `exe -> name` overrides stored in `settings.json` and editable in **Settings → Storage** (or directly from the inspector's **Edit Game** form).

---

## Logs & Crash Reports

Because the desktop app runs without a console window in release builds, `bloop-app` writes persistent logs and panic crash reports to `%LOCALAPPDATA%\bloop\logs\`:

- `bloop-app.YYYY-MM-DD.log`: rotated daily, keeping the 7 newest log files.
- `crash-<unix_secs>.txt`: written automatically on panic with thread, source location, message, and backtrace, keeping the 10 newest crash files.
- **System tray shortcut:** Right-click the tray icon and choose **Open Logs Folder** to open the log directory in Explorer.
- **Verbosity:** Override the default `info` level via the `BLOOP_LOG` environment variable (for example `BLOOP_LOG=debug` or `BLOOP_LOG=bloop_app=trace,info`).
- **CLI:** `bloop-cli` logs errors directly to `stderr`.
