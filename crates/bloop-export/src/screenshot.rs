//! Colour-managed HDR/SDR screenshot processing and PNG encoding.
//!
//! SDR captures (8-bit BGRA) and HDR captures (16-bit float scRGB) share one
//! output contract:
//! - an 8-bit sRGB PNG (`<stem>.png`, tagged with an `sRGB` chunk) for sharing
//!   and the Windows clipboard, plus
//! - on HDR displays, a 16-bit PQ BT.2020 PNG master (`<stem>.hdr.png`, tagged
//!   with `cICP` `[9, 16, 0, 1]` and `cLLI`) so full HDR fidelity is preserved.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::thread;

use bloop_core::screenshot::{CapturedStill, CropRect, StillPixelFormat};
use serde::{Deserialize, Serialize};

use crate::runner::{ensure_parent_dir, temp_sibling, ExportError};
use crate::tonemap::{TonemapConfig, TonemapCurve};

const SCRGB_WHITE_NITS: f32 = 80.0;
const PQ_MAX_NITS: f32 = 10_000.0;
const PQ_M1: f32 = 0.159_301_76;
const PQ_M2: f32 = 78.843_75;
const PQ_C1: f32 = 0.835_937_5;
const PQ_C2: f32 = 18.851_563;
const PQ_C3: f32 = 18.687_5;

const SRGB_LUT_LEN: usize = 16_385;
const PQ_LUT_LEN: usize = 4_097;

/// Rec. ITU-R BT.2087: BT.709 linear RGB to BT.2020 linear RGB.
const BT709_TO_BT2020: [[f32; 3]; 3] = [
    [0.627_404, 0.329_283, 0.043_313],
    [0.069_097, 0.919_540, 0.011_362],
    [0.016_391, 0.088_013, 0.895_596],
];

/// Rectangular pixel region passed across IPC/CLI and saved in sidecars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshotRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl From<CropRect> for ScreenshotRegion {
    fn from(rect: CropRect) -> Self {
        Self {
            x: rect.x,
            y: rect.y,
            width: rect.width,
            height: rect.height,
        }
    }
}

impl From<ScreenshotRegion> for CropRect {
    fn from(region: ScreenshotRegion) -> Self {
        Self {
            x: region.x,
            y: region.y,
            width: region.width,
            height: region.height,
        }
    }
}

/// Result of saving a screenshot (8-bit sRGB PNG + optional 16-bit HDR master + sidecar).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedScreenshot {
    pub sdr_path: PathBuf,
    pub hdr_master_path: Option<PathBuf>,
    pub sidecar_path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
    pub hdr_bytes: Option<u64>,
    pub is_hdr: bool,
    pub peak_nits: Option<f32>,
    pub sdr_white_nits: Option<f32>,
    pub region: Option<ScreenshotRegion>,
}

/// Rendered 8-bit sRGB image buffer + encoded PNG bytes ready for disk and clipboard.
#[derive(Debug, Clone)]
pub struct RenderedSdrImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub png_bytes: Vec<u8>,
}

/// Tightly packed 8-bit sRGB RGB pixels (`width * height * 3`) for fast BMP preview and crop reuse.
#[derive(Debug, Clone)]
pub struct RenderedSdrPixels {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
}

/// Optional game/app & favorite metadata stored in a screenshot's `.bloop.json` sidecar.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScreenshotMeta {
    pub game: Option<String>,
    pub exe_name: Option<String>,
    pub favorite: bool,
}

#[derive(Debug, Serialize)]
struct ScreenshotSidecar<'a> {
    kind: &'static str,
    width: u32,
    height: u32,
    is_hdr: bool,
    peak_nits: Option<f32>,
    sdr_white_nits: Option<f32>,
    hdr_master_file: Option<&'a str>,
    region: Option<ScreenshotRegion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    game: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    exe_name: Option<&'a str>,
    favorite: bool,
}

/// Precomputed per-frame tonemap parameters to avoid redundant divisions and curve denominators.
#[derive(Debug, Clone, Copy)]
struct PreparedTonemap {
    inv_npl: f32,
    peak_nits: f32,
    curve: TonemapCurve,
    hable_inv_denom: f32,
    reinhard_inv_denom: f32,
    mobius_linear_only: bool,
    mobius_a: f32,
    mobius_b: f32,
    mobius_scale: f32,
}

impl PreparedTonemap {
    fn new(tonemap: &TonemapConfig) -> Self {
        let npl = tonemap.sdr_white_nits.clamp(80.0, 500.0);
        let peak_nits = if tonemap.peak_nits.is_finite() && tonemap.peak_nits > 0.0 {
            tonemap.peak_nits.min(PQ_MAX_NITS)
        } else {
            1000.0
        };
        let peak = (peak_nits / npl).clamp(1.0, 100.0);
        let hable_denom = hable_curve(peak);
        let reinhard_denom = peak / (1.0 + peak);
        let transition = 0.3_f32;
        let mobius_linear_only = peak <= transition + 1e-4;
        let (mobius_a, mobius_b, mobius_scale) = if mobius_linear_only {
            (0.0, 1.0, 1.0)
        } else {
            let a = -transition * transition * (peak - 1.0)
                / (transition * transition - 2.0 * transition + peak);
            let b =
                (transition * transition - 2.0 * transition * peak + peak) / (peak - 1.0).max(1e-4);
            let scale = (b * b + 2.0 * b * transition + transition * transition) / (b - a).max(1e-4);
            (a, b, scale)
        };

        Self {
            inv_npl: 1.0 / npl,
            peak_nits,
            curve: tonemap.curve,
            hable_inv_denom: if hable_denom > 0.0 {
                1.0 / hable_denom
            } else {
                0.0
            },
            reinhard_inv_denom: if reinhard_denom > 0.0 {
                1.0 / reinhard_denom
            } else {
                0.0
            },
            mobius_linear_only,
            mobius_a,
            mobius_b,
            mobius_scale,
        }
    }

    #[inline]
    fn scrgb_to_srgb8(self, scrgb: [f32; 3], srgb_lut: &[u8; SRGB_LUT_LEN]) -> [u8; 3] {
        let gain = SCRGB_WHITE_NITS;
        let mut rgb = [
            ((sanitise_scrgb(scrgb[0]) * gain).min(self.peak_nits)) * self.inv_npl,
            ((sanitise_scrgb(scrgb[1]) * gain).min(self.peak_nits)) * self.inv_npl,
            ((sanitise_scrgb(scrgb[2]) * gain).min(self.peak_nits)) * self.inv_npl,
        ];
        let sig = rgb[0].max(rgb[1]).max(rgb[2]);
        if sig > 0.0 {
            let mapped = match self.curve {
                TonemapCurve::Hable | TonemapCurve::Bt2390 | TonemapCurve::Spline => {
                    if self.hable_inv_denom > 0.0 {
                        hable_curve(sig) * self.hable_inv_denom
                    } else {
                        sig.min(1.0)
                    }
                }
                TonemapCurve::Reinhard => {
                    if self.reinhard_inv_denom > 0.0 {
                        (sig / (1.0 + sig)) * self.reinhard_inv_denom
                    } else {
                        sig.min(1.0)
                    }
                }
                TonemapCurve::Mobius => {
                    if sig <= 0.3 {
                        sig
                    } else if self.mobius_linear_only {
                        sig.min(1.0)
                    } else {
                        (self.mobius_scale * (sig + self.mobius_a) / (sig + self.mobius_b)).min(1.0)
                    }
                }
                TonemapCurve::Clip => sig.min(1.0),
            }
            .clamp(0.0, 1.0);

            let scale = mapped / sig;
            rgb[0] = (rgb[0] * scale).clamp(0.0, 1.0);
            rgb[1] = (rgb[1] * scale).clamp(0.0, 1.0);
            rgb[2] = (rgb[2] * scale).clamp(0.0, 1.0);
        }

        [
            linear_to_srgb_u8_fast(rgb[0], srgb_lut),
            linear_to_srgb_u8_fast(rgb[1], srgb_lut),
            linear_to_srgb_u8_fast(rgb[2], srgb_lut),
        ]
    }
}

fn linear_to_srgb_u8_lut() -> &'static [u8; SRGB_LUT_LEN] {
    static LUT: OnceLock<[u8; SRGB_LUT_LEN]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0u8; SRGB_LUT_LEN];
        let denom = (SRGB_LUT_LEN - 1) as f32;
        for (i, slot) in table.iter_mut().enumerate() {
            let x = (i as f32) / denom;
            *slot = (linear_to_srgb(x) * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        table
    })
}

