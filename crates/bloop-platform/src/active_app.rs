//! Offline monitor-aware foreground game/app detection and local wall-clock helpers.
//!
//! No network lookups and no process injection: resolution relies strictly on
//! Win32 window Z-order, `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`,
//! PE `VersionInfo` strings, window titles, and user-managed local aliases.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::path::Path;

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowLongW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    GWL_EXSTYLE, WS_EX_TOOLWINDOW,
};

const MAX_GAME_NAME_CHARS: usize = 60;

/// Detected foreground game or application on the captured display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedApp {
    pub game: String,
    pub exe_name: Option<String>,
}

impl DetectedApp {
    pub fn desktop() -> Self {
        Self {
            game: "Desktop".to_string(),
            exe_name: None,
        }
    }
}

/// Local wall-clock date/time used for human-readable filenames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

impl LocalDateTime {
    /// Format as `YYYY-MM-DD HH-MM-SS` (NTFS-safe, chronologically sortable).
    pub fn format_filename_timestamp(&self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}-{:02}-{:02}",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        )
    }
}

/// Return the current local wall-clock date and time from Windows.
pub fn local_now() -> LocalDateTime {
    // SAFETY: `GetLocalTime` writes a plain-old-data `SYSTEMTIME` struct.
    let st = unsafe { GetLocalTime() };
    LocalDateTime {
        year: st.wYear,
        month: st.wMonth,
        day: st.wDay,
        hour: st.wHour,
        minute: st.wMinute,
        second: st.wSecond,
    }
}

/// Normalize an executable name to canonical lowercase `foo.exe` form.
pub fn normalize_exe_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let file = Path::new(trimmed)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(trimmed)
        .trim();
    if file.is_empty() {
        return None;
    }
    let lower = file.to_ascii_lowercase();
    if lower.ends_with(".exe") {
        Some(lower)
    } else {
        Some(format!("{lower}.exe"))
    }
}

/// Sanitize a game or application display name so it is clean in the UI and
/// safe as part of an NTFS filename or folder name.
pub fn sanitize_game_name(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if matches!(ch, '™' | '®' | '©' | '\u{2120}') || (ch as u32) < 0x20 || ch == '\u{007f}' {
            continue;
        }
        if matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            cleaned.push(' ');
        } else {
            cleaned.push(ch);
        }
    }

    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|c: char| c == ' ' || c == '.');
    if trimmed.is_empty() {
        return None;
    }

    let capped: String = trimmed.chars().take(MAX_GAME_NAME_CHARS).collect();
    let final_name = capped.trim_matches(|c: char| c == ' ' || c == '.');
    if final_name.is_empty() {
        return None;
    }

    let stem_upper = final_name
        .split('.')
        .next()
        .unwrap_or(final_name)
        .trim()
        .to_ascii_uppercase();
    if is_reserved_windows_name(&stem_upper) {
        Some(format!("{final_name}_"))
    } else {
        Some(final_name.to_string())
    }
}

