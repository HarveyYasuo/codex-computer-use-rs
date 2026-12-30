//! `codex-computer-use-rs` — a Rust reimplementation of the Codex Windows
//! computer-use helper protocol.
//!
//! The helper speaks newline-delimited JSON on stdio and implements both the
//! window-targeted (`list_windows`, `get_window_state`, …) and the full-desktop
//! (`desktop_*`) method families used by `@oai/cua`.

mod audio;
mod autodraw;
mod capture;
mod input;
mod interrupt;
pub(crate) mod keys;
mod mcp;
mod overlay;
mod protocol;
mod sys;
mod uia;
mod voice;

use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use windows::Win32::Foundation::RECT;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use protocol::*;

#[derive(Debug, Clone)]
struct Shot {
    id: String,
    origin_x: i32,
    origin_y: i32,
    width: i32,
    height: i32,
    /// Source pixels per image pixel (1.0 when the capture is not downscaled).
    scale: f64,
    /// Window frame geometry when the capture was taken, so a moved window can
    /// still be addressed and a resized one is rejected instead of misplaced.
    frame_left: i32,
    frame_top: i32,
    frame_width: i32,
    frame_height: i32,
}

#[derive(Debug, Clone, Copy)]
struct DesktopShot {
    origin_x: i32,
    origin_y: i32,
    width: i32,
    height: i32,
    source_width: i32,
    source_height: i32,
    scale: f64,
}

fn desktop_point(shot: DesktopShot, x: f64, y: f64, screen: RECT) -> Result<(i32, i32), String> {
    if !x.is_finite()
        || !y.is_finite()
        || x < 0.0
        || y < 0.0
        || x >= shot.width as f64
        || y >= shot.height as f64
    {
        return Err(format!(
            "desktop point ({x}, {y}) is outside the latest screenshot ({}x{})",
            shot.width, shot.height
        ));
    }
    if screen.left != shot.origin_x
        || screen.top != shot.origin_y
        || screen.right - screen.left != shot.source_width
        || screen.bottom - screen.top != shot.source_height
    {
        return Err(
            "the virtual screen changed since desktop_screenshot; capture it again".to_string(),
        );
    }
    Ok((
        shot.origin_x + round(x * shot.scale),
        shot.origin_y + round(y * shot.scale),
    ))
}

pub(crate) struct App {
    uia: Option<uia::Uia>,
    recorder: Option<audio::Recorder>,
    shots: std::collections::HashMap<i64, Shot>,
    drag: Option<(String, input::MouseButton)>,
    desktop_origin: (i32, i32),
    desktop_scale: f64,
    desktop_shot: Option<DesktopShot>,
    visual: std::collections::HashMap<i64, (i32, i32, Vec<u8>)>,
    stats_calls: u64,
    stats_by_method: std::collections::BTreeMap<String, u64>,
    stats_capture_ms: u64,
    stats_tree_ms: u64,
    stats_last: Option<Value>,
    last_capture_ms: u64,
    last_tree_ms: u64,
    last_response_bytes: usize,
    should_exit: bool,
    recent_clicks: Vec<String>,
}

impl App {
    pub(crate) fn new() -> Self {
        Self {
            uia: None,
            recent_clicks: Vec::new(),
            recorder: None,
            shots: std::collections::HashMap::new(),
            drag: None,
            desktop_origin: (0, 0),
            desktop_scale: 1.0,
            desktop_shot: None,
            visual: std::collections::HashMap::new(),
            stats_calls: 0,
            stats_by_method: std::collections::BTreeMap::new(),
            stats_capture_ms: 0,
            stats_tree_ms: 0,
            stats_last: None,
            last_capture_ms: 0,
            last_tree_ms: 0,
            last_response_bytes: 0,
            should_exit: false,
        }
    }

    pub(crate) fn clear_recent_clicks(&mut self) {
        self.recent_clicks.clear();
    }
}

fn main() {
    let args = parse_args();
    if args.version {
        println!("codex-computer-use-rs {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.help {
        print_usage();
        return;
    }
    if std::env::args().any(|arg| arg == "--listen") {
        if let Err(error) = voice::listen() {
            eprintln!("voice listener failed: {error}");
            std::process::exit(1);
        }
        return;
    }
    sys::init_dpi();

    if args.system_cursor_manager {
        // The upstream helper spawns itself in this mode to hide the system
        // cursor while a synthetic trajectory plays. Our helper does not hide
        // the cursor, so this mode simply exits.
        return;
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }

    if let Some(parent) = args.parent_pid {
        watch_parent(parent);
    }
    // Scripted runs can opt out of the global Escape hook entirely.
    if std::env::var_os("CUA_NO_INTERRUPT").is_none() {
        interrupt::install(args.mcp);
    }
    overlay::start();

    if args.mcp {
        if std::env::args().any(|arg| arg == "--voice") {
            voice::start();
        }
        if let Err(error) = mcp::serve() {
            eprintln!("computer-use MCP server failed: {error}");
            std::process::exit(1);
        }
        return;
    }

    let mut app = App::new();

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = std::io::BufWriter::new(stdout.lock());

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                let _ = writeln!(std::io::stderr(), "stdin read failed: {error}");
                break;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_str(trimmed) {
            Ok(request) => request,
            Err(error) => {
                let response = json!({
                    "id": 0,
                    "ok": false,
                    "error": format!("invalid computer-use request JSON: {error}"),
                });
                let _ = writeln!(writer, "{response}");
                let _ = writer.flush();
                continue;
            }
        };
        let id = request.id.unwrap_or(0);
        let budget_ms = request_budget(&request.meta);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dispatch(
                &mut app,
                &request.method,
                &request.params,
                &request.meta,
                budget_ms,
            )
        }));
        let response = match outcome {
            Ok(Ok(result)) => Response::ok(id, result),
            Ok(Err(DispatchError::Message(error))) => Response::err(id, error),
            Ok(Err(DispatchError::Approval(approval))) => Response {
                id,
                ok: false,
                result: None,
                error: Some("computer use requires approval".to_string()),
                approval_request: Some(approval),
            },
            Err(_) => Response::err(
                id,
                "computer-use helper panicked while handling the request",
            ),
        };
        match serde_json::to_string(&response) {
            Ok(encoded) => {
                app.note_response_bytes(encoded.len());
                let _ = writeln!(writer, "{encoded}");
                let _ = writer.flush();
            }
            Err(error) => {
                let fallback = json!({
                    "id": id,
                    "ok": false,
                    "error": format!("failed to encode computer-use response: {error}"),
                });
                let _ = writeln!(writer, "{fallback}");
                let _ = writer.flush();
            }
        }
        if app.should_exit {
            break;
        }
    }
}

