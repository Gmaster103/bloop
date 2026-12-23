//! RGB in, NV12 or P010 out, plus the tiny health sample.
//!
//! NVENC takes 4:2:0, never RGB. On this class of hardware the video processor
//! cannot produce HDR: it accepts exactly one output colour space, `YCbCr studio
//! 709`, and answers every P2020 or PQ request with a plane copy. It also cannot
//! read an FP16 surface at all. So the conversion is done here instead, by a
//! compute shader writing the two planes of the encoder's surface directly. That
//! keeps the whole path on the GPU and, unlike the video processor, makes the
//! matrix and the range our own arithmetic rather than a driver's opinion.
//!
//! The one exception to "nothing touches system memory" is the 64x36 health
//! sample, which exists precisely to be read back.

use std::any::Any;
use std::mem::ManuallyDrop;
use std::ops::Deref;
use std::sync::Arc;

use windows::core::Interface;
use windows::Win32::Foundation::{RECT, TRUE};
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Buffer, ID3D11ComputeShader, ID3D11Resource, ID3D11SamplerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11UnorderedAccessView, ID3D11VideoContext,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView, D3D11_BIND_CONSTANT_BUFFER,
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_BIND_UNORDERED_ACCESS,
    D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_READ,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_FLAG_DO_NOT_WAIT, D3D11_MAP_READ,
    D3D11_SAMPLER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_UAV, D3D11_TEX2D_VPIV,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_UAV_DIMENSION_TEXTURE2D,
    D3D11_UNORDERED_ACCESS_VIEW_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_P010,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16_UNORM,
    DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING;

use bloop_core::encode::GpuFormat;

use crate::device::{share_texture, DeviceHandle};
use crate::hdr::compile;
use crate::PlatformError;

/// The health sample's size, from the design's §7.1.
const HEALTH_WIDTH: u32 = 64;
const HEALTH_HEIGHT: u32 = 36;
/// Live preview thumbnail dimensions from the design's §7.7.
pub const PREVIEW_WIDTH: u32 = 480;
pub const PREVIEW_HEIGHT: u32 = 270;

/// One thread per 2x2 block: four luma texels and one chroma texel.
const THREADS: u32 = 8;

/// The colour layout of the surface handed to the converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DxgiInput {
    /// The SDR desktop: 8-bit BGRA, BT.709, sRGB transfer.
    SrgbBgra,
    /// Pre-transformed PQ codes in BT.2020 primaries (`R10G10B10A2_UNORM`).
    PqRgb10,
    /// Raw WGC HDR desktop: linear scRGB FP16 (`R16G16B16A16_FLOAT`), converted
    /// directly to PQ BT.2020 + P010 in a single compute pass.
    ScrgbFp16,
}

impl DxgiInput {
    /// The DXGI format the source texture is in.
    fn format(self) -> DXGI_FORMAT {
        match self {
            DxgiInput::SrgbBgra => DXGI_FORMAT_B8G8R8A8_UNORM,
            DxgiInput::PqRgb10 => DXGI_FORMAT_R10G10B10A2_UNORM,
            DxgiInput::ScrgbFp16 => DXGI_FORMAT_R16G16B16A16_FLOAT,
        }
    }

    /// Shader mode flag (`0` = SDR BT.709, `1` = PQ BT.2020, `2` = scRGB FP16).
    fn hdr_mode(self) -> u32 {
        match self {
            DxgiInput::SrgbBgra => 0,
            DxgiInput::PqRgb10 => 1,
            DxgiInput::ScrgbFp16 => 2,
        }
    }
}

/// Studio-range constants for one output layout.
struct Range {
    /// Luma at 0.0, and the span to 1.0.
    luma: (f32, f32),
    /// Chroma at 0.0, and the span either side of it.
    chroma: (f32, f32),
    /// Code value to the fraction a UNORM plane stores.
    word: f32,
}

/// The DXGI format the encoder takes for this layout.
fn dxgi_format(format: GpuFormat) -> DXGI_FORMAT {
    match format {
        GpuFormat::Nv12 => DXGI_FORMAT_NV12,
        GpuFormat::P010 => DXGI_FORMAT_P010,
    }
}

/// The view a shader needs to write this layout's luma plane.
fn luma_format(format: GpuFormat) -> DXGI_FORMAT {
    match format {
        GpuFormat::Nv12 => DXGI_FORMAT_R8_UNORM,
        GpuFormat::P010 => DXGI_FORMAT_R16_UNORM,
    }
}

/// The view a shader needs to write this layout's interleaved chroma plane.
fn chroma_format(format: GpuFormat) -> DXGI_FORMAT {
    match format {
        GpuFormat::Nv12 => DXGI_FORMAT_R8G8_UNORM,
        GpuFormat::P010 => DXGI_FORMAT_R16G16_UNORM,
    }
}

/// The studio range the encoder's bitstream will claim.
fn range(format: GpuFormat) -> Range {
    match format {
        // 8-bit studio: luma 16..235, chroma 128 +/- 112.
        GpuFormat::Nv12 => Range {
            luma: (16.0, 219.0),
            chroma: (128.0, 224.0),
            word: 1.0 / 255.0,
        },
        // 10-bit studio: luma 64..940, chroma 512 +/- 448. P010 keeps its ten
        // bits in the top of each sixteen-bit word, so a code is `code << 6`
        // of a full-scale word.
        GpuFormat::P010 => Range {
            luma: (64.0, 876.0),
            chroma: (512.0, 896.0),
            word: 64.0 / 65535.0,
        },
    }
}

