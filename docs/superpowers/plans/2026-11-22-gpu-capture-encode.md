# GPU Capture and Encode Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Make the headless recorder real: WGC HDR capture converted on the GPU to PQ/BT.2020 P010 and encoded by NVENC without the frames touching system memory, then wired end to end.

**Architecture:** `bloop-platform` requests FP16 scRGB from WGC on HDR displays, converts it in a pixel shader to PQ/BT.2020, and uses the D3D11 video processor to produce P010 (HDR) or NV12 (SDR). `bloop-core` wraps each texture in an FFmpeg D3D11 `hw_frames_ctx` for NVENC and never names a Windows type. `bloop-cli` assembles the source, the encoder factory, the hotkeys and the save path.

**Tech Stack:** Rust 2021, `windows` 0.58 (WGC, D3D11 video processor, D3DCompiler, DisplayConfig), FFmpeg 8.1 through `ffmpeg-next`/`ffmpeg::ffi`, NVENC.

**Spec:** `docs/superpowers/specs/2026-11-18-bloop-design.md` (§6.1 capture, §7.1 colour, §7.2 encode, M0 exit criterion). This plan supersedes Task 15 of `docs/superpowers/plans/2026-11-18-foundation-capture-buffer.md`; read that task for the CLI's acceptance test.

## Global Constraints

- The HDR master is 10-bit PQ / BT.2020, limited range; the SDR master is 8-bit BT.709 limited range. There is no user-facing HDR toggle.
- WGC on an HDR display is captured as `R16G16B16A16Float`, scRGB (BT.709 primaries, linear, `1.0 = 80 nits`). WGC on an SDR display is `B8G8R8A8UIntNormalized`.
- The HDR composition is **scene-referred and absolute**: the desktop's SDR white is already placed at `SDR_WHITE_LEVEL / 80` in scRGB (e.g. 2.5 for 200 nits). The capture transform therefore uses the fixed 80-nit reference and must **not** multiply by the SDR white level again. That would double the boost and make every SDR pixel too bright.
- The SDR white level is recorded as display metadata (for export tonemapping and the UI) and is never a capture gain.
- No CPU readback on the capture path except the 64×36 health sample (9 KB at most, at 4 Hz).
- An HDR display with no 10-bit hardware encoder is refused; never fall back to 8-bit. (§7.2 allows a tonemap-at-capture fallback for such GPUs; refusing is the safer M0 behaviour, and the fallback is listed as follow-on below rather than half-built here.)
- The scRGB → PQ/BT.2020 step is a re-encoding of the same linear light for the encoder, not a tonemap: no highlight is rolled off below the display peak and no shadow is lifted. "Converted only at export" (§7.1) survives in spirit because nothing is tone-mapped at capture.
- `bloop-core` does not link any Windows API. GPU handles cross the boundary as `*mut c_void` plus an owner or a release callback.
- A texture handed to the encoder is unique to that frame and is kept alive by the encoder's `AVBuffer`; the source never overwrites it. The converter therefore allocates a fresh output texture per frame (pooling is follow-on work). The WGC source texture is held until the next conversion is queued.
- **Every frame sent to NVENC must have a non-NULL `AVFrame.buf[0]`.** `nvenc.c` gates the whole send path on `if (frame && frame->buf[0])`; a frame without it is silently treated as a flush. That buffer is also what keeps the texture alive until NVENC is done with it.
- Video-processor surfaces need bind flags: an **input** view requires `D3D11_BIND_SHADER_RESOURCE`, an **output** view requires `D3D11_BIND_RENDER_TARGET`. NVENC's D3D11 input also requires `D3D11_BIND_RENDER_TARGET`. Any texture that is both read and written by a processor gets both flags.
- Every commit must pass `cargo fmt --all -- --check` and `cargo clippy --workspace --all-targets -- -D warnings`.
- Build and test environment: `LIBCLANG_PATH`, `FFMPEG_DIR=D:\dev\_tools\ffmpeg-n8.1-shared\ffmpeg-n8.1-latest-win64-gpl-shared-8.1`, and `%FFMPEG_DIR%\bin` on `PATH`.

## Review Focus

Five ways this path produces a plausible-looking wrong clip:

1. **Applying the SDR white level as a capture gain.** WGC's FP16 desktop is absolute scRGB; SDR white already sits at `SDRWhiteLevel/80`. Multiplying by the white level again over-brightens every SDR pixel. Test: `sc_white_stays_at_80_nits_whatever_the_desktop_slider_says` in Task 2 and `a_1_0_scrgb_patch_becomes_the_pq_code_for_80_nits` in Task 4.
2. **Display colour space changes mid-record (HDR toggled).** The WGC pool format and every converter become wrong. The source must rebuild before the next frame and the pipeline's existing colour rebuild must still split the clip. Test: the pool-format helper and the existing pipeline colour-rebuild test; the live toggle is a manual check.
3. **Content smaller than the capture pool.** `ContentSize` is the truth; pixels outside it are undefined and must not leak into a sample or a frame. Test: the `content_size` helper in Task 8 refuses invalid sizes and never stretches, and the converter crops with a source rect.
4. **Out-of-range FP16 values.** scRGB can carry negatives, values above the display peak, and `NaN`; the shader must turn `NaN` into black and clamp everything else to `[0, peak]` rather than emit a poisoned PQ code. Test: `nan_negative_and_over_peak_inputs_do_not_poison_the_output` in Task 4.
5. **No 10-bit encoder while the display is HDR.** The session must refuse with a clear error and produce no file, not an SDR clip labelled HDR. Test: `an_hdr_config_is_refused_by_an_eight_bit_encoder` in Task 6, and the CLI probes before it opens any segment in Task 9.

| Focus | Task that owns the code | Test |
|---|---|---|
| 1 | 2 (math), 4 (shader) | `sc_white_stays_at_80_nits…`, `a_1_0_scrgb_patch…` |
| 2 | 8 (source rebuild) | `pool_format_follows_the_display`, `converter_input_follows_the_display`; existing rebuild test |
| 3 | 5 (crop), 8 (`content_size`) | `content_size_never_stretches_…`, converter source rect |
| 4 | 4 | `nan_negative_and_over_peak_inputs…` |
| 5 | 6, 9 | `an_hdr_config_is_refused…` |

---

### Task 1: Display brightness metadata

**Files:**
- Modify: `crates/bloop-platform/Cargo.toml` (add `"Win32_Devices_Display"`)
- Modify: `crates/bloop-platform/src/display.rs`
- Test: `crates/bloop-platform/src/display.rs` (module tests, real hardware)

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub struct DisplayInfo { /* existing */ pub sdr_white_nits: Option<f32> }`
  - `pub fn sdr_white_nits_of(desc: &DXGI_OUTPUT_DESC1) -> Option<f32>`

- [ ] **Step 1: Write the failing test**

In `display.rs` module tests, extend the existing real-display test:

```rust
#[test]
fn hdr_displays_report_their_sdr_white_level() {
    for display in list_displays() {
        if display.color.is_hdr() {
            let white = display
                .sdr_white_nits
                .expect("an HDR display has an SDR white level");
            assert!(
                (80.0..=1000.0).contains(&white),
                "white level {white} is implausible"
            );
        } else {
            assert_eq!(display.sdr_white_nits, None, "SDR has no HDR white level");
        }
    }
}
```

- [ ] **Step 2: Run it and verify it fails**

Run: `cargo test -p bloop-platform display::tests -- --nocapture`
Expected: FAIL — no field `sdr_white_nits`, no function.

- [ ] **Step 3: Implement**

Add the field to `DisplayInfo`:

```rust
/// The desktop's SDR white level on this display, in nits. Recorded as
/// metadata for export tonemapping and the UI; never used as a capture gain,
/// because the HDR composition already places SDR white at this level.
pub sdr_white_nits: Option<f32>,
```

Implement `sdr_white_nits_of` with this shape:

```rust
/// The user's SDR white level on this display, in nits.
///
/// DisplayConfig reports it in units of 1/1000 of 80 nits, which is also the
/// scRGB reference white, so 1000 means "80 nits" and 2500 means "200 nits".
/// `None` means the display does not report a level.
pub fn sdr_white_nits_of(desc: &DXGI_OUTPUT_DESC1) -> Option<f32>
```

Implementation notes: `GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, …)`, `QueryDisplayConfig`. DXGI's `DeviceName` (`\\.\DISPLAY1`) matches a **source**, not a target, so for each path call `DisplayConfigGetDeviceInfo` with `DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME` on `path.sourceInfo` and compare `viewGdiDeviceName` to `desc.DeviceName` (NUL-terminated UTF-16, case-insensitive). Then call it again with `DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL` on that path's `path.targetInfo`. Convert `SDRWhiteLevel` to nits with `/ 1000.0 * 80.0`; return `None` for a failed call or a reported zero. Never panic. `describe` passes the value through only for HDR displays, `None` otherwise.

- [ ] **Step 4: Run the tests and verify**

Run: `cargo test -p bloop-platform display::tests -- --nocapture`
Expected: PASS; the HDR display's white level is in `80..=1000` nits and the SDR display's is `None`.

- [ ] **Step 5: Commit**

```bash
git add crates/bloop-platform
git commit -m "feat(platform): read the display's SDR white level"
```

---

### Task 2: PQ and BT.2020 colour math, on the CPU

**Files:**
- Create: `crates/bloop-platform/src/hdr.rs`
- Modify: `crates/bloop-platform/src/lib.rs` (`pub mod hdr;`)
- Test: `crates/bloop-platform/src/hdr.rs` (module tests)

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub const SCRGB_WHITE_NITS: f32 = 80.0;`
  - `pub fn pq_encode(linear_nits: f32) -> f32`
  - `pub fn bt709_to_bt2020(rgb: [f32; 3]) -> [f32; 3]`
  - `pub fn master_linear(scrgb: [f32; 3], peak_nits: f32) -> [f32; 3]` — linear **BT.709** nits
  - `pub fn master_pq(scrgb: [f32; 3], peak_nits: f32) -> [f32; 3]` — PQ **BT.2020** codes, the whole capture transform

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn pq_matches_st2084_reference_points() {
    assert!((pq_encode(80.0) - 0.485_857).abs() < 1e-4);
    assert!((pq_encode(200.0) - 0.579_133).abs() < 1e-4);
    assert!((pq_encode(1000.0) - 0.751_827).abs() < 1e-4);
    assert!(pq_encode(0.0).abs() < 1e-6);
}