fn is_reserved_windows_name(upper: &str) -> bool {
    matches!(
        upper,
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn is_generic_pe_string(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return true;
    }
    matches!(
        lower.as_str(),
        "application"
            | "game"
            | "client"
            | "launcher"
            | "executable"
            | "bootstrap"
            | "bootstrappackagedgame"
            | "unreal engine"
            | "unrealgame"
            | "unity"
            | "unityplayer"
            | "unity engine"
            | "todo: <product name>"
            | "todo: <file description>"
            | "microsoft windows operating system"
            | "electron"
            | "nwjs"
    ) || lower.starts_with("todo:")
}

fn is_engine_or_launcher(exe_stem: &str, product_name: Option<&str>, file_desc: Option<&str>) -> bool {
    if exe_stem.ends_with("-win64-shipping")
        || exe_stem.ends_with("-win32-shipping")
        || exe_stem.ends_with("-wingdk-shipping")
        || exe_stem.ends_with("-win64-test")
        || matches!(
            exe_stem,
            "javaw" | "java" | "python" | "pythonw" | "electron" | "bootstrappackagedgame"
        )
    {
        return true;
    }
    for s in [product_name, file_desc].into_iter().flatten() {
        let lower = s.trim().to_ascii_lowercase();
        if lower == "unreal engine"
            || lower == "unrealgame"
            || lower == "bootstrappackagedgame"
            || lower == "unity"
            || lower == "unityplayer"
            || lower == "unity engine"
        {
            return true;
        }
    }
    false
}

fn is_tabbed_or_chat_app(exe_stem: &str) -> bool {
    matches!(
        exe_stem,
        "chrome"
            | "msedge"
            | "firefox"
            | "brave"
            | "opera"
            | "vivaldi"
            | "arc"
            | "zen"
            | "discord"
            | "discordptb"
            | "discordcanary"
            | "slack"
            | "teams"
            | "ms-teams"
            | "telegram"
            | "whatsapp"
            | "code"
            | "cursor"
            | "windsurf"
            | "devenv"
            | "idea64"
            | "obs64"
            | "explorer"
    )
}

pub(crate) fn cleaned_exe_stem(exe_name: &str) -> Option<String> {
    let mut stem = exe_name
        .strip_suffix(".exe")
        .unwrap_or(exe_name)
        .to_string();
    let lower = stem.to_ascii_lowercase();
    for suffix in [
        "-win64-shipping",
        "-win32-shipping",
        "-wingdk-shipping",
        "-win64-test",
    ] {
        if lower.ends_with(suffix) {
            stem.truncate(stem.len() - suffix.len());
            break;
        }
    }
    let spaced = stem.replace(['_', '-'], " ");
    sanitize_game_name(&spaced)
}

fn lookup_alias(exe_name: &str, aliases: &BTreeMap<String, String>) -> Option<String> {
    if let Some(val) = aliases.get(exe_name) {
        if let Some(clean) = sanitize_game_name(val) {
            return Some(clean);
        }
    }
    for (k, v) in aliases {
        if let Some(norm_k) = normalize_exe_name(k) {
            if norm_k == exe_name {
                if let Some(clean) = sanitize_game_name(v) {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn non_generic_sanitized(raw: Option<&str>) -> Option<String> {
    let s = raw?;
    let clean = sanitize_game_name(s)?;
    if is_generic_pe_string(&clean) {
        None
    } else {
        Some(clean)
    }
}

/// Pure heuristic resolver turning process metadata and user aliases into a [`DetectedApp`].
pub fn resolve_app_name(
    exe_name: Option<&str>,
    product_name: Option<&str>,
    file_description: Option<&str>,
    window_title: Option<&str>,
    aliases: &BTreeMap<String, String>,
) -> DetectedApp {
    let norm_exe = exe_name.and_then(normalize_exe_name);
    if let Some(ref exe) = norm_exe {
        if let Some(aliased) = lookup_alias(exe, aliases) {
            return DetectedApp {
                game: aliased,
                exe_name: Some(exe.clone()),
            };
        }
    }

    let exe_stem = norm_exe
        .as_deref()
        .map(|e| e.strip_suffix(".exe").unwrap_or(e))
        .unwrap_or("");
    let title_clean = window_title.and_then(sanitize_game_name);
    let product_clean = non_generic_sanitized(product_name);
    let desc_clean = non_generic_sanitized(file_description);
    let stem_clean = norm_exe.as_deref().and_then(cleaned_exe_stem);

    let chosen = if is_engine_or_launcher(exe_stem, product_name, file_description) {
        title_clean.or(product_clean).or(desc_clean).or(stem_clean)
    } else if is_tabbed_or_chat_app(exe_stem) {
        product_clean.or(desc_clean).or(stem_clean).or(title_clean)
    } else {
        product_clean.or(desc_clean).or(title_clean).or(stem_clean)
    };

    match chosen {
        Some(game) => DetectedApp {
            game,
            exe_name: norm_exe,
        },
        None => DetectedApp::desktop(),
    }
}

pub(crate) fn is_ignored_process(exe_lower: &str) -> bool {
    matches!(
        exe_lower,
        "shellexperiencehost.exe"
            | "searchhost.exe"
            | "searchapp.exe"
            | "startmenuexperiencehost.exe"
            | "lockapp.exe"
            | "dwm.exe"
            | "textinputhost.exe"
            | "bloop-app.exe"
            | "bloop.exe"
    )
}

pub(crate) fn is_ignored_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "Windows.UI.Core.CoreWindow"
    )
}

pub(crate) fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: `buf` is a writable stack buffer of length `buf.len()`.
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

pub(crate) fn window_title(hwnd: HWND) -> String {
    // SAFETY: queries title length for a valid window handle.
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    // SAFETY: `buf` has space for `len` characters plus NUL terminator.
    let written = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if written <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..written as usize])
}

struct ProcessHandleGuard(windows::Win32::Foundation::HANDLE);

impl Drop for ProcessHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: handle acquired from `OpenProcess`.
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

pub(crate) fn process_image_path(pid: u32) -> Option<String> {
    // SAFETY: queries limited info handle; closed by `ProcessHandleGuard`.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let _guard = ProcessHandleGuard(handle);
    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    // SAFETY: `buf` is writable up to `size` UTF-16 code units.
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .ok()?;
    }
    Some(String::from_utf16_lossy(&buf[..size as usize]))
}

fn query_version_string(buffer: &[u8], sub_block: &str) -> Option<String> {
    let mut wide: Vec<u16> = sub_block.encode_utf16().collect();
    wide.push(0);
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len: u32 = 0;
    // SAFETY: `buffer` holds bytes returned by `GetFileVersionInfoW` and `wide` is NUL-terminated.
    let ok = unsafe {
        VerQueryValueW(
            buffer.as_ptr().cast(),
            PCWSTR(wide.as_ptr()),
            &mut ptr,
            &mut len,
        )
    };
    if !ok.as_bool() || ptr.is_null() || len == 0 {
        return None;
    }
    // SAFETY: `ptr` points to a NUL-terminated UTF-16 string of at most `len` code units inside `buffer`.
    let slice = unsafe { std::slice::from_raw_parts(ptr.cast::<u16>(), len as usize) };
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let text = String::from_utf16_lossy(&slice[..end]).trim().to_string();
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

pub(crate) fn read_pe_version_info(exe_path: &str) -> (Option<String>, Option<String>) {
    let mut wide: Vec<u16> = exe_path.encode_utf16().collect();
    wide.push(0);
    let mut handle = 0u32;
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(wide.as_ptr()), Some(&mut handle)) };
    if size == 0 {
        return (None, None);
    }
    let mut buf = vec![0u8; size as usize];
    // SAFETY: `buf` has exact size returned by `GetFileVersionInfoSizeW`.
    let ok = unsafe {
        GetFileVersionInfoW(
            PCWSTR(wide.as_ptr()),
            handle,
            size,
            buf.as_mut_ptr().cast(),
        )
    };
    if ok.is_err() {
        return (None, None);
    }

    let mut codepages: Vec<String> = Vec::with_capacity(3);
    let mut trans_ptr: *mut c_void = std::ptr::null_mut();
    let mut trans_len: u32 = 0;
    let trans_query: Vec<u16> = "\\VarFileInfo\\Translation\0".encode_utf16().collect();
    // SAFETY: queries translation table inside `buf`.
    if unsafe {
        VerQueryValueW(
            buf.as_ptr().cast(),
            PCWSTR(trans_query.as_ptr()),
            &mut trans_ptr,
            &mut trans_len,
        )
    }
    .as_bool()
        && !trans_ptr.is_null()
        && trans_len >= 4
    {
        // SAFETY: `trans_ptr` points to `(lang_id, code_page)` u16 pairs inside `buf`.
        let pair = unsafe { std::slice::from_raw_parts(trans_ptr.cast::<u16>(), 2) };
        codepages.push(format!("{:04x}{:04x}", pair[0], pair[1]));
    }
    codepages.push("040904b0".to_string());
    codepages.push("040904e4".to_string());

    let mut product_name = None;
    let mut file_desc = None;
    for cp in codepages {
        if product_name.is_none() {
            product_name = query_version_string(&buf, &format!("\\StringFileInfo\\{cp}\\ProductName"));
        }
        if file_desc.is_none() {
            file_desc =
                query_version_string(&buf, &format!("\\StringFileInfo\\{cp}\\FileDescription"));
        }
        if product_name.is_some() && file_desc.is_some() {
            break;
        }
    }
    (product_name, file_desc)
}