/// Compute even-aligned output dimensions for GPU `resolution_scale` (`0.5..=1.0`).
///
/// Never upscales above the even-aligned source size and floors at `320x180`
/// (or the source size when the source itself is smaller).
pub fn scaled_dimensions(src_w: u32, src_h: u32, scale: f32) -> (u32, u32) {
    let ew = (src_w & !1).max(2);
    let eh = (src_h & !1).max(2);
    let s = if scale.is_finite() {
        scale.clamp(0.5, 1.0)
    } else {
        1.0
    };
    if (s - 1.0).abs() < 0.001 {
        return (ew, eh);
    }
    let min_w = 320u32.min(ew);
    let min_h = 180u32.min(eh);
    let w = (((src_w as f32 * s).round() as u32) & !1).clamp(min_w, ew);
    let h = (((src_h as f32 * s).round() as u32) & !1).clamp(min_h, eh);
    (w.max(2), h.max(2))
}

/// What the shaders are told about one conversion.
#[repr(C)]
#[derive(Clone, Copy)]
struct Params {
    width: u32,
    height: u32,
    /// 0 = SDR BT.709, 1 = PQ BT.2020, 2 = scRGB FP16.
    hdr: u32,
    pad: u32,
    luma_offset: f32,
    luma_scale: f32,
    chroma_offset: f32,
    chroma_scale: f32,
    word_scale: f32,
    peak_nits: f32,
    src_width: u32,
    src_height: u32,
}

/// A converted 4:2:0 GPU surface produced by [`Converter::convert`].
///
/// Holds an ownership token tied to a pooled output slot so the converter will
/// not overwrite this texture while either this handle or a [`FrameHandle`](bloop_core::encode::FrameHandle)
/// owner keeps it alive.
pub struct ConvertedSurface {
    texture: ID3D11Texture2D,
    owner: Arc<dyn Any + Send + Sync>,
}

impl ConvertedSurface {
    /// Extract the pool ownership token for [`FrameHandle::owner`](bloop_core::encode::FrameHandle::owner).
    pub fn into_owner(self) -> Arc<dyn Any + Send + Sync> {
        self.owner
    }
}

impl Deref for ConvertedSurface {
    type Target = ID3D11Texture2D;

    fn deref(&self) -> &Self::Target {
        &self.texture
    }
}

struct OutputSlot {
    texture: ID3D11Texture2D,
    luma: Option<ID3D11UnorderedAccessView>,
    chroma: Option<ID3D11UnorderedAccessView>,
    vp_output: Option<ID3D11VideoProcessorOutputView>,
    owner: Arc<dyn Any + Send + Sync>,
}

/// Hardware video-processor path for SDR `BGRA -> NV12`, running on the
/// dedicated Video engine instead of the 3D/compute cores used by games.
struct SdrVideoProcessor {
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl SdrVideoProcessor {
    fn try_create(
        device: &DeviceHandle,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
    ) -> Option<Self> {
        let video_device: ID3D11VideoDevice = device.d3d_device().cast().ok()?;
        let video_context: ID3D11VideoContext = device.context().cast().ok()?;
        let video_context1: ID3D11VideoContext1 = device.context().cast().ok()?;

        let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: Default::default(),
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: Default::default(),
            OutputWidth: dst_width,
            OutputHeight: dst_height,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };

        // SAFETY: `desc` is fully initialized and COM interfaces are live.
        unsafe {
            let enumerator = video_device
                .CreateVideoProcessorEnumerator(&desc)
                .ok()?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0).ok()?;

            video_context1.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            video_context1.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_width as i32,
                bottom: src_height as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: dst_width as i32,
                bottom: dst_height as i32,
            };
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, TRUE, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, TRUE, Some(&dst_rect));
            video_context.VideoProcessorSetOutputTargetRect(&processor, TRUE, Some(&dst_rect));

            Some(Self {
                video_device,
                video_context,
                enumerator,
                processor,
            })
        }
    }

    fn create_output_view(
        &self,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView, PlatformError> {
        let resource: ID3D11Resource = texture.cast().map_err(PlatformError::Win)?;
        let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let mut view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: `resource`, `enumerator`, and `desc` are valid and live.
        unsafe {
            self.video_device
                .CreateVideoProcessorOutputView(&resource, &self.enumerator, &desc, Some(&mut view))
                .map_err(PlatformError::Win)?;
        }
        view.ok_or(PlatformError::ConversionUnavailable)
    }

    fn convert(
        &self,
        source: &ID3D11Texture2D,
        output_view: &ID3D11VideoProcessorOutputView,
    ) -> Result<(), PlatformError> {
        let resource: ID3D11Resource = source.cast().map_err(PlatformError::Win)?;
        let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: `resource` and `enumerator` are valid and live.
        unsafe {
            self.video_device
                .CreateVideoProcessorInputView(
                    &resource,
                    &self.enumerator,
                    &desc,
                    Some(&mut input_view),
                )
                .map_err(PlatformError::Win)?;
        }
        let input_view = input_view.ok_or(PlatformError::ConversionUnavailable)?;
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: TRUE,
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        }];
        // SAFETY: `processor`, `output_view`, and `streams[0].pInputSurface` are live;
        // `ManuallyDrop::drop` releases the input view immediately after the blt.
        let res = unsafe {
            let blt = self
                .video_context
                .VideoProcessorBlt(&self.processor, output_view, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            blt
        };
        res.map_err(PlatformError::Win)
    }
}

