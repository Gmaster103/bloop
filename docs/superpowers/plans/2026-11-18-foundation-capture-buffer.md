# bloop Foundation (Capture → Buffer → Save) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A headless Windows binary that continuously buffers the last `replay_length` seconds of an HDR display capture, and writes a keyframe-accurate MKV clip to disk on a global hotkey.

**Architecture:** One capture session feeds one hardware encoder through FFmpeg's lavc wrappers; encoded packets are written into fixed-size MKV segment files whose byte ranges are indexed in memory. Saving hardlinks the interior segments, remuxes only the two boundary segments, and finalises one MKV — so save cost is flat in replay length. Colour metadata is validated at capture, at encode, and at mux, and a mismatch is a hard error.

**Tech Stack:** Rust 1.8x, `windows` crate (WinRT `Windows.Graphics.Capture`, D3D11), `ffmpeg-next`/`ffmpeg-sys-next` against a GPL FFmpeg build (BtbN shared build during development), `parking_lot`, `crossbeam-channel`, `thiserror`, `tracing`, `rusqlite` (bundled) from Task 9.

**Spec:** `docs/superpowers/specs/2026-11-18-bloop-design.md`

**Scope of this plan:** M0 and M1 from the spec's build order — the risk-retiring colour path, plus the buffer, save, hotkey, and capture-health signal. No GUI, no audio, no exports, no screenshots. Those are separate plans (see "Follow-on plans" at the end). This plan produces software that is testable on its own: `bloop --headless` buffers and saves clips.

## Global Constraints

- Windows 10 2004+ floor. Display capture, HDR, and simple audio need 2004+; per-process audio is build 20348+ (Windows 11) and is not in this plan.
- All first-party code is Rust. FFmpeg, D3D11, and Windows APIs are called through FFI and are not reimplemented.
- Licence GPL-3.0-or-later (`license = "GPL-3.0-or-later"` in every manifest). FFmpeg must be a GPL shared build with `--enable-gpl --enable-version3` and libplacebo present, and must report `hevc_nvenc`, `h264_nvenc`, and `h264_amf`.
- No process injection, ever. No hooks into other processes.
- Hardware encoding for HDR masters (NVENC, AMF, QuickSync, AV1 where available). x264 is permitted only as an 8-bit SDR fallback and cannot produce HDR.
- A colour-metadata mismatch at any stage is a **hard error**, never a warning.
- `replay_length` is one number: buffer capacity and clip length, 15 s – 10 min, default 45 s.
- The master is variable frame rate with real presentation timestamps. Frame rate is a **cap**; frames are dropped deliberately, never duplicated.
- Masters are MKV. Exports (later plans) are MP4.
- Keyframe interval default 1 s, configurable 1–4 s.
- Default clip folder is `Videos\bloop`.
- The application is offline. No network calls anywhere.
- `bloop`'s own windows are flagged `WDA_EXCLUDEFROMCAPTURE` (relevant from Task 15 onward).

## Review Focus

Failure modes the spec implies but no single task's happy-path tests cover. Each has a test pinned in the task named.

1. **The display's colour space changes mid-session** (HDR toggled, resolution/refresh change, cable swap) — the encoder and muxer must be rebuilt so no clip carries metadata that contradicts its frames. Pinned in Task 8.
2. **A save is requested immediately after buffering starts, when less than `replay_length` of history exists** — the user must get the clip that exists, marked truncated, never an error or an empty file. Pinned in Tasks 4 and 10.
3. **The requested window begins and ends mid-segment** — the head and tail must be remuxed from their keyframes, and the result must not include a partial GOP that decodes to garbage. Pinned in Task 9.
4. **The write fails mid-buffer** (disk full, removable drive removed, permission revoked) — buffering stops cleanly, the last complete clip survives, and the failure is reported rather than silently reducing buffer length. Pinned in Task 5.
5. **The machine sleeps, or the session locks and unlocks** — presentation timestamps jump, and a naive ring would produce a clip spanning the gap or a wildly wrong duration. Pinned in Task 3.

---

## Task 1: Workspace, toolchain, and the FFmpeg reality check

Everything later assumes a known-good toolchain and an FFmpeg that actually has the encoders. This task exists so that discovery happens once, before any code depends on it.

**Files:**
- Create: `Cargo.toml` (workspace)
- Create: `rust-toolchain.toml`
- Create: `.gitignore`
- Create: `crates/bloop-core/Cargo.toml`, `crates/bloop-core/src/lib.rs`
- Create: `docs/dev-environment.md`

**Interfaces:**
- Consumes: nothing.
- Produces: a workspace where `cargo test` runs; the environment facts recorded in `docs/dev-environment.md` (FFmpeg version string, `FFMPEG_DIR`, encoder names confirmed present).

- [ ] **Step 1: Initialise the repository**

```bash
cd /d/dev/bloop && git init && git add . && git commit -m "chore: initial commit"
```

- [ ] **Step 2: Create the workspace and pin the toolchain**

`Cargo.toml` declares a virtual workspace with members `crates/bloop-core`, `crates/bloop-platform`, `crates/bloop-store`, `crates/bloop-cli`, workspace resolver `"2"`, and `[workspace.package] edition = "2021"`, `version = "0.1.0"`, `license = "GPL-3.0-or-later"`.

`rust-toolchain.toml` pins a stable channel with `rustfmt` and `clippy`.