fn inspect_candidate_window(
    hwnd: HWND,
    target_monitor: Option<HMONITOR>,
    self_pid: u32,
    aliases: &BTreeMap<String, String>,
) -> Option<DetectedApp> {
    if hwnd.is_invalid() {
        return None;
    }
    // SAFETY: Win32 window state queries on a candidate HWND.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return None;
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return None;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        if let Some(target) = target_monitor {
            let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
            if mon != target {
                return None;
            }
        }
    }

    let mut pid: u32 = 0;
    // SAFETY: queries owning PID of `hwnd`.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 || pid == self_pid {
        return None;
    }

    let class_name = window_class_name(hwnd);
    if is_ignored_class(&class_name) {
        return None;
    }

    let image_path = process_image_path(pid)?;
    let exe_name = Path::new(&image_path)
        .file_name()
        .and_then(|s| s.to_str())
        .and_then(normalize_exe_name)?;
    if is_ignored_process(&exe_name) {
        return None;
    }

    let title = window_title(hwnd);
    if (exe_name == "explorer.exe" || exe_name == "applicationframehost.exe")
        && title.trim().is_empty()
    {
        return None;
    }

    let (product_name, file_desc) = read_pe_version_info(&image_path);
    Some(resolve_app_name(
        Some(&exe_name),
        product_name.as_deref(),
        file_desc.as_deref(),
        Some(&title),
        aliases,
    ))
}