/// Turns frames into the 4:2:0 layout the encoder takes.
pub struct Converter {
    device: DeviceHandle,
    convert: ID3D11ComputeShader,
    health_shader: ID3D11ComputeShader,
    preview_shader: ID3D11ComputeShader,
    params: ID3D11Buffer,
    linear_sampler: ID3D11SamplerState,
    sdr_vp: Option<SdrVideoProcessor>,
    input: DxgiInput,
    format: GpuFormat,
    src_width: u32,
    src_height: u32,
    width: u32,
    height: u32,
    output_pool: Vec<OutputSlot>,
    health: ID3D11Texture2D,
    health_view: ID3D11UnorderedAccessView,
    health_staging: [ID3D11Texture2D; 2],
    health_write_idx: usize,
    health_pending: [bool; 2],
    preview: Option<ID3D11Texture2D>,
    preview_view: Option<ID3D11UnorderedAccessView>,
    preview_staging: Option<[ID3D11Texture2D; 2]>,
    preview_write_idx: usize,
    preview_pending: [bool; 2],
}

impl Converter {
    /// Build a converter from `input` to `format` at `width` x `height`.
    ///
    /// The GPU is asked once, up front, whether it will let a shader write the
    /// planes; a GPU that will not is a refusal, never a black frame.
    pub fn new(
        device: &DeviceHandle,
        input: DxgiInput,
        format: GpuFormat,
        width: u32,
        height: u32,
    ) -> Result<Self, PlatformError> {
        Self::new_with_peak_nits(device, input, format, width, height, 1000.0)
    }

    /// Build a converter with an explicit HDR display peak luminance in nits.
    pub fn new_with_peak_nits(
        device: &DeviceHandle,
        input: DxgiInput,
        format: GpuFormat,
        width: u32,
        height: u32,
        peak_nits: f32,
    ) -> Result<Self, PlatformError> {
        Self::new_scaled(device, input, format, width, height, width, height, peak_nits)
    }

    /// Build a converter that optionally downscales `(src_width, src_height)` to
    /// `(dst_width, dst_height)` on the GPU (VideoProcessor for SDR, linear-scRGB
    /// bilinear sampling before PQ/4:2:0 for HDR).
    #[allow(clippy::too_many_arguments)]
    pub fn new_scaled(
        device: &DeviceHandle,
        input: DxgiInput,
        format: GpuFormat,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        peak_nits: f32,
    ) -> Result<Self, PlatformError> {
        if dst_width == 0
            || dst_height == 0
            || src_width == 0
            || src_height == 0
            || !dst_width.is_multiple_of(2)
            || !dst_height.is_multiple_of(2)
        {
            return Err(PlatformError::ConversionUnavailable);
        }

        let width = dst_width;
        let height = dst_height;
        let d3d = device.d3d_device();
        let convert_bytecode = compile(SHADER_HLSL, "Convert", "cs_5_0")?;
        let health_bytecode = compile(SHADER_HLSL, "Health", "cs_5_0")?;
        let preview_bytecode = compile(SHADER_HLSL, "Preview", "cs_5_0")?;

        let mut convert: Option<ID3D11ComputeShader> = None;
        let mut health_shader: Option<ID3D11ComputeShader> = None;
        let mut preview_shader: Option<ID3D11ComputeShader> = None;
        // SAFETY: all shader blobs are compiler outputs alive here and the
        // out-parameters are valid.
        unsafe {
            d3d.CreateComputeShader(&convert_bytecode, None, Some(&mut convert))
                .map_err(PlatformError::Win)?;
            d3d.CreateComputeShader(&health_bytecode, None, Some(&mut health_shader))
                .map_err(PlatformError::Win)?;
            d3d.CreateComputeShader(&preview_bytecode, None, Some(&mut preview_shader))
                .map_err(PlatformError::Win)?;
        }

        let sampler_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MipLODBias: 0.0,
            MaxAnisotropy: 1,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            BorderColor: [0.0; 4],
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
        };
        let mut linear_sampler: Option<ID3D11SamplerState> = None;
        // SAFETY: `sampler_desc` is complete and `linear_sampler` is a valid out-parameter.
        unsafe {
            d3d.CreateSamplerState(&sampler_desc, Some(&mut linear_sampler))
                .map_err(PlatformError::Win)?;
        }

