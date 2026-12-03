//! The converter is the only thing that turns an RGB surface into the 4:2:0
//! layout NVENC takes, so these tests check the matrices and the range
//! conventions the encoder will stamp, not just "it produced something".
//!
//! The BT.2020 expectations below were checked against FFmpeg: a full-range
//! `gbrp10le` red scaled with `out_color_matrix=bt2020nc` gives `Y=295 U=387
//! V=961`, which is `2(1-Kb)` and `2(1-Kr)` applied to `0.2627 / 0.6780 /
//! 0.0593` and not the BT.709 denominators.

use windows::core::Interface;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};

use bloop_core::encode::GpuFormat;
use bloop_platform::hdr::{master_pq, pq_encode};
use bloop_platform::{Converter, DeviceHandle, DxgiInput};

const WIDTH: u32 = 8;
const HEIGHT: u32 = 8;

/// SDR black is studio-range black in NV12: Y 16, chroma 128. A full-range
/// conversion here would make the SDR master darker than the desktop.
#[test]
fn black_nv12_is_limited_range_black() {
    let device = DeviceHandle::get().expect("a device");
    let mut converter =
        Converter::new(&device, DxgiInput::SrgbBgra, GpuFormat::Nv12, WIDTH, HEIGHT)
            .expect("an SDR converter");
    let source = bgra_texture(&device, [0, 0, 0, 255]);
    let output = converter.convert(&source).expect("conversion runs");
    let image = read_nv12(&device, &output);

    let y = image.y(0, 0);
    assert!((14..=20).contains(&y), "luma {y} is not studio black");
    let (u, v) = image.uv(0, 0);
    assert!(
        (120..=136).contains(&u) && (120..=136).contains(&v),
        "chroma {u}/{v} is not neutral"
    );
}

/// PQ white (code 1023 on all channels) is studio-range white in P010.
#[test]
fn white_p010_is_limited_range_white() {
    let device = DeviceHandle::get().expect("a device");
    let mut converter = Converter::new(&device, DxgiInput::PqRgb10, GpuFormat::P010, WIDTH, HEIGHT)
        .expect("an HDR converter");
    let source = rgb10_texture(&device, [1023, 1023, 1023]);
    let output = converter.convert(&source).expect("conversion runs");
    let image = read_p010(&device, &output);

    let y = image.y(0, 0);
    assert!((920..=940).contains(&y), "luma {y} is not studio white");
    let (u, v) = image.uv(0, 0);
    assert!(
        (490..=534).contains(&u) && (490..=534).contains(&v),
        "chroma {u}/{v} is not neutral"
    );
}

/// A PQ-encoded 2020 red has known Y/Cb/Cr codes under BT.2100 non-constant
/// luminance; anything far from them means the converter used the wrong matrix,
/// the wrong denominators or the wrong range.
#[test]
fn pure_red_p010_lands_on_the_2020_red_coordinate() {
    let device = DeviceHandle::get().expect("a device");
    let mut converter = Converter::new(&device, DxgiInput::PqRgb10, GpuFormat::P010, WIDTH, HEIGHT)
        .expect("an HDR converter");
    let red = (pq_encode(1000.0) * 1023.0).round() as u32;
    let source = rgb10_texture(&device, [red, 0, 0]);
    let output = converter.convert(&source).expect("conversion runs");
    let image = read_p010(&device, &output);

    // BT.2020 non-constant luminance: Y = Kr R + Kg G + Kb B, and the chroma
    // denominators are 2(1 - Kb) and 2(1 - Kr).
    let (kr, kb) = (0.2627_f32, 0.0593_f32);
    let r = pq_encode(1000.0);
    let y = kr * r;
    let want_y = (64.0 + 876.0 * y).round() as i32;
    let want_cb = (512.0 + 896.0 * (0.0 - y) / (2.0 * (1.0 - kb))).round() as i32;
    let want_cr = (512.0 + 896.0 * (r - y) / (2.0 * (1.0 - kr))).round() as i32;

    let got_y = image.y(0, 0) as i32;
    let (got_cb, got_cr) = image.uv(0, 0);
    for (got, want, name) in [
        (got_y, want_y, "Y"),
        (got_cb as i32, want_cb, "Cb"),
        (got_cr as i32, want_cr, "Cr"),
    ] {
        assert!(
            (got - want).abs() <= 8,
            "{name} is {got}, expected about {want}"
        );
    }
}