#[test]
fn pure_709_primaries_land_on_their_2020_coordinates() {
    let red = bt709_to_bt2020([1.0, 0.0, 0.0]);
    assert!((red[0] - 0.627_404).abs() < 1e-4);
    assert!((red[1] - 0.069_097).abs() < 1e-4);
    let blue = bt709_to_bt2020([0.0, 0.0, 1.0]);
    assert!((blue[2] - 0.895_596).abs() < 1e-4);
}

#[test]
fn sc_white_stays_at_80_nits_whatever_the_desktop_slider_says() {
    // The HDR composition is absolute: 1.0 in scRGB is always 80 nits. The
    // desktop's SDR white is already at SDRWhiteLevel/80 (2.5 for 200 nits),
    // so applying that level again would double the boost.
    let white = master_pq([1.0; 3], 1000.0);
    assert!((white[0] - 0.485_857).abs() < 1e-4);
    let sdr_at_200 = master_pq([2.5; 3], 1000.0);
    assert!((sdr_at_200[0] - 0.579_133).abs() < 1e-4);
}

#[test]
fn out_of_range_and_non_finite_values_are_clamped() {
    let clean = master_linear([f32::NAN, -2.0, 1e9], 1000.0);
    assert!(clean.iter().all(|v| v.is_finite() && *v >= 0.0));
    assert_eq!(clean[0], 0.0);
    assert_eq!(clean[1], 0.0);
    assert_eq!(clean[2], 1000.0);

    // +infinity (what FP16 stores for 1e9) clamps to the peak, like any other
    // over-peak value; only NaN becomes black.
    let infinite = master_pq([f32::INFINITY; 3], 1000.0);
    assert!((infinite[0] - pq_encode(1000.0)).abs() < 1e-4);
}
```

- [ ] **Step 2: Run and verify failure**

Run: `cargo test -p bloop-platform hdr::tests`
Expected: FAIL — module missing.

- [ ] **Step 3: Implement the five functions**

`pq_encode` takes absolute nits (`N = nits / 10000`) and applies ST.2084's `m1/m2/c1/c2/c3`; sanitise the input to a finite value clamped to `[0, 10000]` so `NaN` becomes 0.

`bt709_to_bt2020` applies the Rec. ITU-R BT.2087 matrix:

```rust
const M: [[f32; 3]; 3] = [
    [0.627404, 0.329283, 0.043313],
    [0.069097, 0.919540, 0.011362],
    [0.016391, 0.088013, 0.895596],
];
```

`master_linear` sanitises each scRGB component (NaN → 0, then clamp negatives to 0), multiplies by `SCRGB_WHITE_NITS` (80), and clamps the resulting nits to `[0, peak]` (fall back to 10 000 if the peak is not positive). `+inf * 80` clamps to the peak; it does **not** become black. It returns linear BT.709-primaries nits.

`master_pq` is `master_linear` followed by `bt709_to_bt2020` and `pq_encode`, component-wise. This is the single definition the shader mirrors, and the reason the transform test can compare against it directly.

- [ ] **Step 4: Run and verify pass**

Run: `cargo test -p bloop-platform hdr::tests`
Expected: 5 tests pass.

- [ ] **Step 5: Commit**

```bash
git add crates/bloop-platform
git commit -m "feat(platform): ST.2084 and BT.2020 colour math"
```

---

### Task 3: Device handle, surface contract, and frame formats

**Files:**
- Create: `crates/bloop-platform/src/device.rs`
- Modify: `crates/bloop-platform/src/lib.rs` (export `DeviceHandle`, `share_texture`)
- Modify: `crates/bloop-platform/src/capture.rs` (take a device, expose the captured texture)
- Modify: `crates/bloop-core/src/encode.rs` (`GpuFormat`, `DeviceLease`, owned `FrameHandle`)
- Test: `crates/bloop-platform/tests/device.rs`, `crates/bloop-platform/tests/capture_smoke.rs`, `crates/bloop-core/src/encode.rs` (module tests)

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub struct DeviceHandle` (`Clone`); `DeviceHandle::get() -> Result<Self, PlatformError>`; `pub fn pointer(&self) -> *mut c_void`; `pub fn lease(&self) -> DeviceLease`
  - `pub fn share_texture(texture: ID3D11Texture2D) -> Arc<dyn Any + Send + Sync>`
  - `pub struct DeviceLease` (`Drop` releases); `DeviceLease::as_ptr`; `DeviceLease::disarm`
  - `pub enum GpuFormat { Nv12, P010 }` with `is_10_bit`, `for_color`, `av_pixel_format`
  - `pub struct FrameHandle { /* existing */ pub format: GpuFormat, pub owner: Option<Arc<dyn Any + Send + Sync>> }` (`Clone`, not `Copy`, manual `Debug`)

- [ ] **Step 1: Write the failing tests**

`tests/device.rs`:

```rust
#[test]
fn a_leased_device_outlives_the_handle() {
    let handle = DeviceHandle::get().expect("a device");
    let lease = handle.lease();
    drop(handle);
    // The lease still owns one live reference; dropping it releases that one.
    assert!(!lease.as_ptr().is_null());
    drop(lease);
}
```

And in `encode.rs`:

```rust
#[test]
fn a_frame_handle_reports_the_format_it_carries() {
    let handle = FrameHandle {
        raw: ptr::null_mut(),
        device: ptr::null_mut(),
        width: 2,
        height: 2,
        format: GpuFormat::P010,
        owner: None,
    };
    assert_eq!(handle.format, GpuFormat::P010);
    assert!(handle.format.is_10_bit());
    assert_eq!(GpuFormat::for_color(&ColorInfo::sdr_709()), GpuFormat::Nv12);
    assert_eq!(
        GpuFormat::for_color(&ColorInfo::hdr_pq_2020(1000.0)),
        GpuFormat::P010
    );
}
```

- [ ] **Step 2: Run and verify failure**

Run: `cargo test -p bloop-platform --test device` and `cargo test -p bloop-core encode::tests`
Expected: FAIL — missing types/fields.

- [ ] **Step 3: Implement**