        let safe_peak = if peak_nits.is_finite() && peak_nits > 0.0 {
            peak_nits
        } else {
            10_000.0
        };
        let range = range(format);
        let params = Params {
            width,
            height,
            hdr: input.hdr_mode(),
            pad: 0,
            luma_offset: range.luma.0,
            luma_scale: range.luma.1,
            chroma_offset: range.chroma.0,
            chroma_scale: range.chroma.1,
            word_scale: range.word,
            peak_nits: safe_peak,
            src_width,
            src_height,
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
        // SAFETY: the description matches the initial data, which outlives the
        // call.
        unsafe {
            d3d.CreateBuffer(&buffer_desc, Some(&initial), Some(&mut constant))
                .map_err(PlatformError::Win)?;
        }

        // Use the hardware VideoProcessor for SDR BGRA -> NV12 when dimensions
        // are >= 64x64 so SDR conversion/scaling runs on the Video engine instead of 3D.
        let sdr_vp = if input == DxgiInput::SrgbBgra
            && format == GpuFormat::Nv12
            && src_width >= 64
            && src_height >= 64
            && width >= 64
            && height >= 64
        {
            SdrVideoProcessor::try_create(device, src_width, src_height, width, height)
        } else {
            None
        };

        // The capability check doubles as the first pooled output slot: either a
        // VideoProcessor output view or writable luma/chroma plane UAVs.
        let (first_slot, sdr_vp) = match sdr_vp {
            Some(vp) => match create_vp_output_slot(device, &vp, format, width, height) {
                Ok(slot) => (slot, Some(vp)),
                Err(_) => (create_output_slot(device, format, width, height)?, None),
            },
            None => (create_output_slot(device, format, width, height)?, None),
        };

        let health = create_texture(
            device,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            HEALTH_WIDTH,
            HEALTH_HEIGHT,
            D3D11_BIND_UNORDERED_ACCESS.0 as u32,
        )?;
        let health_view = plane_view(device, &health, DXGI_FORMAT_B8G8R8A8_UNORM)?;
        let health_staging = [
            create_staging_bgra(device, HEALTH_WIDTH, HEALTH_HEIGHT)?,
            create_staging_bgra(device, HEALTH_WIDTH, HEALTH_HEIGHT)?,
        ];

        Ok(Self {
            device: device.clone(),
            convert: convert.ok_or(PlatformError::ConversionUnavailable)?,
            health_shader: health_shader.ok_or(PlatformError::ConversionUnavailable)?,
            preview_shader: preview_shader.ok_or(PlatformError::ConversionUnavailable)?,
            params: constant.ok_or(PlatformError::ConversionUnavailable)?,
            linear_sampler: linear_sampler.ok_or(PlatformError::ConversionUnavailable)?,
            sdr_vp,
            input,
            format,
            src_width,
            src_height,
            width,
            height,
            output_pool: vec![first_slot],
            health,
            health_view,
            health_staging,
            health_write_idx: 0,
            health_pending: [false, false],
            preview: None,
            preview_view: None,
            preview_staging: None,
            preview_write_idx: 0,
            preview_pending: [false, false],
        })
    }

    /// Output dimensions `(dst_width, dst_height)` produced by this converter.
    pub fn output_size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Whether this converter uses the hardware `ID3D11VideoProcessor` path.
    pub fn uses_video_processor(&self) -> bool {
        self.sdr_vp.is_some()
    }

    /// Convert one frame into a pooled surface in the encoder's format.
    ///
    /// Slots whose `ConvertedSurface` / `FrameHandle` owner has been dropped are
    /// recycled with zero texture or view allocations; any slot still held by a
    /// caller is left untouched and another slot is used or created.
    pub fn convert(&mut self, source: &ID3D11Texture2D) -> Result<ConvertedSurface, PlatformError> {
        self.check(source)?;
        let slot_index = self.acquire_slot()?;
        let slot = &self.output_pool[slot_index];

        if let (Some(vp), Some(vp_output)) = (&self.sdr_vp, &slot.vp_output) {
            vp.convert(source, vp_output)?;
            return Ok(ConvertedSurface {
                texture: slot.texture.clone(),
                owner: Arc::clone(&slot.owner),
            });
        }

        let view = source_view(&self.device, source)?;
        let context = self.device.context();
        let planes: [Option<ID3D11UnorderedAccessView>; 2] = [
            Some(slot.luma.clone().expect("compute slot has luma UAV")),
            Some(slot.chroma.clone().expect("compute slot has chroma UAV")),
        ];

        // SAFETY: every object bound here is alive and owned by `self` or by the
        // local `view`, which outlive the dispatch; the pipeline is unbound
        // afterwards so the caller can reuse its context and the surface.
        unsafe {
            context.CSSetShader(&self.convert, None);
            context.CSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.CSSetShaderResources(0, Some(&[Some(view.clone())]));
            context.CSSetSamplers(0, Some(&[Some(self.linear_sampler.clone())]));
            context.CSSetUnorderedAccessViews(0, 2, Some(planes.as_ptr()), None);
            context.Dispatch(
                self.width.div_ceil(2).div_ceil(THREADS),
                self.height.div_ceil(2).div_ceil(THREADS),
                1,
            );
            context.CSSetUnorderedAccessViews(0, 2, Some([None, None].as_ptr()), None);
            context.CSSetSamplers(0, Some(&[None]));
            context.CSSetShaderResources(0, Some(&[None]));
            context.CSSetConstantBuffers(0, Some(&[None]));
            context.CSSetShader(None, None);
        }

        Ok(ConvertedSurface {
            texture: slot.texture.clone(),
            owner: Arc::clone(&slot.owner),
        })
    }

    /// Find an idle slot in `output_pool` or create a new one.
    fn acquire_slot(&mut self) -> Result<usize, PlatformError> {
        if let Some(index) = self
            .output_pool
            .iter()
            .position(|slot| Arc::strong_count(&slot.owner) == 1)
        {
            return Ok(index);
        }
        let slot = match &self.sdr_vp {
            Some(vp) => create_vp_output_slot(&self.device, vp, self.format, self.width, self.height)?,
            None => create_output_slot(&self.device, self.format, self.width, self.height)?,
        };
        self.output_pool.push(slot);
        Ok(self.output_pool.len() - 1)
    }

