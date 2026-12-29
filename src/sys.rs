//! Win32 helpers: window discovery, process identity, activation, clipboard.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HGLOBAL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    SetClipboardData,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::{
    AttachThreadInput, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{SetActiveWindow, SetFocus};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetAncestor, GetClassNameW, GetForegroundWindow, GetWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, SetForegroundWindow, ShowWindow,
    WindowFromPoint, GA_ROOT, GWL_EXSTYLE, GW_HWNDNEXT, SW_RESTORE, SW_SHOWNORMAL,
    WS_EX_TOOLWINDOW,
};

pub const EXCLUDED_CLASSES: &[&str] = &[
    "progman",
    "shell_traywnd",
    "shell_secondarytraywnd",
    "windows.ui.core.corewindow",
    "windows.ui.core.appwindow",
    "default ime",
    "msctfime ui",
    "ime",
    "input occlusion window",
    "backstop window",
    "non client input sink window",
    "lockapp.exe",
];

pub const EXCLUDED_PROCESSES: &[&str] = &[
    "lockapp.exe",
    "textinputhost.exe",
    "shellexperiencehost.exe",
    "startmenuexperiencehost.exe",
    "searchhost.exe",
    "searchapp.exe",
];

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct WindowInfo {
    pub hwnd: HWND,
    pub id: i64,
    pub app: String,
    pub title: String,
    pub pid: u32,
    pub exe: String,
    pub rect: RECT,
}

impl WindowInfo {
    pub fn to_protocol(&self) -> crate::protocol::Window {
        crate::protocol::Window {
            app: self.app.clone(),
            id: self.id,
            title: if self.title.is_empty() {
                None
            } else {
                Some(self.title.clone())
            },
        }
    }
}

pub fn init_dpi() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn hwnd(id: i64) -> HWND {
    HWND(id as usize as *mut core::ffi::c_void)
}

pub fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let written = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if written <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..written as usize])
    }
}

pub fn window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let written = unsafe { GetClassNameW(hwnd, &mut buf) };
    if written <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..written as usize])
    }
}

pub fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

pub fn process_exe(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle: HANDLE = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        );
        let _ = CloseHandle(handle);
        ok.ok()?;
        let path = String::from_utf16_lossy(&buf[..size as usize]);
        Some(PathBuf::from(path))
    }
}

pub fn app_id_for_exe(exe: &str) -> String {
    format!("process:{}", exe.to_ascii_lowercase())
}

pub fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut core::ffi::c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    ok.is_ok() && cloaked != 0
}

pub fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    let extended = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut RECT as *mut core::ffi::c_void,
            std::mem::size_of::<RECT>() as u32,
        )
    };
    if extended.is_ok() && rect.right > rect.left && rect.bottom > rect.top {
        return Some(rect);
    }
    let ok = unsafe { GetWindowRect(hwnd, &mut rect) };
    if ok.is_ok() && rect.right > rect.left && rect.bottom > rect.top {
        Some(rect)
    } else {
        None
    }
}

pub fn is_usable_window(hwnd: HWND) -> bool {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
    }
    if is_cloaked(hwnd) {
        return false;
    }
    let class = window_class(hwnd).to_ascii_lowercase();
    if EXCLUDED_CLASSES.contains(&class.as_str()) {
        return false;
    }
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    if (ex_style as u32 & WS_EX_TOOLWINDOW.0) != 0 {
        return false;
    }
    let pid = window_pid(hwnd);
    if pid == 0 || pid == std::process::id() {
        return false;
    }
    let exe = process_exe(pid)
        .and_then(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
        })
        .unwrap_or_default();
    if EXCLUDED_PROCESSES.contains(&exe.as_str()) {
        return false;
    }
    if window_title(hwnd).trim().is_empty() {
        return false;
    }
    match window_rect(hwnd) {
        Some(rect) => rect.right > rect.left && rect.bottom > rect.top,
        None => false,
    }
}

unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let out = &mut *(lparam.0 as *mut Vec<HWND>);
    out.push(hwnd);
    BOOL(1)
}

pub fn raw_top_level_windows() -> Vec<HWND> {
    let mut out: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut out as *mut Vec<HWND> as isize));
    }
    out
}

