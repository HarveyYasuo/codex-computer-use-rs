//! Synthetic input: cursor movement, clicks, wheel, drag, key chords, text.
//!
//! Uses `SendInput` for every event, including absolute cursor moves. Moves go
//! through `SendInput` rather than `SetCursorPos` because only injected input
//! produces the `WM_MOUSEMOVE` stream applications need while a button is held
//! down; `SetCursorPos` repositions the pointer but the app only sees the
//! button-down and button-up positions, which turns any multi-point stroke into
//! a single straight line (or a dot when the path is closed).

use std::thread;
use std::time::Duration;

use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, MOUSEINPUT, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
    MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK,
    MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, VIRTUAL_KEY, MOUSE_EVENT_FLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};

/// Read the current pointer position so a click can restore it afterward.
pub fn cursor_position() -> Option<POINT> {
    let mut point = POINT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut point) }
        .ok()
        .map(|_| point)
}

/// Restore the pointer without injecting another click or drag event.
pub fn restore_cursor(point: POINT) -> bool {
    unsafe { windows::Win32::UI::WindowsAndMessaging::SetCursorPos(point.x, point.y) }.is_ok()
}

use crate::keys::{parse_chord, Chord};

const WHEEL_DELTA: i32 = 120;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

impl MouseButton {
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.unwrap_or("left").trim().to_ascii_lowercase().as_str() {
            "" | "left" | "l" => Ok(Self::Left),
            "right" | "r" => Ok(Self::Right),
            "middle" | "m" | "center" => Ok(Self::Middle),
            other => Err(format!("unsupported mouse button: {other}; expected left, right, or middle")),
        }
    }

    fn down_flag(self) -> MOUSE_EVENT_FLAGS {
        match self {
            Self::Left => MOUSEEVENTF_LEFTDOWN,
            Self::Right => MOUSEEVENTF_RIGHTDOWN,
            Self::Middle => MOUSEEVENTF_MIDDLEDOWN,
        }
    }

    fn up_flag(self) -> MOUSE_EVENT_FLAGS {
        match self {
            Self::Left => MOUSEEVENTF_LEFTUP,
            Self::Right => MOUSEEVENTF_RIGHTUP,
            Self::Middle => MOUSEEVENTF_MIDDLEUP,
        }
    }
}