`crates/bloop-core/src/lib.rs` starts as `//! bloop core types and pipeline.` plus nothing else.

- [ ] **Step 3: Write the failing environment test**

`crates/bloop-core/src/lib.rs` gains:

```rust
#[test]
fn ffmpeg_has_required_encoders() {
    let codecs = ffmpeg_next::codec::encoder::find_by_name("hevc_nvenc");
    assert!(codecs.is_some(), "hevc_nvenc missing from libavcodec");
    assert!(ffmpeg_next::codec::encoder::find_by_name("h264_amf").is_some());
}
```

- [ ] **Step 4: Run it and read the failure**

Run: `cargo test -p bloop-core ffmpeg_has_required_encoders -- --nocapture`
Expected: FAIL — either a link error (FFmpeg not wired) or an assertion naming the missing encoder.

- [ ] **Step 5: Wire FFmpeg and record the environment**

Obtain a BtbN `ffmpeg-n7.*-win64-gpl-shared` build, set `FFMPEG_DIR` to the directory holding `include/` and `lib/`, and add `ffmpeg-next` to `bloop-core` (feature flags that link dynamically). Then record in `docs/dev-environment.md`: the `ffmpeg -version` first line, the `--enable-gpl` configuration line, `FFMPEG_DIR`, and the DLLs that must ship beside the binary (`avcodec`, `avformat`, `avutil`, `swscale`, `swresample`).

Re-run Step 4 until it passes. If `hevc_nvenc` is absent, the wrong build was downloaded — fix the build, do not weaken the test.

- [ ] **Step 6: Commit**

```bash
git add -A && git commit -m "chore: rust workspace and ffmpeg toolchain check"
```

---

## Task 2: Colour metadata, validated

The anti-goal is a clip that plays but looks wrong. This task makes "wrong" unrepresentable: a `ColorInfo` that cannot be constructed in an inconsistent state, and a validator that rejects the combinations that cause washed-out or over-saturated output.

**Files:**
- Create: `crates/bloop-core/src/color.rs`
- Modify: `crates/bloop-core/src/lib.rs` (add `pub mod color;`)

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub enum ColorPrimaries { Bt709, Bt2020 }`
  - `pub enum TransferCharacteristic { Srgb, Pq }`
  - `pub enum ColorMatrix { Bt709, Bt2020Nc }`
  - `pub enum ColorRange { Limited, Full }`
  - `pub struct ColorInfo { pub primaries: ColorPrimaries, pub transfer: TransferCharacteristic, pub matrix: ColorMatrix, pub range: ColorRange, pub peak_nits: Option<f32> }`
  - `impl ColorInfo { pub fn sdr_709() -> Self; pub fn hdr_pq_2020(peak_nits: f32) -> Self; pub fn validate(&self) -> Result<(), ColorError>; pub fn is_hdr(&self) -> bool }`
  - `pub enum ColorError { HdrWithoutPeak, PeakOnSdr, MismatchedFamily }`

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn sdr_709_is_valid_and_not_hdr() { /* sdr_709() validates, is_hdr() == false */ }

#[test]
fn hdr_pq_2020_requires_peak_luminance() {
    // hdr_pq_2020(0.0) -> Err(ColorError::HdrWithoutPeak)
    // hdr_pq_2020(1000.0) -> Ok
}

#[test]
fn mixed_families_are_rejected() {
    // PQ transfer with Bt709 primaries -> Err(ColorError::MismatchedFamily)
    // Pq transfer with Bt2020 primaries and Bt709 matrix -> Err
}

#[test]
fn sdr_with_peak_luminance_is_rejected() {
    // Srgb/Bt709/Bt2020Nc combos -> Err(ColorError::PeakOnSdr)
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core color:: -- --nocapture`
Expected: FAIL — `unresolved import` / `ColorInfo not found`.

- [ ] **Step 3: Implement `color.rs`**

`validate` returns `HdrWithoutPeak` when `transfer == Pq` and `peak_nits` is `None` or `<= 0.0`; `PeakOnSdr` when `transfer == Srgb` and `peak_nits` is `Some`; `MismatchedFamily` when `transfer == Pq` and either `primaries != Bt2020` or `matrix != Bt2020Nc`. `is_hdr` is `matches!(self.transfer, TransferCharacteristic::Pq)`.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core color:: -- --nocapture`
Expected: 4 tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): validated colour metadata"
```

---

## Task 3: The frame clock — caps, counters, and the sleep gap

VFR with a cap, and a measurable definition of a dropped frame. This is also where a suspend/resume or lock/unlock is turned into a defined, testable behaviour instead of a corrupt clip.