`DeviceHandle` owns an `ID3D11Device`, its immediate `ID3D11DeviceContext`, and the WinRT `IDirect3DDevice` WGC needs. `get` creates the device with `D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT` (the second flag is what makes `ID3D11VideoDevice` available) and wraps it with `CreateDirect3D11DeviceFromDXGIDevice`. Then call `ID3D10Multithread::SetMultithreadProtected(TRUE)` on the device: WGC's free-threaded pool and the pipeline thread touch the same device, and without the protection the debug layer reports races. Add `"Win32_Graphics_Direct3D10"` to the crate features for that interface. Pick the default hardware adapter for now; same-adapter selection is follow-on work.

Accessors: `pub fn d3d_device(&self) -> &ID3D11Device` (integration tests must create textures on this device; it is a read-only borrow, so callers cannot take the handle away), and `pub(crate)` accessors for the immediate context and the WinRT device.

`lease` clones the `ID3D11Device` (COM `AddRef`), takes its raw pointer, forgets the clone (the pointer now owns that reference), and wraps it in:

```rust
/// One owned device reference, waiting for an owner that will release it.
pub struct DeviceLease {
    raw: *mut c_void,
    release: unsafe extern "C" fn(*mut c_void),
}

impl DeviceLease {
    /// # Safety
    /// `raw` must own exactly one reference and `release` must free exactly one.
    pub unsafe fn from_raw(raw: *mut c_void, release: unsafe extern "C" fn(*mut c_void)) -> Self;

    /// The pointer; the lease still owns it.
    pub fn as_ptr(&self) -> *mut c_void;

    /// Give up ownership to a caller that will release it (FFmpeg's hw device
    /// context does). Forgetting the lease without this leaks one reference.
    pub fn disarm(self) {
        std::mem::forget(self);
    }
}

impl Drop for DeviceLease {
    fn drop(&mut self) {
        // SAFETY: the lease holds exactly one owned reference.
        unsafe { (self.release)(self.raw) }
    }
}
```

`DeviceHandle::lease` supplies `release` as `unsafe extern "C" fn(ptr) { drop(ID3D11Device::from_raw(ptr)) }` in `device.rs`; `bloop-core` only calls the function pointer.

`share_texture` wraps a texture in a private `SharedTexture(ID3D11Texture2D)` with `unsafe impl Send`/`Sync` (D3D11 resources are free-threaded; the owner is only kept alive, never called through concurrently) and returns `Arc::new(SharedTexture(texture))`. Integration tests use this to build a `FrameHandle` for the encoder.

`FrameHandle` gains `format` and `owner`, loses `Copy` (keep `Clone`, write a manual `Debug` that omits the owner). `Frame` loses `Copy` for the same reason. The owner is what keeps the texture alive after the source moves on; the encoder clones it into an FFmpeg buffer.

`capture.rs`: `CaptureSession::start(device: &DeviceHandle, display_id, pool_frames)` uses the passed device and its WinRT projection; delete `create_device`. `CapturedFrame` becomes:

```rust
pub struct CapturedFrame {
    pub pts_ns: i64,
    pub width: u32,
    pub height: u32,
    texture: ID3D11Texture2D,
}

impl CapturedFrame {
    /// The WGC texture, valid for as long as this frame is alive.
    pub fn texture(&self) -> &ID3D11Texture2D { &self.texture }
}
```

Keep a `device: ID3D11Device` clone inside `CaptureSession` for now so the session never outlives its device by accident.

Update `capture_smoke.rs` to create a `DeviceHandle` and assert `!frame.texture().as_raw().is_null()` plus the width/height.

Update the `FrameHandle` literal in `pipeline_rebuild.rs` with `format: GpuFormat::Nv12, owner: None`.

- [ ] **Step 4: Run and verify pass**

Run: `cargo test --workspace`
Expected: all existing tests plus the new ones pass. The capture smoke test still delivers a real frame.

- [ ] **Step 5: Commit**

```bash
git add crates/bloop-core crates/bloop-platform
git commit -m "feat: GPU surface contract across the crate boundary"
```

---

### Task 4: The GPU transform, scRGB FP16 to PQ/BT.2020 R10G10B10A2

**Files:**
- Modify: `crates/bloop-platform/Cargo.toml` (add `"Win32_Graphics_Direct3D_Fxc"`)
- Modify: `crates/bloop-platform/src/hdr.rs`
- Modify: `crates/bloop-platform/src/lib.rs` (`PlatformError::Shader`)
- Test: `crates/bloop-platform/tests/hdr_transform.rs`

**Interfaces:**
- Consumes: `bloop_platform::device::DeviceHandle`, `bloop_platform::hdr::{master_pq, pq_encode}`.
- Produces:
  - `pub struct HdrTransform`
  - `impl HdrTransform { pub fn new(device: &DeviceHandle, width: u32, height: u32, peak_nits: f32) -> Result<Self, PlatformError>; pub fn output(&self) -> &ID3D11Texture2D; pub fn run(&mut self, source: &ID3D11Texture2D) -> Result<(), PlatformError>; }`

- [ ] **Step 1: Write the failing GPU tests**

`tests/hdr_transform.rs`:

```rust
#[test]
fn a_1_0_scrgb_patch_becomes_the_pq_code_for_80_nits() {
    let device = DeviceHandle::get().expect("a D3D11 device");
    let mut transform = HdrTransform::new(&device, 4, 4, 1000.0).expect("transform compiles");
    let source = fp16_texture(&device, 4, 4, [1.0, 1.0, 1.0, 1.0]);
    transform.run(&source).expect("transform runs");
    let [r, g, b, a] = read_rgb10(&device, transform.output());

    // The desktop is absolute: 1.0 scRGB is 80 nits, not the SDR white level.
    let expected = (master_pq([1.0; 3], 1000.0)[0] * 1023.0).round() as i32;
    for channel in [r, g, b] {
        assert!((channel as i32 - expected).abs() <= 2, "{channel} vs {expected}");
    }
    assert_eq!(a, 1023);
}

#[test]
fn pure_red_moves_to_the_2020_red_coordinate() {
    let device = DeviceHandle::get().expect("a D3D11 device");
    let mut transform = HdrTransform::new(&device, 4, 4, 1000.0).expect("transform compiles");
    let source = fp16_texture(&device, 4, 4, [1.0, 0.0, 0.0, 1.0]);
    transform.run(&source).expect("transform runs");
    let [r, g, b, _] = read_rgb10(&device, transform.output());

    let expected =
        master_pq([1.0, 0.0, 0.0], 1000.0).map(|code| (code * 1023.0).round() as i32);
    for (channel, want) in [(r, expected[0]), (g, expected[1]), (b, expected[2])] {
        assert!((channel as i32 - want).abs() <= 3, "{channel} vs {want}");
    }
    assert!(r > g && g > b, "red must stay dominant in BT.2020");
}

#[test]
fn nan_negative_and_over_peak_inputs_do_not_poison_the_output() {
    let device = DeviceHandle::get().expect("a D3D11 device");
    let mut transform = HdrTransform::new(&device, 4, 4, 1000.0).expect("transform compiles");

    // FP16 cannot hold 1e9: it stores infinity. Infinity must clamp to the
    // display peak, not become black. Note that the 10-bit surface carries PQ
    // *codes*: 1000 nits is code 769, not 1023.
    let peak_code = (pq_encode(1000.0) * 1023.0).round() as i32;
    for (texel, expected) in [
        ([f32::NAN, 0.0, 0.0, 1.0], [0, 0, 0]),
        ([-1.0, 0.0, 0.0, 1.0], [0, 0, 0]),
        ([1e9, 1e9, 1e9, 1.0], [peak_code, peak_code, peak_code]),
    ] {
        let source = fp16_texture(&device, 4, 4, texel);
        transform.run(&source).expect("transform runs");
        let [r, g, b, a] = read_rgb10(&device, transform.output());
        assert_eq!(a, 1023);
        for (channel, want) in [(r, expected[0]), (g, expected[1]), (b, expected[2])] {
            assert!(
                (channel as i32 - want).abs() <= 2,
                "texel {texel:?}: {channel} vs {want}"
            );
        }
    }
}
```

Add helpers in the test that create an `R16G16B16A16_FLOAT` source (`D3D11_BIND_SHADER_RESOURCE`, uploaded texels), and read an `R10G10B10A2_UNORM` staging texture (`r = v & 0x3ff`, `g = (v >> 10) & 0x3ff`, `b = (v >> 20) & 0x3ff`, `a = v >> 30`).

- [ ] **Step 2: Run and verify failure**

Run: `cargo test -p bloop-platform --test hdr_transform`
Expected: FAIL — no `HdrTransform`.

