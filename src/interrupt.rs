//! Physical-Escape interrupt hook.
//!
//! The shipped helper installs a low-level keyboard hook that ignores injected
//! events and terminates with exit code 130 when the user presses Escape, which
//! the JavaScript transport maps to:
//!
//! > Computer Use was stopped by the user with the physical Escape key.
//!
//! In MCP mode the process must survive so the client keeps its tool list. There
//! Escape cancels the request that is currently running; pressing it while idle
//! only dismisses the status overlay. The interrupt is bound to the session that
//! was active and expires quickly, so a stray Escape can never poison a later,
//! unrelated task.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, SetWindowsHookExW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
};

pub const STOP_MESSAGE: &str = "Computer Use was stopped by the user with the physical Escape key. Stop your work, do not call further Computer Use tools in this turn, and send a final message noting that the user stopped Computer Use.";

/// How long an Escape press stays valid before it is discarded as stale.
const INTERRUPT_WINDOW_MS: u64 = 20_000;

#[cfg(test)]
static WINDOW_OVERRIDE: AtomicU64 = AtomicU64::new(u64::MAX);

fn window_ms() -> u64 {
    #[cfg(test)]
    {
        let value = WINDOW_OVERRIDE.load(Ordering::SeqCst);
        if value != u64::MAX {
            return value;
        }
    }
    INTERRUPT_WINDOW_MS
}

static INSTALLED: AtomicBool = AtomicBool::new(false);
/// In MCP mode the process must stay alive so the client keeps its tool list;
/// Escape raises a one-shot interrupt instead of terminating the server.
static MCP_MODE: AtomicBool = AtomicBool::new(false);
static IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static INTERRUPT_ACTIVE: AtomicBool = AtomicBool::new(false);
static INTERRUPT_AT_MS: AtomicU64 = AtomicU64::new(0);
static EPOCH: OnceLock<Instant> = OnceLock::new();
static INTERRUPT_SESSION: Mutex<Option<String>> = Mutex::new(None);
static ACTIVE_SESSION: Mutex<Option<String>> = Mutex::new(None);