pub fn describe(hwnd: HWND) -> Option<WindowInfo> {
    let mut pid = window_pid(hwnd);
    let mut exe = process_exe(pid)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
        .unwrap_or_default();
    // UWP windows are owned by ApplicationFrameHost; resolve the hosted app.
    if exe.eq_ignore_ascii_case("ApplicationFrameHost.exe") {
        if let Some(child) = hosted_child_process(hwnd, pid) {
            if let Some(child_exe) = process_exe(child)
                .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            {
                pid = child;
                exe = child_exe;
            }
        }
    }
    let rect = window_rect(hwnd)?;
    Some(WindowInfo {
        hwnd,
        id: hwnd.0 as i64,
        app: app_id_for_exe(&exe),
        title: window_title(hwnd),
        pid,
        exe,
        rect,
    })
}

unsafe extern "system" fn child_pid_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let state = &mut *(lparam.0 as *mut (u32, u32));
    let pid = window_pid(hwnd);
    if pid != 0 && pid != state.0 {
        state.1 = pid;
        return BOOL(0);
    }
    BOOL(1)
}

/// Find a child window owned by a different process (the real UWP app).
fn hosted_child_process(hwnd: HWND, parent_pid: u32) -> Option<u32> {
    let mut state = (parent_pid, 0u32);
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::EnumChildWindows(
            Some(hwnd),
            Some(child_pid_proc),
            LPARAM(&mut state as *mut (u32, u32) as isize),
        );
    }
    (state.1 != 0).then_some(state.1)
}

pub fn list_windows() -> Vec<WindowInfo> {
    let mut out: Vec<WindowInfo> = raw_top_level_windows()
        .into_iter()
        .filter(|h| is_usable_window(*h))
        .filter_map(describe)
        .collect();
    out.sort_by(|a, b| a.app.cmp(&b.app).then_with(|| a.title.cmp(&b.title)));
    out
}

/// Look up a window without re-applying the user-facing filter. Input and
/// capture still work for windows that are temporarily minimized.
pub fn window_by_id_live(id: i64) -> Option<WindowInfo> {
    let hwnd = hwnd(id);
    if hwnd.is_invalid() || unsafe { !IsWindow(Some(hwnd)).as_bool() } {
        return None;
    }
    describe(hwnd)
}

/// Virtual-screen rectangle (all monitors).
pub fn virtual_screen_rect() -> RECT {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    let (x, y, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    RECT {
        left: x,
        top: y,
        right: x + w.max(1),
        bottom: y + h.max(1),
    }
}

pub fn primary_monitor() -> isize {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTOPRIMARY};
    unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY).0 as isize }
}

/// Refuse to click when another application covers the point. Popups and menus
/// of the same process are accepted.
pub fn ensure_point_on(hwnd: HWND, x: i32, y: i32) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
    };
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    let (mut target, mut actual) = (0u32, 0u32);
    let root = unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut target));
        GetWindowThreadProcessId(hit, Some(&mut actual));
        GetAncestor(hit, GA_ROOT)
    };
    if !point_is_on_target(hwnd.0 as isize, root.0 as isize, target, actual) {
        return Err(format!(
            "({x}, {y}) is covered by another application; nothing was clicked"
        ));
    }
    Ok(())
}

fn point_is_on_target(hwnd: isize, root: isize, target_pid: u32, hit_pid: u32) -> bool {
    root == hwnd || (target_pid != 0 && target_pid == hit_pid)
}

/// True while a same-process popup or menu remains at the clicked point.
/// Moving the pointer away can dismiss hover-driven menus, so click callers
/// leave it in place until the menu closes.
pub fn same_process_popup_at(hwnd: HWND, x: i32, y: i32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
    };
    let hit = unsafe { WindowFromPoint(POINT { x, y }) };
    let root = unsafe { GetAncestor(hit, GA_ROOT) };
    let (mut target_pid, mut hit_pid) = (0u32, 0u32);
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut target_pid));
        GetWindowThreadProcessId(hit, Some(&mut hit_pid));
    }
    same_process_popup(hwnd.0 as isize, root.0 as isize, target_pid, hit_pid)
}