fn print_usage() {
    println!(
        "codex-computer-use-rs {}\n\
         \n\
         Rust reimplementation of the Codex Windows computer-use helper.\n\
         \n\
         The helper reads newline-delimited JSON requests from stdin and writes\n\
         newline-delimited JSON responses to stdout. It is normally spawned by\n\
         @oai/cua, not run by hand.\n\
         \n\
         Options:\n\
           --parent-pid <pid>       exit when the parent process exits\n\
           --previous-notify <cmd>  accepted for wire compatibility\n\
           --system-cursor-manager  accepted for wire compatibility\n\
           --mcp                    run as a Model Context Protocol stdio server\n\
           -h, --help               print this help\n\
           -V, --version            print the version\n\
         \n\
         Environment:\n\
           SKY_ENABLE_AUDIO=1       expose start_audio_recording/stop_audio_recording\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn watch_parent(pid: u32) {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, INFINITE, PROCESS_ACCESS_RIGHTS,
    };
    const SYNCHRONIZE: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(0x0010_0000);
    std::thread::spawn(move || unsafe {
        if let Ok(handle) = OpenProcess(SYNCHRONIZE, false, pid) {
            WaitForSingleObject(handle, INFINITE);
            let _ = CloseHandle(HANDLE(handle.0));
            std::process::exit(0);
        }
    });
}

fn request_budget(meta: &Option<Value>) -> Option<u64> {
    meta.as_ref()?.get("x-oai-cua-request-budget-ms")?.as_u64()
}

/// A dispatch failure: either a plain error or an approval prompt the client
/// must resolve before the request can proceed.
pub(crate) enum DispatchError {
    Message(String),
    Approval(Value),
}

impl From<String> for DispatchError {
    fn from(value: String) -> Self {
        DispatchError::Message(value)
    }
}

fn approved_apps(meta: &Option<Value>) -> Option<String> {
    meta.as_ref()?
        .get("x-oai-cua-approved-app")?
        .as_str()
        .map(str::to_owned)
}

pub(crate) fn dispatch(
    app: &mut App,
    method: &str,
    params: &Value,
    meta: &Option<Value>,
    budget_ms: Option<u64>,
) -> Result<Value, DispatchError> {
    if crate::interrupt::take_interrupt() {
        return Err(DispatchError::Message(
            crate::interrupt::STOP_MESSAGE.to_string(),
        ));
    }
    crate::overlay::touch();
    let _request = crate::interrupt::RequestGuard::begin();
    if matches!(
        method,
        "drag" | "drag_path" | "type_text" | "press_key" | "desktop_mouse_down"
    ) {
        app.recent_clicks.clear();
    }
    let started = Instant::now();
    let result = dispatch_inner(app, method, params, meta, budget_ms);
    let total_ms = started.elapsed().as_millis() as u64;
    crate::overlay::touch();

    app.stats_calls += 1;
    *app.stats_by_method.entry(method.to_string()).or_insert(0) += 1;
    app.stats_capture_ms += app.last_capture_ms;
    app.stats_tree_ms += app.last_tree_ms;
    app.stats_last = Some(json!({
        "method": method,
        "totalMs": total_ms,
        "captureMs": app.last_capture_ms,
        "treeMs": app.last_tree_ms,
        "responseBytes": app.last_response_bytes,
    }));
    app.last_capture_ms = 0;
    app.last_tree_ms = 0;

    finish_dispatch_result(result)
}

fn finish_dispatch_result(result: Result<Value, DispatchError>) -> Result<Value, DispatchError> {
    let returned_stop_message = matches!(
        &result,
        Err(DispatchError::Message(message)) if message == crate::interrupt::STOP_MESSAGE
    );
    let interrupt_pending = crate::interrupt::take_interrupt();
    if returned_stop_message || interrupt_pending {
        // A lower layer may already have consumed Escape before returning the
        // stop message. Check once more so no pending signal leaks to the next
        // dispatch request.
        if returned_stop_message && !interrupt_pending {
            let _ = crate::interrupt::take_interrupt();
        }
        return Err(DispatchError::Message(
            crate::interrupt::STOP_MESSAGE.to_string(),
        ));
    }
    result
}

