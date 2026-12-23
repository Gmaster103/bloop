//! Colour-managed PQ/BT.2020 HDR → BT.709/sRGB SDR filtergraph builder.

use serde::{Deserialize, Serialize};

/// Tonemapping operator applied after linearizing PQ to BT.2020/BT.709 light.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TonemapCurve {
    #[default]
    Hable,
    Bt2390,
    Spline,
    Mobius,
    Reinhard,
    Clip,
}

impl TonemapCurve {
    /// FFmpeg CPU `tonemap=` filter operator name (`Bt2390`/`Spline` degrade to `hable`).
    pub fn as_ffmpeg_str(self) -> &'static str {
        self.cpu_zscale_name()
    }

    /// FFmpeg CPU `zscale + tonemap` operator name (`Bt2390` and `Spline` degrade to `hable`).
    pub fn cpu_zscale_name(self) -> &'static str {
        match self {
            TonemapCurve::Hable | TonemapCurve::Bt2390 | TonemapCurve::Spline => "hable",
            TonemapCurve::Mobius => "mobius",
            TonemapCurve::Reinhard => "reinhard",
            TonemapCurve::Clip => "clip",
        }
    }

    /// FFmpeg GPU `libplacebo=tonemapping=` operator name.
    pub fn libplacebo_name(self) -> &'static str {
        match self {
            TonemapCurve::Hable => "hable",
            TonemapCurve::Bt2390 => "bt.2390",
            TonemapCurve::Spline => "spline",
            TonemapCurve::Mobius => "mobius",
            TonemapCurve::Reinhard => "reinhard",
            TonemapCurve::Clip => "clip",
        }
    }
}

/// Parameters controlling HDR PQ/BT.2020 → SDR BT.709 conversion.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TonemapConfig {
    /// Mastering/display peak luminance in nits (e.g. `1000.0`).
    pub peak_nits: f32,
    /// Desktop SDR white level recorded at capture time, in nits (default `203.0`).
    pub sdr_white_nits: f32,
    /// Highlight desaturation strength (`0.0` preserves hue cleanly with Hable).
    pub desat: f32,
    /// Tonemap roll-off curve.
    pub curve: TonemapCurve,
}

impl Default for TonemapConfig {
    fn default() -> Self {
        Self {
            peak_nits: 1000.0,
            sdr_white_nits: 203.0,
            desat: 0.0,
            curve: TonemapCurve::Hable,
        }
    }
}

/// Build an FFmpeg `-vf` chain converting 10-bit PQ BT.2020 limited-range input
/// to 8-bit `yuv420p` BT.709 limited-range SDR, optionally capped to `max_height`.
pub fn build_hdr_to_sdr_filter(cfg: &TonemapConfig, max_height: Option<u32>) -> String {
    let npl = cfg.sdr_white_nits.clamp(80.0, 500.0);
    let peak = (cfg.peak_nits / npl).clamp(1.0, 100.0);
    let desat = cfg.desat.clamp(0.0, 1.0);
    let scale = max_height
        .map(|h| format!(",scale=-2:'min(ih,{h})':flags=lanczos"))
        .unwrap_or_default();

    format!(
        "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv,\
         zscale=t=linear:npl={npl:.2},format=gbrpf32le,zscale=p=bt709,\
         tonemap=tonemap={curve}:desat={desat:.2}:peak={peak:.2},\
         zscale=t=bt709:m=bt709:r=tv{scale},format=yuv420p",
        curve = cfg.curve.cpu_zscale_name()
    )
}

/// Build an FFmpeg GPU Vulkan `libplacebo` filter chain converting 10-bit PQ BT.2020
/// HDR input to 8-bit `output_pix_fmt` (`nv12` or `yuv420p`) BT.709 limited-range SDR,
/// optionally capping output height while keeping even dimensions.
pub fn build_hdr_to_sdr_libplacebo_filter(
    cfg: &TonemapConfig,
    max_height: Option<u32>,
    output_pix_fmt: &str,
) -> String {
    let scale_opts = max_height
        .map(|h| format!("w='trunc(iw*min(1,{h}/ih)/2)*2':h='trunc(min(ih,{h})/2)*2':"))
        .unwrap_or_default();
    let curve = cfg.curve.libplacebo_name();
    format!(
        "setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc:range=tv,\
         hwupload,libplacebo={scale_opts}tonemapping={curve}:peak_detect=false:contrast_recovery=0:\
         gamut_mode=perceptual:colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv:\
         format={output_pix_fmt},hwdownload,format={output_pix_fmt}"
    )
}