/// List the visible top-level windows owned by `hwnd`'s process. UI frameworks
/// often host menus and popups in separate top-level windows.
pub fn visible_process_windows(hwnd: HWND) -> Vec<isize> {
    let process_id = window_pid(hwnd);
    if process_id == 0 {
        return Vec::new();
    }
    raw_top_level_windows()
        .into_iter()
        .filter(|candidate| unsafe { IsWindowVisible(*candidate).as_bool() })
        .filter(|candidate| window_pid(*candidate) == process_id)
        .map(|candidate| candidate.0 as isize)
        .collect()
}

pub(crate) fn process_window_set_changed(before: &[isize], after: &[isize]) -> bool {
    after.iter().any(|window| !before.contains(window))
}

fn same_process_popup(hwnd: isize, root: isize, target_pid: u32, hit_pid: u32) -> bool {
    root != hwnd && target_pid != 0 && target_pid == hit_pid
}

#[cfg(test)]
mod point_guard_tests {
    use super::*;

    #[test]
    fn accepts_child_window_with_target_root_even_when_process_differs() {
        let target = 10;
        assert!(point_is_on_target(target, target, 100, 200));
    }

    #[test]
    fn accepts_popup_from_same_process() {
        assert!(point_is_on_target(10, 20, 100, 100));
    }

    #[test]
    fn blocks_another_process_covering_the_target() {
        assert!(!point_is_on_target(10, 20, 100, 200));
    }

    #[test]
    fn recognizes_same_process_popup_for_hover_preservation() {
        assert!(same_process_popup(10, 20, 100, 100));
        assert!(!same_process_popup(10, 10, 100, 100));
        assert!(!same_process_popup(10, 20, 100, 200));
    }

    #[test]
    fn detects_new_same_process_popup_windows() {
        assert!(process_window_set_changed(&[10], &[10, 11]));
        assert!(!process_window_set_changed(&[10, 11], &[10, 11]));
    }
}

/// Handle of the foreground window, used to detect dialogs opened by a click.
pub fn foreground_id() -> isize {
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow().0 as isize }
}

/// Raise and focus a window, attaching to the foreground thread when needed.
/// Confirm that it really became foreground. Keyboard input always goes to the
/// foreground window, so silently continuing after a failed activation would
/// type into whatever window happens to be in front. The caller gets an error
/// instead and no input is synthesized.
pub fn activate(hwnd: HWND) -> Result<(), String> {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        if foreground_is(hwnd) {
            let _ = BringWindowToTop(hwnd);
            return Ok(());
        }
        let own_tid = windows::Win32::System::Threading::GetCurrentThreadId();
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(900);
        loop {
            let fg = GetForegroundWindow();
            let fg_tid = GetWindowThreadProcessId(fg, None);
            let attached = fg_tid != 0
                && fg_tid != own_tid
                && AttachThreadInput(own_tid, fg_tid, true).as_bool();
            let _ = SetForegroundWindow(hwnd);
            let _ = BringWindowToTop(hwnd);
            let _ = SetActiveWindow(hwnd);
            let _ = SetFocus(Some(hwnd));
            if attached {
                let _ = AttachThreadInput(own_tid, fg_tid, false);
            }
            if foreground_is(hwnd) {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(60));
        }
        Err(format!(
            "window {} could not be activated; keyboard and pointer input was not sent (another window holds the foreground)",
            hwnd.0 as i64
        ))
    }
}

fn foreground_is(hwnd: HWND) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_invalid() {
            return false;
        }
        fg == hwnd || GetAncestor(fg, GA_ROOT) == hwnd
    }
}

/// Whether this window (or one of its popups) currently owns the foreground.
pub fn is_foreground(hwnd: HWND) -> bool {
    foreground_is(hwnd)
}

/// Resolve the top-level window that owns a screen point, ignoring windows
/// owned by `skip_pid`. The computer-use overlay is a topmost click-through
/// window, so it must not be mistaken for the surface that will receive input.
pub fn window_at_point_skipping(x: i32, y: i32, skip_pid: u32) -> Option<WindowInfo> {
    unsafe {
        let mut hwnd = WindowFromPoint(POINT { x, y });
        let mut guard = 0;
        while !hwnd.0.is_null() && guard < 64 {
            let root = GetAncestor(hwnd, GA_ROOT);
            let target = if root.0.is_null() { hwnd } else { root };
            if let Some(info) = describe(target) {
                if skip_pid == 0 || info.pid != skip_pid {
                    return Some(info);
                }
            }
            let Ok(next) = GetWindow(target, GW_HWNDNEXT) else {
                break;
            };
            hwnd = next;
            guard += 1;
        }
        None
    }
}