#[inline]
fn linear_to_srgb_u8_fast(linear: f32, lut: &[u8; SRGB_LUT_LEN]) -> u8 {
    let x = linear.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        (x * (12.92 * 255.0)).round().clamp(0.0, 255.0) as u8
    } else {
        let idx = ((x * ((SRGB_LUT_LEN - 1) as f32)).round() as usize).min(SRGB_LUT_LEN - 1);
        lut[idx]
    }
}

fn pq_lut() -> &'static [f32; PQ_LUT_LEN] {
    static LUT: OnceLock<[f32; PQ_LUT_LEN]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut table = [0.0f32; PQ_LUT_LEN];
        let denom = (PQ_LUT_LEN - 1) as f32;
        for (i, slot) in table.iter_mut().enumerate() {
            let u = (i as f32) / denom;
            let nits = u.powi(4) * PQ_MAX_NITS;
            *slot = pq_encode(nits);
        }
        table
    })
}

#[inline]
fn pq_encode_fast(linear_nits: f32, lut: &[f32; PQ_LUT_LEN]) -> f32 {
    let nits = sanitise_scrgb(linear_nits).min(PQ_MAX_NITS);
    if nits <= 0.0 {
        return 0.0;
    }
    let norm = nits / PQ_MAX_NITS;
    let u = norm.sqrt().sqrt();
    if u < 2.0 / ((PQ_LUT_LEN - 1) as f32) {
        return pq_encode(nits);
    }
    let pos = u * ((PQ_LUT_LEN - 1) as f32);
    let idx = (pos as usize).min(PQ_LUT_LEN - 2);
    let frac = pos - (idx as f32);
    lut[idx] + (lut[idx + 1] - lut[idx]) * frac
}

fn worker_count(height: u32, px_count: usize) -> usize {
    if height < 64 || px_count < 65_536 {
        return 1;
    }
    thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .clamp(1, 16)
}

/// Decode an IEEE-754 binary16 half-float bit pattern into `f32`.
#[inline]
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits & 0x8000) << 16;
    let exp = u32::from((bits >> 10) & 0x1f);
    let mant = u32::from(bits & 0x03ff);

    let out_bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal binary16 -> normalize into binary32.
            let mut m = mant;
            let mut e = 127 - 15 + 1;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03ff;
            sign | (e << 23) | (m << 13)
        }
    } else if exp == 0x1f {
        // Inf or NaN.
        sign | (0xff << 23) | (mant << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (mant << 13)
    };

    f32::from_bits(out_bits)
}

/// Convert one scRGB pixel (`1.0 == 80 nits`) to 16-bit PQ BT.2020 RGB samples (`0..=65535`).
pub fn scrgb_to_hdr_pq_rgb16(scrgb: [f32; 3], peak_nits: f32) -> [u16; 3] {
    let peak = if peak_nits.is_finite() && peak_nits > 0.0 {
        peak_nits.min(PQ_MAX_NITS)
    } else {
        1000.0
    };
    let lut = pq_lut();
    scrgb_to_hdr_pq_rgb16_with_lut(scrgb, peak, lut)
}

#[inline]
fn scrgb_to_hdr_pq_rgb16_with_lut(
    scrgb: [f32; 3],
    peak: f32,
    lut: &[f32; PQ_LUT_LEN],
) -> [u16; 3] {
    let linear_709 = [
        (sanitise_scrgb(scrgb[0]) * SCRGB_WHITE_NITS).min(peak),
        (sanitise_scrgb(scrgb[1]) * SCRGB_WHITE_NITS).min(peak),
        (sanitise_scrgb(scrgb[2]) * SCRGB_WHITE_NITS).min(peak),
    ];
    let bt2020 = [
        BT709_TO_BT2020[0][0] * linear_709[0]
            + BT709_TO_BT2020[0][1] * linear_709[1]
            + BT709_TO_BT2020[0][2] * linear_709[2],
        BT709_TO_BT2020[1][0] * linear_709[0]
            + BT709_TO_BT2020[1][1] * linear_709[1]
            + BT709_TO_BT2020[1][2] * linear_709[2],
        BT709_TO_BT2020[2][0] * linear_709[0]
            + BT709_TO_BT2020[2][1] * linear_709[1]
            + BT709_TO_BT2020[2][2] * linear_709[2],
    ];
    [
        (pq_encode_fast(bt2020[0], lut).clamp(0.0, 1.0) * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as u16,
        (pq_encode_fast(bt2020[1], lut).clamp(0.0, 1.0) * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as u16,
        (pq_encode_fast(bt2020[2], lut).clamp(0.0, 1.0) * 65535.0)
            .round()
            .clamp(0.0, 65535.0) as u16,
    ]
}

/// Tonemap one scRGB pixel (`1.0 == 80 nits`) to 8-bit sRGB `[R, G, B]`.
pub fn scrgb_to_srgb8(scrgb: [f32; 3], tonemap: &TonemapConfig) -> [u8; 3] {
    let prepared = PreparedTonemap::new(tonemap);
    let lut = linear_to_srgb_u8_lut();
    prepared.scrgb_to_srgb8(scrgb, lut)
}

/// Convert `still` (optionally cropped) to tightly packed 8-bit sRGB `rgb` pixels without PNG encoding.
pub fn render_sdr_pixels(
    still: &CapturedStill,
    region: Option<CropRect>,
    tonemap: &TonemapConfig,
) -> Result<RenderedSdrPixels, ExportError> {
    still
        .validate()
        .map_err(|e| ExportError::Unsupported(e.to_string()))?;
    let crop = resolve_crop(still, region)?;

    let px_count = (crop.width as usize) * (crop.height as usize);
    let mut rgb = vec![0u8; px_count * 3];
    convert_sdr_buffers(still, crop, tonemap, &mut rgb, None);

    Ok(RenderedSdrPixels {
        width: crop.width,
        height: crop.height,
        rgb,
    })
}

/// Expand tightly packed 8-bit RGB (`width * height * 3`) into RGBA (`width * height * 4`).
pub fn rgba_from_rgb(rgb: &[u8]) -> Vec<u8> {
    let px_count = rgb.len() / 3;
    let mut rgba = vec![0u8; px_count * 4];
    let workers = if px_count < 65_536 {
        1
    } else {
        thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .clamp(1, 16)
    };

    if workers == 1 {
        expand_rgb_to_rgba_slice(rgb, &mut rgba);
    } else {
        let px_per_band = px_count.div_ceil(workers);
        thread::scope(|scope| {
            for (src_band, dst_band) in rgb
                .chunks(px_per_band * 3)
                .zip(rgba.chunks_mut(px_per_band * 4))
            {
                scope.spawn(move || expand_rgb_to_rgba_slice(src_band, dst_band));
            }
        });
    }
    rgba
}

#[inline]
fn expand_rgb_to_rgba_slice(rgb: &[u8], rgba: &mut [u8]) {
    for (src, dst) in rgb
        .as_chunks::<3>()
        .0
        .iter()
        .zip(rgba.as_chunks_mut::<4>().0.iter_mut())
    {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
        dst[3] = 255;
    }
}

/// Crop tightly packed 8-bit RGB (`full_width * full_height * 3`) to `crop`.
pub fn crop_rgb(
    full_width: u32,
    full_height: u32,
    full_rgb: &[u8],
    crop: CropRect,
) -> Result<Vec<u8>, ExportError> {
    let valid = crop
        .validate_against(full_width, full_height)
        .map_err(|e| ExportError::Unsupported(e.to_string()))?;
    let expected = (full_width as usize) * (full_height as usize) * 3;
    if full_rgb.len() != expected {
        return Err(ExportError::Unsupported(
            "cached RGB buffer size does not match frame dimensions".to_string(),
        ));
    }

    let src_stride = (full_width as usize) * 3;
    let src_x_bytes = (valid.x as usize) * 3;
    let row_bytes = (valid.width as usize) * 3;
    let mut out = vec![0u8; row_bytes * (valid.height as usize)];

    for (dy, dst_row) in out.chunks_exact_mut(row_bytes).enumerate() {
        let sy = (valid.y as usize) + dy;
        let offset = sy * src_stride + src_x_bytes;
        dst_row.copy_from_slice(&full_rgb[offset..offset + row_bytes]);
    }
    Ok(out)
}

/// Encode tightly packed 8-bit sRGB RGB bytes (`width * height * 3`) into an sRGB-tagged PNG.
pub fn encode_sdr_png_from_rgb(
    width: u32,
    height: u32,
    rgb: &[u8],
) -> Result<Vec<u8>, ExportError> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(3))
        .ok_or_else(|| ExportError::Unsupported("screenshot dimensions overflow".to_string()))?;
    if width == 0 || height == 0 || rgb.len() != expected {
        return Err(ExportError::Unsupported(
            "RGB buffer does not match PNG dimensions".to_string(),
        ));
    }

    let mut png_bytes = Vec::with_capacity(expected / 2);
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, width, height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| ExportError::Unsupported(format!("png header failed: {e}")))?;
        // Perceptual rendering intent (`0`) for sRGB PNG.
        writer
            .write_chunk(png::chunk::ChunkType(*b"sRGB"), &[0])
            .map_err(|e| ExportError::Unsupported(format!("png sRGB chunk failed: {e}")))?;
        writer
            .write_image_data(rgb)
            .map_err(|e| ExportError::Unsupported(format!("png encode failed: {e}")))?;
    }
    Ok(png_bytes)
}