/// Build an FFmpeg GPU `libplacebo` + 1080×1920 centre-crop SDR BT.709 filter chain.
pub fn build_tiktok_centre_crop_libplacebo_filter(cfg: &TonemapConfig) -> String {
    let hdr_base = build_hdr_to_sdr_libplacebo_filter(cfg, None, "yuv420p");
    let crop_chain =
        "scale=1080:1920:force_original_aspect_ratio=increase:flags=lanczos,crop=1080:1920,setsar=1,format=yuv420p";
    format!("{hdr_base},{crop_chain}")
}

/// Build an FFmpeg `-filter_complex` segment using Vulkan `libplacebo` for HDR→SDR
/// and CPU `split/boxblur/overlay` for 1080×1920 blurred-bars TikTok reframing.
pub fn build_tiktok_blurred_bars_libplacebo_complex(cfg: &TonemapConfig) -> String {
    let hdr_base = build_hdr_to_sdr_libplacebo_filter(cfg, None, "yuv420p");
    format!(
        "[0:v:0]{hdr_base},split=2[bg0][fg0];\
         [bg0]scale=1080:1920:force_original_aspect_ratio=increase:flags=lanczos,crop=1080:1920,boxblur=25:5[bg];\
         [fg0]scale=1080:1920:force_original_aspect_ratio=decrease:flags=lanczos[fg];\
         [bg][fg]overlay=(W-w)/2:(H-h)/2,setsar=1,format=yuv420p[vout]"
    )
}

/// Build an FFmpeg `-vf` chain for an already-SDR source, optionally capping height.
pub fn build_sdr_scale_filter(max_height: Option<u32>) -> String {
    match max_height {
        Some(h) => format!("scale=-2:'min(ih,{h})':flags=lanczos,format=yuv420p"),
        None => "format=yuv420p".to_string(),
    }
}

/// Build an FFmpeg `-vf` chain producing a 1080×1920 centre-cropped SDR BT.709 frame.
pub fn build_tiktok_centre_crop_filter(is_hdr: bool, tonemap: &TonemapConfig) -> String {
    let crop_chain =
        "scale=1080:1920:force_original_aspect_ratio=increase:flags=lanczos,crop=1080:1920,setsar=1,format=yuv420p";
    if is_hdr {
        let hdr_base = build_hdr_to_sdr_filter(tonemap, None);
        let prefix = hdr_base.strip_suffix(",format=yuv420p").unwrap_or(&hdr_base);
        format!("{prefix},{crop_chain}")
    } else {
        crop_chain.to_string()
    }
}