fn mouse_input(flags: MOUSE_EVENT_FLAGS, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: data,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(vk: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn send(inputs: &[INPUT]) -> Result<(), String> {
    if inputs.is_empty() {
        return Ok(());
    }
    let sent = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        let error = unsafe { windows::Win32::Foundation::GetLastError() };
        return Err(format!(
            "SendInput sent {sent} of {} events; GetLastError={error:?}",
            inputs.len()
        ));
    }
    Ok(())
}

/// True when a virtual screen is available (sanity check before synthetic input).
pub fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

pub fn clamp_to_virtual_screen(x: i32, y: i32) -> POINT {
    let (ox, oy, w, h) = virtual_screen();
    POINT {
        x: x.clamp(ox, ox + w.saturating_sub(1).max(0)),
        y: y.clamp(oy, oy + h.saturating_sub(1).max(0)),
    }
}

/// Absolute pointer move encoded for the current virtual desktop.
fn mouse_move_input(x: i32, y: i32) -> INPUT {
    let (ox, oy, width, height) = virtual_screen();
    let span_x = (width - 1).max(1) as f64;
    let span_y = (height - 1).max(1) as f64;
    let nx = (((x - ox) as f64 / span_x) * 65535.0).round() as i32;
    let ny = (((y - oy) as f64 / span_y) * 65535.0).round() as i32;
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: nx,
                dy: ny,
                mouseData: 0,
                dwFlags: MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Move the pointer with injected input so the target window receives a real
/// `WM_MOUSEMOVE` stream (required by drawing apps while a button is held).
pub fn move_to(x: i32, y: i32) -> Result<(), String> {
    let point = clamp_to_virtual_screen(x, y);
    send(&[mouse_move_input(point.x, point.y)]).map_err(|e| {
        format!(
            "moving the cursor to ({}, {}) failed: {e}",
            point.x, point.y
        )
    })
}

pub fn click_at(x: i32, y: i32, button: MouseButton, count: u32) -> Result<(), String> {
    let count = count.clamp(1, 3);
    move_to(x, y)?;
    thread::sleep(Duration::from_millis(12));
    let down = mouse_input(button.down_flag(), 0);
    let up = mouse_input(button.up_flag(), 0);
    for i in 0..count {
        send(&[down, up])?;
        if i + 1 < count {
            thread::sleep(Duration::from_millis(60));
        }
    }
    crate::overlay::pulse();
    Ok(())
}

pub fn mouse_down(x: i32, y: i32, button: MouseButton) -> Result<(), String> {
    move_to(x, y)?;
    thread::sleep(Duration::from_millis(10));
    send(&[mouse_input(button.down_flag(), 0)])
}

pub fn mouse_up(button: MouseButton) -> Result<(), String> {
    send(&[mouse_input(button.up_flag(), 0)])
}

/// Scroll by a pixel delta at a point. Positive deltas scroll down/right, as
/// the `window2` API specifies; `SendInput` uses the opposite wheel sign.
pub fn scroll_at(x: i32, y: i32, delta_x: f64, delta_y: f64) -> Result<(), String> {
    // Roughly one wheel notch per 100 px of window-relative movement.
    let vertical = notches(delta_y, 100.0);
    let horizontal = notches(delta_x, 100.0);
    scroll_notches(x, y, horizontal, vertical)
}

/// Scroll by wheel units at a point (`120` is one notch), as `desktop_scroll`
/// specifies.
pub fn scroll_wheel_at(x: i32, y: i32, units_x: f64, units_y: f64) -> Result<(), String> {
    let vertical = notches(units_y, WHEEL_DELTA as f64);
    let horizontal = notches(units_x, WHEEL_DELTA as f64);
    scroll_notches(x, y, horizontal, vertical)
}

fn notches(delta: f64, units_per_notch: f64) -> i32 {
    if !delta.is_finite() || delta == 0.0 {
        return 0;
    }
    let count = (delta / units_per_notch).round() as i32;
    if count == 0 {
        delta.signum() as i32
    } else {
        count
    }
}

fn scroll_notches(x: i32, y: i32, horizontal: i32, vertical: i32) -> Result<(), String> {
    move_to(x, y)?;
    thread::sleep(Duration::from_millis(10));
    let mut batch: Vec<INPUT> = Vec::new();
    for _ in 0..vertical.unsigned_abs() {
        // Positive notches mean "scroll down", i.e. negative wheel data.
        let data = if vertical > 0 {
            (-WHEEL_DELTA) as u32
        } else {
            WHEEL_DELTA as u32
        };
        batch.push(mouse_input(MOUSEEVENTF_WHEEL, data));
    }
    for _ in 0..horizontal.unsigned_abs() {
        let data = if horizontal > 0 {
            (-WHEEL_DELTA) as u32
        } else {
            WHEEL_DELTA as u32
        };
        batch.push(mouse_input(MOUSEEVENTF_HWHEEL, data));
    }
    for chunk in batch.chunks(6) {
        send(chunk)?;
        thread::sleep(Duration::from_millis(30));
    }
    Ok(())
}

pub fn drag(from: (i32, i32), to: (i32, i32), duration_ms: u64) -> Result<(), String> {
    move_to(from.0, from.1)?;
    thread::sleep(Duration::from_millis(20));
    send(&[mouse_input(MOUSEEVENTF_LEFTDOWN, 0)])?;
    let steps = 18u64;
    for step in 1..=steps {
        let t = step as f64 / steps as f64;
        let x = from.0 + ((to.0 - from.0) as f64 * t).round() as i32;
        let y = from.1 + ((to.1 - from.1) as f64 * t).round() as i32;
        move_to(x, y)?;
        thread::sleep(Duration::from_millis((duration_ms / steps).max(4)));
    }
    thread::sleep(Duration::from_millis(30));
    send(&[mouse_input(MOUSEEVENTF_LEFTUP, 0)])
}

/// Draw one continuous stroke through every point: mouse down, interpolated
/// moves, mouse up. Replaces chaining dozens of `drag` calls.
pub fn drag_path(points: &[(i32, i32)], duration_ms: u64) -> Result<(usize, u64), String> {
    let samples = plan_stroke(points, duration_ms)?;
    let duration_ms = duration_ms.clamp(80, 5_000);
    let moves = samples.len().saturating_sub(1);
    let per_step = (duration_ms as f64 / moves.max(1) as f64).clamp(0.5, 20.0);

    move_to(samples[0].0, samples[0].1)?;
    thread::sleep(Duration::from_millis(15));
    send(&[mouse_input(MOUSEEVENTF_LEFTDOWN, 0)])?;
    thread::sleep(Duration::from_millis(12));

    let started = std::time::Instant::now();
    for (x, y) in &samples[1..] {
        move_to(*x, *y)?;
        thread::sleep(Duration::from_secs_f64(per_step / 1000.0));
    }

    thread::sleep(Duration::from_millis(25));
    send(&[mouse_input(MOUSEEVENTF_LEFTUP, 0)])?;
    Ok((moves, started.elapsed().as_millis() as u64))
}

/// Interpolate a path every ~5 px, keeping the number of moves bounded by the
/// requested duration so a huge point list cannot turn into a multi-minute
/// stroke. Pure (no input) so the geometry is testable.
pub(crate) fn plan_stroke(
    points: &[(i32, i32)],
    duration_ms: u64,
) -> Result<Vec<(i32, i32)>, String> {
    if points.len() < 2 {
        return Err("a path needs at least two points".to_string());
    }
    let duration_ms = duration_ms.clamp(80, 5_000);

    // One entry per segment: x0, y0, dx, dy, steps.
    let mut plan: Vec<(i32, i32, i32, i32, u32)> = Vec::with_capacity(points.len() - 1);
    let mut total_steps = 0u32;
    for pair in points.windows(2) {
        let (x0, y0) = pair[0];
        let (x1, y1) = pair[1];
        let distance = (((x1 - x0) as f64).powi(2) + ((y1 - y0) as f64).powi(2)).sqrt();
        let steps = ((distance / 5.0).ceil() as u32).clamp(1, 60);
        plan.push((x0, y0, x1 - x0, y1 - y0, steps));
        total_steps += steps;
    }

    // The stroke cannot be denser than one move per millisecond of budget.
    let max_steps = duration_ms as u32;
    if total_steps > max_steps {
        let factor = max_steps as f64 / total_steps as f64;
        for segment in &mut plan {
            segment.4 = ((segment.4 as f64 * factor).round() as u32).max(1);
        }
    }

    let mut samples = Vec::with_capacity(total_steps as usize + 1);
    samples.push(points[0]);
    for (x0, y0, dx, dy, steps) in plan {
        for step in 1..=steps {
            let t = step as f64 / steps as f64;
            samples.push((
                x0 + (dx as f64 * t).round() as i32,
                y0 + (dy as f64 * t).round() as i32,
            ));
        }
    }
    Ok(samples)
}

#[cfg(test)]
mod stroke_tests {
    use super::plan_stroke;

    #[test]
    fn interpolation_starts_and_ends_on_the_requested_points() {
        let points = [(100, 100), (300, 100), (300, 400)];
        let samples = plan_stroke(&points, 400).unwrap();
        assert_eq!(samples.first().copied(), Some((100, 100)));
        assert_eq!(samples.last().copied(), Some((300, 400)));
        assert!(samples.contains(&(300, 100)) || samples.iter().any(|p| p.0 == 300));
    }

    #[test]
    fn a_single_segment_is_sampled_densely_enough() {
        let samples = plan_stroke(&[(0, 0), (100, 0)], 400).unwrap();
        assert!(samples.len() >= 20, "{} samples", samples.len());
        assert!(samples.iter().all(|(_, y)| *y == 0));
        assert_eq!(samples.last().copied(), Some((100, 0)));
    }

    #[test]
    fn huge_paths_stay_within_the_time_budget() {
        let mut points = Vec::new();
        for i in 0..2_000 {
            points.push((i as i32, if i % 2 == 0 { 0 } else { 40 }));
        }
        let samples = plan_stroke(&points, 500).unwrap();
        assert!(
            samples.len() <= 500 + points.len(),
            "{} samples for a 500 ms budget",
            samples.len()
        );
        assert_eq!(samples.last().copied(), Some((1999, 40)));
    }

    #[test]
    fn a_path_needs_two_points() {
        assert!(plan_stroke(&[(1, 1)], 100).is_err());
    }
}

pub fn send_chord(chord: &Chord) -> Result<(), String> {
    let mut down: Vec<INPUT> = Vec::with_capacity(chord.keys.len());
    for vk in &chord.keys {
        down.push(key_input(*vk, KEYBD_EVENT_FLAGS(0)));
    }
    send(&down)?;
    thread::sleep(Duration::from_millis(18));
    let mut up: Vec<INPUT> = Vec::with_capacity(chord.keys.len());
    for vk in chord.keys.iter().rev() {
        up.push(key_input(*vk, KEYEVENTF_KEYUP));
    }
    send(&up)
}

pub fn press_keys(input: &str) -> Result<(), String> {
    let chord = parse_chord(input)?;
    send_chord(&chord)
}

pub fn type_unicode(text: &str) -> Result<(), String> {
    for unit in text.encode_utf16() {
        let inputs = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ];
        send(&inputs)?;
    }
    Ok(())
}

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

/// Paste `text` through the clipboard after verifying the round-trip, falling
/// back to synthetic Unicode typing when the clipboard is unusable.
pub fn paste_text(text: &str) -> Result<(), String> {
    let pasted = (|| -> Result<(), String> {
        crate::sys::set_clipboard_text(text)?;
        let readback = crate::sys::clipboard_text()
            .ok_or_else(|| "clipboard did not contain text after writing it".to_string())?;
        if normalize(&readback) != normalize(text) {
            return Err("verify clipboard text before paste failed".to_string());
        }
        press_keys("Control+V")?;
        Ok(())
    })();
    match pasted {
        Ok(()) => Ok(()),
        Err(error) => {
            // Clipboard can be locked by another process; typing still works.
            type_unicode(text).map_err(|typing| format!("{error}; synthetic typing failed: {typing}"))
        }
    }
}

// Keep the unused import intentional: X-buttons are part of the SendInput surface.
#[allow(dead_code)]
fn _x_button_flags() -> (MOUSE_EVENT_FLAGS, MOUSE_EVENT_FLAGS) {
    (MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP)
}
