# bloop — Design

Date: 2026-11-18
Status: draft, revised after builder review
License: GPL-3.0-or-later (see §6.8)
Platform: Windows 10 2004+ / Windows 11 (Linux is a future, non-blocking goal)

## 1. Intent

`bloop` is a small, always-running Windows app that saves the last N seconds of
what you are playing, plus screenshots, without the weight of a full streaming
studio. It exists because OBS can do all of this and does, but it is a
compositor and a streaming suite being used as a hotkey.

The defining requirement is colour fidelity: captures must look the way the
game looked on screen, on an HDR display, without the washed-out or
over-saturated results common in screen capture tools. Discord is the primary
destination, so the app must produce a share-ready SDR copy without the user
understanding any of the following paragraph.

**Who it is for:** the author, first — someone who wants to grab a funny moment
mid-match and paste it into a Discord chat — and, if it turns out well, other
people on GitHub.

## 2. Goals

- Instant "save the last N seconds" from a global hotkey, with no focus steal
  and no dropped frames.
- Continuous full-quality recording, startable and stoppable by hotkey.
- Screen capture that is colour-accurate on HDR displays; no over- or
  under-saturation.
- Screenshots, including a drag-a-region capture in the style of Snipping Tool.
- A library window to browse, trim, and export clips.
- Export presets that produce correct files for Discord, YouTube, and TikTok.
- Per-source audio levels at capture, mixed down to one track at export.
- Settings that explain themselves: every control states its consequence on
  hover or focus, and the ones that affect your files say so inline.
- Small binary, low idle footprint, no plugin system, no scene graph.

## 3. Non-goals

- Streaming (RTMP/SRT/WHIP). Not a streaming tool.
- Scenes, sources, filters, transitions, overlays for viewers.
- Plugin/extension API.
- A video editor. Trimming is in/out points only; no effects, no timeline.
- Browser sources, virtual camera.
- macOS.
- Linux *for v1*. The architecture keeps the platform boundary honest so a
  Linux backend can be added later; nothing ships for Linux in v1.

## 4. Anti-goals

Things that would make this a failure even if it technically works:

- Missing the moment: a dropped frame, a stalled buffer, a hotkey that does not
  fire. Reliability beats features.
- Growing into OBS: once scenes or a plugin API appear, the reason for the
  project is gone.
- Any in-game overlay built by injecting into the game process.
- Silent colour error: a clip that "works" but looks wrong.
- Telemetry, accounts, network calls. The app is offline.

## 5. Constraints

- **Windows-first.** HDR capture is a documented, supported path on Windows and
  is not yet reliable on Linux; the HDR promise is therefore a Windows promise.
- **Windows 10 2004+ is the floor, with one documented split.** Display
  capture, HDR, and simple audio need 2004+. Per-process audio capture — the
  voice-chat stem — is a `PROCESS_LOOPBACK` capability of build 20348+ (the
  Windows 11 era), so advanced audio is Windows 11 only.
- **Rust.** All first-party code. FFmpeg, the hardware encoder SDKs, and the
  D3D11/Windows APIs are C/C++ libraries called through FFI; they are not
  reimplemented.
- **GPL-3.0-or-later**, with a name/logo policy separate from the code
  licence. This settles the FFmpeg build: the standard GPL shared build
  (`--enable-gpl --enable-version3`, x264/x265 and libplacebo included) links
  as-is. GPL-2.0 was the original intent, but every prebuilt GPL FFmpeg
  distribution in wide use enables version3, and hand-building one to avoid it
  is not a reasonable cost for a single developer.
- **No process injection.** Capturing a game's swapchain by hooking is out.
- **Hardware video encoding** for HDR masters (NVENC, AMF, QuickSync, and AV1
  where available). x264 is permitted as an 8-bit SDR fallback only, because
  GPL-2.0 makes it legal and it covers old GPUs; it cannot produce HDR.
- Single instance, tray-resident, offline.

## 6. Approaches considered