- [ ] **Step 3: Implement**

`HdrTransform` owns the compiled vertex and pixel shaders, the output `R10G10B10A2_UNORM` texture, an immutable constant buffer, and the blend/raster state defaults. Create the output with `D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE`: it is a render target now and a video-processor *input* in Task 5. `new` takes the display peak; the gain is the fixed `SCRGB_WHITE_NITS` (80).

HLSL, embedded as a `const &str`:

```hlsl
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) { float gain; float peak_nits; float2 pad; };

float3 pq(float3 nits) {
    const float m1 = 0.1593017578125, m2 = 78.84375;
    const float c1 = 0.8359375, c2 = 18.8515625, c3 = 18.6875;
    float3 n = saturate(nits / 10000.0);
    float3 p = pow(n, m1);
    return pow((c1 + c2 * p) / (1.0 + c3 * p), m2);
}

float4 PS(float4 pos : SV_Position) : SV_Target {
    float3 c = src.Load(int3(pos.xy, 0)).rgb;
    c = isnan(c) ? 0.0 : c;                    // NaN is black, per component
    float3 nits = clamp(c * gain, 0.0, peak_nits);   // +inf and negatives clamp
    float3 b2020 = mul(nits, float3x3(
        0.627404, 0.069097, 0.016391,
        0.329283, 0.919540, 0.088013,
        0.043313, 0.011362, 0.895596));
    return float4(pq(b2020), 1.0);
}
```

The `float3x3` literal is the **transpose** of the BT.2087 matrix; HLSL's `mul(row_vector, M)` gives `dot(v, column j)`, and column *j* of this literal is row *j* of the matrix. That is the same matrix `bt709_to_bt2020` applies, so the shader and `master_pq` agree.

The vertex shader generates a full-screen triangle from `SV_VertexID`:

```hlsl
float4 VS(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}
```

`D3DCompile` (from `d3dcompiler_47.dll`) compiles both at `HdrTransform::new`; a compile error maps to `PlatformError::Shader` carrying the compiler's message, never a blank screen.

`run` creates an SRV for the source (it changes every frame), binds it with the constant buffer, sets the viewport, clears the output, draws 3 vertices, then unbinds the SRV and render target so the caller can reuse the texture. `output` returns the transform's texture; the video processor reads it on the same immediate context, which orders the draw before the blit.

- [ ] **Step 4: Run and verify pass**

Run: `cargo test -p bloop-platform --test hdr_transform -- --nocapture`
Expected: 3 tests pass. If the driver rejects R10G10B10A2 as a render target (it should not on FL11.0+), fail the task rather than switching blindly to FP16; report the driver.

- [ ] **Step 5: Commit**

```bash
git add crates/bloop-platform
git commit -m "feat(platform): GPU scRGB to PQ/BT.2020 transform"
```

---

### Task 5: Compute-shader conversion to P010/NV12 and the health downsample

> **Revised during execution.** This task originally used `ID3D11VideoProcessor`. Measured on the development GPU (RTX 4090, driver 616.64), the video processor accepts exactly one output colour space — `YCBCR_STUDIO_G22_LEFT_P709` — and answers every P2020 or PQ request with a plane copy instead of a matrix; it also cannot take an FP16 surface as input at all. The conversion therefore happens in a compute shader that writes the two planes of the encoder's surface directly. The ruling and the measurements are in `.superpowers/sdd/2026-11-22-gpu-capture-encode/progress.md`.

**Files:**
- Create: `crates/bloop-platform/src/convert.rs`
- Modify: `crates/bloop-platform/src/lib.rs` (export `Converter`, `DxgiInput`, `PlatformError::{ConversionUnavailable, WrongSourceFormat}`)
- Modify: `crates/bloop-platform/src/hdr.rs` (`compile` becomes `pub(crate)`, shared with this module)
- Test: `crates/bloop-platform/tests/converter.rs`

**Interfaces:**
- Consumes: `DeviceHandle`, `bloop_core::encode::GpuFormat`, `bloop_platform::hdr::{compile, pq_encode}`.
- Produces:
  - `pub struct Converter`
  - `impl Converter { pub fn new(device: &DeviceHandle, input: DxgiInput, format: GpuFormat, width: u32, height: u32) -> Result<Self, PlatformError>; pub fn convert(&mut self, source: &ID3D11Texture2D) -> Result<ID3D11Texture2D, PlatformError>; pub fn sample_health(&mut self, source: &ID3D11Texture2D) -> Result<Vec<u8>, PlatformError>; }`
  - `pub enum DxgiInput { SrgbBgra, PqRgb10 }`

- [ ] **Step 1: Write the failing tests**

`tests/converter.rs`:

```rust
#[test]
fn black_nv12_is_limited_range_black() {
    // BGRA (0,0,0) -> Nv12; read Y/U/V from a staging texture.
    // Y in 14..=20, U/V in 120..=136.
}

#[test]
fn white_p010_is_limited_range_white() {
    // R10G10B10A2 (1023,1023,1023) -> P010; Y in 920..=940, U/V in 490..=534.
}

#[test]
fn pure_red_p010_lands_on_the_2020_red_coordinate() {
    // Source red at PQ(1000 nits), G = B = 0. BT.2100 non-constant luminance,
    // applied to the PQ-encoded signals:
    //   r = pq_encode(1000.0)                              // 0.751827
    //   y = 0.2627 * r                                     // 0.197505
    //   y_code  = 64 + 876 * y                             // ~237
    //   cb_code = 512 + 896 * (0.0 - y) / (2 * (1 - Kb))   // ~418
    //   cr_code = 512 + 896 * (r - y) / (2 * (1 - Kr))     // ~849
    // Assert each within 8 codes.
}

#[test]
fn health_sample_of_a_black_surface_is_all_zero() {
    // Sample a black SDR source: every RGB byte is 0 (alpha may be 255).
}

#[test]
fn health_sample_of_a_white_surface_is_not_zero() {
    // The same with a white source: the sample has non-zero bytes.
}
```

The chroma denominators are `2(1 - Kb)` and `2(1 - Kr)`, which is 1.8556 / 1.5748 for BT.709 and **1.8814 / 1.4746** for BT.2020. An earlier draft of this plan used the BT.709 pair for BT.2020; FFmpeg settles it — scaling full-range `gbrp10le` red with `out_color_matrix=bt2020nc` gives `Y=295 U=387 V=961`, which is the derived pair, and `Cr` would be 722 with the BT.709 denominator.

Staging readback for P010: `D3D11_USAGE_STAGING`, `CPU_ACCESS_READ`, `CopyResource`, `Map`; Y is the first `RowPitch * height` bytes (16-bit little-endian, 10 bits in the high bits, so compare `word >> 6`), chroma follows at `RowPitch * height` with interleaved Cb/Cr.

- [ ] **Step 2: Run and verify failure**

Run: `cargo test -p bloop-platform --test converter`
Expected: FAIL — module missing.

- [ ] **Step 3: Implement**

`Converter::new` compiles two compute entry points from one HLSL source with `hdr::compile(…, "cs_5_0")`, and builds an immutable constant buffer holding the frame size, the luma weights selector, and the studio-range constants for the target layout:

| output | luma | chroma | code to UNORM |
|---|---|---|---|
| `GpuFormat::Nv12` | 16 + 219·Y | 128 + 224·C | `code / 255` |
| `GpuFormat::P010` | 64 + 876·Y | 512 + 896·C | `code · 64 / 65535` |

P010 keeps its ten bits in the top of each sixteen-bit word, so `code · 64` is exactly `code << 6` of a full-scale word and the low six bits stay zero.

It then proves the GPU will do the conversion before returning: a throwaway surface in the target layout, viewed as the two planes the shader writes. D3D11 refuses a render target on NV12 and P010, but it does allow **unordered-access views cast to the planes** — `R8_UNORM` and `R8G8_UNORM` on NV12, `R16_UNORM` and `R16G16_UNORM` on P010 — and those views address the real planes. A GPU that refuses either view returns `PlatformError::ConversionUnavailable`, never a black frame.

`convert` allocates a fresh output texture with `D3D11_BIND_UNORDERED_ACCESS | D3D11_BIND_SHADER_RESOURCE` and a fresh source view, then dispatches one thread per 2×2 block:

- the four luma texels are written at full resolution, each from its own pixel;
- the single chroma texel is written from the average of the four pixels, which is the same as averaging the chroma afterwards because the matrix is linear.