fn now_ms() -> u64 {
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

unsafe extern "system" fn hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let message = wparam.0 as u32;
        if message == WM_KEYDOWN || message == WM_SYSKEYDOWN {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let injected = info.flags.contains(LLKHF_INJECTED);
            if !injected && info.vkCode == VK_ESCAPE.0 as u32 {
                if MCP_MODE.load(Ordering::SeqCst) {
                    if IN_FLIGHT.load(Ordering::SeqCst) != 0 {
                        *INTERRUPT_SESSION.lock().unwrap() = ACTIVE_SESSION.lock().unwrap().clone();
                        INTERRUPT_AT_MS.store(now_ms(), Ordering::SeqCst);
                        INTERRUPT_ACTIVE.store(true, Ordering::SeqCst);
                    } else {
                        // Nothing is running: treat Escape as "hide the pill".
                        crate::overlay::dismiss();
                    }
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

/// Record which client session is currently driving the desktop, so an Escape
/// only cancels that session.
pub fn set_active_session(session: Option<&str>) {
    *ACTIVE_SESSION.lock().unwrap() = session.map(str::to_owned);
}

pub fn begin_request() {
    IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
}

pub fn end_request() {
    let _ = IN_FLIGHT.try_update(Ordering::SeqCst, Ordering::SeqCst, |active| {
        Some(active.saturating_sub(1))
    });
}

/// Keep physical Escape armed for this scope, including every early return.
pub struct RequestGuard;

impl RequestGuard {
    pub fn begin() -> Self {
        begin_request();
        Self
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        end_request();
    }
}

/// Return the standard cancellation response while an Escape is pending.
pub fn stop_message_if_requested() -> Option<&'static str> {
    requested().then_some(STOP_MESSAGE)
}

/// A spoken "stop": same effect as Escape, also while the model is thinking.
pub fn request_stop() {
    *INTERRUPT_SESSION.lock().unwrap() = ACTIVE_SESSION.lock().unwrap().clone();
    INTERRUPT_AT_MS.store(now_ms(), Ordering::SeqCst);
    INTERRUPT_ACTIVE.store(true, Ordering::SeqCst);
}

/// Consume a pending, recent Escape that belongs to the active session.
pub fn take_interrupt() -> bool {
    if !INTERRUPT_ACTIVE.swap(false, Ordering::SeqCst) {
        return false;
    }
    let at = INTERRUPT_AT_MS.swap(0, Ordering::SeqCst);
    let target = INTERRUPT_SESSION.lock().unwrap().take();
    let current = ACTIVE_SESSION.lock().unwrap().clone();
    let recent = now_ms().saturating_sub(at) < window_ms();
    let same_session = match (&target, &current) {
        (None, _) => true,
        (Some(target), Some(current)) => target == current,
        (Some(_), None) => false,
    };
    recent && same_session
}

/// True while a relevant interrupt is pending, for long-running loops.
pub fn requested() -> bool {
    if !INTERRUPT_ACTIVE.load(Ordering::SeqCst) {
        return false;
    }
    let at = INTERRUPT_AT_MS.load(Ordering::SeqCst);
    if now_ms().saturating_sub(at) >= window_ms() {
        return false;
    }
    let target = INTERRUPT_SESSION.lock().unwrap().clone();
    let current = ACTIVE_SESSION.lock().unwrap().clone();
    match (&target, &current) {
        (None, _) => true,
        (Some(target), Some(current)) => target == current,
        (Some(_), None) => false,
    }
}

#[cfg(test)]
pub fn simulate_interrupt(session: Option<&str>) {
    *INTERRUPT_SESSION.lock().unwrap() = session.map(str::to_owned);
    INTERRUPT_AT_MS.store(now_ms(), Ordering::SeqCst);
    INTERRUPT_ACTIVE.store(true, Ordering::SeqCst);
}

#[cfg(test)]
pub(crate) static TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupts_are_scoped_to_a_session_and_expire() {
        let _lock = TEST_LOCK.lock().unwrap();
        set_active_session(Some("ses_a"));
        simulate_interrupt(Some("ses_a"));
        assert!(requested());
        assert!(take_interrupt());
        assert!(!take_interrupt());

        set_active_session(Some("ses_b"));
        simulate_interrupt(Some("ses_a"));
        assert!(!take_interrupt(), "another session must not inherit it");

        set_active_session(Some("ses_c"));
        simulate_interrupt(None);
        assert!(take_interrupt(), "unscoped interrupts still apply");

        set_active_session(Some("ses_d"));
        simulate_interrupt(Some("ses_d"));
        WINDOW_OVERRIDE.store(0, Ordering::SeqCst);
        assert!(!requested());
        assert!(!take_interrupt(), "stale interrupts are discarded");
        WINDOW_OVERRIDE.store(u64::MAX, Ordering::SeqCst);
    }

    #[test]
    fn nested_request_guards_keep_escape_armed_until_outer_exit() {
        let _lock = TEST_LOCK.lock().unwrap();
        set_active_session(None);
        assert_eq!(IN_FLIGHT.load(Ordering::SeqCst), 0);

        let outer = RequestGuard::begin();
        let inner = RequestGuard::begin();
        simulate_interrupt(None);
        assert_eq!(stop_message_if_requested(), Some(STOP_MESSAGE));

        drop(inner);
        assert_eq!(IN_FLIGHT.load(Ordering::SeqCst), 1);
        assert_eq!(stop_message_if_requested(), Some(STOP_MESSAGE));

        drop(outer);
        assert_eq!(IN_FLIGHT.load(Ordering::SeqCst), 0);
        assert!(take_interrupt(), "the dispatch boundary consumes Escape");
    }
}