fn dispatch_inner(
    app: &mut App,
    method: &str,
    params: &Value,
    meta: &Option<Value>,
    budget_ms: Option<u64>,
) -> Result<Value, DispatchError> {
    match method {
        "list_windows" => Ok(json!(sys::list_windows()
            .iter()
            .map(|window| window.to_protocol())
            .collect::<Vec<_>>())),
        "list_apps" => Ok(app.list_apps()),
        "get_window" => {
            let window = window_from_params(params)?;
            Ok(json!(window.to_protocol()))
        }
        "get_window_state" => app
            .get_window_state(params, budget_ms)
            .map_err(DispatchError::from),
        "find_elements" => app
            .find_elements(params, budget_ms)
            .map_err(DispatchError::from),
        "wait_for" => app.wait_for(params).map_err(DispatchError::from),
        "activate_window" => {
            let window = window_from_params(params)?;
            sys::activate(window.hwnd)?;
            Ok(Value::Null)
        }
        "click" => app.click(params).map_err(DispatchError::from),
        "click_element" => app.click_element(params).map_err(DispatchError::from),
        "scroll" => app.scroll(params),
        "scroll_element" => app.scroll_element(params),
        "drag" => app.drag(params),
        "drag_path" => app.drag_path(params),
        "type_text" => {
            let window = window_from_params(params)?;
            let text = req_str(params, "text")?;
            sys::activate(window.hwnd)?;
            unit(input::paste_text(&text))
        }
        "press_key" => {
            let window = window_from_params(params)?;
            let key = req_str(params, "key")?;
            sys::activate(window.hwnd)?;
            unit(input::press_keys(&key))
        }
        "perform_secondary_action" => {
            let window = window_from_params(params)?;
            let element_index = req_i64(params, "element_index")? as usize;
            let action = req_str(params, "action")?;
            unit(
                app.uia()?
                    .secondary_action(window.id, element_index, &action),
            )
        }
        "set_value" => {
            let window = window_from_params(params)?;
            let element_index = req_i64(params, "element_index")? as usize;
            let value = req_str(params, "value")?;
            unit(app.uia()?.set_value(window.id, element_index, &value))
        }
        "launch_app" => app.launch_app(params, meta),
        "start_audio_recording" => {
            if !audio::enabled() {
                return Err("computer audio is not enabled; set SKY_ENABLE_AUDIO=1"
                    .to_string()
                    .into());
            }
            if approved_apps(meta).as_deref() != Some("computer-audio") {
                return Err(DispatchError::Approval(json!({
                    "app": "computer-audio",
                    "displayName": "computer audio",
                    "riskLevel": "low",
                    "allowPersistentApproval": false,
                })));
            }
            let max_ms = arg_i64(params, "max_duration_ms").unwrap_or(30_000).max(0) as u32;
            if app.recorder.is_some() {
                if let Some(previous) = app.recorder.take() {
                    let _ = previous.stop();
                }
            }
            app.recorder = Some(audio::Recorder::start(max_ms)?);
            Ok(Value::Null)
        }
        "stop_audio_recording" => {
            let Some(recorder) = app.recorder.take() else {
                return Err("computer audio is not being recorded".to_string().into());
            };
            let path = recorder.stop()?;
            Ok(json!({ "filepath": path.to_string_lossy() }))
        }
        "diagnostic_state" => Ok(json!({
            "helper": "codex-computer-use-rs",
            "version": env!("CARGO_PKG_VERSION"),
            "pid": std::process::id(),
            "windows": sys::list_windows().len(),
            "uia": app.uia.is_some(),
            "recording": app.recorder.is_some(),
            "drag": app.drag.as_ref().map(|(id, _)| id.clone()),
            "stats": {
                "calls": app.stats_calls,
                "byMethod": app.stats_by_method,
                "captureMsTotal": app.stats_capture_ms,
                "treeMsTotal": app.stats_tree_ms,
                "last": app.stats_last,
            },
        })),
        "end_turn" => {
            app.release_input();
            if let Some(recorder) = app.recorder.take() {
                let _ = recorder.stop();
            }
            app.shots.clear();
            app.visual.clear();
            Ok(Value::Null)
        }
        "close" => {
            app.release_input();
            if let Some(recorder) = app.recorder.take() {
                let _ = recorder.stop();
            }
            app.should_exit = true;
            Ok(Value::Null)
        }

        // ---- full desktop API -------------------------------------------------
        "desktop_get_screenshot" => {
            let max_dimension = arg_i64(params, "max_dimension").unwrap_or(0).max(0) as u32;
            let capture = capture::capture_desktop(max_dimension)?;
            let rect = sys::virtual_screen_rect();
            app.desktop_origin = (rect.left, rect.top);
            app.desktop_scale = capture.scale();
            app.desktop_shot = Some(DesktopShot {
                origin_x: rect.left,
                origin_y: rect.top,
                width: capture.width,
                height: capture.height,
                source_width: capture.source_width,
                source_height: capture.source_height,
                scale: capture.scale(),
            });
            Ok(json!({ "url": capture.data_url() }))
        }
        "desktop_click" => {
            let x = req_f64(params, "x")?;
            let y = req_f64(params, "y")?;
            let button = input::MouseButton::parse(arg_str(params, "mouse_button").as_deref())?;
            let count = arg_i64(params, "click_count").unwrap_or(1).clamp(1, 3) as u32;
            let shot = app.desktop_shot.ok_or_else(|| {
                "take desktop_screenshot before desktop_click so coordinates can be checked"
                    .to_string()
            })?;
            let (screen_x, screen_y) = desktop_point(shot, x, y, sys::virtual_screen_rect())?;
            input::click_at(screen_x, screen_y, button, count)?;
            app.clear_recent_clicks();
            Ok(json!({ "method": "desktop_mouse", "screen_x": screen_x, "screen_y": screen_y }))
        }
        "desktop_scroll" => {
            let x = req_f64(params, "x")?;
            let y = req_f64(params, "y")?;
            let dx = arg_f64(params, "delta_x").unwrap_or(0.0);
            let dy = arg_f64(params, "delta_y").unwrap_or(0.0);
            unit(input::scroll_wheel_at(
                app.desktop_origin.0 + round(x * app.desktop_scale),
                app.desktop_origin.1 + round(y * app.desktop_scale),
                dx,
                dy,
            ))
        }
        "desktop_move" => {
            let x = req_f64(params, "x")?;
            let y = req_f64(params, "y")?;
            unit(input::move_to(
                app.desktop_origin.0 + round(x * app.desktop_scale),
                app.desktop_origin.1 + round(y * app.desktop_scale),
            ))
        }
        "desktop_mouse_down" => {
            let x = req_f64(params, "x")?;
            let y = req_f64(params, "y")?;
            let drag_id = req_str(params, "drag_id")?;
            app.drag = Some((drag_id, input::MouseButton::Left));
            unit(input::mouse_down(
                app.desktop_origin.0 + round(x * app.desktop_scale),
                app.desktop_origin.1 + round(y * app.desktop_scale),
                input::MouseButton::Left,
            ))
        }
        "desktop_mouse_up" => {
            let _ = arg_str(params, "drag_id");
            app.drag = None;
            unit(input::mouse_up(input::MouseButton::Left))
        }
        "desktop_type_text" => {
            let text = req_str(params, "text")?;
            unit(input::paste_text(&text))
        }
        "desktop_press_key" => {
            let key = req_str(params, "key")?;
            unit(input::press_keys(&key))
        }
        "desktop_paste" => {
            let text = req_str(params, "text")?;
            unit(input::paste_text(&text))
        }
        "desktop_cancel" => {
            app.release_input();
            Ok(Value::Null)
        }
        "desktop_cleanup_mouse_up" => {
            app.release_input();
            Ok(Value::Null)
        }
        "desktop_close" => {
            app.release_input();
            if let Some(recorder) = app.recorder.take() {
                let _ = recorder.stop();
            }
            Ok(Value::Null)
        }

        other => Err(format!("unknown computer-use method: {other}").into()),
    }
}

fn round(value: f64) -> i32 {
    value.round() as i32
}

/// Lowercase and strip common Latin diacritics so "Busqueda" matches "Búsqueda".
fn normalize(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.to_lowercase().chars() {
        out.push(match ch {
            'á' | 'à' | 'ä' | 'â' | 'ã' => 'a',
            'é' | 'è' | 'ë' | 'ê' => 'e',
            'í' | 'ì' | 'ï' | 'î' => 'i',
            'ó' | 'ò' | 'ö' | 'ô' | 'õ' => 'o',
            'ú' | 'ù' | 'ü' | 'û' => 'u',
            'ñ' => 'n',
            'ç' => 'c',
            other => other,
        });
    }
    out
}

/// Adapt a unit-returning operation to the JSON result type used by dispatch.
fn unit(result: Result<(), String>) -> Result<Value, DispatchError> {
    result.map(|_| Value::Null).map_err(DispatchError::from)
}

fn window_id_from(params: &Value) -> Result<i64, String> {
    params
        .get("window")
        .and_then(|window| arg_i64(window, "id"))
        .or_else(|| arg_i64(params, "id"))
        .ok_or_else(|| "window is required".to_string())
}

fn window_from_params(params: &Value) -> Result<sys::WindowInfo, String> {
    let id = window_id_from(params)?;
    sys::window_by_id_live(id).ok_or_else(|| format!("window {id} is no longer available"))
}