/// Encode tightly packed 8-bit RGB (`width * height * 3`) into an uncompressed 24-bit BMP.
pub fn encode_bmp24_from_rgb(width: u32, height: u32, rgb: &[u8]) -> Result<Vec<u8>, ExportError> {
    let px_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| ExportError::Unsupported("BMP dimensions overflow".to_string()))?;
    let expected = px_count
        .checked_mul(3)
        .ok_or_else(|| ExportError::Unsupported("BMP buffer overflow".to_string()))?;
    if width == 0 || height == 0 || rgb.len() != expected {
        return Err(ExportError::Unsupported(
            "RGB buffer does not match BMP dimensions".to_string(),
        ));
    }

    let src_row_bytes = (width as usize) * 3;
    let dst_row_stride = (src_row_bytes + 3) & !3;
    let image_bytes = dst_row_stride
        .checked_mul(height as usize)
        .ok_or_else(|| ExportError::Unsupported("BMP image size overflow".to_string()))?;
    let total_bytes = 54usize
        .checked_add(image_bytes)
        .ok_or_else(|| ExportError::Unsupported("BMP total size overflow".to_string()))?;
    let file_size_u32 = u32::try_from(total_bytes)
        .map_err(|_| ExportError::Unsupported("BMP exceeds 4 GiB limit".to_string()))?;
    let image_size_u32 = u32::try_from(image_bytes)
        .map_err(|_| ExportError::Unsupported("BMP exceeds 4 GiB limit".to_string()))?;

    let mut out = vec![0u8; total_bytes];
    // BITMAPFILEHEADER (14 bytes)
    out[0..2].copy_from_slice(b"BM");
    out[2..6].copy_from_slice(&file_size_u32.to_le_bytes());
    out[10..14].copy_from_slice(&54u32.to_le_bytes());

    // BITMAPINFOHEADER (40 bytes)
    out[14..18].copy_from_slice(&40u32.to_le_bytes());
    out[18..22].copy_from_slice(&(width as i32).to_le_bytes());
    out[22..26].copy_from_slice(&(height as i32).to_le_bytes());
    out[26..28].copy_from_slice(&1u16.to_le_bytes());
    out[28..30].copy_from_slice(&24u16.to_le_bytes());
    out[34..38].copy_from_slice(&image_size_u32.to_le_bytes());

    let workers = worker_count(height, px_count);
    let pixels_out = &mut out[54..];
    if workers == 1 {
        write_bmp_band(rgb, pixels_out, height as usize, 0, src_row_bytes, dst_row_stride);
    } else {
        let band_rows = (height as usize).div_ceil(workers);
        thread::scope(|scope| {
            for (band_idx, dst_band) in pixels_out.chunks_mut(band_rows * dst_row_stride).enumerate() {
                let start_dst_row = band_idx * band_rows;
                let rows_in_band = dst_band.len() / dst_row_stride;
                scope.spawn(move || {
                    write_bmp_band(
                        rgb,
                        dst_band,
                        height as usize,
                        start_dst_row,
                        src_row_bytes,
                        dst_row_stride,
                    );
                    let _ = rows_in_band;
                });
            }
        });
    }

    Ok(out)
}

fn write_bmp_band(
    rgb: &[u8],
    dst_band: &mut [u8],
    total_height: usize,
    start_dst_row: usize,
    src_row_bytes: usize,
    dst_row_stride: usize,
) {
    for (local_row, dst_row) in dst_band.chunks_exact_mut(dst_row_stride).enumerate() {
        let dst_y = start_dst_row + local_row;
        let src_y = total_height - 1 - dst_y;
        let src_row = &rgb[src_y * src_row_bytes..(src_y + 1) * src_row_bytes];
        for (src_px, dst_px) in src_row
            .as_chunks::<3>()
            .0
            .iter()
            .zip(dst_row[..src_row_bytes].as_chunks_mut::<3>().0.iter_mut())
        {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
        }
    }
}