/// Build an FFmpeg `-filter_complex` segment taking `[0:v:0]` and emitting `[vout]`
/// as a 1080×1920 letterboxed frame over a blurred background copy.
pub fn build_tiktok_blurred_bars_complex(is_hdr: bool, tonemap: &TonemapConfig) -> String {
    let hdr_prefix = if is_hdr {
        let hdr_base = build_hdr_to_sdr_filter(tonemap, None);
        let stripped = hdr_base.strip_suffix(",format=yuv420p").unwrap_or(&hdr_base);
        format!("{stripped},")
    } else {
        String::new()
    };
    format!(
        "[0:v:0]{hdr_prefix}split=2[bg0][fg0];\
         [bg0]scale=1080:1920:force_original_aspect_ratio=increase:flags=lanczos,crop=1080:1920,boxblur=25:5[bg];\
         [fg0]scale=1080:1920:force_original_aspect_ratio=decrease:flags=lanczos[fg];\
         [bg][fg]overlay=(W-w)/2:(H-h)/2,setsar=1,format=yuv420p[vout]"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdr_filter_includes_pq_to_709_and_optional_scale() {
        let f1080 = build_hdr_to_sdr_filter(&TonemapConfig::default(), Some(1080));
        assert!(f1080.contains("tonemap=tonemap=hable"));
        assert!(f1080.contains("zscale=t=bt709:m=bt709:r=tv"));
        assert!(f1080.contains("min(ih,1080)"));
        assert!(f1080.ends_with(",format=yuv420p"));

        let f_full = build_hdr_to_sdr_filter(&TonemapConfig::default(), None);
        assert!(!f_full.contains("scale=-2"));
        assert!(f_full.ends_with(",format=yuv420p"));
    }

    #[test]
    fn tiktok_filters_cover_centre_crop_and_blurred_bars() {
        let cc_hdr = build_tiktok_centre_crop_filter(true, &TonemapConfig::default());
        assert!(cc_hdr.contains("tonemap=tonemap=hable"));
        assert!(cc_hdr.contains("crop=1080:1920"));
        assert!(cc_hdr.ends_with(",format=yuv420p"));

        let cc_sdr = build_tiktok_centre_crop_filter(false, &TonemapConfig::default());
        assert!(!cc_sdr.contains("tonemap="));
        assert!(cc_sdr.contains("crop=1080:1920"));

        let bb_hdr = build_tiktok_blurred_bars_complex(true, &TonemapConfig::default());
        assert!(bb_hdr.starts_with("[0:v:0]"));
        assert!(bb_hdr.contains("boxblur=25:5"));
        assert!(bb_hdr.contains("overlay=(W-w)/2:(H-h)/2"));
        assert!(bb_hdr.ends_with("[vout]"));

        let bb_sdr = build_tiktok_blurred_bars_complex(false, &TonemapConfig::default());
        assert!(bb_sdr.starts_with("[0:v:0]split=2"));
        assert!(bb_sdr.ends_with("[vout]"));
    }

    #[test]
    fn libplacebo_filters_support_all_six_curves_and_cpu_degradation() {
        let cases = [
            (TonemapCurve::Hable, "hable", "hable"),
            (TonemapCurve::Bt2390, "bt.2390", "hable"),
            (TonemapCurve::Spline, "spline", "hable"),
            (TonemapCurve::Mobius, "mobius", "mobius"),
            (TonemapCurve::Reinhard, "reinhard", "reinhard"),
            (TonemapCurve::Clip, "clip", "clip"),
        ];
        for (curve, gpu_name, cpu_name) in cases {
            assert_eq!(curve.libplacebo_name(), gpu_name);
            assert_eq!(curve.cpu_zscale_name(), cpu_name);
            let cfg = TonemapConfig {
                curve,
                ..TonemapConfig::default()
            };
            let gpu_vf = build_hdr_to_sdr_libplacebo_filter(&cfg, Some(720), "nv12");
            assert!(gpu_vf.contains("hwupload,libplacebo="));
            assert!(gpu_vf.contains(&format!("tonemapping={gpu_name}")));
            assert!(gpu_vf.contains("peak_detect=false"));
            assert!(gpu_vf.contains("gamut_mode=perceptual"));
            assert!(gpu_vf.contains("hwdownload,format=nv12"));
            assert!(gpu_vf.contains("min(ih,720)"));

            let cpu_vf = build_hdr_to_sdr_filter(&cfg, None);
            assert!(cpu_vf.contains(&format!("tonemap=tonemap={cpu_name}")));
        }

        let cfg = TonemapConfig {
            curve: TonemapCurve::Bt2390,
            ..TonemapConfig::default()
        };
        let cc = build_tiktok_centre_crop_libplacebo_filter(&cfg);
        assert!(cc.contains("tonemapping=bt.2390"));
        assert!(cc.contains("hwdownload,format=yuv420p,scale=1080:1920"));
        assert!(cc.ends_with(",format=yuv420p"));

        let bb = build_tiktok_blurred_bars_libplacebo_complex(&cfg);
        assert!(bb.starts_with("[0:v:0]"));
        assert!(bb.contains("tonemapping=bt.2390"));
        assert!(bb.contains("hwdownload,format=yuv420p,split=2[bg0][fg0]"));
        assert!(bb.ends_with("[vout]"));
    }

    #[test]
    fn tonemap_curve_serde_handles_bt2390_and_spline() {
        let j1 = serde_json::to_string(&TonemapCurve::Bt2390).unwrap();
        assert_eq!(j1, "\"bt2390\"");
        assert_eq!(
            serde_json::from_str::<TonemapCurve>(&j1).unwrap(),
            TonemapCurve::Bt2390
        );
        let j2 = serde_json::to_string(&TonemapCurve::Spline).unwrap();
        assert_eq!(j2, "\"spline\"");
        assert_eq!(
            serde_json::from_str::<TonemapCurve>(&j2).unwrap(),
            TonemapCurve::Spline
        );
    }
}
