//! The GPU transform has to agree with `master_pq` exactly: it is the same
//! maths, the shader is just the version that runs over a whole frame.

use windows::Win32::Graphics::Direct3D11::{
    ID3D11DeviceContext, ID3D11Texture2D, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_MAP_READ, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};

use bloop_platform::hdr::{master_pq, pq_encode};
use bloop_platform::{DeviceHandle, HdrTransform};

/// A 1.0 scRGB patch is 80 nits, and 80 nits has one PQ code; the transform must
/// produce it without consulting the desktop's SDR white level.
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
        assert!(
            (channel as i32 - expected).abs() <= 2,
            "{channel} vs {expected}"
        );
    }
    // The format's alpha is two bits wide, not ten, so 1.0 is the maximum code.
    assert_eq!(a, 3, "R10G10B10A2 alpha is two bits");
}

/// A pure 709 primary must land on its BT.2020 code, which is what proves the
/// matrix in the shader is the transpose and not the matrix itself.
#[test]
fn pure_red_moves_to_the_2020_red_coordinate() {
    let device = DeviceHandle::get().expect("a D3D11 device");
    let mut transform = HdrTransform::new(&device, 4, 4, 1000.0).expect("transform compiles");
    let source = fp16_texture(&device, 4, 4, [1.0, 0.0, 0.0, 1.0]);
    transform.run(&source).expect("transform runs");
    let [r, g, b, _] = read_rgb10(&device, transform.output());

    let expected = master_pq([1.0, 0.0, 0.0], 1000.0).map(|code| (code * 1023.0).round() as i32);
    for (channel, want) in [(r, expected[0]), (g, expected[1]), (b, expected[2])] {
        assert!((channel as i32 - want).abs() <= 3, "{channel} vs {want}");
    }
    assert!(r > g && g > b, "red must stay dominant in BT.2020");
}

/// Poisoned texels must not reach the encoder: NaN is black, negative is black,
/// and infinity (what FP16 stores for 1e9) clamps to the display peak.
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
        assert_eq!(a, 3, "R10G10B10A2 alpha is two bits");
        for (channel, want) in [(r, expected[0]), (g, expected[1]), (b, expected[2])] {
            assert!(
                (channel as i32 - want).abs() <= 2,
                "texel {texel:?}: {channel} vs {want}"
            );
        }
    }
}

/// Every texel of the frame is written, not only the first one: a shader that
/// sampled a single position would leave the rest of a real frame black.
#[test]
fn the_whole_surface_is_written() {
    let device = DeviceHandle::get().expect("a D3D11 device");
    let mut transform = HdrTransform::new(&device, 6, 4, 1000.0).expect("transform compiles");
    let source = fp16_texture(&device, 6, 4, [2.5, 2.5, 2.5, 1.0]);
    transform.run(&source).expect("transform runs");

    let expected = (master_pq([2.5; 3], 1000.0)[0] * 1023.0).round() as i32;
    for (x, y, value) in read_all_rgb10(&device, transform.output()) {
        let r = (value & 0x3ff) as i32;
        assert!(
            (r - expected).abs() <= 2,
            "texel ({x}, {y}) is {r}, expected {expected}"
        );
    }
}

// --- test helpers ---------------------------------------------------------

fn fp16_texture(
    device: &DeviceHandle,
    width: u32,
    height: u32,
    texel: [f32; 4],
) -> ID3D11Texture2D {
    let mut texels = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        for channel in texel {
            texels.push(to_half(channel));
        }
    }

    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let initial = D3D11_SUBRESOURCE_DATA {
        pSysMem: texels.as_ptr().cast(),
        SysMemPitch: width * 8,
        SysMemSlicePitch: 0,
    };

    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: the description and the initial data describe the same buffer,
    // which outlives the call.
    unsafe {
        device
            .d3d_device()
            .CreateTexture2D(&desc, Some(&initial), Some(&mut texture))
            .expect("create an FP16 source texture");
    }
    texture.expect("a source texture")
}

fn read_rgb10(device: &DeviceHandle, texture: &ID3D11Texture2D) -> [u32; 4] {
    let (_, _, value) = read_all_rgb10(device, texture)
        .into_iter()
        .next()
        .expect("at least one texel");
    [
        value & 0x3ff,
        (value >> 10) & 0x3ff,
        (value >> 20) & 0x3ff,
        value >> 30,
    ]
}

fn read_all_rgb10(device: &DeviceHandle, texture: &ID3D11Texture2D) -> Vec<(u32, u32, u32)> {
    let context = unsafe { device.d3d_device().GetImmediateContext() }.expect("a context");

    let mut source = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: `texture` is live and the call only fills the description.
    unsafe { texture.GetDesc(&mut source) };

    let staging = D3D11_TEXTURE2D_DESC {
        Width: source.Width,
        Height: source.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_R10G10B10A2_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };

    let mut copy: Option<ID3D11Texture2D> = None;
    // SAFETY: the description is complete and the out-parameter is valid.
    unsafe {
        device
            .d3d_device()
            .CreateTexture2D(&staging, None, Some(&mut copy))
            .expect("create a staging texture");
    }
    let copy = copy.expect("a staging texture");

    // SAFETY: both textures have the same size and format, and the source is not
    // being written while the copy runs on this context.
    unsafe {
        context.CopyResource(&copy, texture);
        read_back(&context, &copy, source.Width, source.Height)
    }
}

unsafe fn read_back(
    context: &ID3D11DeviceContext,
    copy: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Vec<(u32, u32, u32)> {
    let mut mapped = Default::default();
    // SAFETY: the staging texture allows read access, and `mapped` is untouched
    // until the call fills it.
    unsafe {
        context
            .Map(copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .expect("map the staging texture");
    }

    let mut texels = Vec::with_capacity((width * height) as usize);
    // SAFETY: the mapping covers a row pitch by height block of texels, which is
    // exactly the region read here.
    unsafe {
        for y in 0..height {
            let row = mapped
                .pData
                .cast::<u8>()
                .add((y * mapped.RowPitch) as usize);
            for x in 0..width {
                let value = row.cast::<u32>().add(x as usize).read_unaligned();
                texels.push((x, y, value));
            }
        }
        context.Unmap(copy, 0);
    }
    texels
}

/// The resources this file names but never uses directly, only as bounds.
/// IEEE binary32 to binary16, enough for the exact values these tests use.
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
