//! Opt-in HTTPS GitHub Releases update checker, SHA-256 verifier, and installer launcher.
//!
//! No function in this module performs network I/O unless explicitly invoked by
//! the user (or by the app startup hook when `check_updates_on_startup` is on).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::PlatformError;

pub const GITHUB_REPO_WEB_PREFIX: &str = "https://github.com/Gmaster103/bloop/";
pub const GITHUB_OBJECTS_PREFIX: &str = "https://objects.githubusercontent.com/";
pub const GITHUB_RELEASES_API_URL: &str =
    "https://api.github.com/repos/Gmaster103/bloop/releases/latest";

/// Maximum JSON API response size accepted from GitHub Releases (2 MiB).
pub const MAX_API_BYTES: usize = 2 * 1024 * 1024;
/// Maximum `.sha256` checksum asset size accepted (64 KiB).
pub const MAX_SHA256_BYTES: usize = 64 * 1024;
/// Maximum NSIS installer asset size accepted (512 MiB).
pub const MAX_INSTALLER_BYTES: usize = 512 * 1024 * 1024;

/// Parse a semantic version triple `(major, minor, patch)`, accepting an
/// optional leading `v`/`V` and ignoring any `-prerelease` or `+build` suffix.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let without_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let core = without_v
        .split(['-', '+'])
        .next()
        .unwrap_or(without_v);
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Return `true` when `latest` parses as a strictly greater semver triple than `current`.
pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

/// Extract a lowercase 64-character SHA-256 hex digest from a `.sha256` file
/// (accepting `sha256sum` / PowerShell `<hex>  <filename>` or bare `<hex>`).
pub fn parse_sha256_file(contents: &str) -> Option<String> {
    let first_line = contents.lines().find(|l| !l.trim().is_empty())?;
    let token = first_line
        .trim()
        .trim_start_matches('\u{feff}')
        .split_whitespace()
        .next()?;
    if token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}

/// Validate that a browser/release URL belongs to the official `bloop` repo.
pub fn is_allowed_repo_url(url: &str) -> bool {
    if url.is_empty()
        || url.len() > 2048
        || url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
    {
        return false;
    }
    url.starts_with(GITHUB_REPO_WEB_PREFIX)
}

/// Validate that a release asset download URL uses HTTPS on GitHub or GitHub's
/// release object CDN.
pub fn is_allowed_asset_url(url: &str) -> bool {
    if url.is_empty()
        || url.len() > 4096
        || url
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
    {
        return false;
    }
    url.starts_with(GITHUB_REPO_WEB_PREFIX) || url.starts_with(GITHUB_OBJECTS_PREFIX)
}

/// Compute the lowercase hex SHA-256 digest of a file on disk.
pub fn compute_file_sha256(path: &Path) -> Result<String, PlatformError> {
    let mut file = File::open(path)
        .map_err(|e| PlatformError::InvalidInput(format!("cannot open file for hashing: {e}")))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| PlatformError::InvalidInput(format!("failed reading file for hashing: {e}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    Ok(hex_lower(&digest))
}

/// Verify `temp_path` matches `expected_sha256` (case-insensitive) and move it
/// into `dest_path`. Removes `temp_path` on checksum mismatch.
pub fn verify_and_stage_installer(
    temp_path: &Path,
    expected_sha256: &str,
    dest_path: &Path,
) -> Result<String, PlatformError> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        let _ = fs::remove_file(temp_path);
        return Err(PlatformError::InvalidInput(
            "expected SHA-256 checksum is invalid".to_string(),
        ));
    }

    let actual = match compute_file_sha256(temp_path) {
        Ok(h) => h,
        Err(e) => {
            let _ = fs::remove_file(temp_path);
            return Err(e);
        }
    };

    if actual != expected {
        let _ = fs::remove_file(temp_path);
        return Err(PlatformError::InvalidInput(format!(
            "SHA-256 mismatch: expected {expected}, got {actual}"
        )));
    }

    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            PlatformError::InvalidInput(format!("failed to create staging directory: {e}"))
        })?;
    }
    if dest_path.exists() {
        let _ = fs::remove_file(dest_path);
    }
    if fs::rename(temp_path, dest_path).is_err() {
        let mut reader = File::open(temp_path).map_err(|e| {
            PlatformError::InvalidInput(format!("failed opening verified installer: {e}"))
        })?;
        let mut writer = File::create(dest_path).map_err(|e| {
            PlatformError::InvalidInput(format!("failed creating staged installer: {e}"))
        })?;
        std::io::copy(&mut reader, &mut writer).map_err(|e| {
            let _ = fs::remove_file(dest_path);
            PlatformError::InvalidInput(format!("failed copying verified installer: {e}"))
        })?;
        let _ = writer.sync_all();
        let _ = fs::remove_file(temp_path);
    }

    Ok(actual)
}