**Files:**
- Create: `crates/bloop-core/src/clock.rs`
- Modify: `crates/bloop-core/src/lib.rs` (add `pub mod clock;`)

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub struct Counters { pub captured: u64, pub delivered: u64, pub dropped_cap: u64, pub dropped_stall: u64 }`
  - `pub enum Verdict { Deliver, DropForCap, SuspendDetected }`
  - `pub struct FrameClock { /* private */ }`
  - `impl FrameClock { pub fn new(cap_fps: Option<u32>) -> Self; pub fn on_frame(&mut self, pts_ns: i64) -> Verdict; pub fn counters(&self) -> Counters; pub fn reset_session(&mut self) }`
  - `pub const SUSPEND_THRESHOLD_NS: i64` = `5_000_000_000`

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn first_frame_always_delivers() { /* on_frame(0) == Deliver, captured == 1, delivered == 1 */ }

#[test]
fn cap_drops_frames_above_the_rate() {
    // cap 60 fps: frames every 8_333_333 ns all Deliver;
    // two frames 1_000_000 ns apart -> second is DropForCap, dropped_cap == 1
}

#[test]
fn counters_conserve_frames() {
    // after a mixed sequence: captured == delivered + dropped_cap + dropped_stall
}

#[test]
fn a_long_gap_is_a_suspend_not_a_drop() {
    // on_frame at t=0, then t = 6 * 10^9 -> SuspendDetected, dropped_stall == 1
}

#[test]
fn no_cap_delivers_everything() { /* cap None: 1000 frames 1 ms apart, all Deliver */ }
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core clock:: -- --nocapture`
Expected: FAIL — `FrameClock not found`.

- [ ] **Step 3: Implement `clock.rs`**

`on_frame` increments `captured`; if `pts_ns - last_pts > SUSPEND_THRESHOLD_NS` it increments `dropped_stall`, calls `reset_session()` internally, and returns `SuspendDetected`; else if `cap_fps` is set and `pts_ns - last_delivered_pts < 1e9 / cap_fps` it increments `dropped_cap` and returns `DropForCap`; else it increments `delivered` and returns `Deliver`. `reset_session` clears the last-timestamp memory but **not** the counters.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core clock:: -- --nocapture`
Expected: 5 tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): frame clock with cap, counters, suspend detection"
```

---

## Task 4: The ring index — which segments make up a clip

Pure logic, no I/O: given sealed segments and a `replay_length`, decide the head segment, the interior segments, and the tail segment — including the case where history is shorter than the request.

**Files:**
- Create: `crates/bloop-core/src/ring.rs`
- Modify: `crates/bloop-core/src/lib.rs` (add `pub mod ring;`)

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub struct Segment { pub index: u64, pub path: PathBuf, pub start_ns: i64, pub end_ns: i64, pub keyframes_ns: Vec<i64>, pub bytes: u64 }`
  - `pub struct ClipPlan { pub start_ns: i64, pub end_ns: i64, pub head: Segment, pub interior: Vec<Segment>, pub tail: Segment, pub truncated: bool }`
  - `pub struct RingIndex { /* private */ }`
  - `impl RingIndex { pub fn new(replay_ns: i64) -> Self; pub fn push(&mut self, seg: Segment) -> Vec<Segment>; pub fn plan_clip(&self, newest_ns: i64) -> Option<ClipPlan>; pub fn len_ns(&self) -> i64; pub fn segments(&self) -> &[Segment] }`

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn plan_covers_the_requested_window() {
    // 10 segments of 10 s each; replay 45 s; newest 100 s
    // -> start_ns == 55 s, end_ns == 100 s, truncated == false
}

#[test]
fn plan_is_clamped_when_history_is_short() {
    // 2 segments of 10 s; replay 45 s; newest 20 s
    // -> start_ns == 0, truncated == true, head and tail are the real segments
}

#[test]
fn plan_start_snaps_to_a_keyframe_at_or_before_start() {
    // keyframes at 0, 1_000_000_000, 2_000_000_000 in the head segment;
    // requested start 1_500_000_000 -> plan.start_ns == 1_000_000_000
}

#[test]
fn eviction_returns_segments_older_than_replay() {
    // replay 20 s; push segments at 0-10, 10-20, 20-30 s
    // -> push of the third evicts the first
}

#[test]
fn empty_ring_plans_nothing() { /* plan_clip(0) == None */ }

#[test]
fn head_and_tail_may_be_the_same_segment() {
    // one 10 s segment, replay 2 s -> head.index == tail.index, interior empty
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core ring:: -- --nocapture`
Expected: FAIL — `RingIndex not found`.

- [ ] **Step 3: Implement `ring.rs`**

`plan_clip` walks segments newest-last, accumulating until `end_ns - seg.start_ns >= replay_ns`; `start_ns` is the largest keyframe `<= newest_ns - replay_ns`, falling back to the oldest segment's first keyframe with `truncated = true`. `push` evicts from the front while the total span exceeds `replay_ns` **and** at least two segments remain after eviction.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core ring:: -- --nocapture`
Expected: 6 tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): ring index and clip planning"
```

---

## Task 5: MKV segment writer with colour assertions

Writes encoded packets to a segment file and stamps colour metadata. Also owns the disk-failure behaviour: a write error poisons the segment rather than producing a half-file that later looks valid.

**Files:**
- Create: `crates/bloop-core/src/mux.rs`
- Modify: `crates/bloop-core/src/lib.rs` (add `pub mod mux;`)
- Create: `crates/bloop-core/tests/mkv_writer.rs`

**Interfaces:**
- Consumes: `ColorInfo` from Task 2.
- Produces:
  - `pub struct MuxConfig { pub color: ColorInfo }`
  - `pub struct SegmentWriter { /* private */ }`
  - `impl SegmentWriter { pub fn create(path: PathBuf, cfg: MuxConfig) -> Result<Self, MuxError>; pub fn write_packet(&mut self, pkt: &ffmpeg_next::Packet) -> Result<(), MuxError>; pub fn finalize(self) -> Result<u64, MuxError>; pub fn keyframes_ns(&self) -> &[i64] }`
  - `pub enum MuxError { ColourMismatch, Write(io::Error), Ffmpeg(ffmpeg_next::Error) }`

- [ ] **Step 1: Write the failing test**

`crates/bloop-core/tests/mkv_writer.rs` generates a 2-second 10-bit HEVC stream with `ffmpeg` (via `std::process::Command`, using the `testsrc2` source and `hevc_nvenc` or `libx265`) into a temporary directory, muxes the packets through `SegmentWriter`, then shells out to `ffprobe -v error -show_streams -of json` and asserts:

```rust
#[test]
fn segment_preserves_hdr_colour_tags() {
    // assert json streams[0].color_primaries == "bt2020"
    // assert json streams[0].color_transfer == "smpte2084"
    // assert json streams[0].color_space == "bt2020nc"
    // assert json streams[0].pix_fmt == "yuv420p10le"
}