/// A black surface samples as black through the health path, so a session that
/// is idle is not mistaken for a session that is playing.
#[test]
fn health_sample_of_a_black_surface_is_all_zero() {
    let device = DeviceHandle::get().expect("a device");
    let mut converter =
        Converter::new(&device, DxgiInput::SrgbBgra, GpuFormat::Nv12, WIDTH, HEIGHT)
            .expect("an SDR converter");
    let source = bgra_texture(&device, [0, 0, 0, 255]);
    let sample = converter.sample_health(&source).expect("a health sample");

    assert_eq!(sample.len(), 64 * 36 * 4, "the sample is 64x36 BGRA");
    for (index, value) in sample.iter().enumerate() {
        if index % 4 == 3 {
            continue;
        }
        assert!(*value <= 2, "byte {index} is {value}, not black");
    }
}

/// The same path with a bright surface must not report black, or the health
/// check would call a working capture frozen.
#[test]
fn health_sample_of_a_white_surface_is_not_zero() {
    let device = DeviceHandle::get().expect("a device");
    let mut converter =
        Converter::new(&device, DxgiInput::SrgbBgra, GpuFormat::Nv12, WIDTH, HEIGHT)
            .expect("an SDR converter");
    let source = bgra_texture(&device, [255, 255, 255, 255]);
    let sample = converter.sample_health(&source).expect("a health sample");

    assert_eq!(sample.len(), 64 * 36 * 4);
    assert!(
        sample.iter().step_by(4).any(|value| *value > 128),
        "white must not sample as black"
    );

    // Repeated sampling reuses the staging texture and returns the same bytes.
    let second = converter
        .sample_health(&source)
        .expect("second health sample");
    assert_eq!(second, sample);
}

/// Output surfaces are pooled once released, while any surface whose handle or
/// owner is still held remains untouched.
#[test]
fn converter_reuses_released_surface_and_preserves_in_flight_ones() {
    let device = DeviceHandle::get().expect("a device");
    let mut converter =
        Converter::new(&device, DxgiInput::SrgbBgra, GpuFormat::Nv12, WIDTH, HEIGHT)
            .expect("an SDR converter");
    let source = bgra_texture(&device, [0, 0, 0, 255]);

    let first = converter.convert(&source).expect("first conversion");
    let first_ptr = first.as_raw();
    drop(first);

    let second = converter.convert(&source).expect("second conversion");
    assert_eq!(
        second.as_raw(),
        first_ptr,
        "a released surface must be recycled instead of allocating per frame"
    );

    // Holding either the surface or its extracted owner keeps the slot busy.
    let owner = second.into_owner();
    let third = converter.convert(&source).expect("third conversion");
    assert_ne!(
        third.as_raw(),
        first_ptr,
        "an in-flight surface must never be overwritten while its owner is alive"
    );

    drop(owner);
    drop(third);
    let fourth = converter.convert(&source).expect("fourth conversion");
    assert_eq!(fourth.as_raw(), first_ptr);
}

