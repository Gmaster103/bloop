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
}

/// Decode an IEEE-754 binary16 half-float bit pattern into `f32`.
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
    let linear_709 = scrgb.map(|c| (sanitise_scrgb(c) * SCRGB_WHITE_NITS).min(peak));
    let bt2020 = BT709_TO_BT2020.map(|row| {
        row[0] * linear_709[0] + row[1] * linear_709[1] + row[2] * linear_709[2]
    });
    bt2020.map(|nits| {
        let code = pq_encode(nits).clamp(0.0, 1.0);
        (code * 65535.0).round().clamp(0.0, 65535.0) as u16
    })
}

/// Tonemap one scRGB pixel (`1.0 == 80 nits`) to 8-bit sRGB `[R, G, B]`.
pub fn scrgb_to_srgb8(scrgb: [f32; 3], tonemap: &TonemapConfig) -> [u8; 3] {
    let npl = tonemap.sdr_white_nits.clamp(80.0, 500.0);
    let peak_nits = if tonemap.peak_nits.is_finite() && tonemap.peak_nits > 0.0 {
        tonemap.peak_nits.min(PQ_MAX_NITS)
    } else {
        1000.0
    };
    let peak = (peak_nits / npl).clamp(1.0, 100.0);

    let mut rgb = scrgb.map(|c| (sanitise_scrgb(c) * SCRGB_WHITE_NITS).min(peak_nits) / npl);
    let sig = rgb[0].max(rgb[1]).max(rgb[2]);
    if sig > 0.0 {
        let mapped = match tonemap.curve {
            TonemapCurve::Hable => {
                let denom = hable_curve(peak);
                if denom > 0.0 {
                    hable_curve(sig) / denom
                } else {
                    sig.min(1.0)
                }
            }
            TonemapCurve::Reinhard => {
                let denom = peak / (1.0 + peak);
                if denom > 0.0 {
                    (sig / (1.0 + sig)) / denom
                } else {
                    sig.min(1.0)
                }
            }
            TonemapCurve::Mobius => mobius_curve(sig, peak, 0.3),
            TonemapCurve::Clip => sig.min(1.0),
        }
        .clamp(0.0, 1.0);

        let scale = mapped / sig;
        for c in &mut rgb {
            *c = (*c * scale).clamp(0.0, 1.0);
        }
    }

    rgb.map(|linear| {
        let srgb = linear_to_srgb(linear.clamp(0.0, 1.0));
        (srgb * 255.0).round().clamp(0.0, 255.0) as u8
    })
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
    let mut rgba = Vec::with_capacity(px_count * 4);
    let mut rgb = Vec::with_capacity(px_count * 3);

    match still.format {
        StillPixelFormat::Bgra8Srgb => {
            let src_stride = (still.width as usize) * 4;
            let row_start_x = (crop.x as usize) * 4;
            let row_bytes = (crop.width as usize) * 4;
            for y in crop.y..(crop.y + crop.height) {
                let offset = (y as usize) * src_stride + row_start_x;
                let row = &still.pixels[offset..offset + row_bytes];
                for bgra in row.as_chunks::<4>().0 {
                    let r = bgra[2];
                    let g = bgra[1];
                    let b = bgra[0];
                    rgba.extend_from_slice(&[r, g, b, 255]);
                    rgb.extend_from_slice(&[r, g, b]);
                }
            }
        }
        StillPixelFormat::Rgba16FloatScrgb => {
            let src_stride = (still.width as usize) * 8;
            let row_start_x = (crop.x as usize) * 8;
            let row_bytes = (crop.width as usize) * 8;
            let mut effective_tm = *tonemap;
            if let Some(peak) = still.color.peak_nits {
                effective_tm.peak_nits = peak;
            }
            for y in crop.y..(crop.y + crop.height) {
                let offset = (y as usize) * src_stride + row_start_x;
                let row = &still.pixels[offset..offset + row_bytes];
                for px in row.as_chunks::<8>().0 {
                    let r = f16_to_f32(u16::from_le_bytes([px[0], px[1]]));
                    let g = f16_to_f32(u16::from_le_bytes([px[2], px[3]]));
                    let b = f16_to_f32(u16::from_le_bytes([px[4], px[5]]));
                    let [sr, sg, sb] = scrgb_to_srgb8([r, g, b], &effective_tm);
                    rgba.extend_from_slice(&[sr, sg, sb, 255]);
                    rgb.extend_from_slice(&[sr, sg, sb]);
                }
            }
        }
    }

    let mut png_bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png_bytes, crop.width, crop.height);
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
            .write_image_data(&rgb)
            .map_err(|e| ExportError::Unsupported(format!("png encode failed: {e}")))?;
    }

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

    let px_count = (crop.width as usize) * (crop.height as usize);
    let mut rgb16_be = Vec::with_capacity(px_count * 6);
    let src_stride = (still.width as usize) * 8;
    let row_start_x = (crop.x as usize) * 8;
    let row_bytes = (crop.width as usize) * 8;

    for y in crop.y..(crop.y + crop.height) {
        let offset = (y as usize) * src_stride + row_start_x;
        let row = &still.pixels[offset..offset + row_bytes];
        for px in row.as_chunks::<8>().0 {
            let r = f16_to_f32(u16::from_le_bytes([px[0], px[1]]));
            let g = f16_to_f32(u16::from_le_bytes([px[2], px[3]]));
            let b = f16_to_f32(u16::from_le_bytes([px[4], px[5]]));
            let [pr, pg, pb] = scrgb_to_hdr_pq_rgb16([r, g, b], peak_nits);
            rgb16_be.extend_from_slice(&pr.to_be_bytes());
            rgb16_be.extend_from_slice(&pg.to_be_bytes());
            rgb16_be.extend_from_slice(&pb.to_be_bytes());
        }
    }

    let mut png_bytes = Vec::new();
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

    let rendered = render_sdr_image(still, Some(crop), &tonemap)?;
    let sdr_path = dest_dir.join(format!("{filename_stem}.png"));
    write_atomic_bytes(&sdr_path, &rendered.png_bytes)?;

    let mut hdr_master_path = None;
    let mut hdr_bytes = None;
    let mut hdr_file_name = None;

    if still.color.is_hdr() && still.format == StillPixelFormat::Rgba16FloatScrgb {
        let hdr_png = encode_hdr_pq_png(
            still,
            Some(crop),
            peak_nits.unwrap_or(1000.0),
            sdr_white_nits.unwrap_or(203.0),
        )?;
        let file_name = format!("{filename_stem}.hdr.png");
        let master_path = dest_dir.join(&file_name);
        write_atomic_bytes(&master_path, &hdr_png)?;
        hdr_bytes = Some(hdr_png.len() as u64);
        hdr_master_path = Some(master_path);
        hdr_file_name = Some(file_name);
    }

    let saved_region = region.map(ScreenshotRegion::from);
    let sidecar_path = sdr_path.with_extension("bloop.json");
    let sidecar = ScreenshotSidecar {
        kind: "screenshot",
        width: crop.width,
        height: crop.height,
        is_hdr: still.color.is_hdr(),
        peak_nits,
        sdr_white_nits,
        hdr_master_file: hdr_file_name.as_deref(),
        region: saved_region,
    };
    let sidecar_bytes = serde_json::to_vec_pretty(&sidecar)
        .map_err(|e| ExportError::Unsupported(format!("sidecar serialize failed: {e}")))?;
    write_atomic_bytes(&sidecar_path, &sidecar_bytes)?;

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
        file.sync_all()?;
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

fn mobius_curve(x: f32, peak: f32, transition: f32) -> f32 {
    if x <= transition {
        return x;
    }
    if peak <= transition + 1e-4 {
        return x.min(1.0);
    }
    let a = -transition * transition * (peak - 1.0) / (transition * transition - 2.0 * transition + peak);
    let b = (transition * transition - 2.0 * transition * peak + peak) / (peak - 1.0).max(1e-4);
    let scale = (b * b + 2.0 * b * transition + transition * transition) / (b - a).max(1e-4);
    (scale * (x + a) / (x + b)).min(1.0)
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
}