#[test]
fn write_error_poisons_the_segment() {
    // create the writer on a path inside a directory that is then made read-only
    // (or a file handle closed by the OS): write_packet returns Err(MuxError::Write)
    // and finalize() returns Err, and the partial file is removed
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core --test mkv_writer -- --nocapture`
Expected: FAIL — `SegmentWriter not found`.

- [ ] **Step 3: Implement `mux.rs`**

Create the output context with `ffmpeg_next::format::output_as(path, "matroska")`, add a video stream whose `codecpar` copies the encoder's parameters, set `color_primaries`/`color_transfer`/`color_space`/`color_range` from `ColorInfo` **before** `write_header`, and reject a packet whose `stream` colour fields disagree with `MuxConfig` (`ColourMismatch`). Track keyframe timestamps from packets with the keyframe flag set. On `Write` error, drop the context and delete the file in `Drop`.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core --test mkv_writer -- --nocapture`
Expected: 2 tests pass. If `ffprobe` is not on `PATH`, the test fails loudly with an instruction to set `FFPROBE_PATH` — it must not skip silently.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): mkv segment writer with colour tagging"
```

---

## Task 6: Hardware encoder wrapper and capability probe

FFmpeg's lavc wrappers are used rather than the vendor SDK headers: one FFI surface, one option syntax, and HDR tagging comes free with the stream parameters.

**Files:**
- Create: `crates/bloop-core/src/encode.rs`
- Modify: `crates/bloop-core/src/lib.rs` (add `pub mod encode;`)
- Create: `crates/bloop-core/tests/encoder_probe.rs`

**Interfaces:**
- Consumes: `ColorInfo` (Task 2), `MuxError` indirectly.
- Produces:
  - `pub struct EncoderConfig { pub width: u32, pub height: u32, pub color: ColorInfo, pub bitrate_bps: u64, pub keyframe_interval_s: u32, pub cap_fps: Option<u32> }`
  - `pub enum EncoderKind { HevcNvenc, HevcAmf, HevcQsv, Av1Nvenc, H264Nvenc, H264X264Sdr }`
  - `pub fn probe_encoder(color: &ColorInfo) -> Option<EncoderKind>`
  - `pub struct FrameHandle { pub raw: *mut core::ffi::c_void, pub width: u32, pub height: u32 }` — an opaque GPU texture pointer. The encoder casts it to the driver texture type; this keeps `bloop-core` free of `windows` types while still passing a texture.
  - `pub struct Frame { pub pts_ns: i64, pub handle: FrameHandle }`
  - `pub trait VideoEncoder { fn submit(&mut self, frame: &Frame) -> Result<(), EncodeError>; fn drain_into(&mut self, sink: &mut dyn FnMut(&ffmpeg_next::Packet) -> Result<(), MuxError>) -> Result<(), EncodeError>; fn stream_params(&self) -> &ffmpeg_next::codec::Parameters }`

- [ ] **Step 1: Write the failing probe test**

`crates/bloop-core/tests/encoder_probe.rs`:

```rust
#[test]
fn hdr_never_falls_back_to_eight_bit() {
    // probe_encoder(&ColorInfo::hdr_pq_2020(1000.0)) must be Some(kind)
    // where kind != H264X264Sdr; if the machine genuinely lacks a 10-bit
    // hardware encoder this test is expected to fail, and the plan says
    // to report that rather than soften the test.
}

