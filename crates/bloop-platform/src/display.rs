//! Displays and the colour space each one is presenting in.
//!
//! The colour space comes from `DXGI_OUTPUT_DESC1`, not from a guess or from a
//! user setting: a display whose colour space we cannot describe raises
//! [`PlatformError::ColourUnreadable`] rather than being recorded with a
//! plausible-looking default, because a wrong tag is exactly the bug bloop
//! exists to avoid.

use bloop_core::color::ColorInfo;
use windows::core::Interface;
use windows::Win32::Devices::Display::{
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
};
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
    DXGI_COLOR_SPACE_TYPE,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIOutput6, DXGI_ERROR_NOT_FOUND,
    DXGI_OUTPUT_DESC1,
};
use windows::Win32::Graphics::Gdi::{EnumDisplaySettingsW, DEVMODEW, ENUM_CURRENT_SETTINGS, HMONITOR};

use crate::PlatformError;

/// How an adapter/output pair is addressed. Output indexes restart at zero for
/// every adapter, so the adapter number occupies the high half.
const ADAPTER_SHIFT: u32 = 16;

/// One display bloop can capture, with the colour space it presents in.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayInfo {
    /// Stable id: the adapter number in the high half, the output number low.
    pub id: u32,
    /// Desktop X origin in virtual-screen physical pixels.
    pub left: i32,
    /// Desktop Y origin in virtual-screen physical pixels.
    pub top: i32,
    /// Width in pixels of the display's desktop area.
    pub width: u32,
    /// Height in pixels of the display's desktop area.
    pub height: u32,
    /// Refresh rate in hertz, as the mode currently reports it.
    pub refresh_hz: u32,
    /// The colour space the display is presenting in right now.
    pub color: ColorInfo,
    /// The desktop's SDR white level on this display, in nits. Recorded as
    /// metadata for export tonemapping and the UI; never used as a capture
    /// gain, because the HDR composition already places SDR white at this
    /// level. `None` on an SDR display, or when Windows does not report one.
    pub sdr_white_nits: Option<f32>,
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
    let adapter_index = id >> ADAPTER_SHIFT;
    let output_index = id & ((1 << ADAPTER_SHIFT) - 1);

    // SAFETY: factory, adapter, and output are live COM objects queried within this call.
    unsafe {
        let factory = CreateDXGIFactory1::<windows::Win32::Graphics::Dxgi::IDXGIFactory1>().ok()?;
        let adapter = factory.EnumAdapters1(adapter_index).ok()?;
        let output = adapter.EnumOutputs(output_index).ok()?;
        let output6 = output.cast::<IDXGIOutput6>().ok()?;
        output6.GetDesc1().ok()
    }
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

/// Resolve the bloop `display_id` owning `hmonitor`, if attached.
pub(crate) fn display_id_for_hmonitor(hmonitor: HMONITOR) -> Option<u32> {
    if hmonitor.is_invalid() {
        return None;
    }
    outputs()
        .into_iter()
        .find(|(_, desc)| desc.Monitor == hmonitor)
        .map(|(id, _)| id)
}

/// Resolve the DXGI description and [`DisplayInfo`] for the monitor handle `hmonitor`.
pub(crate) fn find_by_hmonitor(hmonitor: HMONITOR) -> Option<(DXGI_OUTPUT_DESC1, DisplayInfo)> {
    if hmonitor.is_invalid() {
        return None;
    }
    let (id, desc) = outputs()
        .into_iter()
        .find(|(_, desc)| desc.Monitor == hmonitor)?;
    let color = color_of(desc.ColorSpace, desc.MaxLuminance)?;
    let info = describe(id, &desc, color)?;
    Some((desc, info))
}

/// Lightweight colour-space and desktop-size query for hot-path display
/// polling, skipping `EnumDisplaySettingsW` and `QueryDisplayConfig`.
pub(crate) fn color_and_size(id: u32) -> Option<(ColorInfo, (u32, u32))> {
    let desc = output_desc(id)?;
    let color = color_of(desc.ColorSpace, desc.MaxLuminance)?;
    let width = (desc.DesktopCoordinates.right - desc.DesktopCoordinates.left) as u32;
    let height = (desc.DesktopCoordinates.bottom - desc.DesktopCoordinates.top) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    Some((color, (width, height)))
}