### 6.1 Screen capture

| Option | Verdict |
|---|---|
| `Windows.Graphics.Capture` (WGC) | **Chosen.** Documented, handles HDR surfaces, gives the composited desktop exactly as drawn, no injection. Limitation: Windows 10 2004+. |
| DXGI Desktop Duplication | Rejected. HDR handling is more manual, one output at a time, fragile around mode changes and fullscreen transitions. |
| Game-capture hooking (OBS-style) | Rejected outright. Injection, anti-cheat conflicts, and the largest single source of complexity in OBS. |

WGC hands back a `Direct3D11CaptureFramePool` frame as a GPU texture. On an HDR
display the surface is FP16 in the display's colour space; on SDR it is BGRA8.
Colour space and peak luminance are read from the output's `DXGI_OUTPUT_DESC1`
(`ColorSpace`, `MaxLuminance`, `MaxFullFrameLuminance`). No CPU readback on the
capture path.

### 6.2 GUI toolkit

| Option | Verdict |
|---|---|
| **Tauri v2** (Rust backend, system WebView2) | **Chosen.** Best-looking result for the effort and trivial UI for lists and scrubbing. Cost: WebView2 dependency, an IPC boundary, and it **cannot decode the masters** — see §7.7 for the proxy strategy that follows from this. |
| egui / Iced / Slint | Rejected. Pure-Rust and small, but "good looking" and video-heavy lists fight the immediate-mode model. |
| Qt (C++) | Rejected. Forces C++ and LGPL bookkeeping; buys nothing here. |

### 6.3 Language

**All Rust, with a narrow escape hatch.** The genuinely dangerous code is the
capture→encode→mux handoff; ownership and borrowing make that class of bug
rare. FFmpeg and the encoder SDKs are C regardless of choice, so "Rust vs a
Rust/C++ hybrid" was really "how much of *our* code is Rust" — the answer is
all of it, behind one trait boundary per stage, so the hot loop can be moved to
C++ later without disturbing anything above it.

### 6.4 Overlay

| Option | Verdict |
|---|---|
| **Topmost windows** (`HWND_TOPMOST`), excluded from capture | **Chosen.** A toast on save. No injection, no anti-cheat surface. Does not work over exclusive fullscreen; documented, and borderless is the normal mode for HDR. |
| Injection overlay | Rejected. |
| Persistent floating pill | Deferred, not v1. Same safe mechanism if it returns. |

### 6.5 Storage and buffer

| Option | Verdict |
|---|---|
| **Disk-backed ring buffer** (memory-mapped fixed-size segments) | **Chosen.** Buffer length is not capped by RAM; 10 minutes of 1440p HDR at ~40 Mbps is ~3 GB on disk. |
| RAM buffer | Rejected. Caps length badly; a 10-minute buffer would need several GB resident. |

### 6.6 Audio

| Option | Verdict |
|---|---|
| **Per-source stems in the master, mixed to one track at export** | **Chosen.** Audio is under a percent of the bitrate, so stems are nearly free; the expense is mixing/exporting, which happens off the hot path. Preserves the ability to rebalance a clip after the fact. |
| One mixed track at capture | Rejected. Irreversible — the usual reason clips with bad mic balance are unusable. |
| Stems preserved in exports by default | Rejected as default. Most destinations want one track; kept as a setting. |
| Per-app stems *in addition to* system loopback | Rejected. See below. |

System loopback already contains every app, so capturing Discord twice and
summing both would double voice chat, and no mixer can subtract what it cannot
identify. The two modes are therefore **mutually exclusive**, not cumulative:

- **Simple** (Windows 10 2004+): `system` + `mic`. Two stems. Covers most users.
- **Advanced** (Windows 11, build 20348+): a chosen set of applications, each
  with its own stem, plus `mic`. These *replace* system loopback as the
  authoritative mix.

The mode is a setting. Switching it changes the stem layout of new clips only.

### 6.7 Trimming