The fresh texture is essential: NVENC reads the surface asynchronously, so one reused output texture would tear.

The shader derives the chroma denominators from the luma weights it already needs, so the matrix and the scaling cannot drift apart:

```hlsl
float3 k = hdr != 0 ? float3(0.2627, 0.6780, 0.0593) : float3(0.2126, 0.7152, 0.0722);
float2 chroma = float2((rgb.b - y) / (2.0 * (1.0 - k.b)), (rgb.r - y) / (2.0 * (1.0 - k.r)));
```

Unbinding needs care: `CSSetUnorderedAccessViews` with a **null array and a non-zero count is an access violation**, not an unbind. Pass an array of `None`s of the same length instead.

`sample_health` dispatches a second entry point over 64×36, writing a nearest sample of the **captured** surface into a BGRA UAV bound at slot 2 (the entry points share one HLSL source, so the register numbers are global). It then copies that surface to a 64×36 staging texture, maps it, copies the rows into a `Vec<u8>` (dropping stride padding), and unmaps. Sampling before the conversion is deliberate: health asks "black or changing", and the earliest place a frozen capture shows up is the capture itself. For an HDR source the bytes are PQ codes — dark, but never zero, which is all the check needs.

`convert` and `sample_health` both check the source's format and size against what the converter was built for and return `PlatformError::WrongSourceFormat` otherwise: a mismatched surface would otherwise be recorded with the wrong colour and no error at all.

- [ ] **Step 4: Run and verify pass**

Run: `cargo test -p bloop-platform --test converter -- --nocapture`
Expected: 5 tests pass.

- [ ] **Step 5: Commit**

```bash
git add crates/bloop-platform
git commit -m "feat(platform): compute-shader conversion to P010/NV12 and health downsample"
```

---

### Task 6: The D3D11 NVENC encoder

**Files:**
- Create: `crates/bloop-core/src/encode/d3d11.rs`
- Create: `crates/bloop-platform/src/surface.rs` (`D3d11SurfacePool`)
- Modify: `crates/bloop-core/src/encode.rs` (`pub mod d3d11; pub use d3d11::D3d11Encoder;`, `SurfacePool`, `VideoEncoder::{request_keyframe, flush}`, `EncoderKind::{supports_hdr, is_nvenc}`, new `EncodeError` variants)
- Modify: `crates/bloop-platform/Cargo.toml` (dev-dependency on `ffmpeg-next`)
- Test: `crates/bloop-platform/tests/d3d11_encode.rs`

**Interfaces:**
- Consumes: `DeviceHandle::{lease, pointer, d3d_device, context}`, `share_texture`, `FrameHandle { raw, width, height, format, owner, .. }`, `EncoderConfig`, `probe_encoder`.
- Produces:
  - `pub struct D3d11Encoder`
  - `impl D3d11Encoder { pub fn new(device: DeviceLease, pool: Box<dyn SurfacePool>, kind: EncoderKind, cfg: &EncoderConfig) -> Result<Self, EncodeError>; }`
  - `impl VideoEncoder for D3d11Encoder`
  - `pub trait SurfacePool { fn stage(&mut self, &FrameHandle) -> Result<Option<FrameHandle>, EncodeError>; fn release(&mut self, &FrameHandle); }`
  - `pub struct D3d11SurfacePool` with `new(&DeviceHandle, width, height, GpuFormat) -> Result<Self, PlatformError>`
  - `EncoderKind::supports_hdr(self) -> bool` (10-bit-capable kinds)
  - `EncoderKind::is_nvenc(self) -> bool` (`HevcNvenc`, `H264Nvenc`, `Av1Nvenc`)
  - `VideoEncoder::{request_keyframe, flush}` (defaults: no-op, `Ok(())`)
  - `EncodeError::{UnsupportedEncoder(EncoderKind), HdrUnsupported(EncoderKind), FrameFormat, DeviceMismatch, SurfacesExhausted}`

- [ ] **Step 1: Write the failing tests**

`tests/d3d11_encode.rs`:

```rust
#[test]
fn sixty_frames_of_p010_produce_a_decodable_hdr_bitstream() {
    let color = ColorInfo::hdr_pq_2020(1000.0);
    let kind = probe_encoder(&color).expect("this machine has a 10-bit encoder");
    assert_eq!(kind, EncoderKind::HevcNvenc, "the plan is written for this machine's NVENC");

    let device = DeviceHandle::get().expect("a device");
    let cfg = EncoderConfig {
        width: 640,
        height: 360,
        color,
        bitrate_bps: 8_000_000,
        keyframe_interval_s: 1,
        cap_fps: Some(30),
    };
    let mut encoder = D3d11Encoder::new(device.lease(), kind, &cfg).expect("the encoder opens");

    let params = encoder.stream_params();
    assert_eq!(params.id(), ffmpeg::codec::Id::HEVC);
    // SAFETY: the parameters own a live AVCodecParameters.
    let raw = unsafe { &*params.as_ptr() };
    assert_eq!(raw.format, ffmpeg::ffi::AV_PIX_FMT_P010LE as i32);
    assert_eq!(raw.color_primaries, ffmpeg::ffi::AVCOL_PRI_BT2020);
    assert_eq!(raw.color_trc, ffmpeg::ffi::AVCOL_TRC_SMPTE2084);
    assert_eq!(raw.color_space, ffmpeg::ffi::AVCOL_SPC_BT2020_NCL);
    assert_eq!(raw.color_range, ffmpeg::ffi::AVCOL_RANGE_MPEG);

    let mut packets = Vec::new();
    for i in 0..60u64 {
        let texture = p010_texture(&device, 640, 360, 0x3ff, 0x200);
        let frame = Frame {
            pts_ns: i as i64 * 1_000_000_000 / 30,
            handle: FrameHandle {
                raw: texture.as_raw(),
                device: device.pointer(),
                width: 640,
                height: 360,
                format: GpuFormat::P010,
                owner: Some(share_texture(texture)),
            },
        };
        encoder.submit(&frame).expect("the frame is accepted");
        encoder
            .drain_into(&mut |packet| {
                packets.push(packet.clone());
                Ok(())
            })
            .expect("packets drain");
    }

    assert!(packets.len() >= 60, "only {} packets", packets.len());
    assert!(packets[0].is_key(), "the first packet must be a keyframe");
    assert!(
        packets.iter().filter(|packet| packet.is_key()).count() >= 2,
        "a one-second GOP must produce more than one keyframe over two seconds"
    );

    // Remux the packets and let ffmpeg decode the whole file.
    // Assert ffmpeg exits 0 with empty stderr.
}

#[test]
fn a_requested_keyframe_becomes_an_idr() {
    // Open the encoder, send 5 frames, call request_keyframe(), send 5 more.
    // Assert some packet with pts >= the 6th frame's pts is a keyframe.
}

#[test]
fn an_hdr_config_is_refused_by_an_eight_bit_encoder() {
    let device = DeviceHandle::get().expect("a device");
    let cfg = EncoderConfig {
        width: 640,
        height: 360,
        color: ColorInfo::hdr_pq_2020(1000.0),
        bitrate_bps: 8_000_000,
        keyframe_interval_s: 1,
        cap_fps: Some(30),
    };
    match D3d11Encoder::new(device.lease(), EncoderKind::H264Nvenc, &cfg) {
        Err(EncodeError::HdrUnsupported(EncoderKind::H264Nvenc)) => {}
        other => panic!("an 8-bit encoder must refuse HDR, got {:?}", other.err()),
    }
}
```