/// Launch a verified `.exe` installer directly (no shell) and detach.
pub fn launch_installer_and_detach(installer_path: &Path) -> Result<(), PlatformError> {
    let is_exe = installer_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("exe"));
    if !is_exe || !installer_path.is_file() {
        return Err(PlatformError::InvalidInput(
            "verified installer executable is missing".to_string(),
        ));
    }
    std::process::Command::new(installer_path)
        .spawn()
        .map_err(|e| PlatformError::InvalidInput(format!("failed to launch installer: {e}")))?;
    Ok(())
}

/// Open an allowlisted repository URL in the user's default browser via `ShellExecuteW`.
#[cfg(windows)]
pub fn open_external_url(url: &str) -> Result<(), PlatformError> {
    if !is_allowed_repo_url(url) {
        return Err(PlatformError::InvalidInput(
            "refusing to open URL outside the official bloop repository".to_string(),
        ));
    }
    use windows::core::{w, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let wide = to_wide_null(url);
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wide.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if (result.0 as isize) <= 32 {
        return Err(PlatformError::InvalidInput(format!(
            "ShellExecuteW failed to open browser (code {})",
            result.0 as isize
        )));
    }
    Ok(())
}

/// Fetch an HTTPS URL into memory using Windows WinHTTP (system TLS & proxy).
#[cfg(windows)]
pub fn winhttp_get_bytes(
    url: &str,
    accept_header: Option<&str>,
    max_bytes: usize,
) -> Result<Vec<u8>, PlatformError> {
    let mut out = Vec::new();
    winhttp_stream_get(url, accept_header, max_bytes, 30_000, |chunk| {
        out.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok(out)
}

/// Download an HTTPS URL directly to `dest_path` using Windows WinHTTP.
#[cfg(windows)]
pub fn winhttp_download_to_file(
    url: &str,
    dest_path: &Path,
    max_bytes: usize,
) -> Result<u64, PlatformError> {
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            PlatformError::InvalidInput(format!("failed to create download directory: {e}"))
        })?;
    }
    let mut file = File::create(dest_path)
        .map_err(|e| PlatformError::InvalidInput(format!("failed to create temp file: {e}")))?;
    let mut written = 0u64;
    let res = winhttp_stream_get(url, None, max_bytes, 120_000, |chunk| {
        file.write_all(chunk).map_err(|e| {
            PlatformError::InvalidInput(format!("failed writing downloaded data: {e}"))
        })?;
        written += chunk.len() as u64;
        Ok(())
    });
    if let Err(err) = res {
        drop(file);
        let _ = fs::remove_file(dest_path);
        return Err(err);
    }
    file.sync_all()
        .map_err(|e| PlatformError::InvalidInput(format!("failed flushing download file: {e}")))?;
    Ok(written)
}

#[cfg(windows)]
struct WinHttpHandle(*mut core::ffi::c_void);

#[cfg(windows)]
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = windows::Win32::Networking::WinHttp::WinHttpCloseHandle(self.0);
            }
        }
    }
}