#[test]
fn sdr_may_fall_back() {
    // probe_encoder(&ColorInfo::sdr_709()) is Some(...) on every machine
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core --test encoder_probe -- --nocapture`
Expected: FAIL — `probe_encoder not found`.

- [ ] **Step 3: Implement `encode.rs`**

`probe_encoder` tries, in order, `hevc_nvenc` (profile `main10`), `hevc_amf`, `hevc_qsv`, `av1_nvenc`, then for SDR only `h264_nvenc` and `h264_amf`, returning the first that both exists in lavc and reports a 10-bit pixel format (`AV_PIX_FMT_P010LE` or `AV_PIX_FMT_CUDA`+main10 profile) when `color.is_hdr()`. Configuration sets `rc`, `bitrate`, `g`, `preset`, `profile`, and the four colour fields.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core --test encoder_probe -- --nocapture`
Expected: 2 tests pass on the author's desktop.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): hardware encoder probe via lavc"
```

---

## Task 7: WGC capture session producing timestamps

The platform crate's first real content: one capture session on one display, handing back GPU textures and presentation timestamps, with the display's colour space read once and re-read on change.

**Files:**
- Create: `crates/bloop-platform/Cargo.toml`
- Create: `crates/bloop-platform/src/lib.rs`
- Create: `crates/bloop-platform/src/display.rs`
- Create: `crates/bloop-platform/src/capture.rs`

**Interfaces:**
- Consumes: `ColorInfo` (Task 2).
- Produces:
  - `pub struct DisplayInfo { pub id: u32, pub width: u32, pub height: u32, pub refresh_hz: u32, pub color: ColorInfo }`
  - `pub fn list_displays() -> Vec<DisplayInfo>`
  - `pub fn color_of_display(id: u32) -> Result<ColorInfo, PlatformError>`
  - `pub struct CaptureSession { /* private */ }`
  - `impl CaptureSession { pub fn start(display_id: u32, pool_frames: i32) -> Result<Self, PlatformError>; pub fn next_frame(&self) -> Result<CapturedFrame, PlatformError>; pub fn display(&self) -> &DisplayInfo }`
  - `pub struct CapturedFrame { pub handle: bloop_core::encode::FrameHandle, pub pts_ns: i64 }`
  - `pub enum PlatformError { NoSuchDisplay, CaptureUnavailable, ColourUnreadable, Win(windows::core::Error) }`

- [ ] **Step 1: Write the failing test**

`crates/bloop-platform/src/display.rs`:

```rust
#[test]
fn at_least_one_display_is_reported_with_a_valid_colour_space() {
    // list_displays() is non-empty; every entry's color.validate().is_ok()
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-platform display:: -- --nocapture`
Expected: FAIL — `list_displays not found`.

- [ ] **Step 3: Implement display enumeration and capture**

`display.rs` enumerates outputs with `IDXGIFactory1::EnumAdapters1` / `EnumOutputs`, reads `DXGI_OUTPUT_DESC1` for `ColorSpace`, `MaxLuminance`, and `MaxFullFrameLuminance`, and maps `DXGI_COLOR_SPACE_TYPE` to `ColorInfo`: `_RGB_FULL_G2084_NONE_P2020` → `hdr_pq_2020(MaxLuminance)`, `_RGB_FULL_G22_NONE_P709` → `sdr_709()`, anything else → `ColourUnreadable` (explicitly not guessed).

`capture.rs` creates a D3D11 device, a `GraphicsCaptureItem` for the monitor, a free-threaded `Direct3D11CaptureFramePool` in the display's native format, and returns the frame's texture plus `SystemRelativeTime` converted to nanoseconds.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-platform display:: -- --nocapture`
Expected: 1 test passes; on an HDR display the reported `color.is_hdr()` is true.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(platform): wgc capture session and display colour space"
```

---

## Task 8: Pipeline assembly and the colour-change rebuild

One place that owns the state machine and the session lifecycle, including the rebuild rule that makes a mid-session HDR change safe.

**Files:**
- Create: `crates/bloop-core/src/pipeline.rs`
- Modify: `crates/bloop-core/src/lib.rs` (add `pub mod pipeline;`)
- Create: `crates/bloop-core/tests/pipeline_rebuild.rs`

**Interfaces:**
- Consumes: `FrameClock` (3), `RingIndex` (4), `SegmentWriter` (5), `probe_encoder`/`VideoEncoder` (6), `CaptureSession`/`DisplayInfo` (7).
- Produces:
  - `pub enum State { Idle, Buffering, Recording, Failed(PipelineError) }`
  - `pub enum PipelineError { InvalidReplay, Encoder(EncodeError), Mux(MuxError), Source(FrameSourceError), Io(io::Error) }`
  - `pub trait FrameSource { fn display_color(&self) -> ColorInfo; fn next_frame(&self) -> Result<Option<Frame>, FrameSourceError>; }` — `CaptureSession` is adapted to this in `bloop-platform`; the tests use a fake source.
  - `pub enum FrameSourceError { Unavailable, DeviceLost }`
  - `pub struct PipelineConfig { pub display_id: u32, pub replay_ns: i64, pub buffer_dir: PathBuf, pub keyframe_interval_s: u32, pub bitrate_bps: u64, pub cap_fps: Option<u32> }`
  - `pub struct Pipeline { /* private */ }`
  - `impl Pipeline { pub fn start(cfg: PipelineConfig) -> Result<Self, PipelineError>; pub fn tick(&mut self) -> Result<TickOutcome, PipelineError>; pub fn state(&self) -> &State; pub fn counters(&self) -> Counters }`
  - `pub enum TickOutcome { Delivered, Dropped, Suspended, Rebuilt }`

- [ ] **Step 1: Write the failing test**

`crates/bloop-core/tests/pipeline_rebuild.rs` drives `Pipeline` against a fake capture source (a trait object injected in tests) that reports SDR for two ticks then HDR for the next:

```rust
#[test]
fn colour_change_rebuilds_encoder_and_muxer() {
    // after the switch, state() is Buffering (not Failed),
    // the ring gained a new segment, and the first segment's colour is SDR
    // while the new one's is HDR
}

#[test]
fn a_long_gap_does_not_produce_a_clip_spanning_it() {
    // two ticks 6 s apart -> TickOutcome::Suspended, and plan_clip() start
    // is after the gap
}

#[test]
fn replay_length_outside_the_supported_range_is_rejected() {
    // Pipeline::start with replay_ns = 5 s      -> Err(PipelineError::InvalidReplay)
    // Pipeline::start with replay_ns = 11 * 60 s -> Err(PipelineError::InvalidReplay)
    // 15 s and 10 min are both Ok
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core --test pipeline_rebuild -- --nocapture`
Expected: FAIL — `Pipeline not found`.

- [ ] **Step 3: Implement `pipeline.rs`**

`tick` pulls a frame, asks the clock, and on `SuspendDetected` finalises the current segment, marks it sealed, and starts a fresh one. On a colour change (`display.color != current_color`) it finalises the segment, drops the encoder and writer, re-probes, and starts a new segment with the new `ColorInfo`. Sealing a segment pushes it into the ring and returns evicted segments for deletion.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core --test pipeline_rebuild -- --nocapture`
Expected: 2 tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): pipeline with colour-change rebuild"
```

---

## Task 9: Save — hardlink the middle, remux the edges

The step that makes the latency claim true, and the place where a bad boundary shows up as a corrupt first second.

**Files:**
- Create: `crates/bloop-core/src/save.rs`
- Modify: `crates/bloop-core/src/lib.rs` (add `pub mod save;`)
- Create: `crates/bloop-core/tests/save_clip.rs`

**Interfaces:**
- Consumes: `RingIndex`/`ClipPlan` (4), `SegmentWriter` (5), `ColorInfo` (2).
- Produces:
  - `pub struct SaveRequest { pub replay_ns: i64, pub dest_dir: PathBuf, pub filename_stem: String }`
  - `pub struct SavedClip { pub path: PathBuf, pub start_ns: i64, pub duration_ns: i64, pub color: ColorInfo, pub truncated: bool, pub bytes: u64 }`
  - `pub fn save_clip(ring: &RingIndex, newest_ns: i64, req: &SaveRequest) -> Result<SavedClip, SaveError>`
  - `pub enum SaveError { NothingBuffered, Io(io::Error), Remux(MuxError), NoKeyframe }`

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn interior_segments_are_hardlinked_not_copied() {
    // two 10 s segments, replay 20 s, save
    // assert same file id / link count == 2 for the interior segment
}

#[test]
fn clip_starts_on_a_keyframe_and_duration_matches_the_window() {
    // ffprobe the result: single video stream, duration within 100 ms of
    // the planned window, colour fields equal to the segment's
}

#[test]
fn truncated_save_reports_truncated() {
    // only 5 s buffered, replay 45 s -> Ok with truncated == true, duration ~5 s
}

#[test]
fn nothing_buffered_is_an_error_not_an_empty_file() {
    // empty ring -> Err(SaveError::NothingBuffered)
}

#[test]
fn a_window_starting_mid_gop_starts_at_the_previous_keyframe() {
    // head segment keyframes at 0 and 1 s; request start 1.4 s
    // -> output first frame is at 1.0 s and decodes cleanly (no decode errors
    //    in ffmpeg -v error -i <clip> -f null -)
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core --test save_clip -- --nocapture`
Expected: FAIL — `save_clip not found`.

- [ ] **Step 3: Implement `save.rs`**

Plan the clip with `RingIndex::plan_clip`. Hardlink interior segment paths into the destination. Create one `SegmentWriter` at the destination path and copy the head segment's packets from the first keyframe `>= plan.start_ns` through its end, then every interior packet, then the tail's packets up to `plan.end_ns`. `finalize` returns the byte count. Delete hardlinks on any error. Emit a sidecar `*.bloop.json` with `ColorInfo`, start, duration, and `truncated`.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core --test save_clip -- --nocapture`
Expected: 5 tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): hardlink-and-remux clip save"
```

---

## Task 10: Save before the buffer is full

Review Focus 2, pinned end to end: the very first save press after launch, when only a second or two exists.

**Files:**
- Modify: `crates/bloop-core/src/save.rs`
- Modify: `crates/bloop-core/tests/save_clip.rs`

**Interfaces:**
- Consumes: Task 9's `save_clip`.
- Produces: no new API; the behaviour is that `truncated == true` and the file is valid and playable.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn save_one_second_after_start_produces_a_playable_clip() {
    // one segment covering 0..1.2 s, newest 1.2 s, replay 45 s
    // -> Ok, truncated == true, duration between 0.9 and 1.3 s,
    //    ffmpeg -v error -i <clip> -f null - prints nothing
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core --test save_clip save_one_second -- --nocapture`
Expected: FAIL if `plan_clip` refuses a single unstale segment, or the remux emits zero packets.

- [ ] **Step 3: Fix the head/tail overlap**

When `head.index == tail.index`, copy one segment's packets in the interval `[plan.start_ns, plan.end_ns]` exactly once, and never write the same packet twice — the bug this test exists to catch is a doubled GOP that plays as a stutter.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core --test save_clip -- --nocapture`
Expected: all `save_clip` tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "fix(core): save when history is shorter than replay length"
```

---

## Task 11: Global hotkeys — keyboard hook and raw mouse input

`RegisterHotKey` cannot see mouse buttons or reserved keys, which is exactly what gaming peripherals emit.

**Files:**
- Create: `crates/bloop-hotkeys/Cargo.toml`
- Create: `crates/bloop-hotkeys/src/lib.rs`
- Create: `crates/bloop-hotkeys/src/win.rs`
- Create: `crates/bloop-hotkeys/tests/parse.rs`

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub enum Action { SaveClip, ToggleRecording, ScreenshotFull, ScreenshotRegion, OpenLibrary }`
  - `pub struct Bind { pub keys: Vec<Key>, pub mouse: Option<MouseButton> }`
  - `pub enum Key { Named(NamedKey), Function(u8), Char(char), Modifier(Modifier) }`
  - `pub fn parse_bind(s: &str) -> Result<Bind, BindError>` (syntax: `ctrl+shift+f9`, `f13`, `mouse4`)
  - `pub struct HotkeyListener { /* private */ }`
  - `impl HotkeyListener { pub fn start(binds: Vec<(Action, Bind)>) -> Result<(Self, crossbeam_channel::Receiver<Action>), HotkeyError> }`
  - `pub enum BindError { UnknownKey(String), Empty, TooManyKeys }`

- [ ] **Step 1: Write the failing parse tests**

```rust
#[test] fn parses_function_keys_above_f12() { /* "f13" -> Key::Function(13) */ }
#[test] fn parses_modifier_combinations() { /* "ctrl+shift+f9" -> 3 keys */ }
#[test] fn parses_mouse_buttons() { /* "mouse4" -> mouse == Some(MouseButton::Four) */ }
#[test] fn rejects_unknown_keys() { /* "hyper+f9" -> Err(UnknownKey("hyper")) */ }
#[test] fn rejects_empty() { /* "" -> Err(Empty) */ }
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-hotkeys --test parse -- --nocapture`
Expected: FAIL — `parse_bind not found`.

- [ ] **Step 3: Implement parsing and the listener**

`parse_bind` is pure. `HotkeyListener::start` installs a `WH_KEYBOARD_LL` hook on a dedicated thread with its own message loop, registers raw input with `RIDEV_INPUTSINK` for mouse buttons 4+, and sends `Action` over a channel when a bind matches with no extra modifiers held. The hook callback must do no allocation and no locking beyond an `AtomicBool` and a channel `try_send`.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-hotkeys --test parse -- --nocapture`
Expected: 5 tests pass. Manual check, recorded in the commit message: bind `f13` and `mouse4`, confirm both fire with the window unfocused.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(hotkeys): global key and mouse binding"
```

---

## Task 12: Capture health — black and frozen detection

The signal that stops a silent failure from being discovered after the moment is gone.

**Files:**
- Create: `crates/bloop-core/src/health.rs`
- Modify: `crates/bloop-core/src/lib.rs` (add `pub mod health;`)
- Create: `crates/bloop-core/tests/health.rs`

**Interfaces:**
- Consumes: nothing (operates on a 64×36 BGRA or RGBA sample).
- Produces:
  - `pub const SAMPLE_W: u32 = 64; pub const SAMPLE_H: u32 = 36;`
  - `pub enum Health { Ok, AllBlack, Frozen }`
  - `pub struct HealthMonitor { /* private */ }`
  - `impl HealthMonitor { pub fn new(frozen_after_ns: i64) -> Self; pub fn observe(&mut self, now_ns: i64, sample: &[u8]) -> Health; pub fn reset(&mut self) }`

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn all_zero_sample_is_black() { /* observe(0, &[0u8; 64*36*4]) == Health::AllBlack */ }
#[test] fn identical_samples_become_frozen_after_the_window() {
    // same non-black sample at t=0 and t=1 s -> Ok; at t=16 s -> Frozen
}
#[test] fn a_changed_sample_clears_frozen() {
    // frozen, then a different sample -> Ok
}
#[test] fn reset_forgets_history() { /* after reset, the same sample is Ok */ }
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core --test health -- --nocapture`
Expected: FAIL — `HealthMonitor not found`.

- [ ] **Step 3: Implement `health.rs`**

Black is "every byte zero". Frozen is "byte-identical to the previous sample, continuously, for longer than `frozen_after_ns`" (default `15_000_000_000`, matching the spec). Never returns an error and never blocks anything; the caller decides what to display.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core --test health -- --nocapture`
Expected: 4 tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): black and frozen capture detection"
```

---

## Task 13: Wiring health into the pipeline at 4 Hz

A monitor that only sees a sample when someone remembers to pass one is decoration. The pipeline samples on a schedule, on a downscaled copy, off the encode path.

**Files:**
- Modify: `crates/bloop-core/src/pipeline.rs`
- Modify: `crates/bloop-core/tests/pipeline_rebuild.rs`

**Interfaces:**
- Consumes: `HealthMonitor` (12).
- Produces:
  - `pub fn health(&self) -> Health` on `Pipeline`
  - `pub const HEALTH_INTERVAL_NS: i64 = 250_000_000;`

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn health_is_sampled_on_schedule_and_does_not_gate_frames() {
    // fake source yields a black frame; after 250 ms of ticks health() == AllBlack
    // while counters().delivered keeps increasing at the same rate as a
    // non-black run
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core --test pipeline_rebuild health_is_sampled -- --nocapture`
Expected: FAIL — `health` not found.