| Option | Verdict |
|---|---|
| **Keyframe-snapped stream copy** | **Chosen as default.** Millisecond-fast, no quality loss. With a 1 s keyframe interval the cut is accurate enough for "drop the boring first three seconds". |
| Frame-accurate re-encode | Available as a slower option for the frame that matters. |
| Editor with a timeline | Out of scope (see §3). |

### 6.8 Licence

GPL-3.0-or-later. MIT/Apache would have required an LGPL-only FFmpeg build (no
x264, dynamic linking), which is more compliance work than the author wants, in
exchange for adoption by parties the project does not need. GPL keeps the work
open, matches the ecosystem, and lets one self-contained binary ship.

Version 3 rather than 2 because the prebuilt GPL FFmpeg distributions in wide
use — BtbN and Gyan alike — enable version3 components. Linking one into a
GPL-2.0-only project would be inconsistent, and building FFmpeg from source to
avoid it is a poor trade for a solo project. The practical difference for users
is nil; copyleft is copyleft. The name and logo are explicitly *not*
GPL-licensed; forks are asked to rename.

## 7. Architecture

Six crates in one workspace. The rule: the platform crate is the only place
that knows about Win32/WinRT, and the core pipeline is the only place that
knows about buffers, encoder pacing, and drift.

```
bloop-app      Tauri UI + IPC commands; owns windows, tray, settings UI
bloop-core     capture→encode→mux pipeline, ring buffer, state machine
bloop-platform Win32/WinRT: WGC, D3D11, WASAPI, hotkeys, display info
bloop-store    library index (SQLite), filenames, folder watching
bloop-export   tonemap + preset encodes, background queue
bloop-hotkeys  global hotkey registration + raw input
```

### 7.1 Capture

One WGC session on one selected display, capturing the **whole composited
desktop**. That is deliberate: it is the thing that satisfies "exactly what I
saw", costs no extra engineering, and cannot break per game.

The consequences are accepted and made visible rather than hidden:

- Alt-tabs, notifications, and other windows appear in the clip. Accepted
  deliberately: the author does not mind, and it is the price of "what I saw".
- **True exclusive fullscreen is the one case that can fail, and no
  non-injecting app can fix it.** A game in exclusive mode bypasses the desktop
  compositor, so WGC — like Desktop Duplication — can receive black or frozen
  frames. The only known remedy is the swapchain hook OBS uses, which §5 rules
  out. In practice Windows 10/11 fullscreen optimisations make most games'
  "fullscreen" a composited borderless window, so this is rare rather than
  normal. The app detects the state, warns in the UI and on the first save of
  that session, and points at borderless — it never silently saves a black clip.
- Multi-monitor: the selected display is recorded; a game on another display is
  not followed. The display is a setting.
- Colour fidelity is orthogonal to all of the above. The framebuffer is taken
  in the display's native format and colour space and converted only at export;
  scope never affects colour.

**Capture health is a feature, not a diagnostic.** The dangerous failure is the
silent one: a black or frozen surface that still produces a well-formed file.
Every ~500 ms the pipeline downscales the newest frame on the GPU to 64×36 and
reads back those 9 KB — negligible, and never on the encode path. Two states
raise a warning: a frame that is entirely black while a game window is
foreground, and a frame byte-identical to the previous sample for more than 15 s.
The warning is ambient and never stops the buffer — a static menu or a paused
game is a legitimate reason for identical frames, so it reports rather than
intervenes. This also catches DRM-protected surfaces and captures that have
stalled without erroring, which are otherwise indistinguishable from success.

Frames never touch system memory. `bloop`'s own windows are flagged
`WDA_EXCLUDEFROMCAPTURE`, so the toast and the library never appear inside a
clip.

**Settled:** v1 is display capture only. Window capture and follow-the-game
capture are rejected — they are a second capture path with per-game failure
modes, and they are not needed to get the colours right.

### 7.2 Encode and pacing

