# bloop

A small, offline-first Windows 10/11 replay buffer, screen recorder, and screenshot tool built in Rust and Tauri v2 with end-to-end HDR colour fidelity. Never miss a blooper during your gaming sessions with your friends.

- **True HDR masters (MKV):** Captures the composited desktop or a single window (`Display` / `Window` toggle right on the main transport bar, with zero-overhead `"Waiting for window…"` standby) using `Windows.Graphics.Capture` in native FP16 scRGB (HDR) or BGRA8 (SDR), optionally downscales on the GPU (`100%` / `75%` / `50%`, including the built-in `Light · 75% · 30s` profile), converts to 10-bit PQ BT.2020 `P010` or `NV12`, and hardware-encodes via NVENC, AMD AMF (`hevc_amf`/`av1_amf`/`h264_amf`), or Intel QSV (`hevc_qsv`/`av1_qsv`/`h264_qsv`) with per-vendor **Encoder Load** (`Light`/`Balanced`/`Quality`) and zero process injection.
- **Instant replay saves:** Disk-backed ring buffer with NTFS hardlinks + boundary remuxing (`clips/YYYY-MM-DD/`).
- **Per-source audio stems & live Mic DSP:** WASAPI system loopback, explicit Output/Mic device selection with a live **Settings → Audio** VU meter (zero background overhead when closed), Windows 11 **System · Exclude 1 App** mode with automatic root-process hot-switching, or **Selected Apps** per-process loopback (`PROCESS_LOOPBACK`, build 20348+) + microphone written as separate Opus stems in the MKV master (or optionally merged into one track), per-profile **Mic Control** (`Open Mic` toggle mute / `Push-to-Talk` / `Push-to-Mute`) with an optional global press/release hotkey (`Mouse3`–`Mouse5` or keyboard, empty by default) and clickable live capture-bar pill, zero-dependency pure-Rust Mic DSP (80 Hz Butterworth high-pass filter + hysteresis noise gate with live VU threshold marker and `Open`/`Gated` status), plus toggleable in-memory synthesized sound cues (including mic mute/unmute pips).
- **Colour-managed exports:** GPU-accelerated Vulkan `libplacebo` PQ/BT.2020 → BT.709/sRGB tonemapping (`Hable`, `BT.2390`, `Spline`, `Mobius`, `Reinhard`, `Clip`) + hardware H.264 encoding (`h264_nvenc` / `h264_amf` / `h264_qsv`) with transparent CPU fallback (`zscale` + `tonemap` + `libx264`). Includes **Discord** upload-cap fitting (keeps `libx264` CPU encode for accurate size caps paired with GPU tonemapping), **YouTube** HDR passthrough (both HEVC `hvc1` and AV1 `av01`), **TikTok** 9:16 vertical (`centre-crop` / `blurred-bars`), **Custom** MP4 presets, side-by-side tonemap comparison, live export/trim/proxy progress & ETA readouts with `GPU` / `CPU fallback` job badges, Windows clipboard file copy (`CF_HDROP`) for instant `Ctrl+V` pasting into Discord/Telegram/Explorer (auto-copy on manual Discord exports + **Copy File** button on completed export cards), and a built-in 10-bit PQ HDR test pattern generator.
- **Live preview & read-only buffer peek:** Optional 480×270 GPU preview strip (off by default) with live colour space & capture counters, plus read-only replay buffer peeking without saving.
- **Resilient capture & safe library cleanup:** Automatic mid-buffer encoder recovery, audio device-loss silence padding and reconnect, sleep/lock suspend gap handling, stale buffer cleanup on startup, state banners, `WDA_EXCLUDEFROMCAPTURE` topmost save toasts when minimized or unfocused, and safe automatic deletion to the Windows Recycle Bin (`IFileOperation` + `FOFX_RECYCLEONDELETE`, clearing disposable cache immediately and eliminating zombie items on Rescan).
- **Fast & Exact MKV trims with multi-stem waveform:** Unified In/Out window over the 720p SDR preview proxy with cached color-coded per-stem audio waveforms (`System` cyan, `Mic` emerald, clickable stem chips), click/drag seek, live playhead, and NLE player shortcuts (`Space`, `I`/`O`, `Shift+I`/`O`, `,`/`.`, `J`/`K`/`L`, `[`/`]`).
- **HDR/SDR screenshots:** Full-display and frozen drag-a-region capture saving 8-bit sRGB PNG (also placed on the clipboard as `CF_DIB` + `PNG`) plus 16-bit PQ BT.2020 PNG (`cICP` / `cLLI`) on HDR displays.
- **Clean media folders & optional disk quota auto-prune:** Optional Clean mode keeping only `.mkv` clips in the Clips folder and SDR `.png` files in the Screenshot folder (storing `.bloop.json` sidecars and 16-bit `.hdr.png` masters inside the Data folder with automatic cross-drive migration), plus an optional clip folder disk quota (off by default) that moves oldest non-favorite clips to the Windows Recycle Bin on save and startup while always protecting Favorites ★ and screenshots, with a live usage bar and **Prune Now** preview in **Settings → Storage**.
- **Per-user installer & portable zip:** Ships as both a no-UAC per-user Windows NSIS installer (`-setup.exe`, `%LOCALAPPDATA%\bloop`) and a portable `.zip`, each bundling FFmpeg 8.1 shared libraries + `ffmpeg.exe`/`ffprobe.exe` and a `.sha256` checksum.
- **Offline & private:** Zero telemetry, zero accounts, zero network calls by default; includes an optional opt-in GitHub Releases update check (`Settings → Startup`, off by default) using native Windows WinHTTP with strict SHA-256 verification before installing.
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
| Mic Mute / Push-to-Talk | Unassigned (optional) |