- [ ] **Step 3: Implement sampling**

Every `HEALTH_INTERVAL_NS`, downscale the newest frame on the GPU to 64×36 into a staging texture, copy to a mapped 9 KB buffer, read back, `observe`. This runs on the capture thread; keep it allocation-free by reusing the staging texture and the readback buffer. Any readback failure yields `Health::Ok` and a `tracing::warn!` — health must never take down the pipeline.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core --test pipeline_rebuild -- --nocapture`
Expected: all pipeline tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): scheduled capture health sampling"
```

---

## Task 14: Recording as a retention flag

"Record" must not become a second encoder with its own lifecycle. It is the same buffer, with segments marked permanent.

**Files:**
- Modify: `crates/bloop-core/src/ring.rs`
- Modify: `crates/bloop-core/src/pipeline.rs`
- Modify: `crates/bloop-core/tests/pipeline_rebuild.rs`

**Interfaces:**
- Consumes: Tasks 4 and 8.
- Produces:
  - `pub struct Segment { /* existing fields */ pub retained: bool }`
  - `impl RingIndex { pub fn retain_range(&mut self, from_ns: i64); }`
  - `pub fn set_recording(&mut self, on: bool) -> Result<(), PipelineError>` on `Pipeline`
  - `pub fn finish_recording(&mut self) -> Result<SavedClip, SaveError>` completing the retained run as one clip