#[test]
fn scrgb_fp16_fused_p010_matches_master_pq() {
    let device = DeviceHandle::get().expect("a device");
    let mut converter = Converter::new_with_peak_nits(
        &device,
        DxgiInput::ScrgbFp16,
        GpuFormat::P010,
        WIDTH,
        HEIGHT,
        1000.0,
    )
    .expect("a fused scRGB HDR converter");

    // 1.0 scRGB white = 80 nits PQ.
    let white_src = fp16_texture(&device, WIDTH, HEIGHT, [1.0, 1.0, 1.0, 1.0]);
    let white_out = converter.convert(&white_src).expect("convert white");
    let white_img = read_p010(&device, &white_out);
    let pq_white = master_pq([1.0, 1.0, 1.0], 1000.0)[0];
    let want_y_white = (64.0 + 876.0 * pq_white).round() as i32;
    assert!(
        (white_img.y(0, 0) as i32 - want_y_white).abs() <= 4,
        "1.0 scRGB white Y={}, expected ~{}",
        white_img.y(0, 0),
        want_y_white
    );
    drop(white_out);

    // Pure BT.709 red at 12.5 scRGB (= 1000 nits) through BT.2087 matrix + PQ + P010.
    let red_src = fp16_texture(&device, WIDTH, HEIGHT, [12.5, 0.0, 0.0, 1.0]);
    let red_out = converter.convert(&red_src).expect("convert red");
    let red_img = read_p010(&device, &red_out);
    let pq_red = master_pq([12.5, 0.0, 0.0], 1000.0);
    let (kr, kg, kb) = (0.2627_f32, 0.6780_f32, 0.0593_f32);
    let y = kr * pq_red[0] + kg * pq_red[1] + kb * pq_red[2];
    let want_y = (64.0 + 876.0 * y).round() as i32;
    let want_cb = (512.0 + 896.0 * (pq_red[2] - y) / (2.0 * (1.0 - kb))).round() as i32;
    let want_cr = (512.0 + 896.0 * (pq_red[0] - y) / (2.0 * (1.0 - kr))).round() as i32;
    let got_y = red_img.y(0, 0) as i32;
    let (got_cb, got_cr) = red_img.uv(0, 0);
    for (got, want, name) in [
        (got_y, want_y, "Y"),
        (got_cb as i32, want_cb, "Cb"),
        (got_cr as i32, want_cr, "Cr"),
    ] {
        assert!(
            (got - want).abs() <= 8,
            "{name} is {got}, expected about {want}"
        );
    }
    drop(red_out);

    // NaN and negative values clamp to studio black (Y=64).
    let bad_src = fp16_texture(&device, WIDTH, HEIGHT, [f32::NAN, -5.0, -1.0, 1.0]);
    let bad_out = converter.convert(&bad_src).expect("convert poisoned");
    let bad_img = read_p010(&device, &bad_out);
    assert!(
        (60..=68).contains(&bad_img.y(0, 0)),
        "poisoned scRGB Y={} did not clamp to studio black",
        bad_img.y(0, 0)
    );
}

#[test]
fn sdr_video_processor_nv12_matches_bt709_studio_range() {
    const W: u32 = 64;
    const H: u32 = 64;
    let device = DeviceHandle::get().expect("a device");
    let mut converter = Converter::new(&device, DxgiInput::SrgbBgra, GpuFormat::Nv12, W, H)
        .expect("an SDR converter");
    assert!(
        converter.uses_video_processor(),
        "expected 64x64 SDR converter to use hardware ID3D11VideoProcessor"
    );

    let black = bgra_texture_sized(&device, W, H, [0, 0, 0, 255]);
    let black_out = converter.convert(&black).expect("convert black");
    let black_img = Nv12(read_back_sized(&device, &black_out, DXGI_FORMAT_NV12, W, H));
    assert!((14..=20).contains(&black_img.y(0, 0)), "black Y={}", black_img.y(0, 0));
    let (bu, bv) = black_img.uv(0, 0);
    assert!((122..=134).contains(&bu) && (122..=134).contains(&bv), "black UV={bu}/{bv}");
    drop(black_out);

    let white = bgra_texture_sized(&device, W, H, [255, 255, 255, 255]);
    let white_out = converter.convert(&white).expect("convert white");
    let white_img = Nv12(read_back_sized(&device, &white_out, DXGI_FORMAT_NV12, W, H));
    assert!((231..=239).contains(&white_img.y(0, 0)), "white Y={}", white_img.y(0, 0));
    drop(white_out);

    // Pure BT.709 red (BGRA = [0, 0, 255, 255]):
    // Y ≈ 16 + 219 * 0.2126 = 62.6, Cb ≈ 128 - 224 * 0.2126 / 1.8556 = 102.3, Cr ≈ 240.
    let red = bgra_texture_sized(&device, W, H, [0, 0, 255, 255]);
    let red_out = converter.convert(&red).expect("convert red");
    let red_img = Nv12(read_back_sized(&device, &red_out, DXGI_FORMAT_NV12, W, H));
    let (ru, rv) = red_img.uv(0, 0);
    assert!((55..=70).contains(&red_img.y(0, 0)), "red Y={}", red_img.y(0, 0));
    assert!((96..=108).contains(&ru), "red Cb={ru}");
    assert!((232..=248).contains(&rv), "red Cr={rv}");
}