/// True when a window cannot be captured in its current state.
fn needs_restore(window: &sys::WindowInfo) -> bool {
    sys::is_minimized(window.hwnd) || window.rect.left <= -30000 || window.rect.top <= -30000
}

struct Observation {
    foreground: isize,
    signature: Option<Vec<u8>>,
    process_windows: Vec<isize>,
}

fn observe(window: &sys::WindowInfo) -> Observation {
    let signature = capture::capture_window(window.hwnd, window.rect, 0)
        .ok()
        .map(|c| c.signature);
    Observation {
        foreground: sys::foreground_id(),
        signature,
        process_windows: sys::visible_process_windows(window.hwnd),
    }
}

/// Poll for up to ~600 ms and return as soon as something visibly changes.
fn wait_change(window: &sys::WindowInfo, before: Observation) -> bool {
    let deadline = Instant::now() + Duration::from_millis(600);
    loop {
        std::thread::sleep(Duration::from_millis(60));
        let now = observe(window);
        let changed = now.foreground != before.foreground
            || sys::process_window_set_changed(&before.process_windows, &now.process_windows)
            || match (&before.signature, &now.signature) {
                (Some(a), Some(b)) => capture::change_ratio(a, b) > 0.0,
                (Some(_), None) => true,
                _ => false,
            };
        if changed || Instant::now() >= deadline {
            return changed;
        }
    }
}

fn click_and_restore_cursor(
    hwnd: windows::Win32::Foundation::HWND,
    x: i32,
    y: i32,
    button: input::MouseButton,
    count: u32,
) -> Result<bool, String> {
    let original = input::cursor_position();
    let click_result = input::click_at(x, y, button, count);
    let cursor_restored = if !should_restore_cursor(sys::same_process_popup_at(hwnd, x, y)) {
        false
    } else {
        std::thread::sleep(Duration::from_millis(30));
        original.is_some_and(input::restore_cursor)
    };
    click_result?;
    Ok(cursor_restored)
}

fn should_restore_cursor(same_process_popup_open: bool) -> bool {
    !same_process_popup_open
}

/// Restore a minimized window and wait for the restore to become visible.
fn prepare_window(window: &sys::WindowInfo) -> Result<(), String> {
    if !needs_restore(window) {
        return Ok(());
    }
    sys::restore(window.hwnd);
    for _ in 0..25 {
        std::thread::sleep(Duration::from_millis(40));
        if let Some(fresh) = sys::window_by_id_live(window.id) {
            if !needs_restore(&fresh) {
                return Ok(());
            }
        }
    }
    // Some windows only restore when they are raised.
    let _ = sys::activate(window.hwnd);
    for _ in 0..12 {
        std::thread::sleep(Duration::from_millis(40));
        if let Some(fresh) = sys::window_by_id_live(window.id) {
            if !needs_restore(&fresh) {
                return Ok(());
            }
        }
    }
    Err(format!(
        "window {} is minimized and could not be restored; call activate_window or capture a different window",
        window.id
    ))
}

fn shot_origin(rect: RECT, width: i32, height: i32) -> (i32, i32) {
    let frame_width = rect.right - rect.left;
    let frame_height = rect.bottom - rect.top;
    let offset_x = ((frame_width - width).max(0)) / 2;
    let offset_y = ((frame_height - height).max(0)) / 2;
    (rect.left + offset_x, rect.top + offset_y)
}

fn app_hint(target: &str) -> Option<String> {
    let lower = target.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("process:") {
        return Some(rest.to_string());
    }
    if let Some(name) = lower.rsplit(['\\', '/']).next() {
        if name.ends_with(".exe") {
            return Some(name.to_string());
        }
        if let Some(stem) = name.strip_suffix(".lnk") {
            return Some(stem.to_string());
        }
    }
    None
}

impl App {
    pub(crate) fn note_response_bytes(&mut self, bytes: usize) {
        self.last_response_bytes = bytes;
    }

    fn uia(&mut self) -> Result<&mut uia::Uia, String> {
        if self.uia.is_none() {
            self.uia = Some(uia::Uia::new()?);
        }
        Ok(self.uia.as_mut().expect("UIA was just initialized"))
    }

    fn release_input(&mut self) {
        if self.drag.take().is_some() {
            let _ = input::mouse_up(input::MouseButton::Left);
        }
    }

    fn list_apps(&self) -> Value {
        let windows = sys::list_windows();
        let mut entries: Vec<AppEntry> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for window in &windows {
            let entry = entries.iter_mut().find(|entry| entry.id == window.app);
            match entry {
                Some(entry) => entry.windows.push(window.to_protocol()),
                None => {
                    seen.insert(window.app.clone());
                    entries.push(AppEntry {
                        id: window.app.clone(),
                        display_name: Some(display_name_for(&window.exe)),
                        windows: vec![window.to_protocol()],
                        is_running: Some(true),
                    });
                }
            }
        }

        for app in sys::shell_apps() {
            if seen.contains(&app.id) || entries.len() >= 500 {
                continue;
            }
            entries.push(AppEntry {
                id: app.id.clone(),
                display_name: Some(app.name.clone()),
                windows: Vec::new(),
                is_running: Some(false),
            });
        }

        json!(entries)
    }

