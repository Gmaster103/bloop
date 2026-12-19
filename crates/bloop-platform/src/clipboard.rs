//! Windows clipboard export (`CF_DIB` + `"PNG"` for images, `CF_HDROP` for files).

use std::ffi::c_void;
use std::fs;
use std::mem::size_of;
use std::path::PathBuf;
use std::ptr::copy_nonoverlapping;
use std::thread;
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{GlobalFree, BOOL, HANDLE, HGLOBAL, POINT};
use windows::Win32::Graphics::Gdi::BITMAPINFOHEADER;
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
};
use windows::Win32::System::Ole::{CF_DIB, CF_HDROP};
use windows::Win32::UI::Shell::DROPFILES;

use crate::trash::normalize_shell_path;
use crate::PlatformError;

const CLIPBOARD_RETRIES: usize = 5;
const CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(15);

struct ClipboardGuard;

impl Drop for ClipboardGuard {
    fn drop(&mut self) {
        // SAFETY: constructed only after a successful `OpenClipboard`.
        unsafe {
            let _ = CloseClipboard();
        }
    }
}

/// Build an uncompressed 32-bit bottom-up Windows DIB (`BITMAPINFOHEADER` + BGRA pixels)
/// from tightly packed top-down RGBA bytes.
pub fn build_dib_v3_from_rgba(
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Vec<u8>, PlatformError> {
    if width == 0 || height == 0 {
        return Err(PlatformError::ContentSize);
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(PlatformError::ContentSize)?;
    if rgba.len() != expected {
        return Err(PlatformError::WrongSourceFormat);
    }

    let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
    let image_bytes = expected as u32;
    let header = BITMAPINFOHEADER {
        biSize: header_size as u32,
        biWidth: width as i32,
        biHeight: height as i32,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: 0, // BI_RGB
        biSizeImage: image_bytes,
        biXPelsPerMeter: 0,
        biYPelsPerMeter: 0,
        biClrUsed: 0,
        biClrImportant: 0,
    };

    let mut out = vec![0u8; header_size + expected];
    // SAFETY: `BITMAPINFOHEADER` is a plain-old-data C struct with no padding invariants.
    let header_bytes = unsafe {
        std::slice::from_raw_parts((&header as *const BITMAPINFOHEADER).cast::<u8>(), header_size)
    };
    out[..header_size].copy_from_slice(header_bytes);

    let row_bytes = (width as usize) * 4;
    let pixel_dest = &mut out[header_size..];
    for (dst_idx, dst_row) in pixel_dest.chunks_exact_mut(row_bytes).enumerate() {
        let src_y = (height as usize) - 1 - dst_idx;
        let src_row = &rgba[src_y * row_bytes..(src_y + 1) * row_bytes];
        for (src_px, dst_px) in src_row
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst_row.as_chunks_mut::<4>().0.iter_mut())
        {
            dst_px[0] = src_px[2]; // B
            dst_px[1] = src_px[1]; // G
            dst_px[2] = src_px[0]; // R
            dst_px[3] = 0xFF; // opaque alpha for pasted GDI apps
        }
    }

    Ok(out)
}

/// Place an image onto the Windows clipboard as both `CF_DIB` and `"PNG"`.
pub fn copy_image_to_clipboard(
    width: u32,
    height: u32,
    rgba: &[u8],
    png_bytes: &[u8],
) -> Result<(), PlatformError> {
    let dib = build_dib_v3_from_rgba(width, height, rgba)?;

    open_clipboard_with_retry()?;
    let _guard = ClipboardGuard;

    // SAFETY: clipboard is open via `OpenClipboard`.
    unsafe { EmptyClipboard().map_err(PlatformError::Win)? };

    set_clipboard_bytes(CF_DIB.0 as u32, &dib)?;

    // SAFETY: static wide literal `"PNG"`.
    let png_fmt = unsafe { RegisterClipboardFormatW(w!("PNG")) };
    if png_fmt != 0 && !png_bytes.is_empty() {
        set_clipboard_bytes(png_fmt, png_bytes)?;
    }

    Ok(())
}

/// Build a `CF_HDROP` payload (`DROPFILES` header + double-NUL-terminated UTF-16LE paths).
pub fn build_hdrop_bytes(paths: &[PathBuf]) -> Result<Vec<u8>, PlatformError> {
    if paths.is_empty() {
        return Err(PlatformError::InvalidInput(
            "cannot copy an empty file list to the clipboard".to_string(),
        ));
    }

    let header_size = size_of::<DROPFILES>();
    let header = DROPFILES {
        pFiles: header_size as u32,
        pt: POINT { x: 0, y: 0 },
        fNC: BOOL(0),
        fWide: BOOL(1),
    };

    let mut wide_chars: Vec<u16> = Vec::new();
    for path in paths {
        let normalized = normalize_shell_path(path);
        let text = normalized.as_os_str().to_string_lossy();
        if text.is_empty() {
            return Err(PlatformError::InvalidInput(
                "cannot copy an empty path to the clipboard".to_string(),
            ));
        }
        wide_chars.extend(text.encode_utf16());
        wide_chars.push(0);
    }
    wide_chars.push(0);

    let mut out = vec![0u8; header_size + wide_chars.len() * 2];
    // SAFETY: `DROPFILES` is a plain-old-data C struct.
    let header_bytes = unsafe {
        std::slice::from_raw_parts((&header as *const DROPFILES).cast::<u8>(), header_size)
    };
    out[..header_size].copy_from_slice(header_bytes);

    let mut offset = header_size;
    for unit in wide_chars {
        out[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
        offset += 2;
    }

    Ok(out)
}

/// Place one or more existing files onto the Windows clipboard as `CF_HDROP`
/// so they can be pasted directly into Discord, Telegram, or Explorer (`Ctrl+V`).
pub fn copy_files_to_clipboard(paths: &[PathBuf]) -> Result<(), PlatformError> {
    if paths.is_empty() {
        return Err(PlatformError::InvalidInput(
            "cannot copy an empty file list to the clipboard".to_string(),
        ));
    }

    let mut canonical = Vec::with_capacity(paths.len());
    for path in paths {
        if !path.exists() {
            return Err(PlatformError::InvalidInput(format!(
                "file does not exist: {}",
                path.display()
            )));
        }
        let abs = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        canonical.push(normalize_shell_path(&abs));
    }

    let hdrop = build_hdrop_bytes(&canonical)?;
    open_clipboard_with_retry()?;
    let _guard = ClipboardGuard;

    // SAFETY: clipboard is open via `OpenClipboard`.
    unsafe { EmptyClipboard().map_err(PlatformError::Win)? };
    set_clipboard_bytes(CF_HDROP.0 as u32, &hdrop)?;
    Ok(())
}

fn open_clipboard_with_retry() -> Result<(), PlatformError> {
    let mut attempt = 0;
    loop {
        // SAFETY: passing `None` opens the clipboard without associating a window handle.
        match unsafe { OpenClipboard(None) } {
            Ok(()) => return Ok(()),
            Err(err) => {
                attempt += 1;
                if attempt >= CLIPBOARD_RETRIES {
                    return Err(PlatformError::Win(err));
                }
                thread::sleep(CLIPBOARD_RETRY_DELAY);
            }
        }
    }
}

fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<(), PlatformError> {
    // SAFETY: `GlobalAlloc` allocates `bytes.len()` movable bytes.
    let hmem: HGLOBAL =
        unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }.map_err(PlatformError::Win)?;
    // SAFETY: `hmem` is a valid movable global handle.
    let ptr: *mut c_void = unsafe { GlobalLock(hmem) };
    if ptr.is_null() {
        // SAFETY: `SetClipboardData` has not taken ownership, so we must free `hmem`.
        unsafe {
            let _ = GlobalFree(hmem);
        }
        return Err(PlatformError::CaptureUnavailable);
    }

    // SAFETY: `ptr` points to `bytes.len()` writable bytes.
    unsafe {
        copy_nonoverlapping(bytes.as_ptr(), ptr.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(hmem);
    }

    // SAFETY: clipboard is open and `hmem` is an unlocked `GMEM_MOVEABLE` allocation.
    let res = unsafe { SetClipboardData(format, HANDLE(hmem.0)) };
    if let Err(err) = res {
        // SAFETY: `SetClipboardData` failed, so ownership did not transfer to Windows.
        unsafe {
            let _ = GlobalFree(hmem);
        }
        return Err(PlatformError::Win(err));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_bottom_up_dib_with_rgb_to_bgra_swizzle() {
        // 2x2 image:
        // top row: red (255,0,0,255), green (0,255,0,255)
        // bottom row: blue (0,0,255,255), white (255,255,255,255)
        let rgba = [
            255, 0, 0, 255, 0, 255, 0, 255, // top
            0, 0, 255, 255, 255, 255, 255, 255, // bottom
        ];
        let dib = build_dib_v3_from_rgba(2, 2, &rgba).expect("valid DIB");
        let header_size = std::mem::size_of::<BITMAPINFOHEADER>();
        assert_eq!(header_size, 40);
        assert_eq!(dib.len(), 40 + 16);

        let bi_width = i32::from_le_bytes(dib[4..8].try_into().unwrap());
        let bi_height = i32::from_le_bytes(dib[8..12].try_into().unwrap());
        let bi_bit_count = u16::from_le_bytes(dib[14..16].try_into().unwrap());
        assert_eq!(bi_width, 2);
        assert_eq!(bi_height, 2);
        assert_eq!(bi_bit_count, 32);

        // Bottom-up DIB puts the bottom row first: blue [255,0,0,255], white [255,255,255,255]
        assert_eq!(&dib[40..44], &[255, 0, 0, 255]);
        assert_eq!(&dib[44..48], &[255, 255, 255, 255]);
        // Followed by top row: red [0,0,255,255], green [0,255,0,255]
        assert_eq!(&dib[48..52], &[0, 0, 255, 255]);
        assert_eq!(&dib[52..56], &[0, 255, 0, 255]);
    }

    #[test]
    fn builds_valid_cf_hdrop_payload_and_strips_verbatim_prefix() {
        let p1 = PathBuf::from(r"\\?\C:\Clips\game clip.mp4");
        let p2 = PathBuf::from(r"\\?\UNC\server\share\clip2.mp4");
        let buf = build_hdrop_bytes(&[p1, p2]).expect("valid CF_HDROP");

        let header_size = size_of::<DROPFILES>();
        assert_eq!(header_size, 20);
        let p_files = u32::from_le_bytes(buf[0..4].try_into().unwrap());
        let f_wide = i32::from_le_bytes(buf[16..20].try_into().unwrap());
        assert_eq!(p_files, 20);
        assert_eq!(f_wide, 1);

        let payload_u16: Vec<u16> = buf[header_size..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        assert_eq!(payload_u16[payload_u16.len() - 2..], [0, 0]);

        let expected: Vec<u16> = r"C:\Clips\game clip.mp4"
            .encode_utf16()
            .chain(std::iter::once(0))
            .chain(r"\\server\share\clip2.mp4".encode_utf16())
            .chain([0, 0])
            .collect();
        assert_eq!(payload_u16, expected);
    }

    #[test]
    fn rejects_empty_and_missing_clipboard_file_lists() {
        assert!(build_hdrop_bytes(&[]).is_err());
        assert!(copy_files_to_clipboard(&[]).is_err());
        assert!(copy_files_to_clipboard(&[PathBuf::from(
            r"C:\__bloop_missing_clipboard_file_987654__.mp4"
        )])
        .is_err());
    }
}