// --- helpers --------------------------------------------------------------

fn bgra_texture(device: &DeviceHandle, bgra: [u8; 4]) -> ID3D11Texture2D {
    bgra_texture_sized(device, WIDTH, HEIGHT, bgra)
}

fn bgra_texture_sized(
    device: &DeviceHandle,
    width: u32,
    height: u32,
    bgra: [u8; 4],
) -> ID3D11Texture2D {
    let row: Vec<u8> = bgra
        .iter()
        .copied()
        .cycle()
        .take((width * 4) as usize)
        .collect();
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..height {
        pixels.extend_from_slice(&row);
    }
    upload_sized(device, DXGI_FORMAT_B8G8R8A8_UNORM, width, height, &pixels, width * 4)
}

fn fp16_texture(
    device: &DeviceHandle,
    width: u32,
    height: u32,
    texel: [f32; 4],
) -> ID3D11Texture2D {
    let mut bytes = Vec::with_capacity((width * height * 8) as usize);
    for _ in 0..(width * height) {
        for ch in texel {
            bytes.extend_from_slice(&to_half(ch).to_le_bytes());
        }
    }
    upload_sized(device, DXGI_FORMAT_R16G16B16A16_FLOAT, width, height, &bytes, width * 8)
}

fn to_half(value: f32) -> u16 {
    if value.is_nan() {
        return 0x7e00;
    }
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mantissa = bits & 0x7f_ffff;
    if exponent <= 0 {
        return sign;
    }
    if exponent >= 0x1f {
        return sign | 0x7c00;
    }
    sign | ((exponent as u16) << 10) | (mantissa >> 13) as u16
}

fn rgb10_texture(device: &DeviceHandle, rgb: [u32; 3]) -> ID3D11Texture2D {
    let value = (rgb[0] & 0x3ff) | ((rgb[1] & 0x3ff) << 10) | ((rgb[2] & 0x3ff) << 20) | (3 << 30);
    let row: Vec<u8> = std::iter::repeat_n(value, WIDTH as usize)
        .flat_map(|texel| texel.to_le_bytes())
        .collect();
    let mut pixels = Vec::with_capacity((WIDTH * HEIGHT * 4) as usize);
    for _ in 0..HEIGHT {
        pixels.extend_from_slice(&row);
    }
    upload(device, DXGI_FORMAT_R10G10B10A2_UNORM, &pixels, WIDTH * 4)
}

fn upload(device: &DeviceHandle, format: DXGI_FORMAT, bytes: &[u8], pitch: u32) -> ID3D11Texture2D {
    upload_sized(device, format, WIDTH, HEIGHT, bytes, pitch)
}