/// The DXGI adapter driving display `id`, verified to own that output.
pub(crate) fn adapter_for(id: u32) -> Result<IDXGIAdapter, PlatformError> {
    let adapter_index = id >> ADAPTER_SHIFT;
    let output_index = id & ((1 << ADAPTER_SHIFT) - 1);

    // SAFETY: the factory, adapter, and output are live COM objects queried
    // within this call; missing entries map cleanly to `NoSuchDisplay`.
    unsafe {
        let factory = CreateDXGIFactory1::<windows::Win32::Graphics::Dxgi::IDXGIFactory1>()
            .map_err(PlatformError::Win)?;
        let adapter = factory
            .EnumAdapters1(adapter_index)
            .map_err(|_| PlatformError::NoSuchDisplay)?;
        let output = adapter
            .EnumOutputs(output_index)
            .map_err(|_| PlatformError::NoSuchDisplay)?;
        output
            .cast::<IDXGIOutput6>()
            .map_err(|_| PlatformError::NoSuchDisplay)?;
        adapter.cast::<IDXGIAdapter>().map_err(PlatformError::Win)
    }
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
        left: desc.DesktopCoordinates.left,
        top: desc.DesktopCoordinates.top,
        width,
        height,
        refresh_hz,
        color,
        // Only an HDR display has a meaningful SDR white level; on an SDR
        // display the concept does not exist and a number would be a lie.
        sdr_white_nits: color.is_hdr().then(|| sdr_white_nits_of(desc)).flatten(),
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

/// The scRGB reference white: DisplayConfig counts SDR white in units of
/// 1/1000 of 80 nits.
const SDR_WHITE_UNIT_NITS: f32 = 80.0;

/// The user's SDR white level on this display, in nits.
///
/// DisplayConfig reports it in units of 1/1000 of 80 nits, which is also the
/// scRGB reference white, so 1000 means "80 nits" and 2500 means "200 nits".
/// `None` means the display does not report a level.
pub fn sdr_white_nits_of(desc: &DXGI_OUTPUT_DESC1) -> Option<f32> {
    let mut path_count = 0u32;
    let mut mode_count = 0u32;

    // SAFETY: both out-parameters are valid, and Windows fills them with the
    // array sizes the query below needs.
    let sized = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
    };
    if sized != ERROR_SUCCESS || path_count == 0 {
        return None;
    }

    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];

    // SAFETY: the arrays are exactly the sizes the previous call asked for, and
    // Windows only writes inside them before reporting a smaller count.
    let queried = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    if queried != ERROR_SUCCESS {
        return None;
    }
    paths.truncate(path_count as usize);

    for path in &paths {
        // DXGI names a display with its GDI device name (`\\.\DISPLAY1`), which
        // belongs to the path's *source*, so match on that rather than on the
        // target's friendly name.
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
        source.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
        source.header.adapterId = path.sourceInfo.adapterId;
        source.header.id = path.sourceInfo.id;

        // SAFETY: the request names its own type and size, and the pointer
        // covers the whole struct rather than only its header.
        let got_source = unsafe {
            DisplayConfigGetDeviceInfo(
                (&mut source as *mut DISPLAYCONFIG_SOURCE_DEVICE_NAME)
                    .cast::<DISPLAYCONFIG_DEVICE_INFO_HEADER>(),
            )
        };
        if got_source != ERROR_SUCCESS.0 as i32
            || !same_name(&source.viewGdiDeviceName, &desc.DeviceName)
        {
            continue;
        }

        let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
        level.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
        level.header.size = std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
        level.header.adapterId = path.targetInfo.adapterId;
        level.header.id = path.targetInfo.id;

        // SAFETY: as above, for the white-level request.
        let got_level = unsafe {
            DisplayConfigGetDeviceInfo(
                (&mut level as *mut DISPLAYCONFIG_SDR_WHITE_LEVEL)
                    .cast::<DISPLAYCONFIG_DEVICE_INFO_HEADER>(),
            )
        };
        if got_level != ERROR_SUCCESS.0 as i32 || level.SDRWhiteLevel == 0 {
            continue;
        }

        return Some(level.SDRWhiteLevel as f32 / 1000.0 * SDR_WHITE_UNIT_NITS);
    }

    None
}

/// Whether two NUL-terminated device-name buffers name the same display.
///
/// Device names are ASCII, so a case-insensitive comparison is a plain
/// per-unit lowercase. Windows hands the same name to DXGI and DisplayConfig,
/// but a case difference must never make the display unfindable.
fn same_name(left: &[u16], right: &[u16]) -> bool {
    fn trimmed(name: &[u16]) -> &[u16] {
        let end = name
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(name.len());
        &name[..end]
    }

    fn lowercase(unit: u16) -> u16 {
        if (u16::from(b'A')..=u16::from(b'Z')).contains(&unit) {
            unit + 32
        } else {
            unit
        }
    }

    let left = trimmed(left);
    let right = trimmed(right);
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| lowercase(*a) == lowercase(*b))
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

    /// The SDR white level is metadata for export tonemapping and the UI; an
    /// HDR display must report one, and an SDR display must not pretend to.
    #[test]
    fn hdr_displays_report_their_sdr_white_level() {
        let displays = list_displays();
        assert!(!displays.is_empty(), "no displays were reported");
        for display in displays {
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

    /// GDI device names come back from two different Windows APIs, so the match
    /// is on content, not on exact bytes: a case difference must not hide the
    /// display, and the NUL terminator is not part of the name.
    #[test]
    fn device_name_matching_ignores_case_and_terminator() {
        let wide = |text: &str| -> Vec<u16> {
            let mut units: Vec<u16> = text.encode_utf16().collect();
            units.push(0);
            units
        };
        assert!(same_name(&wide(r"\\.\DISPLAY1"), &wide(r"\\.\display1")));
        assert!(same_name(&wide(r"\\.\DISPLAY1"), &wide(r"\\.\DISPLAY1")));
        assert!(!same_name(&wide(r"\\.\DISPLAY1"), &wide(r"\\.\DISPLAY2")));
        assert!(!same_name(&wide(r"\\.\DISPLAY1"), &wide(r"\\.\DISPLAY10")));
    }
}