`p010_texture` uploads a solid P010 texture with `D3D11_BIND_RENDER_TARGET` (NVENC's requirement) and takes the 10-bit Y and UV codes. A fresh texture per frame is deliberate: it is the case that fails without the surface pool.

The test flushes before asserting the packet count, and asserts on keyframes before and after the requested frame rather than the total: the first frame of a stream is always an IDR, so a stream with one forced keyframe legitimately has two.

Use the same 1/30-second pts formula as the real clock (`pts = i * 1_000_000_000 / 30`) so frame 30 lands exactly on 1e9.

- [ ] **Step 2: Run and verify failure**

Run: `cargo test -p bloop-platform --test d3d11_encode -- --nocapture`
Expected: FAIL — no `D3d11Encoder`.

- [ ] **Step 3: Implement**

Use `ffmpeg::ffi` directly and keep every unsafe block to one documented COM/FFmpeg call. The object owns raw pointers and frees them in `Drop`:

1. Validate first: only `HevcNvenc`, `H264Nvenc` and `Av1Nvenc` are handled by this encoder (`UnsupportedEncoder(kind)` otherwise); `cfg.color.is_hdr()` requires `kind.supports_hdr()` (`HdrUnsupported(kind)` otherwise); width and height must be positive and even (P010/NV12 subsample); the format is `GpuFormat::for_color(&cfg.color)`.
2. `av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_D3D11VA)`; write `lease.as_ptr()` into the **first** field of `hwctx` (FFmpeg 8.1's `AVD3D11VADeviceContext.device` is first; add a comment with the header path). The device now belongs to the context: call `lease.disarm()`, then `av_hwdevice_ctx_init`. On failure, `av_buffer_unref` the device context: `d3d11va_device_uninit` releases the device, so do not also drop the lease.
3. `av_hwframe_ctx_alloc(device_ref)`; set `AVHWFramesContext.format = AV_PIX_FMT_D3D11`, `.sw_format = P010LE` (HDR) or `NV12` (SDR), `.width/.height`, `.initial_pool_size = 1` (a zero pool makes `d3d11va_frames_init` depend on `realloc(NULL, 0)` being non-NULL; one unused texture is cheap and safe); `av_hwframe_ctx_init`. The pool is unused: the platform supplies every texture.
4. `avcodec_find_encoder_by_name(kind.codec_name())`, `avcodec_alloc_context3`; set `width/height` (even), `time_base = {1, 1_000_000_000}`, `framerate = {cap_fps.unwrap_or(60), 1}`, `pix_fmt = AV_PIX_FMT_D3D11`, `hw_frames_ctx = av_buffer_ref(frames)`, `bit_rate`, `gop_size = cap_fps.unwrap_or(60) * keyframe_interval_s`, `max_b_frames = 0`, `profile` via the existing `profile()` helper, colour fields via `raw_color()`, and `flags |= AV_CODEC_FLAG_GLOBAL_HEADER`. Set `forced-idr=1` and `preset=p5` with `av_dict_set` (and free the dict) so an explicit I frame becomes a closed-GOP IDR and NVENC does not warn about a deprecated preset. Open with `avcodec_open2`.
5. `stream_params`: `ffmpeg::codec::Parameters::new()`, `avcodec_parameters_from_context(params.as_mut_ptr(), ctx)`, then **override** `(*params.as_mut_ptr()).format` to `AV_PIX_FMT_P010LE`/`AV_PIX_FMT_NV12`; FFmpeg copies the hardware format (`AV_PIX_FMT_D3D11`) and the muxer wants the software format. (`SegmentWriter` does not check the format, so this is only about a truthful `codecpar`.)
6. `submit`: reject a frame whose `format` differs (`EncodeError::FrameFormat`), whose size differs (`EncodeError::Frame`), or whose `device` is not this encoder's device (`EncodeError::DeviceMismatch`, compare against the raw pointer saved before `disarm`). Ask the `SurfacePool` to copy the frame into a free surface (`stage`); when it has none, receive the ready packets first — they release surfaces — and ask again, and fail with `SurfacesExhausted` if that did not free any. Re-validate the staged handle with the same three checks, because a pool that hands back the wrong surface would make the encoder read another layout.
   Allocate an `AVFrame`; set `format = AV_PIX_FMT_D3D11`, `width`, `height`, `pts`, `hw_frames_ctx = av_buffer_ref(frames)`, `data[0] = staged.raw`, `data[1] = 0`.
   **Always** attach `buf[0] = av_buffer_create(NULL, 0, free_owner, boxed, 0)`: NVENC ignores any frame without it. `owner` is the staged surface's owner, which is `Some` because the pool holds the texture. If `request_keyframe` was called, set `pict_type = AV_PICTURE_TYPE_I` for this frame. Send with `avcodec_send_frame`; free the AVFrame either way.
   `EAGAIN` from `send_frame` is handled the way FFmpeg's own send loop does it: receive the ready packets into `pending`, then retry the same frame. Only a second `EAGAIN` with nothing receivable is an error. A frame that was sent stays in `inflight` until it leaves as a packet; a frame that failed is released back to the pool immediately.
7. `drain_into`: deliver `pending` first — those packets were taken while making room for a later frame and belong to earlier ones — then loop `avcodec_receive_packet` into a zeroed `AVPacket`; on success `release_encoded()` (the front of `inflight`, since `max_b_frames = 0` keeps packets in submission order), move it into `ffmpeg::Packet::empty()` with `av_packet_move_ref`, `set_stream(0)`, `set_time_base(Rational(1, 1_000_000_000))`, call the sink, then drop the packet. `Error::from(ret)` matching `Eof` or `Other { errno: EAGAIN }` ends the loop. After a successful drain following `flush`, `release_all()` frees whatever is still in flight: those surfaces can never become packets.
8. `request_keyframe` sets a flag that `submit` consumes and clears.
9. `flush` sends a null frame (retrying through `pending` on `EAGAIN`) and sets `flushed`.
10. `Drop` frees the codec context, then unrefs the frames buffer and the device buffer.

The surface pool exists because NVENC identifies a D3D11 texture by its pointer and keeps at most four registrations: a new texture per frame fails on frame two or three with `EncodePicture failed: invalid param (8)`. Measured on the RTX 4090 — a fixed pool of 4, 6 or 8 textures encodes indefinitely, replacing them every 2 frames also works, but a fresh texture every frame fails at frame 1 (P010) or 3 (NV12). `D3d11SurfacePool` therefore creates six `RENDER_TARGET` textures up front and stages each frame with `CopyResource`, which never leaves the GPU.

Extend `PipelineError::clone` for the new `EncodeError` variants.

- [ ] **Step 4: Run and verify pass**

Run: `cargo test -p bloop-platform --test d3d11_encode -- --nocapture`
Expected: PASS; `ffmpeg` decodes the remuxed file with empty stderr, the params carry the HDR tags and P010, and a requested keyframe really is a keyframe.

- [ ] **Step 5: Commit**

```bash
git add crates/bloop-core crates/bloop-platform
git commit -m "feat(core): D3D11 NVENC encoder over FFmpeg"
```

---

### Task 7: The save boundary and forced keyframes

**Files:**
- Modify: `crates/bloop-core/src/pipeline.rs`
- Test: `crates/bloop-core/tests/pipeline_rebuild.rs` (extend the existing fakes)

**Interfaces:**
- Consumes: `VideoEncoder::request_keyframe`.
- Produces:
  - `pub fn Pipeline::save_now(&mut self, request: &SaveRequest) -> Result<SavedClip, SaveError>`
  - A sealed session that resumes at the next keyframe, and an idempotent `seal_current(request_key: bool)`.

**Why:** sealing a segment leaves `ClosedSegment` in the session, so today the very next non-key packet fails with "the segment was already finalized". A save would kill the buffer. This is a real bug the review caught; it gets its own task and tests.

- [ ] **Step 1: Write the failing tests**

Extend `pipeline_rebuild.rs`:

```rust
#[test]
fn a_save_seals_the_segment_and_the_next_keyframe_starts_a_new_one() {
    // Feed 3 s of frames. save_now() once. The next non-key packet must be
    // dropped without an error. The next key packet must open a new segment,
    // and a second save_now() must succeed.
}

#[test]
fn sealing_twice_without_new_frames_adds_one_segment() {
    // save_now() twice in a row; the ring grows by one segment, not two.
}

#[test]
fn a_save_asks_the_encoder_for_a_keyframe() {
    // The fake encoder records request_keyframe(); after save_now the next
    // submitted frame is the keyframe that opens the next segment.
}
```

Update the fake encoder to implement `request_keyframe` by forcing its next frame to be a keyframe (set `next_key_ns = i64::MIN` and let `submit` reset it).

- [ ] **Step 2: Run and verify failure**

Run: `cargo test -p bloop-core --test pipeline_rebuild`
Expected: FAIL — no `save_now`, and the post-save write error.

- [ ] **Step 3: Implement**

Add `sealed: bool` to `Session`, set `false` when a session or writer opens.

`seal_current(&mut self, request_key: bool)`:
- if there is no session, or `session.sealed`, return `Ok(())`;
- finalize the writer, push the segment, set `session.sealed = true`;
- if `request_key`, call `session.encoder.request_keyframe()`.

Callers: rotation calls `seal_current(false)` (the packet that triggered rotation is already a keyframe and opens the next writer); `save_now`, `finish_recording` and the colour rebuild call `seal_current(true)` (rebuild drops the session immediately afterwards, so `false` is equivalent, but `true` keeps the rule simple). `discard_current` is unchanged.

`write_packet`:
- if the session is sealed, drop any non-key packet (it belongs to the closed GOP) and return `Ok(())`;
- if sealed and the packet is a keyframe, `open_writer(pts)` and continue;
- otherwise rotate as today when a key packet crosses `segment_ns`.

`open_writer` sets `session.sealed = false`.

`save_now`:

```rust
pub fn save_now(&mut self, request: &SaveRequest) -> Result<SavedClip, SaveError> {
    self.seal_current(true).map_err(save_error)?;
    let saver = &self.saver;
    let ring = &self.ring;
    saver(ring, self.newest_ns, request)
}
```

A save therefore costs at most the encoder's in-flight frames plus the wait for the forced IDR; the new segment starts at that IDR, so the ring keeps a continuous timeline apart from that small gap. A failed save leaves the sealed segment in the ring, and `finish_recording` can retry (R36).

- [ ] **Step 4: Run and verify pass**

Run: `cargo test -p bloop-core --test pipeline_rebuild`
Expected: all rebuild tests plus the three new ones pass.

- [ ] **Step 5: Commit**

```bash
git add crates/bloop-core
git commit -m "fix(core): resume the session at a keyframe after a save"
```

---

### Task 8: The capture source

**Files:**
- Modify: `crates/bloop-platform/src/capture.rs` (pool format by display, `try_next_frame`, `ContentSize`)
- Create: `crates/bloop-platform/src/source.rs` (with module tests for the helpers)
- Modify: `crates/bloop-platform/src/lib.rs` (export `CaptureSource`; add `PlatformError::ContentSize`)
- Modify: `crates/bloop-core/src/pipeline.rs` (`FrameSourceError::FormatChanged`)
- Test: `crates/bloop-platform/tests/capture_source.rs`, module tests in `src/source.rs`

**Interfaces:**
- Consumes: `CaptureSession`, `HdrTransform`, `Converter`, `DeviceHandle`, `FrameSource`, `share_texture`.
- Produces:
  - `pub struct CaptureSource`
  - `impl CaptureSource { pub fn start(display_id: u32, cap_fps: Option<u32>) -> Result<Self, PlatformError>; pub fn device(&self) -> DeviceHandle; pub fn display_size(&self) -> (u32, u32); }`
  - `impl FrameSource for CaptureSource` (`display_color`, `next_frame`, `health_sample`)
  - `pub(crate) fn content_size(pool: (u32, u32), content: Option<SizeInt32>) -> Option<(u32, u32)>`
  - `pub(crate) fn pool_format(color: &ColorInfo) -> DirectXPixelFormat`
  - `pub(crate) fn converter_input(color: &ColorInfo) -> DxgiInput`

- [ ] **Step 1: Write the failing tests**

`tests/capture_source.rs`:

```rust
#[test]
fn a_second_of_capture_produces_frames_in_the_display_format() {
    let mut source = CaptureSource::start(0, Some(30)).expect("capture starts");
    let expected = if source.display_color().is_hdr() {
        GpuFormat::P010
    } else {
        GpuFormat::Nv12
    };
    let mut frames = 0;
    let deadline = Instant::now() + Duration::from_secs(3);
    while frames < 10 && Instant::now() < deadline {
        match source.next_frame().expect("capture is healthy") {
            Some(frame) => {
                assert_eq!(frame.handle.format, expected);
                assert_eq!(frame.handle.width, source.display_size().0);
                assert_eq!(frame.handle.height, source.display_size().1);
                assert!(frame.handle.owner.is_some(), "the frame owns its texture");
                frames += 1;
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(frames >= 10, "only {frames} frames arrived");

    let sample = source.health_sample().expect("a live desktop yields a sample");
    assert_eq!(sample.len(), SAMPLE_W as usize * SAMPLE_H as usize * 4);
    assert!(sample.iter().any(|byte| *byte != 0), "a live desktop is not black");
}
```

Module tests in `source.rs`:

```rust
#[test]
fn content_size_never_stretches_and_refuses_impossible_frames() {
    assert_eq!(content_size((640, 360), Some(size(320, 180))), Some((320, 180)));
    assert_eq!(content_size((640, 360), Some(size(640, 360))), Some((640, 360)));
    assert_eq!(content_size((640, 360), Some(size(1000, 1000))), None);
    assert_eq!(content_size((640, 360), Some(size(0, 180))), None);
    assert_eq!(content_size((640, 360), None), None);
}

#[test]
fn pool_format_follows_the_display() {
    assert_eq!(pool_format(&ColorInfo::sdr_709()), DirectXPixelFormat::B8G8R8A8UIntNormalized);
    assert_eq!(
        pool_format(&ColorInfo::hdr_pq_2020(1000.0)),
        DirectXPixelFormat::R16G16B16A16Float
    );
}

#[test]
fn converter_input_follows_the_display() {
    assert!(matches!(converter_input(&ColorInfo::sdr_709()), DxgiInput::SrgbBgra));
    assert!(matches!(converter_input(&ColorInfo::hdr_pq_2020(1000.0)), DxgiInput::PqRgb10));
}
```

- [ ] **Step 2: Run and verify failure**

Run: `cargo test -p bloop-platform --test capture_source -- --nocapture` and `cargo test -p bloop-platform source::tests`
Expected: FAIL — no `CaptureSource`, no helpers.

- [ ] **Step 3: Implement**

`CaptureSession::start(device: &DeviceHandle, display_id, pool_frames)` picks the pool format with `pool_format(&display.color)`; `describe` reports `ContentSize` (clamped through `content_size`) as the frame's width/height. Add `try_next_frame(&self) -> Result<Option<CapturedFrame>, PlatformError>` (one non-blocking `TryGetNextFrame`; any error means "nothing yet") and keep `next_frame` as the blocking convenience the smoke test uses.

`content_size` accepts only `0 < content <= pool` and returns the content size unchanged; it never scales to the pool. A later frame with a different size is refused, not stretched.

`CaptureSource` owns the `DeviceHandle`, the display id, the cap, and a `RefCell<State>` holding the session, the current colour, the lazily built transform/converter, the content size, the last returned pts, the latest converted texture (for health) and the previous `CapturedFrame` (held so WGC does not recycle its texture before the next blit is queued).

`display_color(&self)` is where the refresh lives, because `Pipeline::tick` calls it before `next_frame` on every tick:

- query `color_of_display` at most once a second;
- if the colour changed, start a new `CaptureSession` first, and only on success swap it in and drop the transform, converter, size, last pts, latest texture and held frame;
- return the current colour.

`next_frame`:

1. loop `session.try_next_frame()`; `None` means `Ok(None)`;
2. on the first frame build the transform (HDR only, with `peak_nits` from `color.peak_nits.unwrap_or(1000.0)`) and the converter (`converter_input(color)`, `GpuFormat::for_color(color)`); a later frame whose size differs returns `FrameSourceError::FormatChanged`;
3. apply the source's frame-rate gate: drop frames whose pts is less than `1e9 / cap_fps` after the last returned one;
4. HDR: `transform.run(source)` then `converter.convert(transform.output())`; SDR: `converter.convert(source)`;
5. keep the converted texture for health, hold the captured frame, and return `Frame { pts_ns, handle: FrameHandle { raw: converted.as_raw(), device: device.pointer(), width, height, format, owner: Some(share_texture(converted)) } }`.

`health_sample` returns `converter.sample_health(latest)` when a converted frame exists, swallowing errors as `None`; the pipeline treats `None` as no sample.

Add a small `fn source_error(error: PlatformError) -> FrameSourceError`: a `Win` error whose HRESULT is `DXGI_ERROR_DEVICE_REMOVED`/`DXGI_ERROR_DEVICE_RESET` becomes `DeviceLost`, everything else becomes `Unavailable`.

Add `FrameSourceError::FormatChanged` with the message "the frame size or format is not the one the session was built for".

- [ ] **Step 4: Run and verify pass**

Run: `cargo test -p bloop-platform --test capture_source -- --nocapture`
Expected: PASS on the HDR display; at least 10 P010 frames, each owning its texture, and a non-zero health sample.

- [ ] **Step 5: Commit**

```bash
git add crates/bloop-core crates/bloop-platform
git commit -m "feat(platform): WGC HDR capture source with GPU conversion"
```

---

### Task 9: The headless CLI, end to end

**Files:**
- Create: `crates/bloop-cli/Cargo.toml`
- Create: `crates/bloop-cli/src/main.rs`
- Create: `crates/bloop-cli/tests/end_to_end.rs`
- Modify: `Cargo.toml` (workspace member)

**Interfaces:**
- Consumes: `CaptureSource`, `D3d11Encoder`, `probe_encoder`, `EncoderKind::is_nvenc`, `save_clip`, `SegmentWriter`, `HotkeyListener`, `Pipeline`, `Pipeline::save_now`.
- Produces: the binary `bloop` with `--headless --display <id> --replay <seconds> --out <dir> --simulate-save-after <seconds> --seconds <seconds> --fps <cap>`.

- [ ] **Step 1: Write the failing test**

`tests/end_to_end.rs`:

```rust
#[test]
fn ten_seconds_of_capture_yields_a_playable_hdr_clip() {
    let out = temp_dir("e2e");
    let status = Command::new(env!("CARGO_BIN_EXE_bloop"))
        .args(["--headless", "--display", "0", "--replay", "10", "--out"])
        .arg(&out)
        .args(["--simulate-save-after", "12", "--seconds", "15", "--fps", "30"])
        .status()
        .expect("bloop runs");
    assert!(status.success());

    // exactly one .mkv in `out`
    let probe = ffprobe_json(&clips[0]);

    // The plan snaps the clip start back to the newest keyframe at or before
    // `newest - replay`, so a 10 s request yields 10 s plus up to one 1 s GOP.
    let duration: f64 = probe["format"]["duration"].as_str().unwrap().parse().unwrap();
    assert!(
        (9.9..=11.1).contains(&duration),
        "clip is {duration}s, wanted 10 s plus at most one keyframe interval"
    );

    let display_is_hdr = list_displays()
        .iter()
        .any(|display| display.id == 0 && display.color.is_hdr());
    let expected_trc = if display_is_hdr { "smpte2084" } else { "bt709" };
    assert_eq!(probe["streams"][0]["color_transfer"], expected_trc);

    let decode = Command::new(ffmpeg())
        .args(["-v", "error", "-i"])
        .arg(&clips[0])
        .args(["-f", "null", "-"])
        .output()
        .unwrap();
    assert_eq!(decode.status.code(), Some(0));
    assert!(decode.stderr.is_empty(), "decode errors: {}", String::from_utf8_lossy(&decode.stderr));
}
```

Helpers: `ffmpeg()` returns `%FFMPEG_DIR%\bin\ffmpeg.exe`, `ffprobe_json` runs `ffprobe -v error -print_format json -show_format -show_streams <path>` and parses with `serde_json` (add it as a dev-dependency of `bloop-cli`), `temp_dir` mirrors the other integration tests.

`MIN_REPLAY_NS` is 10 s, hence `--replay 10`; saving at 12 s leaves a full 10 s window and 3 s of post-save buffering to prove the session resumed.

- [ ] **Step 2: Run and verify failure**

Run: `cargo test -p bloop-cli --test end_to_end -- --nocapture`
Expected: FAIL — binary not found.

- [ ] **Step 3: Implement `main.rs`**

Parse the flags by hand (no clap). The `[[bin]]` name is `bloop` (needed for `CARGO_BIN_EXE_bloop`). Build, in order:

```rust
let source = CaptureSource::start(display, cap_fps)?;
let color = source.display_color();
let kind = probe_encoder(&color);
match kind {
    Some(kind) if kind.is_nvenc() => {}
    Some(kind) => {
        eprintln!("the D3D11 capture path supports NVENC only; this machine offered {kind:?}");
        return exit(1);
    }
    None => {
        eprintln!("no encoder can record this display; refusing to write an SDR clip");
        return exit(1);
    }
}
let device = source.device();
let parts = PipelineParts {
    source: Box::new(source),
    encoder_factory: Box::new({
        let device = device.clone();
        move |cfg| {
            let kind = probe_encoder(&cfg.color).ok_or(EncodeError::NoEncoder)?;
            Ok(Box::new(D3d11Encoder::new(device.lease(), kind, cfg)?) as Box<dyn VideoEncoder>)
        }
    }),
    segment_factory: Box::new(|path, cfg| {
        Ok(Box::new(SegmentWriter::create(path.to_path_buf(), cfg.clone())?) as Box<dyn SegmentFile>)
    }),
    saver: Box::new(save_clip),
};
let mut pipeline = Pipeline::start(
    PipelineConfig {
        display_id: display,
        replay_ns: replay_s as i64 * 1_000_000_000,
        output_dir: out.clone(),
        buffer_dir: out.join("buffer"),
        keyframe_interval_s: 1,
        bitrate_bps: 40_000_000,
        cap_fps,
        segment_ns: DEFAULT_SEGMENT_NS,
    },
    parts,
)?;
```

`source.display_color()` needs `use bloop_core::pipeline::FrameSource;` in scope because it is a trait method.

Start the hotkey listener with the default binds (`f13` save, `f14` record). If it cannot start, print a warning and continue: `--simulate-save-after` still exercises the save path. Keep the listener alive for the whole run.

The loop, until `--seconds` elapses:

- `pipeline.tick()`; on `Dropped` sleep 1 ms; on any error print and exit non-zero;
- `receiver.try_recv()`: `Action::SaveClip` calls `pipeline.save_now(&SaveRequest { replay_ns, dest_dir: out.clone(), filename_stem: format!("clip-{millis}") })`; `Action::ToggleRecording` calls `set_recording`/`finish_recording`;
- `--simulate-save-after` fires the same `SaveClip` handler once, at that elapsed time;
- print one line per second:

```
state=buffering health=ok captured=1800 delivered=1794 dropped_cap=6 dropped_stall=0
```

- and on save:

```
saved=<path> duration_ns=10000000000 color=hdr truncated=false
```

The source gate means `captured` counts frames handed on by the source, not every raw WGC delivery; note that in `--help`. Exit non-zero on any `PipelineError` or `SaveError`. `--simulate-save-after` is a test-only convenience documented in `--help`.

- [ ] **Step 4: Run and verify pass**

Run: `cargo test -p bloop-cli --test end_to_end -- --nocapture`
Expected: PASS; one clip, 10 s plus at most one keyframe interval, HDR tags on an HDR display, clean decode.

- [ ] **Step 5: Manual colour verification (M0 exit)**

Record 20 s of a game on the HDR display (`--seconds 20 --simulate-save-after 15 --replay 10`), save, and watch the clip beside the game in an HDR-aware player. Put the outcome in the commit message: `matches`, or the specific difference. If it does not match, stop and re-plan before any further feature work.

- [ ] **Step 6: Commit**

```bash
git add crates/bloop-cli Cargo.toml
git commit -m "feat(cli): headless HDR capture, save, and M0 colour verification"
```

---

## Follow-on work this plan deliberately leaves out

- Surface pooling (the converter allocates a P010/NV12 texture per frame, and NVENC re-registers an input resource per frame; pool only when profiling shows it matters).
- The tonemap-at-capture fallback §7.2 allows for GPUs with no 10-bit encoder. M0 refuses instead; the fallback needs a tonemap curve, a per-clip SDR marker in the library, and a UI warning, and none of that belongs in a spike.
- HDR10 mastering-display and content-light metadata (the tags are correct; static metadata is a separate export concern).
- SDR export/tonemap (the recorded SDR white level is the input to it), audio, the library and the Tauri UI.
- Multi-GPU laptops with a cross-adapter share (the design's "best effort, documented" case) and adapter selection by display.
- AMF and QuickSync D3D11 encoders; this plan implements NVENC only and refuses the rest clearly.
- WCG SDR displays that compose in FP16 scRGB (`RGB_FULL_G10_NONE_P709`); they are currently refused as unreadable, which is honest but limits WCG SDR users.
- Folding the source's pre-gate drops into the pipeline counters.
- Rebuilding on a live content-size change (a windowed resize currently returns `FormatChanged`).

## Execution

Two execution options:

1. **Subagent-driven (recommended)** — dispatch a fresh subagent per task, review between tasks, fast iteration.
2. **Inline execution** — execute tasks in this session with checkpoints for review.