Hardware encoder selected at startup by probing capability, in preference
order: HEVC Main10 (HDR) → AV1 10-bit → SDR-only H.264.

The master is **variable frame rate**, carrying WGC's real presentation
timestamps. The "frame rate" setting is a **cap**, not a retiming target: frames
above it are dropped deliberately, never duplicated. This keeps the recording
faithful to what was on screen and avoids inventing frames.

This definition matters because it makes "no dropped frames" measurable, which
is the anti-goal in §4:

- **Captured** — frames WGC delivered.
- **Delivered** — frames handed to the encoder.
- **Dropped** — captured minus delivered. A deliberate cap drop and a stall are
  counted separately, and a stall is a bug.

Colour metadata (primaries, transfer, matrix, range, mastering display, content
light level) is carried into the stream and asserted again at mux time; a
mismatch is a hard error, not a warning.

There is **no user-facing HDR toggle**. The master is whatever the display is,
because anything else contradicts the premise. A tonemap-at-capture path exists
only as a capability fallback, for GPUs with no 10-bit encoder: in that case the
frame is tonemapped on the GPU into an 8-bit encoder and the clip is marked SDR
in the library, so the user can see why.

### 7.3 Ring buffer, and what "record" means

Fixed-size segments written sequentially to `buffer/` as they are encoded. A
segment index in memory maps timestamp → file offset. Trim-to-keyframe on save
reads the index and copies only the needed byte ranges; nothing is re-encoded
and nothing is written twice.

**Recording is the same pipeline with a retention flag.** There is one encoder
and one session lifecycle. "Start recording" marks segments permanent from that
point; "stop" clears the flag. A setting controls whether a recording begins
with the preceding buffer as pre-roll (default: off, so the file starts where
the user pressed the key).

Segments are disposable; the moment a clip is saved, the copy is independent of
the buffer.

### 7.4 Muxing

Masters are **MKV**: no end-of-file index to lose, so a crash leaves a playable
file, and it carries HDR metadata and multiple audio tracks without ceremony.
Exports are MP4 (H.264/HEVC/AV1 + AAC) for destination compatibility.

### 7.5 Audio

Sources per §6.6. Each source is captured on the WASAPI clock and written as
its own track. The mixer sets per-source gain live and re-applies it at export,
so a clip can be rebalanced after the fact.

Drift between capture clocks and the video clock is corrected by resampling to
the video timeline. This is the most common "my audio drifts" bug and is tested
explicitly with long recordings.

**Device loss** (headset unplugged, the most common real-world audio failure):
buffering continues, the affected stem goes silent for the gap, and a toast
reports it. It never stops the clip.

### 7.6 Save flow

1. Hotkey fires → the state machine locks the buffer.
2. The last `replay_length` seconds are cut to keyframes at both ends.
3. Interior segments are **hardlinked, not copied** — instantaneous on NTFS
   regardless of size — so only the two boundary segments are remuxed into the
   new clip.
4. Write the clip into `clips/YYYY-MM-DD/` and index it in SQLite.
5. Toast appears (excluded from capture). Never steal focus.
6. Queue the proxy for the library (§7.7) — off the critical path.
7. If a Discord preset is marked "auto", queue the SDR copy; otherwise stop.

**One number, not two.** `replay_length` is how many seconds a save takes and
also the buffer's capacity; there is no separate clip length. Set two minutes
and you buffer two minutes, and a save hands you two minutes.

That makes the linking step load-bearing. A straight copy of a 10-minute buffer
is ~3 GB — several seconds even on NVMe — which would blow the latency goal.
With hardlinks the work is a remux of two boundary segments and is nearly flat
in length.

Latency target: **under one second for replay lengths up to two minutes**, and
bounded by the boundary remux beyond that — a few seconds at the 10-minute
maximum, which is the honest cost of the setting the user chose. The UI shows
the expected save time next to the slider rather than pretending it is constant.

### 7.7 Library, preview, and proxy