    fn get_window_state(
        &mut self,
        params: &Value,
        budget_ms: Option<u64>,
    ) -> Result<Value, String> {
        let mut window = window_from_params(params)?;
        let include_screenshot = arg_bool(params, "include_screenshot").unwrap_or(true);
        let include_text = arg_bool(params, "include_text").unwrap_or(false);
        let incremental = arg_bool(params, "incremental").unwrap_or(false)
            && !arg_bool(params, "full_snapshot").unwrap_or(false);
        if !include_screenshot && !include_text {
            return Err(
                "get_window_state must request include_text, include_screenshot, or both"
                    .to_string(),
            );
        }

        prepare_window(&window)?;
        if let Some(fresh) = sys::window_by_id_live(window.id) {
            window = fresh;
        }
        // Leave headroom for capture and text extraction inside the client budget.
        let walk_budget = Duration::from_millis(
            budget_ms
                .unwrap_or(10_000)
                .saturating_sub(2_500)
                .clamp(800, 5_500),
        );

        let mut screenshots = Vec::new();
        if include_screenshot {
            let max_dimension = arg_i64(params, "max_dimension").unwrap_or(0).max(0) as u32;
            let capture_started = Instant::now();
            let capture = capture::capture_window(window.hwnd, window.rect, max_dimension)?;
            eprintln!(
                "codex-computer-use: window capture {}x{} (source {}x{}) in {}ms",
                capture.width,
                capture.height,
                capture.source_width,
                capture.source_height,
                capture_started.elapsed().as_millis()
            );
            let (origin_x, origin_y) =
                shot_origin(sys::visible_bounds(window.hwnd, window.rect, capture.source_width, capture.source_height), capture.source_width, capture.source_height);
            self.last_capture_ms = capture_started.elapsed().as_millis() as u64;
            let visual_change = match self.visual.get(&window.id) {
                Some((width, height, previous))
                    if *width == capture.width && *height == capture.height =>
                {
                    Some(capture::change_ratio(previous, &capture.signature))
                }
                _ => None,
            };
            let visual_hash = {
                use std::hash::{Hash, Hasher};
                let mut hasher = std::collections::hash_map::DefaultHasher::new();
                capture.signature.hash(&mut hasher);
                hasher.finish()
            };
            self.visual.insert(
                window.id,
                (capture.width, capture.height, capture.signature.clone()),
            );
            let shot = Shot {
                id: "screenshot-0".to_string(),
                origin_x,
                origin_y,
                width: capture.width,
                height: capture.height,
                scale: capture.scale(),
                frame_left: window.rect.left,
                frame_top: window.rect.top,
                frame_width: window.rect.right - window.rect.left,
                frame_height: window.rect.bottom - window.rect.top,
            };
            screenshots.push(Screenshot {
                id: shot.id.clone(),
                z_index: 0,
                url: capture.data_url(),
                origin_x: origin_x as i64,
                origin_y: origin_y as i64,
                width: capture.width as i64,
                height: capture.height as i64,
                visual_change,
                visual_hash: Some(visual_hash),
            });
            self.shots.insert(window.id, shot);
        }

        let compact = arg_bool(params, "compact").unwrap_or(false);
        let visible_only = arg_bool(params, "visible_only").unwrap_or(false);
        let include_tree = arg_bool(params, "include_tree").unwrap_or(true);
        let accessibility = if include_tree {
            let uia_started = Instant::now();
            let snapshot = self.uia()?.snapshot(
                window.id,
                window.hwnd,
                include_text,
                walk_budget,
                compact,
                visible_only,
                true,
                incremental,
            )?;
            eprintln!(
                "codex-computer-use: accessibility {} nodes in {}ms",
                snapshot.nodes.len(),
                uia_started.elapsed().as_millis()
            );
            self.last_tree_ms = uia_started.elapsed().as_millis() as u64;
            Some(AccessibilityState {
                tree: snapshot.tree,
                focused_element: snapshot.focused_element,
                selected_text: snapshot.selected_text,
                selected_elements: snapshot.selected_elements,
                document_text: snapshot.document_text,
            })
        } else {
            None
        };

        let state = WindowState {
            window: window.to_protocol(),
            screenshots,
            accessibility,
        };
        serde_json::to_value(state)
            .map_err(|error| format!("encoding window state failed: {error}"))
    }

    fn wait_for(&mut self, params: &Value) -> Result<Value, String> {
        let mut window = window_from_params(params)?;
        let text = arg_str(params, "text");
        let role = arg_str(params, "role");
        if text.as_deref().is_none_or(|value| value.trim().is_empty())
            && role.as_deref().is_none_or(|value| value.trim().is_empty())
        {
            return Err("wait_for requires non-empty text and/or role".to_string());
        }
        let condition = uia::WaitCondition::parse(&req_str(params, "condition")?)?;
        let timeout_ms = arg_i64(params, "timeout_ms")
            .unwrap_or(5_000)
            .clamp(1, 12_000);
        prepare_window(&window)?;
        if let Some(fresh) = sys::window_by_id_live(window.id) {
            window = fresh;
        }
        let waited = self.uia()?.wait_for(
            window.id,
            window.hwnd,
            text.as_deref().filter(|value| !value.trim().is_empty()),
            role.as_deref().filter(|value| !value.trim().is_empty()),
            condition,
            Duration::from_millis(timeout_ms as u64),
        )?;
        let element = waited.element.map(|node| {
            json!({
                "element_index": node.index,
                "role": node.role,
                "name": node.name,
                "value": node.value,
            })
        });
        let element_index = element
            .as_ref()
            .and_then(|node| node.get("element_index"))
            .cloned();
        Ok(json!({
            "matched": waited.matched,
            "elapsed_ms": waited.elapsed_ms,
            "element": element,
            "element_index": element_index,
            "snapshot_replaced": waited.snapshot_replaced,
            "truncated": waited.truncated,
        }))
    }

    /// Map a screenshot-relative point to absolute screen coordinates.
    fn screen_point(
        &self,
        window: &sys::WindowInfo,
        x: f64,
        y: f64,
        screenshot_id: Option<&str>,
        verb: &str,
    ) -> Result<(i32, i32), String> {
        let shot = self.shots.get(&window.id);
        let (origin_x, origin_y, width, height, scale) = match shot {
            Some(shot) => {
                if let Some(id) = screenshot_id {
                    if id != shot.id {
                        return Err(format!(
                            "screenshot {id} is not the current screenshot for this window; take a new screenshot"
                        ));
                    }
                }
                let frame_width = window.rect.right - window.rect.left;
                let frame_height = window.rect.bottom - window.rect.top;
                if frame_width != shot.frame_width || frame_height != shot.frame_height {
                    return Err(format!(
                        "the window was resized since the screenshot ({}x{} -> {}x{}); take a new screenshot before using coordinates",
                        shot.frame_width, shot.frame_height, frame_width, frame_height
                    ));
                }
                // The capture is centred in the frame, so a moved window shifts
                // the origin by the same delta.
                let dx = window.rect.left - shot.frame_left;
                let dy = window.rect.top - shot.frame_top;
                (
                    shot.origin_x + dx,
                    shot.origin_y + dy,
                    shot.width,
                    shot.height,
                    shot.scale,
                )
            }
            None => (
                window.rect.left,
                window.rect.top,
                window.rect.right - window.rect.left,
                window.rect.bottom - window.rect.top,
                1.0,
            ),
        };
        let local_x = round(x);
        let local_y = round(y);
        if local_x < 0 || local_y < 0 || local_x >= width || local_y >= height {
            return Err(format!(
                "{verb} ({local_x}, {local_y}) is outside window bounds {{ originX: 0, originY: 0, width: {width}, height: {height} }}"
            ));
        }
        Ok((
            origin_x + (local_x as f64 * scale).round() as i32,
            origin_y + (local_y as f64 * scale).round() as i32,
        ))
    }