pub fn is_minimized(hwnd: HWND) -> bool {
    unsafe { IsIconic(hwnd).as_bool() }
}

/// Restore a minimized window without bringing it to the foreground.
pub fn restore(hwnd: HWND) {
    unsafe {
        let _ = ShowWindow(hwnd, SW_RESTORE);
    }
}

/// Read CF_UNICODETEXT from the clipboard.
pub fn clipboard_text() -> Option<String> {
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT.0 as u32).is_err() {
            return None;
        }
        OpenClipboard(None).ok()?;
        let handle = GetClipboardData(CF_UNICODETEXT.0 as u32).ok();
        let text = handle.and_then(|h| {
            let memory = HGLOBAL(h.0);
            let ptr = GlobalLock(memory);
            if ptr.is_null() {
                return None;
            }
            let mut len = 0usize;
            let data = ptr as *const u16;
            while *data.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(data, len);
            let out = String::from_utf16_lossy(slice);
            let _ = GlobalUnlock(memory);
            Some(out)
        });
        let _ = CloseClipboard();
        text
    }
}

/// Replace the clipboard with `text` (CF_UNICODETEXT).
pub fn set_clipboard_text(text: &str) -> Result<(), String> {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * 2;
    unsafe {
        OpenClipboard(None).map_err(|e| format!("open clipboard: {e}"))?;
        let _ = EmptyClipboard();
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes).map_err(|e| format!("global alloc: {e}"))?;
        let ptr = GlobalLock(handle);
        if ptr.is_null() {
            let _ = CloseClipboard();
            return Err("GlobalLock returned a null pointer".to_string());
        }
        std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, bytes);
        let _ = GlobalUnlock(handle);
        let result = SetClipboardData(CF_UNICODETEXT.0 as u32, Some(HANDLE(handle.0)));
        let _ = CloseClipboard();
        result.map_err(|e| format!("set clipboard data: {e}"))?;
    }
    Ok(())
}

pub fn shell_execute(target: &str) -> Result<(), String> {
    let verb = wide("open");
    let file = wide(target);
    let result = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize > 32 {
        Ok(())
    } else {
        Err(format!(
            "Windows failed to launch app (ShellExecuteW returned {})",
            result.0 as isize
        ))
    }
}

#[derive(Debug, Clone)]
pub struct ShellApp {
    pub id: String,
    pub name: String,
    pub target: PathBuf,
}

fn start_menu_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        roots.push(Path::new(&appdata).join("Microsoft\\Windows\\Start Menu\\Programs"));
    }
    if let Ok(programdata) = std::env::var("PROGRAMDATA") {
        roots.push(Path::new(&programdata).join("Microsoft\\Windows\\Start Menu\\Programs"));
    }
    roots
}

fn scan_lnk(dir: &Path, out: &mut Vec<ShellApp>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_lnk(&path, out, depth + 1);
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            let name = path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            out.push(ShellApp {
                id: format!("shell:{}", path.to_string_lossy()),
                name,
                target: path,
            });
        }
    }
}

pub fn shell_apps() -> &'static Vec<ShellApp> {
    static APPS: OnceLock<Vec<ShellApp>> = OnceLock::new();
    APPS.get_or_init(|| {
        let mut out = Vec::new();
        for root in start_menu_roots() {
            scan_lnk(&root, &mut out, 0);
        }
        out.sort_by_key(|app| app.name.to_ascii_lowercase());
        out.dedup_by(|a, b| a.name.eq_ignore_ascii_case(&b.name));
        out
    })
}

/// Window capture omits the invisible resize borders of GetWindowRect.
pub fn visible_bounds(hwnd: HWND, rect: RECT, width: i32, height: i32) -> RECT {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    let mut b = RECT::default();
    let found = unsafe {
        DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, (&mut b as *mut RECT).cast(), std::mem::size_of::<RECT>() as u32)
    };
    if found.is_ok() && b.right - b.left == width && b.bottom - b.top == height { b } else { rect }
}