WebView2 cannot decode HEVC-in-MKV, and even where it plays video it composites
in SDR. So the library never plays a master directly:

- On save, one poster frame is extracted (fast, from the first keyframe).
- A **720p SDR proxy** is generated asynchronously afterwards, in the export
  queue, at low priority.
- The library plays the proxy; trimming scrubs the proxy and applies the cut to
  the master by timestamp. The master is never modified.
- While no proxy exists yet, the clip shows its poster and a "preparing" state.
  It can still be exported and shared; only in-app preview waits.
- Proxies are disposable and can be pruned (default: keep, delete after N days
  as a setting).

This is a deliberate, bounded version of the proxy problem: no second decoder on
the capture path, no colour error in the UI, and the master keeps its full
fidelity.

### Live preview and peek

The main window shows a live thumbnail of what is about to be recorded: one
frame every ~250 ms, downscaled on the GPU to 480×270, with the capture's colour
metadata beside it — `HDR · PQ · BT.2020 · 1000 nits`, or `SDR · sRGB` — plus the
capture/deliver/drop counters and the active encoder. It answers "is it
recording, and is it recording the right thing?" before the moment matters
instead of after.

The same panel offers a **peek**: play the last `replay_length` seconds straight
from the buffer, without saving. A wrong setting is then discovered before ten
clips are wasted rather than after. Peeking reads the buffer and never mutates
it.

Preview is off by default — it costs a downscale and a readback every 250 ms and
there is no reason to pay for it when nobody is looking. Because `bloop`'s
windows are excluded from capture, the obvious bug here cannot happen: a preview
window capturing itself, and recursing.

### 7.8 Trim

In/out handles over the proxy. Default output is a stream copy at the nearest
keyframe. Two explicit choices — "Fast (keyframe)" and "Exact (re-encode)" —
rather than a hidden toggle, so the user knows which they got. Trimming a master
produces a new master; the original is never modified.

### 7.9 Export

One job queue, one worker at a time, progress in the UI. Every preset is a
named bundle of resolution, codec, bitrate, colour handling, container, and
destination.

HDR → SDR conversion is a real colour-managed pass, not a scale: PQ/BT.2020 →
BT.709/sRGB using the session's peak luminance, with transfer function and
primaries converted explicitly (zscale, or `libplacebo`). This is the one place
where "looks right on Discord" is decided.

**Capture and export contend for the same hardware encoder.** Consumer NVENC
has historically limited concurrent sessions, and AMF/QSV behave differently
under load; a 10-bit HDR export alongside a 10-bit capture is the worst case.
Policy: exports **queue behind an active buffer** by default, so gaming is never
disturbed. A setting allows "export while buffering", which either opens a
second session where the driver permits it or falls back to a CPU encode, with
the slowdown stated in the UI rather than discovered.

| Preset | Resolution | Codec | Colour | Container | Notes |
|---|---|---|---|---|---|
| Discord | 1920×1080 | H.264 8-bit | SDR BT.709 (tonemapped) | MP4 | Sized to the configured upload cap; the "share" default. If a clip cannot fit at acceptable quality, the export says so and offers trim-to-fit instead of producing a file that gets rejected |
| YouTube | source | HEVC 10-bit passthrough, or H.264 8-bit SDR | HDR PQ/BT.2020 flagged, or tonemapped | MP4 | Master is usually already valid |
| TikTok | 1080×1920 | H.264 8-bit | SDR BT.709 | MP4 | Vertical; reframe policy is a setting (§10) |
| Custom | user | user | user | user | Format, bitrate, resolution, destination |

Each preset stores its own destination and a "don't ask again" flag. Discord
never asks after the first time.

**Fitting a clip to an upload cap.** Discord's limit belongs to the account, not
the codec, so the Discord preset takes a plan — Free, Nitro Basic, Nitro, or a
custom cap — from settings. The caps live in a small data table, versioned and
overridable, because they change more often than the app ships.