    /// Convert a screenshot-relative rectangle into absolute screen pixels.
    /// Unlike mapping two corners this uses the capture scale directly, so a
    /// canvas that is exactly as wide as the source image stays exact.
    pub(crate) fn shot_rect_to_screen(
        &self,
        window_id: i64,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Result<(i32, i32, i32, i32), String> {
        let window = sys::window_by_id_live(window_id)
            .ok_or_else(|| format!("window {window_id} is no longer available"))?;
        let Some(shot) = self.shots.get(&window_id) else {
            return Err(format!(
                "no screenshot is cached for window {window_id}; call get_window_state first or pass coords:\"screen\""
            ));
        };
        let frame_width = window.rect.right - window.rect.left;
        let frame_height = window.rect.bottom - window.rect.top;
        if frame_width != shot.frame_width || frame_height != shot.frame_height {
            return Err(format!(
                "the window was resized since the screenshot ({}x{} -> {}x{}); take a new screenshot",
                shot.frame_width, shot.frame_height, frame_width, frame_height
            ));
        }
        if x < 0.0 || y < 0.0 || width <= 0.0 || height <= 0.0 {
            return Err("canvas coordinates must be non-negative with a positive size".to_string());
        }
        if x + width > f64::from(shot.width) + 0.5 || y + height > f64::from(shot.height) + 0.5 {
            return Err(format!(
                "canvas ({x:.0}, {y:.0}, {width:.0}x{height:.0}) is outside the screenshot ({}x{})",
                shot.width, shot.height
            ));
        }
        let dx = window.rect.left - shot.frame_left;
        let dy = window.rect.top - shot.frame_top;
        let origin_x = shot.origin_x + dx;
        let origin_y = shot.origin_y + dy;
        Ok((
            origin_x + (x * shot.scale).round() as i32,
            origin_y + (y * shot.scale).round() as i32,
            (width * shot.scale).round().max(1.0) as i32,
            (height * shot.scale).round().max(1.0) as i32,
        ))
    }

    /// Search the accessibility snapshot and return only matching elements.
    fn find_elements(&mut self, params: &Value, budget_ms: Option<u64>) -> Result<Value, String> {
        let mut window = window_from_params(params)?;
        let query = req_str(params, "query")?;
        if query.trim().is_empty() {
            return Err("query is required".to_string());
        }
        prepare_window(&window)?;
        if let Some(fresh) = sys::window_by_id_live(window.id) {
            window = fresh;
        }
        let limit = arg_i64(params, "limit").unwrap_or(20).clamp(1, 100) as usize;
        let roles: Vec<String> = params
            .get("roles")
            .and_then(Value::as_array)
            .map(|roles| {
                roles
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|role| role.trim().to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let terms: Vec<String> = query
            .split_whitespace()
            .map(normalize)
            .filter(|term| !term.is_empty())
            .collect();

        let walk_budget = Duration::from_millis(
            budget_ms
                .unwrap_or(10_000)
                .saturating_sub(2_500)
                .clamp(800, 5_500),
        );
        let snapshot = self.uia()?.snapshot(
            window.id,
            window.hwnd,
            true,
            walk_budget,
            true,
            true,
            false,
            false,
        )?;

        // Report centres in screenshot pixels, the space that click x/y expects.
        let (origin_x, origin_y, scale) = match self.shots.get(&window.id) {
            Some(shot) => (
                shot.origin_x + window.rect.left - shot.frame_left,
                shot.origin_y + window.rect.top - shot.frame_top,
                shot.scale,
            ),
            None => (window.rect.left, window.rect.top, 1.0),
        };
        let to_shot = |pixels: i32| (pixels as f64 / scale).round() as i64;

        let mut matches: Vec<Value> = Vec::new();
        for node in &snapshot.nodes {
            if node.index == usize::MAX || node.offscreen {
                continue;
            }
            if !roles.is_empty() && !roles.contains(&node.role.to_ascii_lowercase()) {
                continue;
            }
            let haystack = normalize(&format!(
                "{} {} {} {} {}",
                node.role, node.name, node.value, node.description, node.automation_id
            ));
            if !terms.iter().all(|term| haystack.contains(term.as_str())) {
                continue;
            }
            let width = (node.rect.right - node.rect.left).max(0);
            let height = (node.rect.bottom - node.rect.top).max(0);
            matches.push(json!({
                "index": node.index,
                "role": node.role,
                "name": node.name,
                "value": node.value,
                "states": node.states,
                "actions": node.actions,
                "center_x": to_shot(node.rect.left + width / 2 - origin_x),
                "center_y": to_shot(node.rect.top + height / 2 - origin_y),
                "width": to_shot(width),
                "height": to_shot(height),
            }));
            if matches.len() >= limit {
                break;
            }
        }

        let mut role_counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        for node in &snapshot.nodes {
            if node.index != usize::MAX {
                *role_counts.entry(node.role.clone()).or_insert(0) += 1;
            }
        }

        Ok(json!({
            "window": window.to_protocol(),
            "query": query,
            "matches": matches,
            "total_nodes": snapshot.nodes.len(),
            "roles": role_counts,
        }))
    }

    /// Bring a freshly launched window to the foreground and wait until it has
    /// laid out UI, so the very next input call cannot race window startup.
    fn ready_window(&mut self, window: &sys::WindowInfo) -> Value {
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut ready = false;
        while Instant::now() < deadline {
            if sys::activate(window.hwnd).is_ok() {
                let has_content = self
                    .uia()
                    .map(|uia| uia.has_content(window.hwnd))
                    .unwrap_or(false);
                if has_content {
                    ready = true;
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        let mut value = json!(window.to_protocol());
        if let Some(object) = value.as_object_mut() {
            object.insert("ready".to_string(), json!(ready));
        }
        value
    }

    fn click(&mut self, params: &Value) -> Result<Value, String> {
        let window = window_from_params(params)?;
        let x = req_f64(params, "x")?;
        let y = req_f64(params, "y")?;
        let button = input::MouseButton::parse(arg_str(params, "mouse_button").as_deref())?;
        let count = arg_i64(params, "click_count").unwrap_or(1).clamp(1, 3) as u32;
        let screenshot_id = arg_str(params, "screenshotId");
        let (screen_x, screen_y) =
            self.screen_point(&window, x, y, screenshot_id.as_deref(), "click")?;
        sys::activate(window.hwnd)?;
        sys::ensure_point_on(window.hwnd, screen_x, screen_y)?;
        let before = observe(&window);
        let cursor_restored =
            click_and_restore_cursor(window.hwnd, screen_x, screen_y, button, count)?;
        self.clear_recent_clicks();
        Ok(json!({
            "method": "mouse",
            "changed": wait_change(&window, before),
            "cursor_restored": cursor_restored,
        }))
    }

    fn click_element(&mut self, params: &Value) -> Result<Value, String> {
        let window = window_from_params(params)?;
        let index = req_i64(params, "element_index")? as usize;
        let button = input::MouseButton::parse(arg_str(params, "mouse_button").as_deref())?;
        let count = arg_i64(params, "click_count").unwrap_or(1).clamp(1, 3) as u32;

        let uia = self.uia()?;
        uia.scroll_into_view(window.id, index);
        sys::activate(window.hwnd)?;
        let rect = uia.live_rect(window.id, index)?;
        let x = rect.left + (rect.right - rect.left) / 2;
        let y = rect.top + (rect.bottom - rect.top) / 2;
        sys::ensure_point_on(window.hwnd, x, y)?;
        self.guard_loop(window.id, index)?;
        let before = observe(&window);
        let cursor_restored = click_and_restore_cursor(window.hwnd, x, y, button, count)?;
        Ok(json!({
            "method": "mouse",
            "changed": wait_change(&window, before),
            "cursor_restored": cursor_restored,
        }))
    }

    /// Stop a model that keeps re-picking the same tool or option.
    fn guard_loop(&mut self, window_id: i64, index: usize) -> Result<(), String> {
        let node = self.uia()?.cached_node(window_id, index)?;
        let selectable = node
            .states
            .iter()
            .any(|s| matches!(s.as_str(), "selected" | "selectable" | "on" | "off"));
        let key = format!("{window_id}:{index}");
        if selectable && self.recent_clicks.iter().filter(|k| **k == key).count() >= 2 {
            return Err(format!(
                "\"{}\" was already clicked twice and nothing was done with it. Do not select it again: \
                 use it now (for shapes, drag on the canvas)",
                node.name
            ));
        }
        self.recent_clicks.push(key);
        if self.recent_clicks.len() > 6 {
            self.recent_clicks.remove(0);
        }
        Ok(())
    }

    fn scroll(&mut self, params: &Value) -> Result<Value, DispatchError> {
        let window = window_from_params(params)?;
        let x = req_f64(params, "x")?;
        let y = req_f64(params, "y")?;
        let scroll_x = arg_f64(params, "scrollX").unwrap_or(0.0);
        let scroll_y = arg_f64(params, "scrollY").unwrap_or(0.0);
        let screenshot_id = arg_str(params, "screenshotId");
        let (screen_x, screen_y) =
            self.screen_point(&window, x, y, screenshot_id.as_deref(), "scroll")?;
        sys::activate(window.hwnd)?;
        unit(input::scroll_at(screen_x, screen_y, scroll_x, scroll_y))
    }

    fn scroll_element(&mut self, params: &Value) -> Result<Value, DispatchError> {
        let window = window_from_params(params)?;
        let index = req_i64(params, "element_index")? as usize;
        let scroll_x = arg_f64(params, "scrollX").unwrap_or(0.0);
        let scroll_y = arg_f64(params, "scrollY").unwrap_or(0.0);
        let action = if scroll_y.abs() >= scroll_x.abs() {
            if scroll_y >= 0.0 {
                "Scroll Down"
            } else {
                "Scroll Up"
            }
        } else if scroll_x >= 0.0 {
            "Scroll Right"
        } else {
            "Scroll Left"
        };
        if self
            .uia()?
            .secondary_action(window.id, index, action)
            .is_ok()
        {
            return Ok(Value::Null);
        }
        // Fall back to a wheel event over the element's centre.
        let node = self.uia()?.cached_node(window.id, index)?;
        if node.offscreen
            || node.rect.right <= node.rect.left
            || node.rect.bottom <= node.rect.top
            || node.rect.left <= -30_000
            || node.rect.top <= -30_000
        {
            return Err(
                format!("element_index {index} is offscreen or has no scrollable bounds").into(),
            );
        }
        let screen_x = node.rect.left + (node.rect.right - node.rect.left) / 2;
        let screen_y = node.rect.top + (node.rect.bottom - node.rect.top) / 2;
        sys::activate(window.hwnd)?;
        unit(input::scroll_at(screen_x, screen_y, scroll_x, scroll_y))
    }

    fn drag(&mut self, params: &Value) -> Result<Value, DispatchError> {
        let window = window_from_params(params)?;
        let from_x = req_f64(params, "from_x")?;
        let from_y = req_f64(params, "from_y")?;
        let to_x = req_f64(params, "to_x")?;
        let to_y = req_f64(params, "to_y")?;
        let screenshot_id = arg_str(params, "screenshotId");
        let (sx, sy) = self.screen_point(
            &window,
            from_x,
            from_y,
            screenshot_id.as_deref(),
            "drag start",
        )?;
        let (ex, ey) =
            self.screen_point(&window, to_x, to_y, screenshot_id.as_deref(), "drag end")?;
        sys::activate(window.hwnd)?;
        unit(input::drag((sx, sy), (ex, ey), 200))
    }

    /// Draw one continuous stroke through a list of screenshot-relative points.
    fn drag_path(&mut self, params: &Value) -> Result<Value, DispatchError> {
        let window = window_from_params(params)?;
        let raw = params
            .get("points")
            .and_then(Value::as_array)
            .ok_or_else(|| "points is required and must be an array of [x, y] pairs".to_string())?;
        if raw.len() < 2 {
            return Err("points must contain at least two [x, y] pairs"
                .to_string()
                .into());
        }
        if raw.len() > 2_000 {
            return Err("points is limited to 2000 entries".to_string().into());
        }
        let duration_ms = arg_i64(params, "duration_ms")
            .unwrap_or(400)
            .clamp(80, 5_000) as u64;
        let screenshot_id = arg_str(params, "screenshotId");

        let mut screen_points = Vec::with_capacity(raw.len());
        for point in raw {
            let pair = point
                .as_array()
                .ok_or_else(|| "each point must be an [x, y] pair".to_string())?;
            let x = pair
                .first()
                .and_then(Value::as_f64)
                .ok_or_else(|| "each point needs an x coordinate".to_string())?;
            let y = pair
                .get(1)
                .and_then(Value::as_f64)
                .ok_or_else(|| "each point needs a y coordinate".to_string())?;
            screen_points.push(self.screen_point(
                &window,
                x,
                y,
                screenshot_id.as_deref(),
                "path point",
            )?);
        }

        sys::activate(window.hwnd)?;
        let (moves, elapsed_ms) = input::drag_path(&screen_points, duration_ms)?;
        Ok(json!({
            "points": screen_points.len(),
            "moves": moves,
            "duration_ms": duration_ms,
            "elapsed_ms": elapsed_ms,
        }))
    }

    fn launch_app(&mut self, params: &Value, meta: &Option<Value>) -> Result<Value, DispatchError> {
        let app = req_str(params, "app")?;
        let approved = approved_apps(meta);
        if approved.as_deref() != Some(app.as_str()) {
            return Err(DispatchError::Approval(json!({
                "app": app,
                "displayName": display_name_for(&app),
                "riskLevel": "low",
                "allowPersistentApproval": true,
            })));
        }
        let before: HashSet<i64> = sys::list_windows().iter().map(|window| window.id).collect();
        let target = app.trim().to_string();

        if let Some(rest) = target.strip_prefix("process:") {
            sys::shell_execute(rest)?;
        } else if target.starts_with("shell:")
            || target.starts_with("ms-")
            || target.starts_with("http://")
            || target.starts_with("https://")
            || Path::new(&target).exists()
        {
            sys::shell_execute(&target)?;
        } else {
            let needle = target.to_ascii_lowercase();
            let catalog = sys::shell_apps();
            let found = catalog
                .iter()
                .find(|candidate| {
                    candidate.id.eq_ignore_ascii_case(&target)
                        || candidate.name.to_ascii_lowercase() == needle
                })
                .or_else(|| {
                    catalog
                        .iter()
                        .find(|candidate| candidate.name.to_ascii_lowercase().contains(&needle))
                });
            match found {
                Some(entry) => sys::shell_execute(&entry.target.to_string_lossy())?,
                None => sys::shell_execute(&target)?,
            }
        }

        let hint = app_hint(&target);
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(15) {
            // Give the app a moment to create its window and, for packaged apps,
            // for the hosted process identity to become resolvable.
            std::thread::sleep(Duration::from_millis(250));
            let windows = sys::list_windows();
            let fresh: Vec<&sys::WindowInfo> = windows
                .iter()
                .filter(|window| !before.contains(&window.id))
                .collect();
            if let Some(hint) = &hint {
                if let Some(window) = fresh
                    .iter()
                    .find(|window| window.exe.to_ascii_lowercase().contains(hint))
                {
                    return Ok(self.ready_window(window));
                }
            }
            if let Some(window) = fresh
                .iter()
                .find(|window| !window.exe.eq_ignore_ascii_case("ApplicationFrameHost.exe"))
            {
                return Ok(self.ready_window(window));
            }
            if hint.is_none() && started.elapsed() > Duration::from_secs(2) {
                if let Some(window) = fresh.first() {
                    return Ok(self.ready_window(window));
                }
            }
        }

        // Last chance: any new window, even if the exe name did not match.
        let windows = sys::list_windows();
        if let Some(window) = windows.iter().find(|window| !before.contains(&window.id)) {
            return Ok(self.ready_window(window));
        }
        Err(format!("launched app did not expose a targetable window: {app}").into())
    }
}

fn display_name_for(app: &str) -> String {
    let name = app.strip_prefix("process:").unwrap_or(app);
    let name = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let stem = name.rsplit_once('.').map(|(stem, _)| stem).unwrap_or(name);
    let mut chars = stem.chars();
    match chars.next() {
        Some(first) if !stem.is_empty() => {
            first.to_uppercase().collect::<String>() + chars.as_str()
        }
        _ => app.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_names_are_readable() {
        assert_eq!(display_name_for("notepad.exe"), "Notepad");
        assert_eq!(display_name_for("process:msedge.exe"), "Msedge");
        assert_eq!(
            display_name_for(r"C:\Program Files\App\chrome.exe"),
            "Chrome"
        );
        assert_eq!(display_name_for(""), "");
    }

    #[test]
    fn app_hints_normalize_process_and_paths() {
        assert_eq!(
            app_hint("process:notepad.exe"),
            Some("notepad.exe".to_string())
        );
        assert_eq!(
            app_hint(r"C:\Windows\notepad.exe"),
            Some("notepad.exe".to_string())
        );
        assert_eq!(
            app_hint(r"C:\Menu\Calculator.lnk"),
            Some("calculator".to_string())
        );
        assert_eq!(app_hint("Calculator"), None);
    }

    #[test]
    fn shot_origin_centers_the_capture_in_the_frame() {
        let rect = RECT {
            left: 100,
            top: 200,
            right: 1100,
            bottom: 800,
        };
        assert_eq!(shot_origin(rect, 984, 584), (108, 208));
        assert_eq!(shot_origin(rect, 1000, 600), (100, 200));
        assert_eq!(shot_origin(rect, 1200, 700), (100, 200));
    }

    #[test]
    fn request_budget_reads_turn_metadata() {
        let meta = Some(serde_json::json!({ "x-oai-cua-request-budget-ms": 15000 }));
        assert_eq!(request_budget(&meta), Some(15_000));
        assert_eq!(request_budget(&None), None);
        let meta = Some(serde_json::json!({ "other": 1 }));
        assert_eq!(request_budget(&meta), None);
    }

    #[test]
    fn approval_metadata_matches_exactly() {
        let meta = Some(serde_json::json!({ "x-oai-cua-approved-app": "process:notepad.exe" }));
        assert_eq!(approved_apps(&meta).as_deref(), Some("process:notepad.exe"));
        let meta = Some(serde_json::json!({ "x-oai-cua-approved-app": 5 }));
        assert_eq!(approved_apps(&meta), None);
    }

    #[test]
    fn successful_non_selection_actions_clear_recent_clicks() {
        let mut app = App::new();
        app.recent_clicks = vec!["a".into(), "b".into()];
        app.clear_recent_clicks();
        assert!(app.recent_clicks.is_empty());
    }

    #[test]
    fn stop_results_from_wait_for_and_batch_consume_pending_interrupts() {
        let _lock = crate::interrupt::TEST_LOCK.lock().unwrap();
        // Standalone wait_for and batch both bubble this cancellation through
        // dispatch as STOP_MESSAGE; neither may leave Escape for the next call.
        for source in ["wait_for", "batch"] {
            crate::interrupt::simulate_interrupt(None);
            let result = finish_dispatch_result(Err(DispatchError::Message(
                crate::interrupt::STOP_MESSAGE.to_string(),
            )));
            assert!(
                matches!(
                    result,
                    Err(DispatchError::Message(message)) if message == crate::interrupt::STOP_MESSAGE
                ),
                "{source} must preserve the stop response"
            );
            assert!(
                !crate::interrupt::take_interrupt(),
                "{source} must not leave Escape pending for the next dispatch"
            );
        }
    }

    #[test]
    fn desktop_click_requires_recent_screenshot_and_valid_point() {
        let shot = DesktopShot {
            origin_x: -1920,
            origin_y: 0,
            width: 1280,
            height: 720,
            source_width: 2560,
            source_height: 1440,
            scale: 2.0,
        };
        let screen = RECT {
            left: -1920,
            top: 0,
            right: 640,
            bottom: 1440,
        };
        assert_eq!(
            desktop_point(shot, 24.0, 31.0, screen).unwrap(),
            (-1872, 62)
        );
        assert!(desktop_point(shot, 1280.0, 10.0, screen).is_err());
        assert!(desktop_point(
            shot,
            10.0,
            10.0,
            RECT {
                right: 641,
                ..screen
            }
        )
        .is_err());
    }

    #[test]
    fn cursor_restore_skips_open_hover_popup() {
        assert!(should_restore_cursor(false));
        assert!(!should_restore_cursor(true));
    }
}