struct EnumSearch<'a> {
    target_monitor: Option<HMONITOR>,
    self_pid: u32,
    aliases: &'a BTreeMap<String, String>,
    found: Option<DetectedApp>,
}

unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to the live stack-allocated `EnumSearch` inside `detect_active_app`.
    let search = unsafe { &mut *(lparam.0 as *mut EnumSearch<'_>) };
    if let Some(app) =
        inspect_candidate_window(hwnd, search.target_monitor, search.self_pid, search.aliases)
    {
        search.found = Some(app);
        return BOOL(0);
    }
    BOOL(1)
}

struct VisibleWindowPidSearch {
    self_pid: u32,
    pids: std::collections::HashSet<u32>,
}

unsafe extern "system" fn enum_visible_window_pids_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points to the live stack-allocated `VisibleWindowPidSearch`.
    let search = unsafe { &mut *(lparam.0 as *mut VisibleWindowPidSearch) };
    // SAFETY: standard Win32 window inspection calls.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let ex_style = GetWindowLongW(hwnd, GWL_EXSTYLE);
        if (ex_style & (WS_EX_TOOLWINDOW.0 as i32)) != 0 {
            return BOOL(1);
        }
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return BOOL(1);
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err()
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            return BOOL(1);
        }
        let class_name = window_class_name(hwnd);
        if is_ignored_class(&class_name) {
            return BOOL(1);
        }
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 && pid != search.self_pid {
            search.pids.insert(pid);
        }
    }
    BOOL(1)
}

/// Collect PIDs that currently own at least one visible top-level window.
pub(crate) fn list_visible_window_pids() -> std::collections::HashSet<u32> {
    let mut search = VisibleWindowPidSearch {
        self_pid: std::process::id(),
        pids: std::collections::HashSet::new(),
    };
    // SAFETY: `search` outlives the synchronous `EnumWindows` callback.
    unsafe {
        let _ = EnumWindows(
            Some(enum_visible_window_pids_proc),
            LPARAM((&mut search as *mut VisibleWindowPidSearch) as isize),
        );
    }
    search.pids
}

/// Resolve a user-friendly display name for `exe_name` using PE version info
/// when accessible, falling back to a cleaned executable stem.
pub(crate) fn friendly_display_name(exe_name: &str, pid: u32) -> String {
    let (product_name, file_desc) = process_image_path(pid)
        .map(|path| read_pe_version_info(&path))
        .unwrap_or((None, None));
    let resolved = resolve_app_name(
        Some(exe_name),
        product_name.as_deref(),
        file_desc.as_deref(),
        None,
        &BTreeMap::new(),
    );
    if resolved.game != "Desktop" && !resolved.game.is_empty() {
        resolved.game
    } else {
        cleaned_exe_stem(exe_name).unwrap_or_else(|| exe_name.to_string())
    }
}