- [ ] **Step 1: Write the failing tests**

```rust
#[test] fn eviction_skips_retained_segments() {
    // retain segment 0, push enough to overflow -> segment 0 survives
}
#[test] fn toggling_recording_off_finishes_one_clip() {
    // start recording, push 3 segments, stop -> exactly one SavedClip whose
    // duration covers the retained range
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-core --test pipeline_rebuild recording -- --nocapture`
Expected: FAIL — `retain_range` / `set_recording` not found.

- [ ] **Step 3: Implement retention**

`eviction` skips `retained` segments and, if everything is retained, keeps growing rather than deleting (this is what a long recording does). `finish_recording` runs the same save path over the retained range, then clears the flags and deletes the retained segments.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-core --test pipeline_rebuild -- --nocapture`
Expected: all pipeline tests pass.

- [ ] **Step 5: Commit**

```bash
git add -A && git commit -m "feat(core): recording as segment retention"
```

---

## Task 15: The headless binary end to end

The deliverable of this plan: something a person can run, press a key, and get a file — with the counters printed so the "no dropped frames" claim is checkable rather than asserted.

**Files:**
- Create: `crates/bloop-cli/Cargo.toml`
- Create: `crates/bloop-cli/src/main.rs`
- Create: `crates/bloop-cli/tests/end_to_end.rs`

**Interfaces:**
- Consumes: everything above.
- Produces: `bloop --headless --display <id> --replay <seconds> --out <dir>`, which prints `state`, `health`, and `Counters` once per second, and on `SaveClip` writes a clip and prints its path, duration, colour, and `truncated`.

- [ ] **Step 1: Write the failing test**

`crates/bloop-cli/tests/end_to_end.rs` runs the binary for ~8 seconds with `--replay 5`, sends a synthetic save through the hotkey path (or an injected `Action` when `--simulate-save-after 6` is passed, so the test does not depend on a real keypress), then asserts with `ffprobe`:

```rust
#[test]
fn eight_seconds_of_capture_yields_a_playable_hdr_clip() {
    // exit code 0; one .mkv in --out; ffprobe duration within 0.5 s of 5;
    // colour_transfer == "smpte2084" on an HDR display, "bt709" otherwise;
    // `ffmpeg -v error -i <clip> -f null -` prints nothing
}
```

- [ ] **Step 2: Run to verify failure**

Run: `cargo test -p bloop-cli --test end_to_end -- --nocapture`
Expected: FAIL — binary not found.

- [ ] **Step 3: Implement `main.rs`**

Parse the flags, start the hotkey listener on a background thread, run the pipeline on the main thread at the display's refresh, sample health, and route `Action::SaveClip` to `save_clip` on a worker thread so a slow save never stalls capture. Print one line per second: `state=buffering health=ok captured=1800 delivered=1794 dropped_cap=6 dropped_stall=0`.

- [ ] **Step 4: Run to verify pass**

Run: `cargo test -p bloop-cli --test end_to_end -- --nocapture`
Expected: 1 test passes.

- [ ] **Step 5: Manual colour verification**

Record 20 s of a game on the HDR display, save, and open the clip in an HDR-aware player beside the game. Write the outcome in the commit message: either "matches" or the specific difference. This is the M0 exit criterion from the spec; if colours do not match, stop and re-plan before any further feature work.

- [ ] **Step 6: Commit**

```bash
git add -A && git commit -m "feat(cli): headless buffer and save, m0 colour verification"
```

---

## Follow-on plans

Written separately, in this order, each producing working software on its own:

1. **Audio and the library** (spec M2–M3): WASAPI stems, drift correction, SQLite index, Tauri window, proxies, Discord export with the plan-based fit.
2. **Trim and screenshots** (M4–M5).
3. **Settings, hotkey UI, and polish** (M6).

## Notes for the implementer

- **Encoder access is via FFmpeg's lavc wrappers, not the vendor SDK headers.** This supersedes the spec's wording about "hardware encoder SDKs"; the codec is still hardware. It keeps one FFI surface and gets HDR tagging for free.
- **FFmpeg static vs shared is deliberately open.** BtbN's GPL *shared* build is the development path; whether the release links statically or ships DLLs is decided before the first public build. Both satisfy GPL-2.0.
- **`ffprobe` and `ffmpeg` must be on `PATH`** for the integration tests, or `FFPROBE_PATH` / `FFMPEG_PATH` set. Tests fail loudly rather than skipping.
- **Never soften a colour assertion to make a test pass.** If `hevc_nvenc` cannot do 10-bit on a machine, that is information about the machine, and the spec says HDR is hardware-only.