#[cfg(windows)]
fn winhttp_stream_get<F>(
    url: &str,
    accept_header: Option<&str>,
    max_bytes: usize,
    recv_timeout_ms: i32,
    mut on_chunk: F,
) -> Result<(), PlatformError>
where
    F: FnMut(&[u8]) -> Result<(), PlatformError>,
{
    use windows::core::{w, PCWSTR};
    use windows::Win32::Networking::WinHttp::{
        WinHttpConnect, WinHttpCrackUrl, WinHttpOpen, WinHttpOpenRequest, WinHttpQueryDataAvailable,
        WinHttpQueryHeaders, WinHttpReadData, WinHttpReceiveResponse, WinHttpSendRequest,
        WinHttpSetOption, WinHttpSetTimeouts, URL_COMPONENTS,
        WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY, WINHTTP_FLAG_SECURE, WINHTTP_INTERNET_SCHEME,
        WINHTTP_OPTION_REDIRECT_POLICY, WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP,
        WINHTTP_QUERY_FLAG_NUMBER, WINHTTP_QUERY_STATUS_CODE,
    };
    const INTERNET_SCHEME_HTTPS: WINHTTP_INTERNET_SCHEME = WINHTTP_INTERNET_SCHEME(2);

    if !url.starts_with("https://") {
        return Err(PlatformError::InvalidInput(
            "only HTTPS URLs are permitted for update checks and downloads".to_string(),
        ));
    }

    let wide_url = to_wide_null(url);
    let mut host_buf = vec![0u16; 256];
    let mut path_buf = vec![0u16; 4096];
    let mut extra_buf = vec![0u16; 4096];
    let mut comps = URL_COMPONENTS {
        dwStructSize: std::mem::size_of::<URL_COMPONENTS>() as u32,
        lpszHostName: windows::core::PWSTR(host_buf.as_mut_ptr()),
        dwHostNameLength: host_buf.len() as u32,
        lpszUrlPath: windows::core::PWSTR(path_buf.as_mut_ptr()),
        dwUrlPathLength: path_buf.len() as u32,
        lpszExtraInfo: windows::core::PWSTR(extra_buf.as_mut_ptr()),
        dwExtraInfoLength: extra_buf.len() as u32,
        ..Default::default()
    };

    unsafe {
        WinHttpCrackUrl(
            &wide_url[..wide_url.len() - 1],
            0,
            &mut comps,
        )?;
    }

    if comps.nScheme != INTERNET_SCHEME_HTTPS {
        return Err(PlatformError::InvalidInput(
            "non-HTTPS scheme rejected".to_string(),
        ));
    }

    let host = utf16_slice_to_null(&host_buf[..comps.dwHostNameLength as usize]);
    let mut path_str = String::from_utf16_lossy(&path_buf[..comps.dwUrlPathLength as usize]);
    if comps.dwExtraInfoLength > 0 {
        path_str.push_str(&String::from_utf16_lossy(
            &extra_buf[..comps.dwExtraInfoLength as usize],
        ));
    }
    if path_str.is_empty() {
        path_str.push('/');
    }
    let wide_path = to_wide_null(&path_str);

    let session_raw = unsafe {
        WinHttpOpen(
            w!("bloop-updater/1.0"),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            0,
        )
    };
    if session_raw.is_null() {
        return Err(PlatformError::Win(windows::core::Error::from_win32()));
    }
    let session = WinHttpHandle(session_raw);

    unsafe {
        WinHttpSetTimeouts(session.0, 10_000, 10_000, 15_000, recv_timeout_ms)?;
        let policy = WINHTTP_OPTION_REDIRECT_POLICY_DISALLOW_HTTPS_TO_HTTP;
        WinHttpSetOption(
            Some(session.0),
            WINHTTP_OPTION_REDIRECT_POLICY,
            Some(std::slice::from_raw_parts(
                (&policy as *const u32).cast::<u8>(),
                std::mem::size_of::<u32>(),
            )),
        )?;
    }

    let connect_raw = unsafe { WinHttpConnect(session.0, PCWSTR(host.as_ptr()), comps.nPort, 0) };
    if connect_raw.is_null() {
        return Err(PlatformError::Win(windows::core::Error::from_win32()));
    }
    let connect = WinHttpHandle(connect_raw);

    let request_raw = unsafe {
        WinHttpOpenRequest(
            connect.0,
            w!("GET"),
            PCWSTR(wide_path.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            std::ptr::null(),
            WINHTTP_FLAG_SECURE,
        )
    };
    if request_raw.is_null() {
        return Err(PlatformError::Win(windows::core::Error::from_win32()));
    }
    let request = WinHttpHandle(request_raw);

    let headers_wide = accept_header.map(|h| to_wide_null(&format!("Accept: {h}\r\n")));
    let headers_slice = headers_wide.as_deref().map(|h| &h[..h.len() - 1]);

    unsafe {
        WinHttpSendRequest(request.0, headers_slice, None, 0, 0, 0)?;
        WinHttpReceiveResponse(request.0, std::ptr::null_mut())?;
    }

    let mut status_code: u32 = 0;
    let mut status_len = std::mem::size_of::<u32>() as u32;
    unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some((&mut status_code as *mut u32).cast::<core::ffi::c_void>()),
            &mut status_len,
            std::ptr::null_mut(),
        )?;
    }
    if !(200..300).contains(&status_code) {
        return Err(PlatformError::InvalidInput(format!(
            "HTTP request returned status {status_code}"
        )));
    }

    let mut total = 0usize;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut available: u32 = 0;
        unsafe {
            WinHttpQueryDataAvailable(request.0, &mut available)?;
        }
        if available == 0 {
            break;
        }
        let mut remaining = available as usize;
        while remaining > 0 {
            let want = remaining.min(buf.len());
            let mut read: u32 = 0;
            unsafe {
                WinHttpReadData(
                    request.0,
                    buf.as_mut_ptr().cast::<core::ffi::c_void>(),
                    want as u32,
                    &mut read,
                )?;
            }
            if read == 0 {
                return Ok(());
            }
            total = total.saturating_add(read as usize);
            if total > max_bytes {
                return Err(PlatformError::InvalidInput(format!(
                    "download exceeded maximum allowed size ({max_bytes} bytes)"
                )));
            }
            on_chunk(&buf[..read as usize])?;
            remaining = remaining.saturating_sub(read as usize);
        }
    }

    Ok(())
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn utf16_slice_to_null(slice: &[u16]) -> Vec<u16> {
    let mut out = slice.to_vec();
    out.push(0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v0.6.0"), Some((0, 6, 0)));
        assert_eq!(parse_semver("0.10.2"), Some((0, 10, 2)));
        assert_eq!(parse_semver("V1.2.3-rc1+build4"), Some((1, 2, 3)));
        assert_eq!(parse_semver("0.6"), None);
        assert_eq!(parse_semver("invalid"), None);
        assert_eq!(parse_semver("1.2.3.4"), None);

        assert!(is_newer_version("0.5.0", "v0.6.0"));
        assert!(is_newer_version("0.9.9", "0.10.0"));
        assert!(!is_newer_version("0.6.0", "v0.6.0"));
        assert!(!is_newer_version("0.6.1", "v0.6.0"));
        assert!(!is_newer_version("0.5.0", "not-a-version"));
    }

    #[test]
    fn sha256_file_parser_accepts_standard_and_bare_digests() {
        let valid = "E15446B80E2E9BE1EF24E91343855714E04D627EF4510A8D741CB25EF167011D";
        let line = format!("{valid}  bloop-v0.6.0-win64-setup.exe\r\n");
        assert_eq!(parse_sha256_file(&line).as_deref(), Some(valid.to_ascii_lowercase().as_str()));
        assert_eq!(parse_sha256_file(valid).as_deref(), Some(valid.to_ascii_lowercase().as_str()));
        assert_eq!(parse_sha256_file("deadbeef  file.exe"), None);
        assert_eq!(parse_sha256_file(""), None);
    }

    #[test]
    fn url_allowlists_reject_untrusted_origins() {
        assert!(is_allowed_repo_url(
            "https://github.com/Gmaster103/bloop/releases/tag/v0.6.0"
        ));
        assert!(!is_allowed_repo_url("https://evil.example/github.com/Gmaster103/bloop/"));
        assert!(!is_allowed_repo_url("http://github.com/Gmaster103/bloop/releases"));
        assert!(!is_allowed_repo_url(
            "https://github.com/Gmaster103/bloop/releases\n"
        ));

        assert!(is_allowed_asset_url(
            "https://github.com/Gmaster103/bloop/releases/download/v0.6.0/bloop-v0.6.0-win64-setup.exe"
        ));
        assert!(is_allowed_asset_url(
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123"
        ));
        assert!(!is_allowed_asset_url("https://example.com/setup.exe"));
    }

    #[test]
    fn verify_and_stage_installer_accepts_match_and_deletes_mismatch() {
        let dir = std::env::temp_dir().join(format!("bloop-updater-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let temp_ok = dir.join("ok.part");
        let dest_ok = dir.join("staged").join("setup.exe");
        fs::write(&temp_ok, b"bloop-installer-bytes").unwrap();
        let digest = compute_file_sha256(&temp_ok).unwrap();
        let staged_hash = verify_and_stage_installer(&temp_ok, &digest.to_ascii_uppercase(), &dest_ok)
            .expect("matching digest must stage");
        assert_eq!(staged_hash, digest);
        assert!(!temp_ok.exists());
        assert!(dest_ok.exists());

        let temp_bad = dir.join("bad.part");
        let dest_bad = dir.join("staged").join("bad.exe");
        fs::write(&temp_bad, b"tampered-bytes").unwrap();
        let err = verify_and_stage_installer(&temp_bad, &digest, &dest_bad)
            .expect_err("mismatch must fail");
        assert!(err.to_string().contains("mismatch"));
        assert!(!temp_bad.exists());
        assert!(!dest_bad.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