/// Detect the topmost visible game or app on the captured monitor (falling back
/// to `"Desktop"` when no qualifying window sits on that monitor).
pub fn detect_active_app(
    display_id: Option<u32>,
    aliases: &BTreeMap<String, String>,
) -> DetectedApp {
    let target_monitor = display_id
        .and_then(crate::display::output_desc)
        .map(|desc| {
            // SAFETY: queries monitor covering the center of `desc.DesktopCoordinates`.
            let rect = RECT {
                left: desc.DesktopCoordinates.left,
                top: desc.DesktopCoordinates.top,
                right: desc.DesktopCoordinates.right,
                bottom: desc.DesktopCoordinates.bottom,
            };
            unsafe {
                windows::Win32::Graphics::Gdi::MonitorFromRect(&rect, MONITOR_DEFAULTTONEAREST)
            }
        });
    let self_pid = std::process::id();

    // SAFETY: inspects the current foreground window first.
    let fg = unsafe { GetForegroundWindow() };
    if let Some(app) = inspect_candidate_window(fg, target_monitor, self_pid, aliases) {
        return app;
    }

    let mut search = EnumSearch {
        target_monitor,
        self_pid,
        aliases,
        found: None,
    };
    // SAFETY: `EnumWindows` calls `enum_windows_proc` synchronously while `search` lives on the stack.
    let _ = unsafe {
        EnumWindows(
            Some(enum_windows_proc),
            LPARAM((&raw mut search) as isize),
        )
    };
    search.found.unwrap_or_else(DetectedApp::desktop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_ntfs_illegal_symbols_and_reserved_names() {
        assert_eq!(
            sanitize_game_name("Cyberpunk 2077™: Phantom / Liberty?"),
            Some("Cyberpunk 2077 Phantom Liberty".to_string())
        );
        assert_eq!(sanitize_game_name("  Game...  "), Some("Game".to_string()));
        assert_eq!(sanitize_game_name("CON"), Some("CON_".to_string()));
        assert_eq!(sanitize_game_name("nul"), Some("nul_".to_string()));
        assert_eq!(sanitize_game_name("///"), None);

        let long = "A".repeat(90);
        assert_eq!(sanitize_game_name(&long).unwrap().len(), MAX_GAME_NAME_CHARS);
    }

    #[test]
    fn alias_override_takes_precedence_over_heuristics() {
        let mut aliases = BTreeMap::new();
        aliases.insert("eldenring.exe".to_string(), "Elden Ring Nightreign".to_string());
        let detected = resolve_app_name(
            Some("EldenRing.EXE"),
            Some("ELDEN RING™"),
            Some("ELDEN RING™"),
            Some("ELDEN RING"),
            &aliases,
        );
        assert_eq!(detected.game, "Elden Ring Nightreign");
        assert_eq!(detected.exe_name.as_deref(), Some("eldenring.exe"));
    }

    #[test]
    fn unreal_engine_prefers_window_title_and_browsers_prefer_product_name() {
        let aliases = BTreeMap::new();
        let ue = resolve_app_name(
            Some("Hades2-Win64-Shipping.exe"),
            Some("Unreal Engine"),
            Some("BootstrapPackagedGame"),
            Some("Hades II"),
            &aliases,
        );
        assert_eq!(ue.game, "Hades II");

        let browser = resolve_app_name(
            Some("chrome.exe"),
            Some("Google Chrome"),
            Some("Google Chrome"),
            Some("YouTube - Crazy Clip - Google Chrome"),
            &aliases,
        );
        assert_eq!(browser.game, "Google Chrome");

        let discord = resolve_app_name(
            Some("Discord.exe"),
            Some("Discord"),
            Some("Discord"),
            Some("#general - My Server - Discord"),
            &aliases,
        );
        assert_eq!(discord.game, "Discord");
    }

    #[test]
    fn native_game_prefers_product_name_and_falls_back_to_desktop() {
        let aliases = BTreeMap::new();
        let game = resolve_app_name(
            Some("eldenring.exe"),
            Some("ELDEN RING™"),
            None,
            Some("ELDEN RING"),
            &aliases,
        );
        assert_eq!(game.game, "ELDEN RING");

        let empty = resolve_app_name(None, None, None, None, &aliases);
        assert_eq!(empty, DetectedApp::desktop());
    }

    #[test]
    fn formats_local_filename_timestamp() {
        let dt = LocalDateTime {
            year: 2026,
            month: 12,
            day: 4,
            hour: 9,
            minute: 5,
            second: 7,
        };
        assert_eq!(dt.format_filename_timestamp(), "2026-12-04 09-05-07");
    }
}