Given a cap, the export computes the fit *before* encoding anything and shows
three numbers side by side: how much fits at the clip's native quality, how much
fits if resolution drops one step, and how much fits at the quality floor. The
container-overhead margin is applied up front instead of being discovered as a
rejected upload.

If the whole clip does not fit, the same in/out control used for trimming
becomes a **segment chooser** — pick the window that matters, with the fitting
duration shown live against the cap. Nothing is silently shortened and nothing
is silently degraded; the user chooses which of the two happens.

This is one component, not two: trimming asks "which part do you want", export
asks "which part fits". Both are in/out over the proxy.

### 7.10 Screenshots

Full display or drag-a-region. The region selector is a topmost window showing
a dimmed, frozen frame with a live pixel-count readout; it captures from the
already-running capture session, so no second screenshot API is involved and the
colours match the video path exactly.

Output: an 8-bit sRGB PNG for sharing (also placed on the clipboard), plus an
HDR master copy (16-bit PNG or AVIF) when the display is HDR. Same
master-plus-export model as video, same reason.

### 7.11 Hotkeys

Actions: save clip, toggle recording, screenshot (full), screenshot (region),
open library. Bindings are arbitrary key and mouse combinations.

Mechanism: `RegisterHotKey` is not sufficient (no mouse, no reserved keys), so a
low-level keyboard hook plus raw input with `RIDEV_INPUTSINK` so binds arrive
even when unfocused. `F13`–`F24` and mouse buttons 4+ are supported, which is
what gaming keyboards and mice emit. Stream Decks need no special handling —
they present as keyboards. Vendor-only macro keys are best-effort and not
promised.

Conflicts are detected at bind time and shown in the UI. Binds are stored with
the settings and can be exported/imported.

### 7.12 Settings

Profiles, because a user's "1080p SDR, 60 s buffer" and "4K HDR, 2 min buffer"
are different modes, not preferences.

- Capture: display, frame-rate cap, resolution scale, live preview on/off and
  its rate, capture-health warnings.
- Replay: `replay_length` (15 s – 10 min, default 45 s) — capacity and clip
  length in one number (§7.6) — plus keyframe interval and bitrate ceiling.
- Encoder: codec preference, hardware/fallback.
- Storage: clip folder (default `Videos\bloop`), screenshot folder, proxy
  retention, free-space floor.
- Audio: mixer mode (Simple/Advanced), devices, per-source gain, extra-track
  setting.
- Exports: presets, destinations, auto-Discord toggle, Discord plan / upload
  cap, allow-export-while-buffering.
- Hotkeys: the action table.
- Startup: launch at login, start buffering on launch, pause on battery.

### Help text

Every control carries help — buttons, settings, and the ambiguous states. The
rule is that help explains the **consequence**, not the name. "Shorter keyframe
interval: trims land closer to where you click, files get bigger" is worth more
than "Keyframe interval (GOP)".

Two tiers:

- **Tooltip on hover *and* on keyboard focus**, ~400 ms delay, on everything.
  Hover-only help does not exist for someone tabbing through the window, so focus
  must show it too.
- **Permanent one-line caption** under the settings where a tooltip is not
  enough and being wrong wastes a clip: `replay_length` (with its save cost),
  keyframe interval, tonemap, bitrate, and each export preset.

Export presets describe their output, not their parameters — "Discord · 1080p ·
SDR · fits your upload limit" tells you more than "H.264, 8 Mbit/s".

The same strings are the settings reference in the README, so they are written
once and cannot drift.

### 7.13 Failure behaviour

- Encoder dies mid-buffer → restart, keep what was written, surface a state
  banner rather than a dialog.
- Disk full → stop buffering, keep the last complete clip, say so in the toast.
- Display mode or colour-space change → rebuild capture session and encoder; a
  clip in progress finishes first.
- Audio device loss → continue, silent stem, toast (§7.5).
- Screen locked or machine asleep → capture pauses; the buffer restarts on
  wake rather than spanning the gap, and a save that would cross a gap takes
  the newer side.
