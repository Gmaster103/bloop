//! Colour math for the HDR capture path, on the CPU.
//!
//! The GPU shader in [`HdrTransform`](crate::HdrTransform) and these functions
//! must agree: the shader is a transcription of [`master_pq`], and the tests
//! here are the reference the GPU tests compare against.
//!
//! The HDR composition bloop captures is absolute scRGB: `1.0` is always
//! [`SCRGB_WHITE_NITS`], regardless of where the user put the desktop's SDR
//! white slider. The slider moves where SDR white sits *in* that scale; it must
//! never be applied again as a capture gain.

use windows::Win32::Graphics::Direct3D::Fxc::{D3DCompile, D3DCOMPILE_OPTIMIZATION_LEVEL3};
use windows::Win32::Graphics::Direct3D::{ID3DBlob, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11PixelShader, ID3D11RenderTargetView, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_SAMPLE_DESC};

use crate::device::DeviceHandle;
use crate::PlatformError;

/// The scRGB reference white: `1.0` in an HDR capture is 80 nits.
pub const SCRGB_WHITE_NITS: f32 = 80.0;

/// The peak light level the PQ encoding can carry.
const PQ_MAX_NITS: f32 = 10_000.0;

/// ST.2084 constants.
const PQ_M1: f32 = 0.159_301_76;
const PQ_M2: f32 = 78.843_75;
const PQ_C1: f32 = 0.835_937_5;
const PQ_C2: f32 = 18.851_563;
const PQ_C3: f32 = 18.687_5;

/// Rec. ITU-R BT.2087: BT.709 RGB to BT.2020 RGB.
const BT709_TO_BT2020: [[f32; 3]; 3] = [
    [0.627_404, 0.329_283, 0.043_313],
    [0.069_097, 0.919_540, 0.011_362],
    [0.016_391, 0.088_013, 0.895_596],
];

/// Encode absolute linear light, in nits, as an ST.2084 (PQ) signal.
///
/// `NaN` becomes black, negatives become black, and anything above 10 000 nits
/// saturates: a poisoned sample must never reach the encoder.
pub fn pq_encode(linear_nits: f32) -> f32 {
    let normalised = sanitise(linear_nits).min(PQ_MAX_NITS) / PQ_MAX_NITS;
    let powered = normalised.powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * powered) / (1.0 + PQ_C3 * powered)).powf(PQ_M2)
}

/// Convert BT.709 linear RGB to BT.2020 linear RGB.
pub fn bt709_to_bt2020(rgb: [f32; 3]) -> [f32; 3] {
    BT709_TO_BT2020.map(|row| row[0] * rgb[0] + row[1] * rgb[1] + row[2] * rgb[2])
}

/// scRGB to linear BT.709 light, in nits, clamped to what the display can show.
///
/// The peak is the display's own maximum luminance: light above it is not
/// visible on that panel, so carrying it into the master would be inventing
/// highlights the user never saw.
pub fn master_linear(scrgb: [f32; 3], peak_nits: f32) -> [f32; 3] {
    let peak = if peak_nits.is_finite() && peak_nits > 0.0 {
        peak_nits
    } else {
        PQ_MAX_NITS
    };

    scrgb.map(|component| (sanitise(component) * SCRGB_WHITE_NITS).min(peak))
}

/// The whole capture transform: scRGB to PQ-encoded BT.2020 codes in `0..=1`.
pub fn master_pq(scrgb: [f32; 3], peak_nits: f32) -> [f32; 3] {
    bt709_to_bt2020(master_linear(scrgb, peak_nits)).map(pq_encode)
}

/// Clamp a sample to a finite, non-negative value, turning `NaN` into black.
fn sanitise(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.max(0.0)
    }
}

// --- the GPU transform ----------------------------------------------------

/// The vertex shader: one triangle that covers the whole render target.
const VERTEX_HLSL: &str = r#"
float4 VS(uint id : SV_VertexID) : SV_Position {
    float2 p = float2((id << 1) & 2, id & 2);
    return float4(p * float2(2, -2) + float2(-1, 1), 0, 1);
}
"#;