fn convert_sdr_buffers(
    still: &CapturedStill,
    crop: CropRect,
    tonemap: &TonemapConfig,
    rgb: &mut [u8],
    rgba: Option<&mut [u8]>,
) {
    let crop_w = crop.width as usize;
    let crop_h = crop.height as usize;
    let px_count = crop_w * crop_h;
    let workers = worker_count(crop.height, px_count);
    let rgb_stride = crop_w * 3;
    let rgba_stride = crop_w * 4;

    match still.format {
        StillPixelFormat::Bgra8Srgb => {
            let src_stride = (still.width as usize) * 4;
            let src_x_bytes = (crop.x as usize) * 4;
            let src_row_bytes = crop_w * 4;
            let src_start_y = crop.y as usize;

            if workers == 1 {
                convert_bgra_band(
                    &still.pixels,
                    src_stride,
                    src_start_y,
                    src_x_bytes,
                    src_row_bytes,
                    rgb,
                    rgba,
                    rgb_stride,
                    rgba_stride,
                );
            } else {
                let band_rows = crop_h.div_ceil(workers);
                let pixels = &still.pixels;
                thread::scope(|scope| match rgba {
                    Some(rgba_buf) => {
                        for (band_idx, (rgb_band, rgba_band)) in rgb
                            .chunks_mut(band_rows * rgb_stride)
                            .zip(rgba_buf.chunks_mut(band_rows * rgba_stride))
                            .enumerate()
                        {
                            let band_y = src_start_y + band_idx * band_rows;
                            scope.spawn(move || {
                                convert_bgra_band(
                                    pixels,
                                    src_stride,
                                    band_y,
                                    src_x_bytes,
                                    src_row_bytes,
                                    rgb_band,
                                    Some(rgba_band),
                                    rgb_stride,
                                    rgba_stride,
                                );
                            });
                        }
                    }
                    None => {
                        for (band_idx, rgb_band) in
                            rgb.chunks_mut(band_rows * rgb_stride).enumerate()
                        {
                            let band_y = src_start_y + band_idx * band_rows;
                            scope.spawn(move || {
                                convert_bgra_band(
                                    pixels,
                                    src_stride,
                                    band_y,
                                    src_x_bytes,
                                    src_row_bytes,
                                    rgb_band,
                                    None,
                                    rgb_stride,
                                    rgba_stride,
                                );
                            });
                        }
                    }
                });
            }
        }
        StillPixelFormat::Rgba16FloatScrgb => {
            let src_stride = (still.width as usize) * 8;
            let src_x_bytes = (crop.x as usize) * 8;
            let src_row_bytes = crop_w * 8;
            let src_start_y = crop.y as usize;
            let mut effective_tm = *tonemap;
            if let Some(peak) = still.color.peak_nits {
                effective_tm.peak_nits = peak;
            }
            let prepared = PreparedTonemap::new(&effective_tm);
            let lut = linear_to_srgb_u8_lut();

            if workers == 1 {
                convert_scrgb_sdr_band(
                    &still.pixels,
                    src_stride,
                    src_start_y,
                    src_x_bytes,
                    src_row_bytes,
                    prepared,
                    lut,
                    rgb,
                    rgba,
                    rgb_stride,
                    rgba_stride,
                );
            } else {
                let band_rows = crop_h.div_ceil(workers);
                let pixels = &still.pixels;
                thread::scope(|scope| match rgba {
                    Some(rgba_buf) => {
                        for (band_idx, (rgb_band, rgba_band)) in rgb
                            .chunks_mut(band_rows * rgb_stride)
                            .zip(rgba_buf.chunks_mut(band_rows * rgba_stride))
                            .enumerate()
                        {
                            let band_y = src_start_y + band_idx * band_rows;
                            scope.spawn(move || {
                                convert_scrgb_sdr_band(
                                    pixels,
                                    src_stride,
                                    band_y,
                                    src_x_bytes,
                                    src_row_bytes,
                                    prepared,
                                    lut,
                                    rgb_band,
                                    Some(rgba_band),
                                    rgb_stride,
                                    rgba_stride,
                                );
                            });
                        }
                    }
                    None => {
                        for (band_idx, rgb_band) in
                            rgb.chunks_mut(band_rows * rgb_stride).enumerate()
                        {
                            let band_y = src_start_y + band_idx * band_rows;
                            scope.spawn(move || {
                                convert_scrgb_sdr_band(
                                    pixels,
                                    src_stride,
                                    band_y,
                                    src_x_bytes,
                                    src_row_bytes,
                                    prepared,
                                    lut,
                                    rgb_band,
                                    None,
                                    rgb_stride,
                                    rgba_stride,
                                );
                            });
                        }
                    }
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_bgra_band(
    pixels: &[u8],
    src_stride: usize,
    start_y: usize,
    src_x_bytes: usize,
    src_row_bytes: usize,
    rgb_band: &mut [u8],
    mut rgba_band: Option<&mut [u8]>,
    rgb_stride: usize,
    rgba_stride: usize,
) {
    let rows = rgb_band.len() / rgb_stride;
    for row_idx in 0..rows {
        let offset = (start_y + row_idx) * src_stride + src_x_bytes;
        let src_row = &pixels[offset..offset + src_row_bytes];
        let dst_rgb = &mut rgb_band[row_idx * rgb_stride..(row_idx + 1) * rgb_stride];

        if let Some(rgba_slice) = rgba_band.as_deref_mut() {
            let dst_rgba = &mut rgba_slice[row_idx * rgba_stride..(row_idx + 1) * rgba_stride];
            for ((bgra, r_out), ra_out) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_rgb.as_chunks_mut::<3>().0.iter_mut())
                .zip(dst_rgba.as_chunks_mut::<4>().0.iter_mut())
            {
                let r = bgra[2];
                let g = bgra[1];
                let b = bgra[0];
                *r_out = [r, g, b];
                *ra_out = [r, g, b, 255];
            }
        } else {
            for (bgra, r_out) in src_row
                .as_chunks::<4>()
                .0
                .iter()
                .zip(dst_rgb.as_chunks_mut::<3>().0.iter_mut())
            {
                *r_out = [bgra[2], bgra[1], bgra[0]];
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn convert_scrgb_sdr_band(
    pixels: &[u8],
    src_stride: usize,
    start_y: usize,
    src_x_bytes: usize,
    src_row_bytes: usize,
    prepared: PreparedTonemap,
    lut: &[u8; SRGB_LUT_LEN],
    rgb_band: &mut [u8],
    mut rgba_band: Option<&mut [u8]>,
    rgb_stride: usize,
    rgba_stride: usize,
) {
    let rows = rgb_band.len() / rgb_stride;
    for row_idx in 0..rows {
        let offset = (start_y + row_idx) * src_stride + src_x_bytes;
        let src_row = &pixels[offset..offset + src_row_bytes];
        let dst_rgb = &mut rgb_band[row_idx * rgb_stride..(row_idx + 1) * rgb_stride];

        if let Some(rgba_slice) = rgba_band.as_deref_mut() {
            let dst_rgba = &mut rgba_slice[row_idx * rgba_stride..(row_idx + 1) * rgba_stride];
            for ((px, r_out), ra_out) in src_row
                .as_chunks::<8>()
                .0
                .iter()
                .zip(dst_rgb.as_chunks_mut::<3>().0.iter_mut())
                .zip(dst_rgba.as_chunks_mut::<4>().0.iter_mut())
            {
                let r = f16_to_f32(u16::from_le_bytes([px[0], px[1]]));
                let g = f16_to_f32(u16::from_le_bytes([px[2], px[3]]));
                let b = f16_to_f32(u16::from_le_bytes([px[4], px[5]]));
                let [sr, sg, sb] = prepared.scrgb_to_srgb8([r, g, b], lut);
                *r_out = [sr, sg, sb];
                *ra_out = [sr, sg, sb, 255];
            }
        } else {
            for (px, r_out) in src_row
                .as_chunks::<8>()
                .0
                .iter()
                .zip(dst_rgb.as_chunks_mut::<3>().0.iter_mut())
            {
                let r = f16_to_f32(u16::from_le_bytes([px[0], px[1]]));
                let g = f16_to_f32(u16::from_le_bytes([px[2], px[3]]));
                let b = f16_to_f32(u16::from_le_bytes([px[4], px[5]]));
                *r_out = prepared.scrgb_to_srgb8([r, g, b], lut);
            }
        }
    }
}

/// Render an 8-bit sRGB image (both tightly packed RGBA for clipboard and encoded PNG bytes)
/// from `still`, optionally cropped to `region`.
pub fn render_sdr_image(
    still: &CapturedStill,
    region: Option<CropRect>,
    tonemap: &TonemapConfig,
) -> Result<RenderedSdrImage, ExportError> {
    still
        .validate()
        .map_err(|e| ExportError::Unsupported(e.to_string()))?;
    let crop = resolve_crop(still, region)?;

    let px_count = (crop.width as usize) * (crop.height as usize);
    let mut rgba = vec![0u8; px_count * 4];
    let mut rgb = vec![0u8; px_count * 3];
    convert_sdr_buffers(still, crop, tonemap, &mut rgb, Some(&mut rgba));
    let png_bytes = encode_sdr_png_from_rgb(crop.width, crop.height, &rgb)?;

    Ok(RenderedSdrImage {
        width: crop.width,
        height: crop.height,
        rgba,
        png_bytes,
    })
}

/// Encode a 16-bit PQ BT.2020 PNG master from an HDR scRGB `CapturedStill`.
pub fn encode_hdr_pq_png(
    still: &CapturedStill,
    region: Option<CropRect>,
    peak_nits: f32,
    sdr_white_nits: f32,
) -> Result<Vec<u8>, ExportError> {
    still
        .validate()
        .map_err(|e| ExportError::Unsupported(e.to_string()))?;
    if still.format != StillPixelFormat::Rgba16FloatScrgb {
        return Err(ExportError::Unsupported(
            "HDR master PNG requires an HDR scRGB capture".to_string(),
        ));
    }
    let crop = resolve_crop(still, region)?;

    let crop_w = crop.width as usize;
    let crop_h = crop.height as usize;
    let px_count = crop_w * crop_h;
    let dst_stride = crop_w * 6;
    let mut rgb16_be = vec![0u8; px_count * 6];
    let src_stride = (still.width as usize) * 8;
    let src_x_bytes = (crop.x as usize) * 8;
    let src_row_bytes = crop_w * 8;
    let src_start_y = crop.y as usize;
    let peak = if peak_nits.is_finite() && peak_nits > 0.0 {
        peak_nits.min(PQ_MAX_NITS)
    } else {
        1000.0
    };
    let lut = pq_lut();
    let workers = worker_count(crop.height, px_count);

    if workers == 1 {
        convert_scrgb_pq16_band(
            &still.pixels,
            src_stride,
            src_start_y,
            src_x_bytes,
            src_row_bytes,
            peak,
            lut,
            &mut rgb16_be,
            dst_stride,
        );
    } else {
        let band_rows = crop_h.div_ceil(workers);
        let pixels = &still.pixels;
        thread::scope(|scope| {
            for (band_idx, dst_band) in rgb16_be.chunks_mut(band_rows * dst_stride).enumerate() {
                let band_y = src_start_y + band_idx * band_rows;
                scope.spawn(move || {
                    convert_scrgb_pq16_band(
                        pixels,
                        src_stride,
                        band_y,
                        src_x_bytes,
                        src_row_bytes,
                        peak,
                        lut,
                        dst_band,
                        dst_stride,
                    );
                });
            }
        });
    }

    let mut png_bytes = Vec::with_capacity(px_count * 3);
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, crop.width, crop.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Sixteen);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder
            .write_header()
            .map_err(|e| ExportError::Unsupported(format!("hdr png header failed: {e}")))?;

        // cICP: BT.2020 (9), SMPTE ST 2084 PQ (16), Identity RGB matrix (0), Full range (1).
        writer
            .write_chunk(png::chunk::ChunkType(*b"cICP"), &[9, 16, 0, 1])
            .map_err(|e| ExportError::Unsupported(format!("png cICP chunk failed: {e}")))?;

        // cLLI: MaxCLL and MaxFALL scaled by 10,000 in 1/10000 cd/m^2 units.
        let max_cll = (peak_nits.clamp(1.0, PQ_MAX_NITS) * 10_000.0).round() as u32;
        let max_fall = (sdr_white_nits.clamp(1.0, PQ_MAX_NITS) * 10_000.0).round() as u32;
        let mut clli = [0u8; 8];
        clli[0..4].copy_from_slice(&max_cll.to_be_bytes());
        clli[4..8].copy_from_slice(&max_fall.to_be_bytes());
        writer
            .write_chunk(png::chunk::ChunkType(*b"cLLI"), &clli)
            .map_err(|e| ExportError::Unsupported(format!("png cLLI chunk failed: {e}")))?;

        writer
            .write_image_data(&rgb16_be)
            .map_err(|e| ExportError::Unsupported(format!("hdr png encode failed: {e}")))?;
    }

    Ok(png_bytes)
}

#[allow(clippy::too_many_arguments)]
fn convert_scrgb_pq16_band(
    pixels: &[u8],
    src_stride: usize,
    start_y: usize,
    src_x_bytes: usize,
    src_row_bytes: usize,
    peak: f32,
    lut: &[f32; PQ_LUT_LEN],
    dst_band: &mut [u8],
    dst_stride: usize,
) {
    let rows = dst_band.len() / dst_stride;
    for row_idx in 0..rows {
        let offset = (start_y + row_idx) * src_stride + src_x_bytes;
        let src_row = &pixels[offset..offset + src_row_bytes];
        let dst_row = &mut dst_band[row_idx * dst_stride..(row_idx + 1) * dst_stride];
        for (px, dst_px) in src_row
            .as_chunks::<8>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<6>().0.iter_mut())
        {
            let r = f16_to_f32(u16::from_le_bytes([px[0], px[1]]));
            let g = f16_to_f32(u16::from_le_bytes([px[2], px[3]]));
            let b = f16_to_f32(u16::from_le_bytes([px[4], px[5]]));
            let [pr, pg, pb] = scrgb_to_hdr_pq_rgb16_with_lut([r, g, b], peak, lut);
            let r_be = pr.to_be_bytes();
            let g_be = pg.to_be_bytes();
            let b_be = pb.to_be_bytes();
            dst_px[0] = r_be[0];
            dst_px[1] = r_be[1];
            dst_px[2] = g_be[0];
            dst_px[3] = g_be[1];
            dst_px[4] = b_be[0];
            dst_px[5] = b_be[1];
        }
    }
}

/// Save a full or region screenshot to `<dest_dir>/<filename_stem>.png`, plus
/// `<filename_stem>.hdr.png` when HDR, plus `<filename_stem>.bloop.json` sidecar.
pub fn save_screenshot(
    still: &CapturedStill,
    dest_dir: &Path,
    filename_stem: &str,
    region: Option<CropRect>,
    tonemap_override: Option<TonemapConfig>,
) -> Result<(SavedScreenshot, RenderedSdrImage), ExportError> {
    still
        .validate()
        .map_err(|e| ExportError::Unsupported(e.to_string()))?;
    let crop = resolve_crop(still, region)?;
    fs::create_dir_all(dest_dir)?;

    let peak_nits = still.color.peak_nits;
    let sdr_white_nits = still.sdr_white_nits;
    let tonemap = tonemap_override.unwrap_or(TonemapConfig {
        peak_nits: peak_nits.unwrap_or(1000.0),
        sdr_white_nits: sdr_white_nits.unwrap_or(203.0),
        ..TonemapConfig::default()
    });

    let is_hdr_scrgb = still.color.is_hdr() && still.format == StillPixelFormat::Rgba16FloatScrgb;
    let (rendered, hdr_png_opt) = if is_hdr_scrgb {
        let peak_val = peak_nits.unwrap_or(1000.0);
        let white_val = sdr_white_nits.unwrap_or(203.0);
        thread::scope(|scope| {
            let sdr_handle = scope.spawn(|| render_sdr_image(still, Some(crop), &tonemap));
            let hdr_handle =
                scope.spawn(|| encode_hdr_pq_png(still, Some(crop), peak_val, white_val));
            let sdr_res = sdr_handle
                .join()
                .map_err(|_| ExportError::Unsupported("SDR screenshot thread panicked".to_string()))?;
            let hdr_res = hdr_handle
                .join()
                .map_err(|_| ExportError::Unsupported("HDR screenshot thread panicked".to_string()))?;
            Ok::<_, ExportError>((sdr_res?, Some(hdr_res?)))
        })?
    } else {
        (render_sdr_image(still, Some(crop), &tonemap)?, None)
    };

    let sdr_path = dest_dir.join(format!("{filename_stem}.png"));
    write_atomic_bytes(&sdr_path, &rendered.png_bytes)?;

    let mut hdr_master_path = None;
    let mut hdr_bytes = None;
    let mut hdr_file_name = None;

    if let Some(hdr_png) = hdr_png_opt {
        let file_name = format!("{filename_stem}.hdr.png");
        let master_path = dest_dir.join(&file_name);
        write_atomic_bytes(&master_path, &hdr_png)?;
        hdr_bytes = Some(hdr_png.len() as u64);
        hdr_master_path = Some(master_path);
        hdr_file_name = Some(file_name);
    }

    let saved_region = region.map(ScreenshotRegion::from);
    let sidecar_path = sdr_path.with_extension("bloop.json");
    write_sidecar_file(
        &sidecar_path,
        crop,
        still.color.is_hdr(),
        peak_nits,
        sdr_white_nits,
        hdr_file_name.as_deref(),
        saved_region,
        None,
    )?;

    let saved = SavedScreenshot {
        sdr_path,
        hdr_master_path,
        sidecar_path,
        width: crop.width,
        height: crop.height,
        bytes: rendered.png_bytes.len() as u64,
        hdr_bytes,
        is_hdr: still.color.is_hdr(),
        peak_nits,
        sdr_white_nits,
        region: saved_region,
    };

    Ok((saved, rendered))
}

/// Save only the 8-bit sRGB PNG + initial `.bloop.json` sidecar (reusing cached RGB pixels when available).
pub fn save_screenshot_sdr(
    still: &CapturedStill,
    dest_dir: &Path,
    filename_stem: &str,
    region: Option<CropRect>,
    cached_full_rgb: Option<&RenderedSdrPixels>,
    tonemap_override: Option<TonemapConfig>,
) -> Result<(SavedScreenshot, RenderedSdrImage), ExportError> {
    save_screenshot_sdr_with_meta(
        still,
        dest_dir,
        filename_stem,
        region,
        cached_full_rgb,
        tonemap_override,
        None,
    )
}

/// Save the 8-bit sRGB PNG + `.bloop.json` sidecar including optional game/app metadata.
pub fn save_screenshot_sdr_with_meta(
    still: &CapturedStill,
    dest_dir: &Path,
    filename_stem: &str,
    region: Option<CropRect>,
    cached_full_rgb: Option<&RenderedSdrPixels>,
    tonemap_override: Option<TonemapConfig>,
    meta: Option<&ScreenshotMeta>,
) -> Result<(SavedScreenshot, RenderedSdrImage), ExportError> {
    save_screenshot_sdr_in_dirs(
        still,
        dest_dir,
        filename_stem,
        region,
        cached_full_rgb,
        tonemap_override,
        meta,
        None,
    )
}

/// Save the 8-bit sRGB PNG into `dest_dir` and its `.bloop.json` sidecar into
/// `sidecar_dir` (when `Some`) or alongside the PNG (when `None`).
#[allow(clippy::too_many_arguments)]
pub fn save_screenshot_sdr_in_dirs(
    still: &CapturedStill,
    dest_dir: &Path,
    filename_stem: &str,
    region: Option<CropRect>,
    cached_full_rgb: Option<&RenderedSdrPixels>,
    tonemap_override: Option<TonemapConfig>,
    meta: Option<&ScreenshotMeta>,
    sidecar_dir: Option<&Path>,
) -> Result<(SavedScreenshot, RenderedSdrImage), ExportError> {
    still
        .validate()
        .map_err(|e| ExportError::Unsupported(e.to_string()))?;
    let crop = resolve_crop(still, region)?;
    fs::create_dir_all(dest_dir)?;

    let peak_nits = still.color.peak_nits;
    let sdr_white_nits = still.sdr_white_nits;
    let rendered = match cached_full_rgb {
        Some(cached) if cached.width == still.width && cached.height == still.height => {
            let rgb = if crop.x == 0
                && crop.y == 0
                && crop.width == still.width
                && crop.height == still.height
            {
                cached.rgb.clone()
            } else {
                crop_rgb(cached.width, cached.height, &cached.rgb, crop)?
            };
            let (rgba, png_bytes) = thread::scope(|scope| {
                let rgba_handle = scope.spawn(|| rgba_from_rgb(&rgb));
                let png_handle =
                    scope.spawn(|| encode_sdr_png_from_rgb(crop.width, crop.height, &rgb));
                let rgba = rgba_handle
                    .join()
                    .map_err(|_| ExportError::Unsupported("RGBA expand thread panicked".to_string()))?;
                let png_bytes = png_handle
                    .join()
                    .map_err(|_| ExportError::Unsupported("PNG encode thread panicked".to_string()))??;
                Ok::<_, ExportError>((rgba, png_bytes))
            })?;
            RenderedSdrImage {
                width: crop.width,
                height: crop.height,
                rgba,
                png_bytes,
            }
        }
        _ => {
            let tonemap = tonemap_override.unwrap_or(TonemapConfig {
                peak_nits: peak_nits.unwrap_or(1000.0),
                sdr_white_nits: sdr_white_nits.unwrap_or(203.0),
                ..TonemapConfig::default()
            });
            render_sdr_image(still, Some(crop), &tonemap)?
        }
    };

    let sdr_path = dest_dir.join(format!("{filename_stem}.png"));
    write_atomic_bytes(&sdr_path, &rendered.png_bytes)?;

    let saved_region = region.map(ScreenshotRegion::from);
    let sidecar_path = match sidecar_dir {
        Some(dir) => {
            fs::create_dir_all(dir)?;
            dir.join(format!("{filename_stem}.bloop.json"))
        }
        None => sdr_path.with_extension("bloop.json"),
    };
    write_sidecar_file(
        &sidecar_path,
        crop,
        still.color.is_hdr(),
        peak_nits,
        sdr_white_nits,
        None,
        saved_region,
        meta,
    )?;

    let saved = SavedScreenshot {
        sdr_path,
        hdr_master_path: None,
        sidecar_path,
        width: crop.width,
        height: crop.height,
        bytes: rendered.png_bytes.len() as u64,
        hdr_bytes: None,
        is_hdr: still.color.is_hdr(),
        peak_nits,
        sdr_white_nits,
        region: saved_region,
    };
    Ok((saved, rendered))
}

/// Encode and write `<filename_stem>.hdr.png`, then update `<filename_stem>.bloop.json` if `<stem>.png` still exists.
pub fn save_screenshot_hdr_master(
    still: &CapturedStill,
    dest_dir: &Path,
    filename_stem: &str,
    region: Option<CropRect>,
) -> Result<(PathBuf, u64), ExportError> {
    save_screenshot_hdr_master_in_dirs(still, dest_dir, filename_stem, region, None, None)
}

/// Encode and write `<filename_stem>.hdr.png` into `hdr_master_dir` (or `dest_dir`
/// when `None`), updating the `.bloop.json` sidecar in `sidecar_dir` (or `dest_dir`).
pub fn save_screenshot_hdr_master_in_dirs(
    still: &CapturedStill,
    dest_dir: &Path,
    filename_stem: &str,
    region: Option<CropRect>,
    sidecar_dir: Option<&Path>,
    hdr_master_dir: Option<&Path>,
) -> Result<(PathBuf, u64), ExportError> {
    still
        .validate()
        .map_err(|e| ExportError::Unsupported(e.to_string()))?;
    let crop = resolve_crop(still, region)?;
    let peak_nits = still.color.peak_nits;
    let sdr_white_nits = still.sdr_white_nits;

    let hdr_png = encode_hdr_pq_png(
        still,
        Some(crop),
        peak_nits.unwrap_or(1000.0),
        sdr_white_nits.unwrap_or(203.0),
    )?;
    let sdr_path = dest_dir.join(format!("{filename_stem}.png"));
    if !sdr_path.exists() {
        return Err(ExportError::Unsupported(
            "screenshot was deleted before HDR master finished".to_string(),
        ));
    }

    let file_name = format!("{filename_stem}.hdr.png");
    let master_dir = hdr_master_dir.unwrap_or(dest_dir);
    fs::create_dir_all(master_dir)?;
    let master_path = master_dir.join(&file_name);
    write_atomic_bytes(&master_path, &hdr_png)?;
    let hdr_bytes = hdr_png.len() as u64;

    if sdr_path.exists() {
        let sidecar_path = match sidecar_dir {
            Some(dir) => {
                fs::create_dir_all(dir)?;
                dir.join(format!("{filename_stem}.bloop.json"))
            }
            None => sdr_path.with_extension("bloop.json"),
        };
        let existing_meta = read_existing_screenshot_meta(&sidecar_path);
        let saved_region = region.map(ScreenshotRegion::from);
        write_sidecar_file(
            &sidecar_path,
            crop,
            still.color.is_hdr(),
            peak_nits,
            sdr_white_nits,
            Some(&file_name),
            saved_region,
            existing_meta.as_ref(),
        )?;
    }

    Ok((master_path, hdr_bytes))
}

fn read_existing_screenshot_meta(sidecar_path: &Path) -> Option<ScreenshotMeta> {
    let raw = fs::read_to_string(sidecar_path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let game = val
        .get("game")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let exe_name = val
        .get("exe_name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let favorite = val
        .get("favorite")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    Some(ScreenshotMeta {
        game,
        exe_name,
        favorite,
    })
}

#[allow(clippy::too_many_arguments)]
fn write_sidecar_file(
    sidecar_path: &Path,
    crop: CropRect,
    is_hdr: bool,
    peak_nits: Option<f32>,
    sdr_white_nits: Option<f32>,
    hdr_master_file: Option<&str>,
    region: Option<ScreenshotRegion>,
    meta: Option<&ScreenshotMeta>,
) -> Result<(), ExportError> {
    let sidecar = ScreenshotSidecar {
        kind: "screenshot",
        width: crop.width,
        height: crop.height,
        is_hdr,
        peak_nits,
        sdr_white_nits,
        hdr_master_file,
        region,
        game: meta.and_then(|m| m.game.as_deref()),
        exe_name: meta.and_then(|m| m.exe_name.as_deref()),
        favorite: meta.is_some_and(|m| m.favorite),
    };
    let sidecar_bytes = serde_json::to_vec_pretty(&sidecar)
        .map_err(|e| ExportError::Unsupported(format!("sidecar serialize failed: {e}")))?;
    write_atomic_bytes(sidecar_path, &sidecar_bytes)
}

/// Write a full-display SDR PNG to `output` for the frozen region-selector overlay.
pub fn write_preview_png(
    still: &CapturedStill,
    output: &Path,
    tonemap_override: Option<TonemapConfig>,
) -> Result<RenderedSdrImage, ExportError> {
    let tonemap = tonemap_override.unwrap_or(TonemapConfig {
        peak_nits: still.color.peak_nits.unwrap_or(1000.0),
        sdr_white_nits: still.sdr_white_nits.unwrap_or(203.0),
        ..TonemapConfig::default()
    });
    let rendered = render_sdr_image(still, None, &tonemap)?;
    write_atomic_bytes(output, &rendered.png_bytes)?;
    Ok(rendered)
}

/// Write a full-display uncompressed 24-bit BMP to `output` for instant region-overlay loading,
/// returning the converted SDR RGB pixels for crop reuse on commit.
pub fn write_preview_bmp(
    still: &CapturedStill,
    output: &Path,
    tonemap_override: Option<TonemapConfig>,
) -> Result<RenderedSdrPixels, ExportError> {
    let tonemap = tonemap_override.unwrap_or(TonemapConfig {
        peak_nits: still.color.peak_nits.unwrap_or(1000.0),
        sdr_white_nits: still.sdr_white_nits.unwrap_or(203.0),
        ..TonemapConfig::default()
    });
    let rendered = render_sdr_pixels(still, None, &tonemap)?;
    let bmp_bytes = encode_bmp24_from_rgb(rendered.width, rendered.height, &rendered.rgb)?;
    ensure_parent_dir(output)?;
    fs::write(output, &bmp_bytes)?;
    Ok(rendered)
}

fn resolve_crop(still: &CapturedStill, region: Option<CropRect>) -> Result<CropRect, ExportError> {
    match region {
        Some(rect) => rect
            .validate_against(still.width, still.height)
            .map_err(|e| ExportError::Unsupported(e.to_string())),
        None => Ok(CropRect {
            x: 0,
            y: 0,
            width: still.width,
            height: still.height,
        }),
    }
}

fn write_atomic_bytes(output: &Path, data: &[u8]) -> Result<(), ExportError> {
    ensure_parent_dir(output)?;
    let temp = temp_sibling(output);
    let write_res = (|| -> Result<(), ExportError> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(data)?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&temp);
        return Err(err);
    }
    if output.exists() {
        let _ = fs::remove_file(output);
    }
    fs::rename(&temp, output)?;
    Ok(())
}

fn sanitise_scrgb(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.max(0.0)
    }
}

fn pq_encode(linear_nits: f32) -> f32 {
    let normalised = sanitise_scrgb(linear_nits).min(PQ_MAX_NITS) / PQ_MAX_NITS;
    let powered = normalised.powf(PQ_M1);
    ((PQ_C1 + PQ_C2 * powered) / (1.0 + PQ_C3 * powered)).powf(PQ_M2)
}

fn hable_curve(x: f32) -> f32 {
    let a = 0.15;
    let b = 0.50;
    let c = 0.10;
    let d = 0.20;
    let e = 0.02;
    let f = 0.30;
    ((x * (a * x + c * b) + d * e) / (x * (a * x + b) + d * f)) - e / f
}

fn linear_to_srgb(linear: f32) -> f32 {
    if linear <= 0.003_130_8 {
        linear * 12.92
    } else {
        1.055 * linear.powf(1.0 / 2.4) - 0.055
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bloop_core::color::ColorInfo;

    fn f32_to_f16_bits(v: f32) -> u16 {
        // Test helper covering normal positive/negative finite values, zero, inf, NaN.
        if v.is_nan() {
            return 0x7e00;
        }
        if v == 0.0 {
            return if v.is_sign_negative() { 0x8000 } else { 0x0000 };
        }
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        if v.is_infinite() {
            return sign | 0x7c00;
        }
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        let mant = (bits >> 13) & 0x03ff;
        if exp <= 0 {
            sign
        } else if exp >= 31 {
            sign | 0x7c00
        } else {
            sign | ((exp as u16) << 10) | (mant as u16)
        }
    }

    fn make_hdr_still(width: u32, height: u32, pixels_scrgb: &[[f32; 3]]) -> CapturedStill {
        let mut bytes = Vec::with_capacity(pixels_scrgb.len() * 8);
        for [r, g, b] in pixels_scrgb {
            bytes.extend_from_slice(&f32_to_f16_bits(*r).to_le_bytes());
            bytes.extend_from_slice(&f32_to_f16_bits(*g).to_le_bytes());
            bytes.extend_from_slice(&f32_to_f16_bits(*b).to_le_bytes());
            bytes.extend_from_slice(&f32_to_f16_bits(1.0).to_le_bytes());
        }
        CapturedStill {
            width,
            height,
            format: StillPixelFormat::Rgba16FloatScrgb,
            color: ColorInfo::hdr_pq_2020(1000.0),
            sdr_white_nits: Some(200.0),
            pixels: bytes,
        }
    }

    fn find_chunk(png_bytes: &[u8], name: &[u8; 4]) -> Option<Vec<u8>> {
        let mut idx = 8; // skip 8-byte PNG signature
        while idx + 12 <= png_bytes.len() {
            let len = u32::from_be_bytes(png_bytes[idx..idx + 4].try_into().unwrap()) as usize;
            let ctype = &png_bytes[idx + 4..idx + 8];
            let data_start = idx + 8;
            let data_end = data_start.checked_add(len)?;
            if data_end + 4 > png_bytes.len() {
                break;
            }
            if ctype == name {
                return Some(png_bytes[data_start..data_end].to_vec());
            }
            idx = data_end + 4;
        }
        None
    }

    #[test]
    fn f16_decoder_handles_special_and_normal_values() {
        assert_eq!(f16_to_f32(0x0000), 0.0);
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0x4000), 2.0);
        assert!((f16_to_f32(0x4100) - 2.5).abs() < 1e-6);
        assert_eq!(f16_to_f32(0xbc00), -1.0);
        assert!(f16_to_f32(0x0001) > 0.0);
        assert!(f16_to_f32(0x7c00).is_infinite());
        assert!(f16_to_f32(0x7e00).is_nan());
    }

    #[test]
    fn scrgb_hdr_pq16_matches_st2084_and_clamps_poison() {
        let white_80 = scrgb_to_hdr_pq_rgb16([1.0, 1.0, 1.0], 1000.0);
        let expected_80 = (0.485_857_f32 * 65535.0).round() as u16;
        assert!((i32::from(white_80[0]) - i32::from(expected_80)).abs() <= 2);

        let peak_1000 = scrgb_to_hdr_pq_rgb16([12.5, 12.5, 12.5], 1000.0);
        let expected_1000 = (0.751_827_f32 * 65535.0).round() as u16;
        assert!((i32::from(peak_1000[0]) - i32::from(expected_1000)).abs() <= 2);

        let zeroed = scrgb_to_hdr_pq_rgb16([f32::NAN, -5.0, 0.0], 1000.0);
        assert_eq!(zeroed, [0, 0, 0]);

        let clamped = scrgb_to_hdr_pq_rgb16([f32::NAN, -5.0, f32::INFINITY], 1000.0);
        let expected_bt2020_blue = (pq_encode(0.895_596 * 1000.0) * 65535.0).round() as u16;
        assert!(clamped[0] > 0 && clamped[1] > 0);
        assert!((i32::from(clamped[2]) - i32::from(expected_bt2020_blue)).abs() <= 5);
    }

    #[test]
    fn tonemap_preserves_neutral_grey_and_monotonicity() {
        let cfg = TonemapConfig::default();
        let mut prev = 0u8;
        for level in [0.0, 0.5, 1.0, 2.5, 6.0, 12.5] {
            let [r, g, b] = scrgb_to_srgb8([level, level, level], &cfg);
            assert_eq!(r, g);
            assert_eq!(g, b);
            assert!(r >= prev);
            prev = r;
        }
        assert_eq!(scrgb_to_srgb8([f32::NAN, -1.0, 0.0], &cfg), [0, 0, 0]);
    }

    #[test]
    fn saves_sdr_and_hdr_full_and_cropped_pngs_with_expected_chunks() {
        let dir = std::env::temp_dir().join(format!("bloop-export-shot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);

        // 1. SDR 4x2 BGRA frame with a 2x1 red crop at (1, 1).
        let mut sdr_pixels = vec![0u8; 4 * 2 * 4];
        // Pixel (1,1) and (2,1) in BGRA = pure red (B=0, G=0, R=255, A=255).
        for x in 1..=2 {
            let idx = (4 + x) * 4;
            sdr_pixels[idx] = 0;
            sdr_pixels[idx + 1] = 0;
            sdr_pixels[idx + 2] = 255;
            sdr_pixels[idx + 3] = 255;
        }
        let sdr_still = CapturedStill {
            width: 4,
            height: 2,
            format: StillPixelFormat::Bgra8Srgb,
            color: ColorInfo::sdr_709(),
            sdr_white_nits: None,
            pixels: sdr_pixels,
        };
        let (sdr_saved, sdr_rendered) = save_screenshot(
            &sdr_still,
            &dir,
            "sdr-crop",
            Some(CropRect {
                x: 1,
                y: 1,
                width: 2,
                height: 1,
            }),
            None,
        )
        .expect("save SDR crop");
        assert!(sdr_saved.sdr_path.exists());
        assert!(sdr_saved.hdr_master_path.is_none());
        assert!(sdr_saved.sidecar_path.exists());
        assert_eq!(sdr_saved.width, 2);
        assert_eq!(sdr_saved.height, 1);
        assert_eq!(sdr_rendered.rgba, vec![255, 0, 0, 255, 255, 0, 0, 255]);
        assert_eq!(find_chunk(&sdr_rendered.png_bytes, b"sRGB"), Some(vec![0]));

        // 2. HDR 2x2 scRGB frame -> produces both 8-bit sRGB PNG and 16-bit cICP/cLLI HDR PNG.
        let hdr_still = make_hdr_still(
            2,
            2,
            &[
                [0.0, 0.0, 0.0],
                [2.5, 2.5, 2.5],
                [12.5, 0.0, 0.0],
                [12.5, 12.5, 12.5],
            ],
        );
        let (hdr_saved, hdr_rendered) =
            save_screenshot(&hdr_still, &dir, "hdr-full", None, None).expect("save HDR full");
        assert!(hdr_saved.sdr_path.exists());
        let hdr_master = hdr_saved.hdr_master_path.expect("HDR master created");
        assert!(hdr_master.exists());
        assert_eq!(find_chunk(&hdr_rendered.png_bytes, b"sRGB"), Some(vec![0]));

        let hdr_bytes = fs::read(&hdr_master).unwrap();
        assert_eq!(find_chunk(&hdr_bytes, b"cICP"), Some(vec![9, 16, 0, 1]));
        assert!(find_chunk(&hdr_bytes, b"cLLI").is_some());

        let decoder = png::Decoder::new(std::io::Cursor::new(&hdr_bytes));
        let mut reader = decoder.read_info().expect("decode HDR PNG header");
        assert_eq!(reader.info().width, 2);
        assert_eq!(reader.info().height, 2);
        assert_eq!(reader.info().bit_depth, png::BitDepth::Sixteen);
        assert_eq!(reader.info().color_type, png::ColorType::Rgb);
        let mut buf = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut buf).expect("decode HDR PNG pixels");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pq_lut_matches_exact_st2084_within_one_lsb() {
        let lut = pq_lut();
        for i in 0..=10_000 {
            let nits = if i < 500 {
                (i as f32) * 0.01 // 0..5 nits dark sweep
            } else {
                ((i - 500) as f32 / 9500.0) * PQ_MAX_NITS
            };
            let exact = (pq_encode(nits).clamp(0.0, 1.0) * 65535.0).round() as i32;
            let fast = (pq_encode_fast(nits, lut).clamp(0.0, 1.0) * 65535.0).round() as i32;
            assert!(
                (exact - fast).abs() <= 1,
                "PQ mismatch at {nits} nits: exact={exact}, fast={fast}"
            );
        }
    }

    #[test]
    fn srgb_lut_matches_exact_within_one_lsb() {
        let lut = linear_to_srgb_u8_lut();
        let mut prev = 0u8;
        for i in 0..=10_000 {
            let x = (i as f32) / 10_000.0;
            let exact = (linear_to_srgb(x).clamp(0.0, 1.0) * 255.0).round() as i32;
            let fast = linear_to_srgb_u8_fast(x, lut);
            assert!(
                (exact - i32::from(fast)).abs() <= 1,
                "sRGB mismatch at {x}: exact={exact}, fast={fast}"
            );
            assert!(fast >= prev, "sRGB LUT not monotonic at {x}");
            prev = fast;
        }
    }

    #[test]
    fn bmp24_encodes_valid_header_and_odd_width_padding() {
        // 3x2 image: row bytes = 9, padded stride = 12.
        // top row: R(255,0,0), G(0,255,0), B(0,0,255)
        // bottom row: W(255,255,255), K(0,0,0), Y(255,255,0)
        let rgb = [
            255, 0, 0, 0, 255, 0, 0, 0, 255, // top
            255, 255, 255, 0, 0, 0, 255, 255, 0, // bottom
        ];
        let bmp = encode_bmp24_from_rgb(3, 2, &rgb).expect("encode BMP24");
        assert_eq!(&bmp[0..2], b"BM");
        assert_eq!(u32::from_le_bytes(bmp[2..6].try_into().unwrap()) as usize, bmp.len());
        assert_eq!(bmp.len(), 54 + 12 * 2);
        assert_eq!(i32::from_le_bytes(bmp[18..22].try_into().unwrap()), 3);
        assert_eq!(i32::from_le_bytes(bmp[22..26].try_into().unwrap()), 2);
        assert_eq!(u16::from_le_bytes(bmp[28..30].try_into().unwrap()), 24);
        // Bottom row first in BGR order + 3 padding zero bytes
        assert_eq!(
            &bmp[54..66],
            &[255, 255, 255, 0, 0, 0, 0, 255, 255, 0, 0, 0]
        );
        // Top row second in BGR order + 3 padding zero bytes
        assert_eq!(
            &bmp[66..78],
            &[0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn split_sdr_and_hdr_master_save_with_cached_crop_matches_full_save() {
        let dir = std::env::temp_dir().join(format!("bloop-split-shot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let still = make_hdr_still(
            4,
            4,
            &[
                [0.0, 0.0, 0.0],
                [1.0, 1.0, 1.0],
                [2.5, 1.0, 0.5],
                [12.5, 12.5, 12.5],
                [0.5, 2.5, 1.0],
                [2.5, 2.5, 2.5],
                [6.0, 1.0, 0.2],
                [10.0, 5.0, 1.0],
                [1.0, 0.5, 2.5],
                [3.0, 3.0, 3.0],
                [0.2, 0.2, 0.2],
                [8.0, 8.0, 8.0],
                [4.0, 2.0, 1.0],
                [0.0, 12.5, 0.0],
                [0.0, 0.0, 12.5],
                [1.5, 1.5, 1.5],
            ],
        );

        let bmp_path = dir.join("preview.bmp");
        let cached = write_preview_bmp(&still, &bmp_path, None).expect("write BMP preview");
        assert!(bmp_path.exists());
        assert_eq!(cached.width, 4);
        assert_eq!(cached.height, 4);

        let crop = CropRect {
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        };
        let (sdr_saved, sdr_rendered) =
            save_screenshot_sdr(&still, &dir, "split-shot", Some(crop), Some(&cached), None)
                .expect("save SDR split");
        assert!(sdr_saved.sdr_path.exists());
        assert!(sdr_saved.hdr_master_path.is_none());

        let (direct_saved, direct_rendered) =
            save_screenshot(&still, &dir, "direct-shot", Some(crop), None).expect("direct save");
        assert_eq!(sdr_rendered.rgba, direct_rendered.rgba);
        assert_eq!(sdr_rendered.png_bytes, direct_rendered.png_bytes);
        assert_eq!(sdr_saved.width, direct_saved.width);
        assert_eq!(sdr_saved.height, direct_saved.height);

        let (hdr_path, hdr_bytes) =
            save_screenshot_hdr_master(&still, &dir, "split-shot", Some(crop))
                .expect("save HDR master split");
        assert!(hdr_path.exists());
        assert!(hdr_bytes > 0);
        let sidecar_raw = fs::read_to_string(&sdr_saved.sidecar_path).unwrap();
        assert!(sidecar_raw.contains("split-shot.hdr.png"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clean_screenshot_dirs_keep_sdr_folder_png_only() {
        let dir = std::env::temp_dir().join(format!("bloop-clean-shot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let shot_dir = dir.join("screenshots");
        let sc_dir = dir.join("data").join("metadata").join("screenshots");
        let hdr_dir = dir.join("data").join("hdr-masters");

        let still = make_hdr_still(16, 16, &vec![[0.5, 0.5, 0.5]; 16 * 16]);
        let meta = ScreenshotMeta {
            game: Some("Elden Ring".to_string()),
            exe_name: Some("eldenring.exe".to_string()),
            favorite: false,
        };
        let (saved, _) = save_screenshot_sdr_in_dirs(
            &still,
            &shot_dir,
            "clean-shot",
            None,
            None,
            None,
            Some(&meta),
            Some(&sc_dir),
        )
        .expect("save SDR in clean dirs");
        assert_eq!(saved.sdr_path, shot_dir.join("clean-shot.png"));
        assert_eq!(saved.sidecar_path, sc_dir.join("clean-shot.bloop.json"));
        assert!(saved.sidecar_path.exists());

        let (master_path, _) = save_screenshot_hdr_master_in_dirs(
            &still,
            &shot_dir,
            "clean-shot",
            None,
            Some(&sc_dir),
            Some(&hdr_dir),
        )
        .expect("save HDR master in clean dirs");
        assert_eq!(master_path, hdr_dir.join("clean-shot.hdr.png"));
        assert!(master_path.exists());

        let entries: Vec<String> = fs::read_dir(&shot_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["clean-shot.png"]);

        let sc_raw = fs::read_to_string(&saved.sidecar_path).unwrap();
        assert!(sc_raw.contains("clean-shot.hdr.png"));
        assert!(sc_raw.contains("Elden Ring"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn benchmark_2560x1440_hdr_screenshot_pipeline_timing() {
        let dir = std::env::temp_dir().join(format!("bloop-bench-shot-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let width = 2560u32;
        let height = 1440u32;
        let px_count = (width as usize) * (height as usize);
        let mut pixels = vec![0u8; px_count * 8];
        for (i, px) in pixels.as_chunks_mut::<8>().0.iter_mut().enumerate() {
            let v: u16 = if i % 3 == 0 { 0x4100 } else { 0x3c00 };
            px[0..2].copy_from_slice(&v.to_le_bytes());
            px[2..4].copy_from_slice(&0x3e00u16.to_le_bytes());
            px[4..6].copy_from_slice(&0x3800u16.to_le_bytes());
            px[6..8].copy_from_slice(&0x3c00u16.to_le_bytes());
        }
        let still = CapturedStill {
            width,
            height,
            format: StillPixelFormat::Rgba16FloatScrgb,
            color: ColorInfo::hdr_pq_2020(1000.0),
            sdr_white_nits: Some(200.0),
            pixels,
        };

        let t0 = std::time::Instant::now();
        let cached = write_preview_bmp(&still, &dir.join("preview.bmp"), None).expect("bmp");
        let bmp_ms = t0.elapsed().as_millis();

        let t1 = std::time::Instant::now();
        let _ = save_screenshot_sdr(&still, &dir, "shot-full", None, None, None).expect("sdr full");
        let sdr_full_ms = t1.elapsed().as_millis();

        let crop = CropRect {
            x: 200,
            y: 150,
            width: 1280,
            height: 720,
        };
        let t2 = std::time::Instant::now();
        let _ = save_screenshot_sdr(&still, &dir, "shot-crop", Some(crop), Some(&cached), None)
            .expect("sdr cached crop");
        let sdr_crop_ms = t2.elapsed().as_millis();

        let t3 = std::time::Instant::now();
        let _ = encode_hdr_pq_png(&still, None, 1000.0, 200.0).expect("hdr png");
        let hdr_ms = t3.elapsed().as_millis();

        eprintln!(
            "2560x1440 HDR timing: preview_bmp={bmp_ms}ms sdr_full={sdr_full_ms}ms sdr_cached_crop={sdr_crop_ms}ms hdr_pq_png={hdr_ms}ms"
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