Bindings can be edited, recorded interactively, checked for conflicts, and exported/imported as JSON in **Settings → Hotkeys**.

---

## Architecture

- `crates/bloop-core`: Capture→encode→mux pipeline, ring buffer, save boundary, clock/counters, health monitor, audio stem encoders, zero-dependency pure-Rust Mic DSP (80 Hz Butterworth high-pass, hysteresis noise gate, click-free mute ramp), still contract.
- `crates/bloop-platform`: Win32/WinRT boundary — WGC capture, DXGI colour discovery, HLSL scRGB→PQ and 4:2:0 compute shaders, WASAPI audio (device enumeration, VU meter, `ExcludeApp` hot-switch), clipboard image (`CF_DIB` / `PNG`) and file (`CF_HDROP`) export, Recycle Bin deletion (`IFileOperation`), in-memory synthesized PCM sound cues, opt-in HTTPS updater (WinHTTP + SHA-256 verification), Windows startup (`HKCU\...\Run`), battery & disk space probes.
- `crates/bloop-hotkeys`: Binding parser, canonical normalization, conflict detection, low-level hook + raw mouse listener with press/release transitions (supporting Push-to-Talk / Push-to-Mute).
- `crates/bloop-store`: SQLite library index (`library.db`) for clips and screenshots, sidecar ingestion, proxy pruning, disk quota usage and favorite-preserving prune selection.
- `crates/bloop-export`: FFmpeg/FFprobe runner, HDR→SDR tonemapping, Discord upload-cap fitter, TikTok vertical filters, MKV Fast/Exact trim, per-stem audio waveform extraction, 8-bit/16-bit PNG encoder, single-worker priority queue.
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
- **Auto-copy Discord exports (`auto_copy_discord_export`):** On by default for manual Discord exports. Automatically places completed manual Discord MP4 exports on the Windows clipboard (`CF_HDROP`) so you can paste directly with `Ctrl+V`. YouTube, TikTok, and Custom exports never overwrite your clipboard automatically.
- **Auto-Discord on save (`auto_discord_on_save`):** Off by default so saving stays instant; turning this on queues an automatic Discord SDR copy after each clip save (skipped with a toast if the clip exceeds the upload cap).
- **Auto-copy background Auto-Discord exports (`auto_copy_auto_discord`):** Off by default so background exports do not overwrite your clipboard mid-game. Nested under **Auto-Discord on save**.
- **Allow export while buffering (`allow_while_buffering`):** Off by default to protect GPU encoder headroom during gameplay; turning this on runs exports concurrently.
- **Free-space floor (`free_space_floor_gib`):** Buffering stops automatically if free disk space drops below this floor so Windows and games stay safe.
- **Launch at Windows login (`launch_at_login`):** Starts `bloop` automatically when you sign in to Windows via `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (no admin privileges required).
- **Pause buffering on battery (`pause_on_battery`):** Protects battery life by stopping background capture whenever AC power is disconnected.
- **Recording pre-roll (`record_preroll`):** Off by default so manual recordings begin cleanly where you pressed `Record`; turning this on retains the preceding replay buffer as pre-roll.
- **Audio mixer mode (`audio_mode`):** `System` captures desktop loopback + Mic; `System · Exclude 1 App (Win11)` captures all system audio except one Windows 11 process tree (auto hot-switching on launch/exit/restart); `Selected Apps (Win11)` captures only chosen application processes + Mic so voice chat is never doubled.
- **Output device (`system_device_id`):** Explicit Windows render endpoint captured in `System` mode (defaults to Default Windows; falls back automatically if unplugged at start). Disabled in `Exclude 1 App` and `Selected Apps` modes because Windows virtual process loopback captures the system mixer.
- **Microphone device (`mic_device_id`):** Explicit Windows capture endpoint recorded when microphone capture is enabled (defaults to Default Windows; falls back automatically if unavailable at start).
- **Excluded application (`excluded_audio_app`):** Executable name (e.g. `spotify.exe`) excluded from System audio via Windows 11 `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` (OS limit: 1 target process tree per session). Uses standard System loopback when not running and hot-switches automatically.
- **Sound cues (`sound_cues_enabled`):** Off by default. Plays subtle in-memory synthesized chimes (no external audio files) asynchronously off the capture and hotkey threads for `Save Clip`, `Recording Start/Stop`, and `Screenshot`. `Save Clip` plays after the replay boundary is frozen (saving a second clip seconds later under System loopback could faintly capture the previous chime).
- **Sound cues volume (`sound_cues_volume`):** Volume multiplier (`0%`–`100%`, default `40%`) applied to synthesized sound cues.
- **Live preview (`live_preview`):** Off by default to avoid periodic GPU readback; turn on to display a 480×270 HDR-tonemapped preview thumbnail and live capture counters.
- **Windows capture border (`show_capture_border`):** On by default so you always know capture is active; turn it off to hide the yellow Windows Graphics Capture border (Windows 11 / Windows 10 build 20348+). Takes effect the next time buffering starts; screenshots apply it immediately.
- **Hide window from capture (`hide_from_capture`):** Off by default so the main `bloop` window remains visible in Discord streams and screen shares; turn on to flag the main window with `WDA_EXCLUDEFROMCAPTURE` (also hides it from `bloop` recordings/Live Preview). Takes effect immediately.
- **Clean clip folder (`clean_clip_folder`):** Off by default. Turning this on keeps only flat `.mkv` clips in the Clips folder and stores `library.db`, sidecar metadata, ring buffer segments, cache, default screenshots, and default exports in the Support / Data folder (`data_folder`). Existing files are not moved.
- **Support / Data folder (`data_folder`):** Defaults to `%LOCALAPPDATA%\bloop\data`; overrideable in **Settings → Storage** to move buffer writes and metadata to another drive.
- **Auto-detect active game or app (`detect_active_app`):** On by default. Inspects the topmost window on the captured monitor offline (no hooks, no network) to name files (`<Game> YYYY-MM-DD HH-MM-SS`) and tag clips/screenshots.
- **Organize in per-game subfolders (`game_subfolders`):** Off by default. Replaces the `YYYY-MM-DD` subfolder with the detected game name for new clips, recordings, and screenshots without moving existing files.
- **Game Aliases (`game_aliases`):** Local `exe -> name` overrides stored in `settings.json` and editable in **Settings → Storage** (or directly from the inspector's **Edit Game** form).
- **Export acceleration (`export_acceleration`):** `Auto (GPU)` uses Vulkan `libplacebo` tonemapping and hardware H.264 encoding (with automatic CPU fallback whenever needed). Discord tight-cap exports always encode on `libx264` for accurate size fitting.
- **Encoder load preset (`encoder_load`):** Tunes NVENC/AMF/QSV speed vs compression efficiency (`Light`, `Balanced`, `Quality`). `Light` reduces GPU encoder headroom on mid-range GPUs.
- **Resolution scale (`resolution_scale`):** Downscales captured frames on the GPU before encoding (`100%`, `75%`, `50%` — DXVA `VideoProcessor` for SDR, linear scRGB shader for HDR) to reduce GPU load and buffer disk usage while keeping HDR colour accuracy intact.
- **Capture target (`capture_target`):** Capture an entire monitor or a single application/game window via Windows Graphics Capture (selectable directly from the main transport bar or in **Settings → Profiles**). Window mode pauses cleanly when minimized and waits in zero-overhead standby until the app reopens.

---

## Logs & Crash Reports

Because the desktop app runs without a console window in release builds, `bloop-app` writes persistent logs and panic crash reports to `%LOCALAPPDATA%\bloop\logs\`:

- `bloop-app.YYYY-MM-DD.log`: rotated daily, keeping the 7 newest log files.
- `crash-<unix_secs>.txt`: written automatically on panic with thread, source location, message, and backtrace, keeping the 10 newest crash files.
- **System tray shortcut:** Right-click the tray icon and choose **Open Logs Folder** to open the log directory in Explorer.
- **Verbosity:** Override the default `info` level via the `BLOOP_LOG` environment variable (for example `BLOOP_LOG=debug` or `BLOOP_LOG=bloop_app=trace,info`).
- **CLI:** `bloop-cli` logs errors directly to `stderr`.
