//! Physical-Escape interrupt hook.
//!
//! The shipped helper installs a low-level keyboard hook that ignores injected
//! events and terminates with exit code 130 when the user presses Escape, which
//! the JavaScript transport maps to:
//!
//! > Computer Use was stopped by the user with the physical Escape key.

use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, SetWindowsHookExW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

static INSTALLED: AtomicBool = AtomicBool::new(false);
/// In MCP mode the process must stay alive so the client keeps its tool list;
/// Escape raises a one-shot interrupt instead of terminating the server.
static MCP_MODE: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let message = wparam.0 as u32;
        if message == WM_KEYDOWN || message == WM_SYSKEYDOWN {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let injected = info.flags.contains(LLKHF_INJECTED);
            if !injected && info.vkCode == VK_ESCAPE.0 as u32 {
                if MCP_MODE.load(Ordering::SeqCst) {
                    INTERRUPTED.store(true, Ordering::SeqCst);
                } else {
                    // Mirror the shipped helper: stop immediately with 130.
                    std::process::exit(130);
                }
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

/// Install the hook on a dedicated thread that pumps messages. Failures are
/// non-fatal: computer use still works, it just cannot be interrupted.
pub fn install(mcp_mode: bool) {
    MCP_MODE.store(mcp_mode, Ordering::SeqCst);
    if INSTALLED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(|| {
        unsafe {
            let _ = SetWindowsHookExW(WH_KEYBOARD_LL, Some(hook_proc), None, 0);
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).as_bool() {}
        }
    });
}

/// Consume a pending physical-Escape interrupt (MCP mode).
pub fn take_interrupt() -> bool {
    INTERRUPTED.swap(false, Ordering::SeqCst)
}

/// True while an interrupt is pending, for long-running loops.
pub fn requested() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}