    /// A 64x36 BGRA view of a source frame, for the capture health check.
    ///
    /// The sample is taken from the captured surface, before the colour
    /// conversion: health asks "black or changing", and the earliest point a
    /// frozen capture can be seen is the capture itself. For an HDR source the
    /// bytes are PQ codes, which is dark but never zero - enough for the check,
    /// and cheaper than decoding.
    pub fn sample_health(&mut self, source: &ID3D11Texture2D) -> Result<Vec<u8>, PlatformError> {
        self.dispatch_health(source)?;
        read_bgra(
            &self.device,
            &self.health,
            &self.health_staging[0],
            HEALTH_WIDTH,
            HEALTH_HEIGHT,
        )
    }

    /// Non-blocking double-buffered health readback.
    ///
    /// Reads the previously copied staging texture with `D3D11_MAP_FLAG_DO_NOT_WAIT`
    /// before queuing the next `Health` compute + `CopyResource` onto the alternate
    /// staging texture, so the capture thread never stalls waiting on the GPU.
    pub fn sample_health_nonblocking(
        &mut self,
        source: &ID3D11Texture2D,
    ) -> Result<Option<Vec<u8>>, PlatformError> {
        let read_idx = 1 - self.health_write_idx;
        let result = if self.health_pending[read_idx] {
            match try_read_bgra_nowait(
                &self.device,
                &self.health_staging[read_idx],
                HEALTH_WIDTH,
                HEALTH_HEIGHT,
            )? {
                Some(bytes) => {
                    self.health_pending[read_idx] = false;
                    Some(bytes)
                }
                None => return Ok(None),
            }
        } else {
            None
        };

        self.dispatch_health(source)?;
        let write_idx = self.health_write_idx;
        let context = self.device.context();
        // SAFETY: both textures have the same dimensions and format.
        unsafe {
            context.CopyResource(&self.health_staging[write_idx], &self.health);
        }
        self.health_pending[write_idx] = true;
        self.health_write_idx = read_idx;
        Ok(result)
    }

    fn dispatch_health(&mut self, source: &ID3D11Texture2D) -> Result<(), PlatformError> {
        let view = source_view(&self.device, source)?;
        let context = self.device.context();
        let target: [Option<ID3D11UnorderedAccessView>; 1] = [Some(self.health_view.clone())];

        // SAFETY: as in `convert`; the health surface is owned by `self` and is
        // not read again until the next call.
        unsafe {
            context.CSSetShader(&self.health_shader, None);
            context.CSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.CSSetShaderResources(0, Some(&[Some(view.clone())]));
            context.CSSetUnorderedAccessViews(2, 1, Some(target.as_ptr()), None);
            context.Dispatch(
                HEALTH_WIDTH.div_ceil(THREADS),
                HEALTH_HEIGHT.div_ceil(THREADS),
                1,
            );
            context.CSSetUnorderedAccessViews(2, 1, Some([None].as_ptr()), None);
            context.CSSetShaderResources(0, Some(&[None]));
            context.CSSetConstantBuffers(0, Some(&[None]));
            context.CSSetShader(None, None);
        }
        Ok(())
    }

    /// Downscale and tonemap one frame to 480x270 BGRA for optional live preview
    /// without stalling the GPU pipeline.
    ///
    /// Preview surfaces are allocated lazily on first call so preview-off runs
    /// pay zero extra VRAM.
    pub fn sample_preview(
        &mut self,
        source: &ID3D11Texture2D,
    ) -> Result<Option<Vec<u8>>, PlatformError> {
        self.check(source)?;
        if self.preview.is_none() {
            let tex = create_texture(
                &self.device,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                PREVIEW_WIDTH,
                PREVIEW_HEIGHT,
                D3D11_BIND_UNORDERED_ACCESS.0 as u32,
            )?;
            let uav = plane_view(&self.device, &tex, DXGI_FORMAT_B8G8R8A8_UNORM)?;
            let staging = [
                create_staging_bgra(&self.device, PREVIEW_WIDTH, PREVIEW_HEIGHT)?,
                create_staging_bgra(&self.device, PREVIEW_WIDTH, PREVIEW_HEIGHT)?,
            ];
            self.preview = Some(tex);
            self.preview_view = Some(uav);
            self.preview_staging = Some(staging);
        }

        let read_idx = 1 - self.preview_write_idx;
        let result = if self.preview_pending[read_idx] {
            let staging = self
                .preview_staging
                .as_ref()
                .expect("preview staging initialized");
            match try_read_bgra_nowait(
                &self.device,
                &staging[read_idx],
                PREVIEW_WIDTH,
                PREVIEW_HEIGHT,
            )? {
                Some(bytes) => {
                    self.preview_pending[read_idx] = false;
                    Some(bytes)
                }
                None => return Ok(None),
            }
        } else {
            None
        };

        let preview = self.preview.as_ref().expect("preview initialized");
        let preview_view = self.preview_view.as_ref().expect("preview UAV initialized");
        let preview_staging = self
            .preview_staging
            .as_ref()
            .expect("preview staging initialized");

        let view = source_view(&self.device, source)?;
        let context = self.device.context();
        let target: [Option<ID3D11UnorderedAccessView>; 1] = [Some(preview_view.clone())];
        let write_idx = self.preview_write_idx;

        // SAFETY: all bound resources outlive the dispatch and slots are unbound cleanly.
        unsafe {
            context.CSSetShader(&self.preview_shader, None);
            context.CSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            context.CSSetShaderResources(0, Some(&[Some(view.clone())]));
            context.CSSetUnorderedAccessViews(3, 1, Some(target.as_ptr()), None);
            context.Dispatch(
                PREVIEW_WIDTH.div_ceil(THREADS),
                PREVIEW_HEIGHT.div_ceil(THREADS),
                1,
            );
            context.CSSetUnorderedAccessViews(3, 1, Some([None].as_ptr()), None);
            context.CSSetShaderResources(0, Some(&[None]));
            context.CSSetConstantBuffers(0, Some(&[None]));
            context.CSSetShader(None, None);
            context.CopyResource(&preview_staging[write_idx], preview);
        }

        self.preview_pending[write_idx] = true;
        self.preview_write_idx = read_idx;
        Ok(result)
    }

