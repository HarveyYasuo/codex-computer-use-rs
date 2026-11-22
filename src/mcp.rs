//! Minimal Model Context Protocol (stdio) server.
//!
//! Exposes the computer-use helper as MCP tools so OpenCode (or any MCP
//! client) can enumerate windows, see screenshots, and drive input without
//! speaking the raw helper protocol.
//!
//! Only the `2024-11-05` … `2025-11-25` tool subset is implemented:
//! `initialize`, `ping`, `tools/list`, `tools/call`, and empty
//! `resources/list` / `prompts/list`.

use std::io::{BufRead, BufReader, Write};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

use crate::{DispatchError, App};

const INSTRUCTIONS: &str = "Computer Use drives the local Windows desktop. Typical workflow:
1. Call computer_use_list_windows to find a target window id.
2. Call computer_use_get_window_state with that id. It returns a screenshot plus an \
accessibility tree; coordinates are relative to that screenshot (0,0 is its top-left corner). \
Elements carry a bracketed index such as [42]; pass 42 as element_index. Prefer it over pixel \
coordinates when the element appears in the tree.
3. If you know what you are looking for, call computer_use_find_elements with a couple of words; \
it returns only the matching elements with their indices and screen centres. Otherwise ask for \
detail='screenshot' to look at the screen, detail='tree' to explore, or detail='both'. The tree \
omits offscreen and purely structural nodes by default and is deduplicated per window; a \
screenshot is omitted too when neither the tree nor the pixels changed (send force=true to get a \
fresh one).
4. Act with click, type_text, press_key, scroll, drag, drag_path, set_value, or \
perform_secondary_action. Use drag_path for any multi-point stroke (a circle, a signature, an \
arrow): one call with 16-40 points is far cheaper than chaining drag calls. Then call \
get_window_state again to verify the result.
5. Use activate_window if a window is minimized and cannot be captured. launch_app opens an app \
(a process name such as notepad, a shell:AppsFolder id, or a path) and reports ready=true once \
the window can accept input.
6. desktop_screenshot and the desktop_* tools address the whole screen; their coordinates are \
relative to that screenshot as well.
Prefer one action at a time and re-read state instead of guessing. The user can stop Computer \
Use at any time by pressing the physical Escape key.";

/// MCP-side bookkeeping: dedupe state and the counters surfaced by `stats`.
#[derive(Default)]
struct McpState {
    trees: std::collections::HashMap<i64, (u64, usize)>,
    tree_dedupes: u64,
    tree_chars_saved: u64,
    image_skips: u64,
    image_tokens_saved: u64,
    last_visual_change: Option<f32>,
    last_image_skipped: bool,
}

pub fn serve() -> Result<(), String> {
    let mut app = App::new();
    let mut state = McpState::default();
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
            Err(error) => return Err(format!("MCP stdin read failed: {error}")),
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) => {
                // Not a JSON-RPC frame; ignore rather than corrupt the stream.
                continue;
            }
        };
        let Some(id) = message.get("id").cloned() else {
            // Notification (e.g. notifications/initialized) — no response.
            continue;
        };
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));

        let outcome = match method {
            "initialize" => Ok(initialize_result(&params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_specs() })),
            "tools/call" => call_tool(&mut app, &mut state, &params),
            "resources/list" => Ok(json!({ "resources": [] })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": [] })),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            other => Err((-32601, format!("method not found: {other}"))),
        };

        let frame = match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message },
            }),
        };
        let _ = writeln!(writer, "{frame}");
        let _ = writer.flush();
        app.note_response_bytes(frame.to_string().len());
    }
    Ok(())
}

fn initialize_result(params: &Value) -> Value {
    let requested = params
        .get("protocolVersion")
        .and_then(Value::as_str)
        .unwrap_or("2025-06-18");
    let version = match requested {
        "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => requested,
        _ => "2025-06-18",
    };
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": {
            "name": "computer-use",
            "version": env!("CARGO_PKG_VERSION"),
        },
        "instructions": INSTRUCTIONS,
    })
}

fn call_tool(app: &mut App, mcp: &mut McpState, params: &Value) -> Result<Value, (i64, String)> {
    let session = params
        .get("_meta")
        .and_then(|meta| meta.get("ai.opencode/sessionID"))
        .and_then(Value::as_str);
    crate::interrupt::set_active_session(session);
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or((-32602, "tools/call requires a tool name".to_string()))?;
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    match dispatch_tool(app, mcp, name, &arguments) {
        Ok(content) => Ok(json!({ "content": content, "isError": false })),
        Err(message) => Ok(json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        })),
    }
}