/// The pixel shader, a transcription of [`master_pq`].
///
/// The `float3x3` literal is the *transpose* of the BT.2087 matrix, because
/// HLSL's `mul(row_vector, M)` gives `dot(v, column j)`. Transposed, column `j`
/// of the literal is row `j` of the matrix, so this is the same transform
/// [`bt709_to_bt2020`] applies.
const PIXEL_HLSL: &str = r#"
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
"#;

/// The shader's constant buffer, in the order the HLSL declares it.
#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    gain: f32,
    peak_nits: f32,
    pad: [f32; 2],
}

/// scRGB FP16 in, PQ-encoded BT.2020 codes as `R10G10B10A2_UNORM` out.
///
/// The output texture is a render target for this transform and a video
/// processor *input* one stage later, so it carries both bind flags.
pub struct HdrTransform {
    device: DeviceHandle,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    params: ID3D11Buffer,
    output: ID3D11Texture2D,
    target: ID3D11RenderTargetView,
    width: u32,
    height: u32,
}

impl HdrTransform {
    /// Compile the shaders and build the output surface for a `width` × `height`
    /// display whose peak luminance is `peak_nits`.
    ///
    /// The gain here is the fixed [`SCRGB_WHITE_NITS`], never the desktop's SDR
    /// white level; `peak_nits` only bounds the highlight range.
    pub fn new(
        device: &DeviceHandle,
        width: u32,
        height: u32,
        peak_nits: f32,
    ) -> Result<Self, PlatformError> {
        let d3d = device.d3d_device();
        let vertex_bytecode = compile(VERTEX_HLSL, "VS", "vs_5_0")?;
        let pixel_bytecode = compile(PIXEL_HLSL, "PS", "ps_5_0")?;

        let mut vertex: Option<ID3D11VertexShader> = None;
        let mut pixel: Option<ID3D11PixelShader> = None;
        // SAFETY: both bytecode blobs are the compiler's own output, still alive
        // here, and the out-parameters are valid.
        unsafe {
            d3d.CreateVertexShader(&vertex_bytecode, None, Some(&mut vertex))
                .map_err(PlatformError::Win)?;
            d3d.CreatePixelShader(&pixel_bytecode, None, Some(&mut pixel))
                .map_err(PlatformError::Win)?;
        }

        let params = Params {
            gain: SCRGB_WHITE_NITS,
            peak_nits: if peak_nits.is_finite() && peak_nits > 0.0 {
                peak_nits
            } else {
                PQ_MAX_NITS
            },
            pad: [0.0; 2],
        };
        let buffer_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<Params>() as u32,
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
            StructureByteStride: 0,
        };
        let initial = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&params as *const Params).cast(),
            SysMemPitch: 0,
            SysMemSlicePitch: 0,
        };
        let mut constant: Option<ID3D11Buffer> = None;
        // SAFETY: the description matches the initial data above, which outlives
        // the call.
        unsafe {
            d3d.CreateBuffer(&buffer_desc, Some(&initial), Some(&mut constant))
                .map_err(PlatformError::Win)?;
        }

        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R10G10B10A2_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut output: Option<ID3D11Texture2D> = None;
        // SAFETY: the description is complete and the out-parameter is valid.
        unsafe {
            d3d.CreateTexture2D(&texture_desc, None, Some(&mut output))
                .map_err(PlatformError::Win)?;
        }
        let output = output.ok_or(PlatformError::CaptureUnavailable)?;

        let mut target: Option<ID3D11RenderTargetView> = None;
        // SAFETY: `output` is a live render-target-capable texture.
        unsafe {
            d3d.CreateRenderTargetView(&output, None, Some(&mut target))
                .map_err(PlatformError::Win)?;
        }

        Ok(Self {
            device: device.clone(),
            vertex: vertex.ok_or(PlatformError::CaptureUnavailable)?,
            pixel: pixel.ok_or(PlatformError::CaptureUnavailable)?,
            params: constant.ok_or(PlatformError::CaptureUnavailable)?,
            output,
            target: target.ok_or(PlatformError::CaptureUnavailable)?,
            width,
            height,
        })
    }

    /// The PQ-encoded surface, ready to be read by the video processor.
    pub fn output(&self) -> &ID3D11Texture2D {
        &self.output
    }

    /// Transform one whole source frame onto the output surface.
    pub fn run(&mut self, source: &ID3D11Texture2D) -> Result<(), PlatformError> {
        let context = self.device.context();

        let mut view: Option<ID3D11ShaderResourceView> = None;
        // SAFETY: the source is a live shader-resource texture of this frame's
        // size; the view is created fresh because the texture changes each frame.
        unsafe {
            self.device
                .d3d_device()
                .CreateShaderResourceView(source, None, Some(&mut view))
                .map_err(PlatformError::Win)?;
        }
        let view = view.ok_or(PlatformError::CaptureUnavailable)?;

        let viewport = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: self.width as f32,
            Height: self.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        // SAFETY: every object bound here is alive and owned by `self` or by the
        // local `view`, which outlives the draw; the state is unbound afterwards
        // so the caller can reuse its context and the texture.
        unsafe {
            context.ClearRenderTargetView(&self.target, &[0.0, 0.0, 0.0, 1.0]);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.RSSetViewports(Some(&[viewport]));
            context.OMSetRenderTargets(Some(&[Some(self.target.clone())]), None);
            context.VSSetShader(&self.vertex, None);
            context.PSSetShader(&self.pixel, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(view.clone())]));
            context.Draw(3, 0);
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }
}