    /// A source of the wrong layout would be recorded with the wrong colour and
    /// no error at all, so it is refused here instead.
    fn check(&self, source: &ID3D11Texture2D) -> Result<(), PlatformError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: the source is a live texture and the call only fills the
        // description.
        unsafe { source.GetDesc(&mut desc) };

        if desc.Format != self.input.format()
            || desc.Width < self.src_width
            || desc.Height < self.src_height
        {
            return Err(PlatformError::WrongSourceFormat);
        }
        Ok(())
    }
}

/// The shaders. `Convert` writes one 2x2 block per thread; `Health` copies a
/// nearest sample of the source into the 64x36 health surface.
const SHADER_HLSL: &str = r#"
cbuffer Params : register(b0)
{
    uint width;
    uint height;
    uint hdr;
    uint pad;
    float lumaOffset;
    float lumaScale;
    float chromaOffset;
    float chromaScale;
    float wordScale;
    float peakNits;
    uint srcWidth;
    uint srcHeight;
};

Texture2D<float4> Source : register(t0);
SamplerState LinearClamp : register(s0);
RWTexture2D<float> Luma : register(u0);
RWTexture2D<float2> Chroma : register(u1);
RWTexture2D<float4> HealthTarget : register(u2);
RWTexture2D<float4> PreviewTarget : register(u3);

// The luma weights are also the matrix: with Y = dot(rgb, k), the chroma
// denominators are 2(1 - Kb) and 2(1 - Kr), which is 1.8556 / 1.5748 for
// BT.709 and 1.8814 / 1.4746 for BT.2020. Deriving them here keeps the two
// in step instead of repeating magic numbers.
float3 LumaWeights()
{
    return hdr != 0 ? float3(0.2627, 0.6780, 0.0593) : float3(0.2126, 0.7152, 0.0722);
}

float3 LinearNitsToPq(float3 nits)
{
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    float3 n = saturate(nits / 10000.0);
    float3 p = pow(n, m1);
    return pow((c1 + c2 * p) / (1.0 + c3 * p), m2);
}

float3 ScrgbToPqBt2020(float3 c)
{
    c = isnan(c) ? 0.0 : c;
    float3 nits = clamp(c * 80.0, 0.0, peakNits);
    float3 b2020 = mul(nits, float3x3(
        0.627404, 0.069097, 0.016391,
        0.329283, 0.919540, 0.088013,
        0.043313, 0.011362, 0.895596));
    return LinearNitsToPq(b2020);
}

float EncodeLuma(float y, float3 k)
{
    return (lumaOffset + lumaScale * y) * wordScale;
}

float EncodeChroma(float c)
{
    return (chromaOffset + chromaScale * c) * wordScale;
}

float2 EncodeChromaPair(float3 rgb, float3 k)
{
    float y = dot(rgb, k);
    return float2(
        EncodeChroma((rgb.b - y) / (2.0 * (1.0 - k.b))),
        EncodeChroma((rgb.r - y) / (2.0 * (1.0 - k.r))));
}

float3 SampleSourcePixel(uint x, uint y)
{
    if (srcWidth == width && srcHeight == height)
    {
        return Source.Load(int3(x, y, 0)).rgb;
    }
    uint texW, texH;
    Source.GetDimensions(texW, texH);
    float2 uv = ((float2(x, y) + 0.5) / float2(width, height))
        * (float2(srcWidth, srcHeight) / float2(max(texW, 1u), max(texH, 1u)));
    return Source.SampleLevel(LinearClamp, uv, 0).rgb;
}