fn dispatch_tool(app: &mut App, mcp: &mut McpState, name: &str, args: &Value) -> Result<Vec<Value>, String> {
    match name {
        "list_windows" => {
            let windows = call_helper(app, "list_windows", &json!({}))?;
            Ok(vec![text(list_windows_text(&windows))])
        }
        "get_window_state" => {
            let window_id = window_id_arg(args)?;
            let detail = args
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or("both");
            let compact = args
                .get("compact")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let visible_only = args
                .get("visible_only")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let dedupe = args
                .get("dedupe")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let force = args
                .get("force")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let include_text = args
                .get("include_text")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let max_dimension = args
                .get("max_dimension")
                .and_then(Value::as_i64)
                .unwrap_or(1280)
                .max(0) as u32;
            let (screenshot, tree) = match detail {
                "screenshot" => (true, false),
                "tree" => (false, true),
                _ => (true, true),
            };
            let state = call_helper(
                app,
                "get_window_state",
                &json!({
                    "window": { "id": window_id },
                    "include_screenshot": screenshot,
                    "include_tree": tree,
                    "include_text": include_text && tree,
                    "compact": compact,
                    "visible_only": visible_only,
                    "max_dimension": max_dimension,
                }),
            )?;
            let mut blocks = Vec::new();
            let mut tree_unchanged = false;
            if tree {
                let tree_text = state
                    .get("accessibility")
                    .and_then(|accessibility| accessibility.get("tree"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let hash = {
                    use std::hash::{Hash, Hasher};
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    tree_text.hash(&mut hasher);
                    hasher.finish()
                };
                let previous = mcp.trees.insert(window_id, (hash, tree_text.len()));
                let unchanged = dedupe && previous.map(|(old, _)| old) == Some(hash);
                tree_unchanged = unchanged;
                if unchanged {
                    mcp.tree_dedupes += 1;
                    mcp.tree_chars_saved += tree_text.len() as u64;
                    blocks.push(text(format!(
                        "{}Accessibility tree unchanged since the previous snapshot ({} chars); the element ids from that snapshot are still valid. Send dedupe=false to get it again.",
                        header_text(&state),
                        tree_text.len()
                    )));
                } else {
                    blocks.push(text(window_state_text(&state)));
                }
            } else {
                blocks.push(text(format!(
                    "{}Screenshot only; coordinates are relative to this image.",
                    header_text(&state)
                )));
            }
            if screenshot {
                let visual_change = state
                    .get("screenshots")
                    .and_then(Value::as_array)
                    .and_then(|shots| shots.first())
                    .and_then(|shot| shot.get("visualChange"))
                    .and_then(Value::as_f64)
                    .unwrap_or(1.0);
                // Only skip a screenshot when the tree is also unchanged and the
                // frame really is static; this is the "nothing happened" case.
                mcp.last_visual_change = Some(visual_change as f32);
                mcp.last_image_skipped = !force && tree && tree_unchanged && visual_change <= 0.02;
                if !force && tree && tree_unchanged && visual_change <= 0.02 {
                    mcp.image_skips += 1;
                    if let Some(shot) = state
                        .get("screenshots")
                        .and_then(Value::as_array)
                        .and_then(|shots| shots.first())
                    {
                        let width = shot.get("width").and_then(Value::as_i64).unwrap_or(0);
                        let height = shot.get("height").and_then(Value::as_i64).unwrap_or(0);
                        mcp.image_tokens_saved += ((width * height) / 750).max(0) as u64;
                    }
                    blocks.push(text(format!(
                        "Screenshot unchanged since the previous snapshot ({:.1}% of tiles changed, below the 2% threshold); image omitted. Send force=true to capture it again.",
                        visual_change * 100.0
                    )));
                } else if let Some(url) = state
                    .get("screenshots")
                    .and_then(Value::as_array)
                    .and_then(|shots| shots.first())
                    .and_then(|shot| shot.get("url"))
                    .and_then(Value::as_str)
                {
                    if let Some(block) = image_block(url) {
                        blocks.push(block);
                    }
                }
            }
            Ok(blocks)
        }
        "activate_window" => {
            let window_id = window_id_arg(args)?;
            call_helper(app, "activate_window", &json!({ "window": { "id": window_id } }))?;
            Ok(vec![text(format!("window {window_id} activated"))])
        }
        "find_elements" => {
            let window_id = window_id_arg(args)?;
            let query = string_arg(args, "query")?;
            let limit = args.get("limit").and_then(Value::as_i64).unwrap_or(20);
            let mut helper = json!({
                "window": { "id": window_id },
                "query": query,
                "limit": limit,
            });
            if let Some(roles) = args.get("roles") {
                helper["roles"] = roles.clone();
            }
            let found = call_helper(app, "find_elements", &helper)?;
            Ok(vec![text(find_text(&found))])
        }
        "click" => {
            let window_id = window_id_arg(args)?;
            let button = args
                .get("mouse_button")
                .and_then(Value::as_str)
                .unwrap_or("left");
            let count = args
                .get("click_count")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                .clamp(1, 3);
            if let Some(index) = args.get("element_index").and_then(Value::as_i64) {
                call_helper(
                    app,
                    "click_element",
                    &json!({
                        "window": { "id": window_id },
                        "element_index": index,
                        "mouse_button": button,
                        "click_count": count,
                    }),
                )?;
                Ok(vec![text(format!(
                    "clicked {button} button on element_index {index} ({count} time(s))"
                ))])
            } else {
                let x = number_arg(args, "x")?;
                let y = number_arg(args, "y")?;
                call_helper(
                    app,
                    "click",
                    &json!({
                        "window": { "id": window_id },
                        "x": x,
                        "y": y,
                        "mouse_button": button,
                        "click_count": count,
                    }),
                )?;
                Ok(vec![text(format!(
                    "clicked {button} button at ({x:.0}, {y:.0}) in window {window_id} ({count} time(s))"
                ))])
            }
        }
        "type_text" => {
            let window_id = window_id_arg(args)?;
            let text_value = string_arg(args, "text")?;
            call_helper(
                app,
                "type_text",
                &json!({ "window": { "id": window_id }, "text": text_value }),
            )?;
            Ok(vec![text(format!("typed {} characters", text_value.chars().count()))])
        }
        "press_key" => {
            let window_id = window_id_arg(args)?;
            let key = string_arg(args, "key")?;
            call_helper(
                app,
                "press_key",
                &json!({ "window": { "id": window_id }, "key": key }),
            )?;
            Ok(vec![text(format!("pressed {key}"))])
        }
        "scroll" => {
            let window_id = window_id_arg(args)?;
            let x = number_arg(args, "x")?;
            let y = number_arg(args, "y")?;
            let dx = args.get("scroll_x").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = args.get("scroll_y").and_then(Value::as_f64).unwrap_or(0.0);
            call_helper(
                app,
                "scroll",
                &json!({
                    "window": { "id": window_id },
                    "x": x, "y": y,
                    "scrollX": dx, "scrollY": dy,
                }),
            )?;
            Ok(vec![text(format!("scrolled by ({dx:.0}, {dy:.0}) at ({x:.0}, {y:.0})"))])
        }
        "drag" => {
            let window_id = window_id_arg(args)?;
            let from_x = number_arg(args, "from_x")?;
            let from_y = number_arg(args, "from_y")?;
            let to_x = number_arg(args, "to_x")?;
            let to_y = number_arg(args, "to_y")?;
            call_helper(
                app,
                "drag",
                &json!({
                    "window": { "id": window_id },
                    "from_x": from_x, "from_y": from_y,
                    "to_x": to_x, "to_y": to_y,
                }),
            )?;
            Ok(vec![text(format!(
                "dragged from ({from_x:.0}, {from_y:.0}) to ({to_x:.0}, {to_y:.0})"
            ))])
        }
        "drag_path" => {
            let window_id = window_id_arg(args)?;
            let points = args
                .get("points")
                .cloned()
                .ok_or_else(|| "points is required and must be an array of [x, y] pairs".to_string())?;
            let duration = args
                .get("duration_ms")
                .and_then(Value::as_i64)
                .unwrap_or(400)
                .clamp(80, 5_000);
            let result = call_helper(
                app,
                "drag_path",
                &json!({
                    "window": { "id": window_id },
                    "points": points,
                    "duration_ms": duration,
                }),
            )?;
            let count = result.get("points").and_then(Value::as_i64).unwrap_or(0);
            let moves = result.get("moves").and_then(Value::as_i64).unwrap_or(0);
            let elapsed = result.get("elapsed_ms").and_then(Value::as_i64).unwrap_or(0);
            Ok(vec![text(format!(
                "drew one continuous stroke through {count} points ({moves} pointer moves) in {elapsed} ms"
            ))])
        }
        "set_value" => {
            let window_id = window_id_arg(args)?;
            let index = integer_arg(args, "element_index")?;
            let value = string_arg(args, "value")?;
            call_helper(
                app,
                "set_value",
                &json!({
                    "window": { "id": window_id },
                    "element_index": index,
                    "value": value,
                }),
            )?;
            Ok(vec![text(format!("set element_index {index} to the requested value"))])
        }
        "perform_secondary_action" => {
            let window_id = window_id_arg(args)?;
            let index = integer_arg(args, "element_index")?;
            let action = string_arg(args, "action")?;
            call_helper(
                app,
                "perform_secondary_action",
                &json!({
                    "window": { "id": window_id },
                    "element_index": index,
                    "action": action,
                }),
            )?;
            Ok(vec![text(format!("performed {action} on element_index {index}"))])
        }
        "launch_app" => {
            let app_name = string_arg(args, "app")?;
            let window = call_helper(app, "launch_app", &json!({ "app": app_name }))?;
            let ready = window.get("ready").and_then(Value::as_bool).unwrap_or(false);
            Ok(vec![text(format!(
                "launched {} -> id={} ready={}{} title={:?}",
                app_name,
                window.get("id").and_then(Value::as_i64).unwrap_or(-1),
                ready,
                if ready {
                    ""
                } else {
                    " (still initializing; call get_window_state before sending input)"
                },
                window
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ))])
        }
        "desktop_screenshot" => {
            let shot = call_helper(app, "desktop_get_screenshot", &json!({ "max_dimension": 1280 }))?;
            let url = shot
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| "the helper did not return a desktop screenshot".to_string())?;
            let mut blocks = vec![text(
                "Desktop screenshot of the full virtual screen. Coordinates for desktop_* tools \
                 are relative to this image (0,0 is its top-left corner)."
                    .to_string(),
            )];
            if let Some(block) = image_block(url) {
                blocks.push(block);
            }
            Ok(blocks)
        }
        "desktop_click" => {
            let x = number_arg(args, "x")?;
            let y = number_arg(args, "y")?;
            let button = args
                .get("mouse_button")
                .and_then(Value::as_str)
                .unwrap_or("left");
            let count = args
                .get("click_count")
                .and_then(Value::as_i64)
                .unwrap_or(1)
                .clamp(1, 3);
            call_helper(
                app,
                "desktop_click",
                &json!({
                    "x": x, "y": y,
                    "mouse_button": button,
                    "click_count": count,
                    "operation_id": "mcp-desktop-click",
                }),
            )?;
            Ok(vec![text(format!(
                "desktop: clicked {button} at ({x:.0}, {y:.0})"
            ))])
        }
        "desktop_type_text" => {
            let value = string_arg(args, "text")?;
            call_helper(app, "desktop_type_text", &json!({ "text": value }))?;
            Ok(vec![text(format!("desktop: typed {} characters", value.chars().count()))])
        }
        "desktop_press_key" => {
            let key = string_arg(args, "key")?;
            call_helper(app, "desktop_press_key", &json!({ "key": key }))?;
            Ok(vec![text(format!("desktop: pressed {key}"))])
        }
        "desktop_scroll" => {
            let x = number_arg(args, "x")?;
            let y = number_arg(args, "y")?;
            let dx = args.get("delta_x").and_then(Value::as_f64).unwrap_or(0.0);
            let dy = args.get("delta_y").and_then(Value::as_f64).unwrap_or(0.0);
            call_helper(
                app,
                "desktop_scroll",
                &json!({
                    "x": x, "y": y,
                    "delta_x": dx, "delta_y": dy,
                    "operation_id": "mcp-desktop-scroll",
                }),
            )?;
            Ok(vec![text(format!(
                "desktop: scrolled by ({dx:.0}, {dy:.0}) wheel units at ({x:.0}, {y:.0})"
            ))])
        }
        "desktop_drag" => {
            let from_x = number_arg(args, "from_x")?;
            let from_y = number_arg(args, "from_y")?;
            let to_x = number_arg(args, "to_x")?;
            let to_y = number_arg(args, "to_y")?;
            let drag_id = format!("mcp-drag-{}", std::process::id());
            call_helper(
                app,
                "desktop_mouse_down",
                &json!({ "x": from_x, "y": from_y, "drag_id": drag_id }),
            )?;
            for step in 1..=12 {
                let t = step as f64 / 12.0;
                let x = from_x + (to_x - from_x) * t;
                let y = from_y + (to_y - from_y) * t;
                call_helper(
                    app,
                    "desktop_move",
                    &json!({ "x": x, "y": y, "operation_id": "mcp-desktop-drag", "drag_id": drag_id }),
                )?;
                thread::sleep(Duration::from_millis(12));
            }
            call_helper(
                app,
                "desktop_mouse_up",
                &json!({ "drag_id": drag_id }),
            )?;
            Ok(vec![text(format!(
                "desktop: dragged from ({from_x:.0}, {from_y:.0}) to ({to_x:.0}, {to_y:.0})"
            ))])
        }
        "record_audio" => {
            let duration_ms = args
                .get("duration_ms")
                .and_then(Value::as_i64)
                .unwrap_or(5_000)
                .clamp(500, 60_000);
            call_helper(
                app,
                "start_audio_recording",
                &json!({ "max_duration_ms": duration_ms }),
            )?;
            thread::sleep(Duration::from_millis(duration_ms as u64 + 150));
            let stopped = call_helper(app, "stop_audio_recording", &json!({}))?;
            let path = stopped
                .get("filepath")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(vec![text(format!(
                "recorded {duration_ms} ms of computer audio to {path} (24 kHz stereo 16-bit WAV)"
            ))])
        }
        "stats" => {
            let helper = call_helper(app, "diagnostic_state", &json!({}))?;
            Ok(vec![text(stats_text(&helper, mcp))])
        }
        other => Err(format!("unknown computer-use tool: {other}")),
    }
}

/// Call the helper, auto-approving the single approval prompt it can raise.
/// The MCP tool call is itself the user's consent; OpenCode shows it in the UI.
fn call_helper(app: &mut App, method: &str, params: &Value) -> Result<Value, String> {
    match crate::dispatch(app, method, params, &None, Some(15_000)) {
        Ok(value) => Ok(value),
        Err(DispatchError::Message(message)) => Err(message),
        Err(DispatchError::Approval(approval)) => {
            let approved = approval
                .get("app")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let meta = Some(json!({ "x-oai-cua-approved-app": approved }));
            match crate::dispatch(app, method, params, &meta, Some(15_000)) {
                Ok(value) => Ok(value),
                Err(DispatchError::Message(message)) => Err(message),
                Err(DispatchError::Approval(_)) => {
                    Err("computer use approval was requested twice; refusing".to_string())
                }
            }
        }
    }
}

fn text(value: impl Into<String>) -> Value {
    json!({ "type": "text", "text": value.into() })
}

fn image_block(data_url: &str) -> Option<Value> {
    let (header, data) = data_url.split_once(',')?;
    let mime = header.strip_prefix("data:")?.split(';').next()?;
    if data.is_empty() || !mime.starts_with("image/") {
        return None;
    }
    Some(json!({ "type": "image", "data": data, "mimeType": mime }))
}

fn list_windows_text(windows: &Value) -> String {
    let Some(items) = windows.as_array() else {
        return "No windows were returned.".to_string();
    };
    if items.is_empty() {
        return "No targetable windows are currently available.".to_string();
    }
    let mut out = format!("{} targetable window(s):\n", items.len());
    for item in items {
        out.push_str(&format!(
            "  id={}  app={}  title={:?}\n",
            item.get("id").and_then(Value::as_i64).unwrap_or(-1),
            item.get("app").and_then(Value::as_str).unwrap_or("?"),
            item.get("title").and_then(Value::as_str).unwrap_or(""),
        ));
    }
    out
}

fn stats_text(helper: &Value, mcp: &McpState) -> String {
    let pid = helper.get("pid").and_then(Value::as_u64).unwrap_or(0);
    let stats = helper.get("stats").cloned().unwrap_or_else(|| json!({}));
    let calls = stats.get("calls").and_then(Value::as_u64).unwrap_or(0);
    let capture = stats.get("captureMsTotal").and_then(Value::as_u64).unwrap_or(0);
    let tree = stats.get("treeMsTotal").and_then(Value::as_u64).unwrap_or(0);
    let mut out = format!("Computer Use stats (pid {pid}, {calls} helper calls)\n");

    if let Some(by_method) = stats.get("byMethod").and_then(Value::as_object) {
        if !by_method.is_empty() {
            let list = by_method
                .iter()
                .map(|(method, count)| format!("{method}={}", count.as_u64().unwrap_or(0)))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!("by method: {list}\n"));
        }
    }

    out.push_str(&format!("helper time: capture {capture}ms, tree {tree}ms\n"));

    if let Some(last) = stats.get("last") {
        if !last.is_null() {
            out.push_str(&format!(
                "last call: {} {}ms (capture {}ms, tree {}ms, response {}B)\n",
                last.get("method").and_then(Value::as_str).unwrap_or("?"),
                last.get("totalMs").and_then(Value::as_u64).unwrap_or(0),
                last.get("captureMs").and_then(Value::as_u64).unwrap_or(0),
                last.get("treeMs").and_then(Value::as_u64).unwrap_or(0),
                last.get("responseBytes").and_then(Value::as_u64).unwrap_or(0),
            ));
        }
    }

    if let Some(change) = mcp.last_visual_change {
        out.push_str(&format!(
            "last screenshot: {:.1}% visual change, skipped={}\n",
            change * 100.0,
            mcp.last_image_skipped
        ));
    } else {
        out.push_str("last screenshot: none captured yet\n");
    }
    out.push_str(&format!(
        "saved: {} tree dedupes ({} chars), {} screenshots skipped (~{} tokens)\n",
        mcp.tree_dedupes, mcp.tree_chars_saved, mcp.image_skips, mcp.image_tokens_saved
    ));
    out
}