/// Compile one entry point, keeping the compiler's message on failure.
pub(crate) fn compile(source: &str, entry: &str, target: &str) -> Result<Vec<u8>, PlatformError> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;

    // The compiler reads each of these as a NUL-terminated C string, so they are
    // owned `CString`s rather than slices into adjacent literals.
    let c_source = std::ffi::CString::new(source)
        .map_err(|_| PlatformError::Shader("the shader contains a NUL byte".into()))?;
    let c_entry = std::ffi::CString::new(entry)
        .map_err(|_| PlatformError::Shader("the entry point contains a NUL byte".into()))?;
    let c_target = std::ffi::CString::new(target)
        .map_err(|_| PlatformError::Shader("the target contains a NUL byte".into()))?;

    // SAFETY: all three strings outlive the call, and both out-parameters are
    // valid locals.
    let result = unsafe {
        D3DCompile(
            c_source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            windows::core::PCSTR(c_entry.as_ptr().cast()),
            windows::core::PCSTR(c_target.as_ptr().cast()),
            D3DCOMPILE_OPTIMIZATION_LEVEL3,
            0,
            &mut code,
            Some(&mut errors),
        )
    };

    if let Err(error) = result {
        let message = errors
            .map(|blob| blob_message(&blob))
            .unwrap_or_else(|| error.message());
        return Err(PlatformError::Shader(message));
    }

    let code = code.ok_or_else(|| PlatformError::Shader("the compiler returned no code".into()))?;
    Ok(blob_bytes(&code))
}

/// The bytes of a compiled blob.
fn blob_bytes(blob: &ID3DBlob) -> Vec<u8> {
    // SAFETY: a blob is a live buffer, and the pointer/size pair describes it.
    unsafe {
        let pointer = blob.GetBufferPointer().cast::<u8>();
        let size = blob.GetBufferSize();
        std::slice::from_raw_parts(pointer, size).to_vec()
    }
}

/// A blob's text, for reporting a shader compile error.
fn blob_message(blob: &ID3DBlob) -> String {
    let bytes = blob_bytes(blob);
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn neutral_grey_keeps_its_luminance_through_the_matrix() {
        // Every row sums to one, so a neutral grey must stay neutral. A typo in
        // any coefficient shows up here as a colour cast.
        for level in [0.0, 0.25, 1.0] {
            for channel in bt709_to_bt2020([level; 3]) {
                assert!((channel - level).abs() < 1e-5, "{level} became {channel}");
            }
        }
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

    /// A shader that does not compile must surface the compiler's message, not
    /// a silently uninitialised output surface.
    #[test]
    fn a_broken_shader_reports_the_compiler_message() {
        let error = compile("this is not HLSL;", "PS", "ps_5_0")
            .expect_err("the compiler must refuse this");
        match error {
            PlatformError::Shader(message) => assert!(
                message.to_ascii_lowercase().contains("error"),
                "the message must be the compiler's: {message}"
            ),
            other => panic!("expected a shader error, got {other:?}"),
        }
    }
}