[numthreads(8, 8, 1)]
void Convert(uint3 id : SV_DispatchThreadID)
{
    uint2 chroma = id.xy;
    if (chroma.x * 2 >= width || chroma.y * 2 >= height)
        return;

    float3 k = LumaWeights();

    // Luma is full output resolution; when downscaling, sampling happens in
    // linear scRGB space before PQ encoding and 4:2:0 chroma subsampling.
    float3 p00 = SampleSourcePixel(chroma.x * 2, chroma.y * 2);
    float3 p10 = SampleSourcePixel(chroma.x * 2 + 1, chroma.y * 2);
    float3 p01 = SampleSourcePixel(chroma.x * 2, chroma.y * 2 + 1);
    float3 p11 = SampleSourcePixel(chroma.x * 2 + 1, chroma.y * 2 + 1);

    if (hdr == 2)
    {
        p00 = ScrgbToPqBt2020(p00);
        p10 = ScrgbToPqBt2020(p10);
        p01 = ScrgbToPqBt2020(p01);
        p11 = ScrgbToPqBt2020(p11);
    }

    Luma[int2(chroma.x * 2, chroma.y * 2)] = EncodeLuma(dot(p00, k), k);
    Luma[int2(chroma.x * 2 + 1, chroma.y * 2)] = EncodeLuma(dot(p10, k), k);
    Luma[int2(chroma.x * 2, chroma.y * 2 + 1)] = EncodeLuma(dot(p01, k), k);
    Luma[int2(chroma.x * 2 + 1, chroma.y * 2 + 1)] = EncodeLuma(dot(p11, k), k);

    // Chroma is half resolution: the four pixels share one sample. Averaging the
    // RGB before the matrix is the same as averaging the chroma after it, the
    // matrix being linear, and it costs one dot product instead of four.
    float3 average = (p00 + p10 + p01 + p11) * 0.25;
    Chroma[chroma] = EncodeChromaPair(average, k);
}

[numthreads(8, 8, 1)]
void Health(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= 64 || id.y >= 36)
        return;
    uint2 at = uint2((id.x * srcWidth) / 64, (id.y * srcHeight) / 36);
    HealthTarget[id.xy] = float4(Source.Load(int3(at, 0)).rgb, 1.0);
}

float3 PqToLinearNits(float3 pq)
{
    const float m1 = 0.1593017578125;
    const float m2 = 78.84375;
    const float c1 = 0.8359375;
    const float c2 = 18.8515625;
    const float c3 = 18.6875;
    float3 p = pow(max(pq, 0.0), 1.0 / m2);
    float3 num = max(p - c1, 0.0);
    float3 den = max(c2 - c3 * p, 1e-6);
    return pow(num / den, 1.0 / m1) * 10000.0;
}

float3 Bt2020ToBt709(float3 c)
{
    return float3(
        1.6604910 * c.r - 0.5876411 * c.g - 0.0728499 * c.b,
        -0.1245505 * c.r + 1.1328999 * c.g - 0.0083494 * c.b,
        -0.0181508 * c.r - 0.1005789 * c.g + 1.1187297 * c.b
    );
}

[numthreads(8, 8, 1)]
void Preview(uint3 id : SV_DispatchThreadID)
{
    if (id.x >= 480 || id.y >= 270)
        return;
    uint2 at = uint2((id.x * srcWidth) / 480, (id.y * srcHeight) / 270);
    float3 rgb = Source.Load(int3(at, 0)).rgb;
    if (hdr == 1)
    {
        float3 nits = PqToLinearNits(rgb);
        float3 lin709 = max(Bt2020ToBt709(nits) / 203.0, 0.0);
        float3 tm = lin709 / (1.0 + lin709);
        rgb = pow(saturate(tm), 1.0 / 2.2);
    }
    else if (hdr == 2)
    {
        float3 c = isnan(rgb) ? 0.0 : rgb;
        float3 nits = clamp(c * 80.0, 0.0, peakNits);
        float3 lin709 = max(nits / 203.0, 0.0);
        float3 tm = lin709 / (1.0 + lin709);
        rgb = pow(saturate(tm), 1.0 / 2.2);
    }
    PreviewTarget[id.xy] = float4(rgb, 1.0);
}
"#;