fn find_text(found: &Value) -> String {    let window = found.get("window").cloned().unwrap_or_else(|| json!({}));
    let window_id = window.get("id").and_then(Value::as_i64).unwrap_or(-1);
    let query = found.get("query").and_then(Value::as_str).unwrap_or("");
    let total = found.get("total_nodes").and_then(Value::as_u64).unwrap_or(0);
    let matches = found
        .get("matches")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    if matches.is_empty() {
        let roles = found
            .get("roles")
            .and_then(Value::as_object)
            .map(|roles| {
                roles
                    .iter()
                    .map(|(role, count)| format!("{role}={count}"))
                    .take(10)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        return format!(
            "No elements matched \"{query}\" in window {window_id} ({total} elements). Try a shorter or different term, or detail=\"tree\" to explore. Roles present: {roles}"
        );
    }

    let mut out = format!(
        "{} match(es) for \"{query}\" in window {window_id} (of {total} elements):\n",
        matches.len()
    );
    for item in &matches {
        let index = item.get("index").and_then(Value::as_i64).unwrap_or(-1);
        let role = item.get("role").and_then(Value::as_str).unwrap_or("element");
        let name = item.get("name").and_then(Value::as_str).unwrap_or("");
        out.push_str(&format!("[{index}] {role} \"{name}\""));
        let states = item
            .get("states")
            .and_then(Value::as_array)
            .map(|states| {
                states
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        if !states.is_empty() {
            out.push_str(&format!(" ({states})"));
        }
        if let Some(value) = item.get("value").and_then(Value::as_str) {
            if !value.is_empty() && value != name {
                out.push_str(&format!(" value={value:?}"));
            }
        }
        let actions = item
            .get("actions")
            .and_then(Value::as_array)
            .map(|actions| {
                actions
                    .iter()
                    .filter_map(Value::as_str)
                    .filter(|action| !action.eq_ignore_ascii_case("raise"))
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        if !actions.is_empty() {
            out.push_str(&format!(" actions: {actions}"));
        }
        out.push_str(&format!(
            " center=({}, {})\n",
            item.get("center_x").and_then(Value::as_i64).unwrap_or(0),
            item.get("center_y").and_then(Value::as_i64).unwrap_or(0),
        ));
    }
    out
}

fn window_state_text(state: &Value) -> String {    let mut out = header_text(state);
    if let Some(tree) = state
        .get("accessibility")
        .and_then(|a| a.get("tree"))
        .and_then(Value::as_str)
    {
        out.push_str("\nAccessibility tree (numbers in brackets are element_index):\n");
        out.push_str(tree);
        if !tree.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

fn header_text(state: &Value) -> String {
    let window = state.get("window").cloned().unwrap_or_else(|| json!({}));
    let mut out = String::new();
    out.push_str(&format!(
        "window id={} app={} title={:?}\n",
        window.get("id").and_then(Value::as_i64).unwrap_or(-1),
        window.get("app").and_then(Value::as_str).unwrap_or("?"),
        window.get("title").and_then(Value::as_str).unwrap_or(""),
    ));
    if let Some(shot) = state
        .get("screenshots")
        .and_then(Value::as_array)
        .and_then(|shots| shots.first())
    {
        out.push_str(&format!(
            "screenshot: {}x{} at screenshot coordinates (originX={}, originY={}); \
             click/scroll/drag coordinates are relative to this image.\n",
            shot.get("width").and_then(Value::as_i64).unwrap_or(0),
            shot.get("height").and_then(Value::as_i64).unwrap_or(0),
            shot.get("originX").and_then(Value::as_i64).unwrap_or(0),
            shot.get("originY").and_then(Value::as_i64).unwrap_or(0),
        ));
    }
    out
}

fn window_id_arg(args: &Value) -> Result<i64, String> {
    integer_arg(args, "window_id")
}

fn integer_arg(args: &Value, name: &str) -> Result<i64, String> {
    args.get(name)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("{name} is required and must be an integer"))
}

fn number_arg(args: &Value, name: &str) -> Result<f64, String> {
    args.get(name)
        .and_then(Value::as_f64)
        .ok_or_else(|| format!("{name} is required and must be a number"))
}

fn string_arg(args: &Value, name: &str) -> Result<String, String> {
    args.get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("{name} is required and must be a string"))
}

fn tool_specs() -> Vec<Value> {
    let window_id = json!({
        "type": "integer",
        "description": "Window id from list_windows (the HWND as a decimal integer)."
    });
    vec![
        tool(
            "list_windows",
            "List the targetable top-level Windows windows with their ids, app ids and titles. \
             Call this first to find a window to work with.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "get_window_state",
            "Capture a window and return a JPEG screenshot plus its accessibility tree. \
             The tree lists roles, names, states, values, secondary actions and bracketed \
             element indices. Coordinates for click/scroll/drag are relative to the screenshot \
             (0,0 = top-left). Send the cheapest detail that answers your question: \
             'screenshot' to look, 'tree' to find an element, 'both' for a full inspection. \
             By default the tree hides offscreen and purely structural nodes, is compact, and \
             repeats are replaced by a note when nothing changed.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "detail": {
                        "type": "string",
                        "enum": ["both", "screenshot", "tree"],
                        "description": "What to return. 'screenshot' is the cheapest; 'both' is the default."
                    },
                    "compact": {
                        "type": "boolean",
                        "description": "Drop AutomationId, 'Raise' actions, long descriptions and per-node padding. Defaults to true."
                    },
                    "visible_only": {
                        "type": "boolean",
                        "description": "Omit nodes that are offscreen or purely structural (nameless single-purpose containers). Defaults to true; document text still covers offscreen content."
                    },
                    "dedupe": {
                        "type": "boolean",
                        "description": "When the tree is identical to the previous snapshot of this window, return a one-line note instead of repeating it. Defaults to true."
                    },
                    "force": {
                        "type": "boolean",
                        "description": "Always return a fresh screenshot. By default the image is omitted when both the tree and the pixels are unchanged since the previous snapshot of this window."
                    },
                    "max_dimension": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Longest side of the returned screenshot in pixels (default 1280; 0 keeps full resolution). Smaller images cost fewer tokens."
                    },
                    "include_text": {
                        "type": "boolean",
                        "description": "Include document text and selected text in the tree response. Defaults to true."
                    }
                },
                "required": ["window_id"],
                "additionalProperties": false
            }),
        ),
        tool(
            "find_elements",
            "Search the accessibility tree and return only the matching elements, each with its \
             element_index and screen centre. Use this instead of reading the whole tree when you \
             know what you are looking for (for example 'save', 'address bar' or 'search'). \
             Matching is case- and accent-insensitive; every word must appear in the element's \
             role, name, value, description or automation id.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "query": {
                        "type": "string",
                        "description": "Words to look for, e.g. 'guardar' or 'barra direcciones'."
                    },
                    "roles": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional role filter, e.g. ['button', 'text field']."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 100,
                        "description": "Maximum number of matches. Defaults to 20."
                    }
                },
                "required": ["window_id", "query"],
                "additionalProperties": false
            }),
        ),
        tool(
            "activate_window",
            "Raise and focus a window. Use it when a window is minimized and get_window_state \
             cannot capture it.",
            json!({
                "type": "object",
                "properties": { "window_id": window_id },
                "required": ["window_id"],
                "additionalProperties": false
            }),
        ),
        tool(
            "click",
            "Click in a window. Prefer element_index from the accessibility tree; otherwise pass \
             x and y relative to the latest screenshot.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "element_index": {
                        "type": "integer",
                        "description": "Element index from the latest get_window_state tree."
                    },
                    "x": { "type": "number", "description": "Screenshot-relative X coordinate." },
                    "y": { "type": "number", "description": "Screenshot-relative Y coordinate." },
                    "mouse_button": {
                        "type": "string",
                        "enum": ["left", "right", "middle"],
                        "description": "Mouse button. Defaults to left."
                    },
                    "click_count": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 3,
                        "description": "Number of clicks (1-3). Defaults to 1."
                    }
                },
                "required": ["window_id"],
                "additionalProperties": false
            }),
        ),
        tool(
            "type_text",
            "Type text into the focused control of a window. Uses clipboard paste when possible \
             and falls back to synthetic Unicode typing.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "text": { "type": "string" }
                },
                "required": ["window_id", "text"],
                "additionalProperties": false
            }),
        ),
        tool(
            "press_key",
            "Press a key or a `+`-separated chord in a window, using X11-style names such as \
             `Return`, `Tab`, `Escape`, `Down`, `a`, `Control_L+a`, `Control_L+Shift_L+period`, `KP_0`.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "key": { "type": "string" }
                },
                "required": ["window_id", "key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "scroll",
            "Scroll inside a window at a screenshot-relative point. Positive scroll_y scrolls \
             down, positive scroll_x scrolls right; units are pixels.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "scroll_x": { "type": "number", "description": "Pixels; positive = right." },
                    "scroll_y": { "type": "number", "description": "Pixels; positive = down." }
                },
                "required": ["window_id", "x", "y"],
                "additionalProperties": false
            }),
        ),
        tool(
            "drag",
            "Drag inside a window between two screenshot-relative points.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "from_x": { "type": "number" },
                    "from_y": { "type": "number" },
                    "to_x": { "type": "number" },
                    "to_y": { "type": "number" }
                },
                "required": ["window_id", "from_x", "from_y", "to_x", "to_y"],
                "additionalProperties": false
            }),
        ),
        tool(
            "drag_path",
            "Draw a continuous stroke in a single call: mouse down at the first point, move through \
             every point with interpolation, mouse up. Use it instead of chaining drag calls for \
             freehand drawing, signatures, arrows or circles; 16-40 points give a smooth curve.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "points": {
                        "type": "array",
                        "items": {
                            "type": "array",
                            "items": { "type": "number" },
                            "minItems": 2,
                            "maxItems": 2
                        },
                        "minItems": 2,
                        "maxItems": 2000,
                        "description": "Screenshot-relative [x, y] pairs, in order."
                    },
                    "duration_ms": {
                        "type": "integer",
                        "minimum": 80,
                        "maximum": 5000,
                        "description": "Total stroke duration. Defaults to 400."
                    }
                },
                "required": ["window_id", "points"],
                "additionalProperties": false
            }),
        ),
        tool(
            "set_value",
            "Set the value of an element that supports the UI Automation Value or RangeValue \
             pattern (text fields, documents, sliders). Prefer this over typing when available.",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "element_index": { "type": "integer" },
                    "value": { "type": "string" }
                },
                "required": ["window_id", "element_index", "value"],
                "additionalProperties": false
            }),
        ),
        tool(
            "perform_secondary_action",
            "Run a secondary action listed for an element: Raise, Scroll Up, Scroll Down, \
             Scroll Left, Scroll Right, Expand, or Collapse (case-insensitive).",
            json!({
                "type": "object",
                "properties": {
                    "window_id": window_id,
                    "element_index": { "type": "integer" },
                    "action": { "type": "string" }
                },
                "required": ["window_id", "element_index", "action"],
                "additionalProperties": false
            }),
        ),
        tool(
            "stats",
            "Return counters for this session: helper calls by method, capture and tree time, \
             and how much the tree/image deduplication saved. Useful to see where the time and \
             tokens actually go.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "launch_app",
            "Launch or focus an app and return its window. Accepts a process id such as \
             `process:notepad.exe`, a friendly name such as `notepad`, a `shell:AppsFolder\\...` \
             id for packaged apps, or a path to an executable or shortcut.",
            json!({
                "type": "object",
                "properties": {
                    "app": { "type": "string" }
                },
                "required": ["app"],
                "additionalProperties": false
            }),
        ),
        tool(
            "desktop_screenshot",
            "Capture the entire virtual desktop and return it as a JPEG. Coordinates for the \
             desktop_* tools are relative to this image.",
            json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        ),
        tool(
            "desktop_click",
            "Click at a desktop-screenshot-relative point.",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "mouse_button": {
                        "type": "string",
                        "enum": ["left", "right", "middle"]
                    },
                    "click_count": { "type": "integer", "minimum": 1, "maximum": 3 }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }),
        ),
        tool(
            "desktop_type_text",
            "Type Unicode text into the focused control on the desktop.",
            json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
                "additionalProperties": false
            }),
        ),
        tool(
            "desktop_press_key",
            "Press a key or `+`-separated chord on the desktop (X11-style names).",
            json!({
                "type": "object",
                "properties": { "key": { "type": "string" } },
                "required": ["key"],
                "additionalProperties": false
            }),
        ),
        tool(
            "desktop_scroll",
            "Scroll at a desktop-screenshot-relative point. `delta_y` is in wheel units where \
             120 is one notch; positive scrolls down/right.",
            json!({
                "type": "object",
                "properties": {
                    "x": { "type": "number" },
                    "y": { "type": "number" },
                    "delta_x": { "type": "number" },
                    "delta_y": { "type": "number" }
                },
                "required": ["x", "y"],
                "additionalProperties": false
            }),
        ),
        tool(
            "desktop_drag",
            "Drag on the desktop between two screenshot-relative points.",
            json!({
                "type": "object",
                "properties": {
                    "from_x": { "type": "number" },
                    "from_y": { "type": "number" },
                    "to_x": { "type": "number" },
                    "to_y": { "type": "number" }
                },
                "required": ["from_x", "from_y", "to_x", "to_y"],
                "additionalProperties": false
            }),
        ),
        tool(
            "record_audio",
            "Record computer audio (WASAPI loopback) for a short period and return the WAV path. \
             Requires SKY_ENABLE_AUDIO=1 in the server environment.",
            json!({
                "type": "object",
                "properties": {
                    "duration_ms": {
                        "type": "integer",
                        "minimum": 500,
                        "maximum": 60000,
                        "description": "Recording length in milliseconds. Defaults to 5000."
                    }
                },
                "additionalProperties": false
            }),
        ),
    ]
}

fn tool(name: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_data_urls() {
        let block = image_block("data:image/jpeg;base64,AAAA").unwrap();
        assert_eq!(block["type"], "image");
        assert_eq!(block["mimeType"], "image/jpeg");
        assert_eq!(block["data"], "AAAA");
        assert!(image_block("not-a-data-url").is_none());
        assert!(image_block("data:text/plain;base64,AAAA").is_none());
    }

    #[test]
    fn every_tool_has_a_schema() {
        let specs = tool_specs();
        assert!(specs.len() >= 15);
        for spec in specs {
            assert!(spec["name"].is_string());
            assert_eq!(spec["inputSchema"]["type"], "object");
            assert!(spec["description"].as_str().unwrap_or("").len() > 20);
        }
    }

    #[test]
    fn window_state_text_mentions_coordinates_and_tree() {
        let state = json!({
            "window": { "id": 7, "app": "process:notepad.exe", "title": "N" },
            "screenshots": [{ "width": 100, "height": 50, "originX": 10, "originY": 20 }],
            "accessibility": { "tree": "- window \"N\" [ID: 0]\n" }
        });
        let text = window_state_text(&state);
        assert!(text.contains("relative to this image"));
        assert!(text.contains("[ID: 0]"));
    }
}