fn upload_sized(
    device: &DeviceHandle,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
    bytes: &[u8],
    pitch: u32,
) -> ID3D11Texture2D {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | windows::Win32::Graphics::Direct3D11::D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr().cast(),
        SysMemPitch: pitch,
        SysMemSlicePitch: 0,
    };

    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: the description and the initial data describe the same buffer,
    // which outlives the call.
    unsafe {
        device
            .d3d_device()
            .CreateTexture2D(&desc, Some(&initial), Some(&mut texture))
            .expect("create a source texture");
    }
    texture.expect("a source texture")
}

/// A copy of the surface's planes in system memory, plus the luma row pitch.
struct Planes {
    bytes: Vec<u8>,
    pitch: u32,
    height: u32,
}

fn read_back(device: &DeviceHandle, texture: &ID3D11Texture2D, format: DXGI_FORMAT) -> Planes {
    read_back_sized(device, texture, format, WIDTH, HEIGHT)
}

fn read_back_sized(
    device: &DeviceHandle,
    texture: &ID3D11Texture2D,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
) -> Planes {
    let context = unsafe { device.d3d_device().GetImmediateContext() }.expect("a context");
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: the description is complete and the out-parameter is valid.
    unsafe {
        device
            .d3d_device()
            .CreateTexture2D(&desc, None, Some(&mut staging))
            .expect("create a staging texture");
    }
    let staging = staging.expect("a staging texture");

    let mut mapped = Default::default();
    // SAFETY: both textures have the same size and format; the staging texture
    // allows reads, and `mapped` is untouched until the call fills it.
    unsafe {
        context.CopyResource(&staging, texture);
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .expect("map the staging texture");
    }

    let pitch = mapped.RowPitch;
    let height = desc.Height;
    let bytes = (pitch * (height + height / 2)) as usize;

    // SAFETY: the mapping covers the plane rows read here, and it is unmapped
    // before this function returns.
    let mut copy = vec![0u8; bytes];
    unsafe {
        std::ptr::copy_nonoverlapping(mapped.pData.cast::<u8>(), copy.as_mut_ptr(), bytes);
        context.Unmap(&staging, 0);
    }

    Planes {
        bytes: copy,
        pitch,
        height,
    }
}

fn read_nv12(device: &DeviceHandle, texture: &ID3D11Texture2D) -> Nv12 {
    Nv12(read_back(device, texture, DXGI_FORMAT_NV12))
}

fn read_p010(device: &DeviceHandle, texture: &ID3D11Texture2D) -> P010 {
    P010(read_back(device, texture, DXGI_FORMAT_P010))
}

struct Nv12(Planes);

impl Nv12 {
    fn y(&self, x: u32, y: u32) -> u8 {
        self.0.bytes[(y * self.0.pitch + x) as usize]
    }

    fn uv(&self, x: u32, y: u32) -> (u8, u8) {
        let base = (self.0.pitch * self.0.height) as usize;
        let offset = base + (y / 2 * self.0.pitch + (x / 2) * 2) as usize;
        (self.0.bytes[offset], self.0.bytes[offset + 1])
    }
}

struct P010(Planes);

impl P010 {
    /// The ten bits of a P010 sample live in the top bits of each word.
    fn y(&self, x: u32, y: u32) -> u16 {
        let offset = (y * self.0.pitch + x * 2) as usize;
        u16::from_le_bytes([self.0.bytes[offset], self.0.bytes[offset + 1]]) >> 6
    }

    fn uv(&self, x: u32, y: u32) -> (u16, u16) {
        let base = (self.0.pitch * self.0.height) as usize;
        let offset = base + (y / 2 * self.0.pitch + (x / 2) * 4) as usize;
        let u = u16::from_le_bytes([self.0.bytes[offset], self.0.bytes[offset + 1]]) >> 6;
        let v = u16::from_le_bytes([self.0.bytes[offset + 2], self.0.bytes[offset + 3]]) >> 6;
        (u, v)
    }
}
