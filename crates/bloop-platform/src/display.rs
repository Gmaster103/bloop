//! Displays and the colour space each one is presenting in.
//!
//! The colour space comes from `DXGI_OUTPUT_DESC1`, not from a guess or from a
//! user setting: a display whose colour space we cannot describe raises
//! [`PlatformError::ColourUnreadable`] rather than being recorded with a
//! plausible-looking default, because a wrong tag is exactly the bug bloop
//! exists to avoid.

use bloop_core::color::ColorInfo;
use windows::core::Interface;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_TYPE,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIOutput6, DXGI_ERROR_NOT_FOUND, DXGI_OUTPUT_DESC1,
};
use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS};

use crate::PlatformError;

/// How an adapter/output pair is addressed. Output indexes restart at zero for
/// every adapter, so the adapter number occupies the high half.
const ADAPTER_SHIFT: u32 = 16;

/// One display bloop can capture, with the colour space it presents in.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    /// Stable id: the adapter number in the high half, the output number low.
    pub id: u32,
    /// Width in pixels of the display's desktop area.
    pub width: u32,
    /// Height in pixels of the display's desktop area.
    pub height: u32,
    /// Refresh rate in hertz, as the mode currently reports it.
    pub refresh_hz: u32,
    /// The colour space the display is presenting in right now.
    pub color: ColorInfo,
}

/// Every attached display whose colour space bloop can describe.
///
/// Displays with an unreadable colour space are left out; [`color_of_display`]
/// reports them as [`PlatformError::ColourUnreadable`] when asked directly.
pub fn list_displays() -> Vec<DisplayInfo> {
    outputs()
        .into_iter()
        .filter_map(|(id, desc)| {
            let color = color_of(desc.ColorSpace, desc.MaxLuminance)?;
            describe(id, &desc, color)
        })
        .collect()
}

/// The colour space a single display is presenting in.
pub fn color_of_display(id: u32) -> Result<ColorInfo, PlatformError> {
    let desc = output_desc(id).ok_or(PlatformError::NoSuchDisplay)?;
    color_of(desc.ColorSpace, desc.MaxLuminance).ok_or(PlatformError::ColourUnreadable)
}

/// The raw DXGI description of one display.
pub(crate) fn output_desc(id: u32) -> Option<DXGI_OUTPUT_DESC1> {
    outputs()
        .into_iter()
        .find(|(candidate, _)| *candidate == id)
        .map(|(_, desc)| desc)
}

/// One display's DXGI description together with what bloop reports about it.
///
/// `None` means either that the id names no display or that its colour space
/// cannot be described; [`output_desc`] tells the two apart.
pub(crate) fn find(id: u32) -> Option<(DXGI_OUTPUT_DESC1, DisplayInfo)> {
    let desc = output_desc(id)?;
    let color = color_of(desc.ColorSpace, desc.MaxLuminance)?;
    let info = describe(id, &desc, color)?;
    Some((desc, info))
}

/// Every adapter/output pair DXGI reports, with its bloop id.
fn outputs() -> Vec<(u32, DXGI_OUTPUT_DESC1)> {
    let mut found = Vec::new();

    // SAFETY: the factory, adapters and outputs are COM objects alive for the
    // duration of this call, and every returned value is checked before use.
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<windows::Win32::Graphics::Dxgi::IDXGIFactory1>()
        else {
            return found;
        };

        let mut adapter_index = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
            collect_adapter_outputs(&adapter, adapter_index, &mut found);
            adapter_index += 1;
        }
    }

    found
}

/// Append every output of one adapter that reports its colour space.
fn collect_adapter_outputs(
    adapter: &IDXGIAdapter1,
    adapter_index: u32,
    found: &mut Vec<(u32, DXGI_OUTPUT_DESC1)>,
) {
    let mut output_index = 0u32;
    loop {
        // SAFETY: `adapter` is a live IDXGIAdapter1; a missing output is the end
        // of the list, not an error worth reporting.
        let output = match unsafe { adapter.EnumOutputs(output_index) } {
            Ok(output) => output,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(_) => break,
        };

        // Only the newer interface carries the colour space; without it there is
        // nothing honest to report, so the display is skipped.
        if let Ok(output6) = output.cast::<IDXGIOutput6>() {
            if let Ok(desc) = unsafe { output6.GetDesc1() } {
                found.push(((adapter_index << ADAPTER_SHIFT) | output_index, desc));
            }
        }

        output_index += 1;
    }
}

/// Turn a DXGI description into a [`DisplayInfo`], computing the refresh rate.
fn describe(id: u32, desc: &DXGI_OUTPUT_DESC1, color: ColorInfo) -> Option<DisplayInfo> {
    let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32;
    let height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32;
    let refresh_hz = refresh_hz(desc)?;
    if width == 0 || height == 0 {
        return None;
    }

    Some(DisplayInfo {
        id,
        width,
        height,
        refresh_hz,
        color,
    })
}

/// The display's current refresh rate, from its Win32 mode.
fn refresh_hz(desc: &DXGI_OUTPUT_DESC1) -> Option<u32> {
    let mut mode = DEVMODEW {
        dmSize: std::mem::size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };

    // SAFETY: `mode` is a correctly sized DEVMODEW and the device name is a
    // fixed-length, NUL-terminated UTF-16 buffer.
    let ok = unsafe {
        EnumDisplaySettingsW(
            windows::core::PCWSTR(desc.DeviceName.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
    };
    if !ok.as_bool() {
        return None;
    }

    Some(mode.dmDisplayFrequency).filter(|hz| *hz > 1)
}

/// Map a DXGI colour space to the metadata bloop records with.
///
/// Only the two spaces whose meaning is unambiguous are accepted. A display in
/// any other mode is reported as unreadable rather than mislabelled.
fn color_of(space: DXGI_COLOR_SPACE_TYPE, max_luminance: f32) -> Option<ColorInfo> {
    if space == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020 {
        // PQ over BT.2020: the peak luminance is the display's own, which is what
        // tonemapping needs at export time.
        return Some(ColorInfo::hdr_pq_2020(max_luminance));
    }
    if space == DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 {
        return Some(ColorInfo::sdr_709());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every machine that can run bloop has at least one display, and bloop must
    /// be able to say what colour space that display is in.
    #[test]
    fn at_least_one_display_is_reported_with_a_valid_colour_space() {
        let displays = list_displays();
        assert!(
            !displays.is_empty(),
            "no displays were reported, so capture could never start"
        );
        for display in &displays {
            assert!(
                display.color.validate().is_ok(),
                "display {} reported an invalid colour space: {:?}",
                display.id,
                display.color
            );
            assert!(display.width > 0 && display.height > 0);
            assert!(display.refresh_hz > 0);
        }
    }

    /// A colour space this build cannot describe must be refused, not guessed.
    #[test]
    fn an_unknown_colour_space_is_refused() {
        use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709;
        assert!(color_of(DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, 1000.0).is_none());
    }

    /// The two supported spaces map to the metadata the encoder will stamp.
    #[test]
    fn supported_colour_spaces_map_to_their_metadata() {
        let hdr = color_of(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, 1000.0)
            .expect("PQ/BT.2020 is supported");
        assert!(hdr.is_hdr());
        let sdr = color_of(DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, 0.0)
            .expect("sRGB/BT.709 is supported");
        assert!(!sdr.is_hdr());
    }
}