/// One pooled output texture paired with its luma/chroma UAVs and pin token.
fn create_output_slot(
    device: &DeviceHandle,
    format: GpuFormat,
    width: u32,
    height: u32,
) -> Result<OutputSlot, PlatformError> {
    let texture = create_texture(
        device,
        dxgi_format(format),
        width,
        height,
        (D3D11_BIND_UNORDERED_ACCESS.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
    )?;
    let luma = plane_view(device, &texture, luma_format(format))?;
    let chroma = plane_view(device, &texture, chroma_format(format))?;
    let owner = share_texture(texture.clone());
    Ok(OutputSlot {
        texture,
        luma: Some(luma),
        chroma: Some(chroma),
        vp_output: None,
        owner,
    })
}

/// One pooled NV12 output texture paired with a VideoProcessor output view.
fn create_vp_output_slot(
    device: &DeviceHandle,
    vp: &SdrVideoProcessor,
    format: GpuFormat,
    width: u32,
    height: u32,
) -> Result<OutputSlot, PlatformError> {
    let texture = create_texture(
        device,
        dxgi_format(format),
        width,
        height,
        (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
    )?;
    let vp_output = vp.create_output_view(&texture)?;
    let owner = share_texture(texture.clone());
    Ok(OutputSlot {
        texture,
        luma: None,
        chroma: None,
        vp_output: Some(vp_output),
        owner,
    })
}

/// A reusable CPU-readable BGRA staging texture for health readback.
fn create_staging_bgra(
    device: &DeviceHandle,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D, PlatformError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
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
            .map_err(PlatformError::Win)?;
    }
    staging.ok_or(PlatformError::ConversionUnavailable)
}

/// A default-usage texture with the given bind flags.
fn create_texture(
    device: &DeviceHandle,
    format: DXGI_FORMAT,
    width: u32,
    height: u32,
    bind: u32,
) -> Result<ID3D11Texture2D, PlatformError> {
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
        BindFlags: bind,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: the description is complete and the out-parameter is valid.
    unsafe {
        device
            .d3d_device()
            .CreateTexture2D(&desc, None, Some(&mut texture))
            .map_err(PlatformError::Win)?;
    }
    texture.ok_or(PlatformError::ConversionUnavailable)
}

/// A shader-resource view of a whole source frame.
fn source_view(
    device: &DeviceHandle,
    source: &ID3D11Texture2D,
) -> Result<ID3D11ShaderResourceView, PlatformError> {
    let mut view: Option<ID3D11ShaderResourceView> = None;
    // SAFETY: the source is a live texture and the out-parameter is valid; the
    // view is created per call because the texture changes every frame.
    unsafe {
        device
            .d3d_device()
            .CreateShaderResourceView(source, None, Some(&mut view))
            .map_err(PlatformError::Win)?;
    }
    view.ok_or(PlatformError::ConversionUnavailable)
}

/// A shader-writable view of one plane of a 4:2:0 texture.
///
/// D3D11 will not make a render target of NV12 or P010, but it will cast the
/// planes to `R8`/`R8G8` and `R16`/`R16G16` unordered-access views, which is how
/// the shader reaches them.
fn plane_view(
    device: &DeviceHandle,
    texture: &ID3D11Texture2D,
    format: DXGI_FORMAT,
) -> Result<ID3D11UnorderedAccessView, PlatformError> {
    let desc = D3D11_UNORDERED_ACCESS_VIEW_DESC {
        Format: format,
        ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
        Anonymous: windows::Win32::Graphics::Direct3D11::D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
        },
    };

    let mut view: Option<ID3D11UnorderedAccessView> = None;
    // SAFETY: the texture is live and the description names a format it can be
    // cast to; the out-parameter is valid.
    unsafe {
        device
            .d3d_device()
            .CreateUnorderedAccessView(texture, Some(&desc), Some(&mut view))
            .map_err(|_| PlatformError::ConversionUnavailable)?;
    }
    view.ok_or(PlatformError::ConversionUnavailable)
}

/// Copy a BGRA surface back through a reusable staging texture as tightly packed rows.
fn read_bgra(
    device: &DeviceHandle,
    texture: &ID3D11Texture2D,
    staging: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Result<Vec<u8>, PlatformError> {
    let context = device.context();
    let mut mapped = Default::default();
    // SAFETY: both textures have the same size and format, the staging texture
    // allows reads, and the mapping is released below.
    unsafe {
        context.CopyResource(staging, texture);
        context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(PlatformError::Win)?;
    }

    let row_bytes = (width * 4) as usize;
    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
    // SAFETY: the mapping covers `RowPitch * Height` bytes and every row read
    // starts inside it.
    unsafe {
        for row in 0..height {
            let start = mapped
                .pData
                .cast::<u8>()
                .add((row * mapped.RowPitch) as usize);
            pixels.extend_from_slice(std::slice::from_raw_parts(start, row_bytes));
        }
        context.Unmap(staging, 0);
    }
    Ok(pixels)
}

/// Non-blocking map of an already-copied BGRA staging texture; returns `Ok(None)`
/// when the GPU has not finished writing it yet (`DXGI_ERROR_WAS_STILL_DRAWING`).
fn try_read_bgra_nowait(
    device: &DeviceHandle,
    staging: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Result<Option<Vec<u8>>, PlatformError> {
    let context = device.context();
    let mut mapped = Default::default();
    // SAFETY: `staging` allows CPU reads; `D3D11_MAP_FLAG_DO_NOT_WAIT` avoids
    // stalling the GPU pipeline when the previous `CopyResource` is still in flight.
    let map_res = unsafe {
        context.Map(
            staging,
            0,
            D3D11_MAP_READ,
            D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32,
            Some(&mut mapped),
        )
    };
    if let Err(err) = map_res {
        if err.code() == DXGI_ERROR_WAS_STILL_DRAWING {
            return Ok(None);
        }
        return Err(PlatformError::Win(err));
    }

    let row_bytes = (width * 4) as usize;
    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
    // SAFETY: the mapping covers `RowPitch * Height` bytes and every row read
    // starts inside it.
    unsafe {
        for row in 0..height {
            let start = mapped
                .pData
                .cast::<u8>()
                .add((row * mapped.RowPitch) as usize);
            pixels.extend_from_slice(std::slice::from_raw_parts(start, row_bytes));
        }
        context.Unmap(staging, 0);
    }
    Ok(Some(pixels))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_dimensions_aligns_clamps_and_never_upscales() {
        assert_eq!(scaled_dimensions(2560, 1440, 1.0), (2560, 1440));
        assert_eq!(scaled_dimensions(2560, 1440, 0.75), (1920, 1080));
        assert_eq!(scaled_dimensions(1920, 1080, 0.5), (960, 540));
        assert_eq!(scaled_dimensions(1921, 1081, 1.0), (1920, 1080));
        assert_eq!(scaled_dimensions(1920, 1080, 1.5), (1920, 1080));
        assert_eq!(scaled_dimensions(1920, 1080, f32::NAN), (1920, 1080));
        assert_eq!(scaled_dimensions(480, 270, 0.5), (320, 180));
        assert_eq!(scaled_dimensions(200, 120, 0.5), (200, 120));
    }
}