- Unclean shutdown → MKV leaves the last segment playable; the buffer is
  reinitialised, not "recovered".
- Every clip records its colour metadata; the library shows HDR or SDR so a
  wrong export is visible before it is shared.

## 8. Risks

| Risk | Mitigation |
|---|---|
| HDR metadata lost between capture, encoder, and muxer | Assert at every stage, hard-fail on mismatch, verify against a reference frame |
| Audio/video drift | Resample audio to the video timeline; test with 30-minute recordings |
| GPU texture format varies by driver and display mode | Probe and convert on GPU only; never assume a format |
| Hybrid-graphics laptops (iGPU panel, dGPU encoder) need a cross-adapter share | **Best effort, documented, not a v1 blocker** — the author's machine is a desktop with a discrete GPU. A staging step is designed into the handoff from M0 so it can be made correct later without a rewrite; startup probes and warns |
| WGC unavailable (Windows older than 2004) | Detect and refuse HDR explicitly rather than silently degrading |
| "Looks right" is subjective | Ship a test pattern and a comparison view: captured frame beside the tonemapped export |
| Unsigned binary triggers SmartScreen | Document it; code signing later if it goes public |
| Scope creep toward a compositor | The non-goals list is a design constraint, not a suggestion |

## 9. Build order

Each milestone is independently usable and independently verifiable.

1. **M0 — spike.** WGC → NVENC/AMF → MKV, 30 s file, no buffer, no UI. Verify
   colour against the screen on an HDR display. This is the risk-retiring step;
   if the colour path is wrong, everything after it is re-planned.
2. **M1 — buffer and hotkey.** Ring buffer, hardlink-and-remux save, toast, the
   capture/deliver/drop counters, capture-health detection, and a measured save
   latency at both ends of the `replay_length` range. A save you cannot trust is
   worse than no save, so the health signal ships here, not at polish time.
3. **M2 — audio.** Loopback + mic, stems, drift test. Advanced per-app mode
   after the simple path is correct.
4. **M3 — library and export.** Index, poster frames, proxies, Discord and
   YouTube presets, tonemap verified side by side.
5. **M4 — trim.** Keyframe copy first, exact mode second.
6. **M5 — screenshots.** Full and region.
7. **M6 — settings and polish.** Profiles, hotkey UI, TikTok preset, tray,
   startup.

## 10. Decisions made while writing (open to veto)

- **MKV masters, MP4 exports** — crash safety and multi-track freedom at
  capture; compatibility at delivery.
- **1 s keyframe interval default** — the size cost is small and it makes fast
  trims feel accurate.
- **Display capture, not window capture** — "what I saw" is the requirement.
- **VFR masters with real timestamps**, frame rate as a cap.
- **One `replay_length` setting**, serving as both buffer capacity and clip
  length, as the author asked. Export/copy latency is stated honestly per
  setting rather than promised as constant.
- **Proxies for preview**, generated after the save, never on the critical path.
- **Exports queue behind an active buffer** by default.
- **No HDR toggle**; tonemap-at-capture exists only as a GPU-capability
  fallback.
- **TikTok reframe defaults to centre-crop** with a blurred-bars alternative in
  settings. Centre-crop loses gameplay at the edges; blurred bars look amateur.
- **Discord bitrate sized to the current free-tier upload cap**, read from a
  setting so it can be updated without a release.
- **Auto-Discord export is off by default.** Save stays instant and silent; a
  second hotkey makes the share copy.
- **No account, no network, ever** — including no update check in v1.

## 11. Left to the builder

- Exact crate choices and FFmpeg binding strategy.
- Ring-buffer segment size and on-disk layout.
- Precise tonemap curve and peak-luminance handling for edge-case displays.
- Proxy encoding settings and pruning policy details.
- UI layout beyond the chosen shape: library grid with a bottom action bar
  (save clip / record / screenshot next to buffer status), plus settings pages.
- Installer/packaging, code signing, release process.
