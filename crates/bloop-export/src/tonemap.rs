//! Colour-managed PQ/BT.2020 HDR → BT.709/sRGB SDR filtergraph builder.

use serde::{Deserialize, Serialize};

/// Tonemapping operator applied after linearizing PQ to BT.2020/BT.709 light.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TonemapCurve {
    #[default]
    Hable,
    Mobius,
    Reinhard,
    Clip,
}

impl TonemapCurve {
    /// FFmpeg `tonemap=` filter operator name.
    pub fn as_ffmpeg_str(self) -> &'static str {
        match self {
            TonemapCurve::Hable => "hable",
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
        curve = cfg.curve.as_ffmpeg_str()
    )
}

/// Build an FFmpeg `-vf` chain for an already-SDR source, optionally capping height.
pub fn build_sdr_scale_filter(max_height: Option<u32>) -> String {
    match max_height {
        Some(h) => format!("scale=-2:'min(ih,{h})':flags=lanczos,format=yuv420p"),
        None => "format=yuv420p".to_string(),
    }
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
}
