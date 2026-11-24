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
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{autodraw, input, sys, App, DispatchError};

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
Use at any time by pressing the physical Escape key.
For image-to-drawing work, use the bundled AutoDraw extension instead of drawing pixel by pixel \
with drag_path: autodraw_begin prepares an image, autodraw_run selects colors and draws optimized \
layers, and autodraw_review records the required per-layer review. AutoDraw draws with whatever \
brush and color are active, so the target canvas must be in the foreground.";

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
    autodraw: autodraw::Integration,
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

fn dispatch_tool(
    app: &mut App,
    mcp: &mut McpState,
    name: &str,
    args: &Value,
) -> Result<Vec<Value>, String> {
    match name {
        "list_windows" => {
            let windows = call_helper(app, "list_windows", &json!({}))?;
            Ok(vec![text(list_windows_text(&windows))])
        }
        "get_window_state" => {
            let window_id = window_id_arg(args)?;
            let detail = args.get("detail").and_then(Value::as_str).unwrap_or("both");
            let compact = args.get("compact").and_then(Value::as_bool).unwrap_or(true);
            let visible_only = args
                .get("visible_only")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let dedupe = args.get("dedupe").and_then(Value::as_bool).unwrap_or(true);
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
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
            call_helper(
                app,
                "activate_window",
                &json!({ "window": { "id": window_id } }),
            )?;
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
            Ok(vec![text(format!(
                "typed {} characters",
                text_value.chars().count()
            ))])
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
            Ok(vec![text(format!(
                "scrolled by ({dx:.0}, {dy:.0}) at ({x:.0}, {y:.0})"
            ))])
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
            let points = args.get("points").cloned().ok_or_else(|| {
                "points is required and must be an array of [x, y] pairs".to_string()
            })?;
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
            let elapsed = result
                .get("elapsed_ms")
                .and_then(Value::as_i64)
                .unwrap_or(0);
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
            Ok(vec![text(format!(
                "set element_index {index} to the requested value"
            ))])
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
            Ok(vec![text(format!(
                "performed {action} on element_index {index}"
            ))])
        }
        "launch_app" => {
            let app_name = string_arg(args, "app")?;
            let window = call_helper(app, "launch_app", &json!({ "app": app_name }))?;
            let ready = window
                .get("ready")
                .and_then(Value::as_bool)
                .unwrap_or(false);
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
                window.get("title").and_then(Value::as_str).unwrap_or("")
            ))])
        }
        "desktop_screenshot" => {
            let shot = call_helper(
                app,
                "desktop_get_screenshot",
                &json!({ "max_dimension": 1280 }),
            )?;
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
            Ok(vec![text(format!(
                "desktop: typed {} characters",
                value.chars().count()
            ))])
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
            call_helper(app, "desktop_mouse_up", &json!({ "drag_id": drag_id }))?;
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
        "autodraw_begin" => autodraw_begin(app, mcp, args),
        "autodraw_run" => autodraw_run(app, mcp, args),
        "autodraw_status" => autodraw_status(mcp, args),
        "autodraw_review" => autodraw_review(mcp, args),
        "autodraw_cancel" => autodraw_cancel(mcp, args),
        "autodraw_call" => autodraw_call(mcp, args),
        "stats" => {
            let helper = call_helper(app, "diagnostic_state", &json!({}))?;
            Ok(vec![text(stats_text(&helper, mcp))])
        }
        other => Err(format!("unknown computer-use tool: {other}")),
    }
}

// ---- AutoDraw extension ---------------------------------------------------

fn autodraw_begin(app: &mut App, mcp: &mut McpState, args: &Value) -> Result<Vec<Value>, String> {
    let summary = ad_begin_inner(app, mcp, args)?;
    Ok(vec![text(summary)])
}

fn ad_begin_inner(app: &mut App, mcp: &mut McpState, args: &Value) -> Result<String, String> {
    let mut image_path = ad_resolve_image(mcp, args)?;
    let color_count = ad_i64(args, "color_count", 8, 2, 32)?;
    let max_side = ad_i64(args, "max_side", 0, 0, 8192)? as u32;
    let mut size_note = String::new();
    if max_side > 0 {
        let state = {
            let client = mcp.autodraw.client()?;
            client.state_dir().to_path_buf()
        };
        if let Some((path, width, height)) =
            autodraw::resize_for_speed(&state, &image_path, max_side)?
        {
            image_path = path;
            size_note = format!("resized to {width}x{height} (max_side {max_side})");
        }
    }
    let previous = mcp.autodraw.session_id.clone();
    let (loaded, prepared) = {
        let client = mcp.autodraw.client()?;
        let loaded = client.call(
            "autodraw_load_image",
            json!({ "path": image_path.to_string_lossy() }),
        )?;
        let prepared = client.call(
            "autodraw_prepare_image",
            json!({ "color_count": color_count }),
        )?;
        (loaded, prepared)
    };
    let loaded_session = loaded
        .get("session_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if loaded_session != previous {
        mcp.autodraw.reset_session();
    }
    ad_store_session(mcp, &loaded);
    ad_store_session(mcp, &prepared);
    if mcp.autodraw.image_width == 0 {
        mcp.autodraw.image_width = prepared
            .get("width")
            .and_then(Value::as_i64)
            .or_else(|| loaded.get("width").and_then(Value::as_i64))
            .unwrap_or(0);
        mcp.autodraw.image_height = prepared
            .get("height")
            .and_then(Value::as_i64)
            .or_else(|| loaded.get("height").and_then(Value::as_i64))
            .unwrap_or(0);
    }
    let window_id = args.get("window_id").and_then(Value::as_i64);

    let canvas = ad_canvas_from_args(
        app,
        args,
        window_id,
        mcp.autodraw.image_width,
        mcp.autodraw.image_height,
    )?;
    if let Some(canvas) = canvas {
        let session = mcp
            .autodraw
            .session_id
            .clone()
            .ok_or_else(|| "AutoDraw did not return a session id".to_string())?;
        {
            let client = mcp.autodraw.client()?;
            client.call(
                "autodraw_set_canvas",
                json!({
                    "session_id": session,
                    "x": canvas.x,
                    "y": canvas.y,
                    "width": canvas.width,
                    "height": canvas.height,
                    "external_palette_control": true
                }),
            )?;
        }
        mcp.autodraw.canvas = Some(canvas);
        // Commit the window only after the canvas is accepted, so a failed
        // begin does not leave a target that later calls would draw into.
        if let Some(window) = window_id {
            mcp.autodraw.window_id = Some(window);
        }
    }

    let mut summary = ad_summary(mcp, "AutoDraw session prepared.");
    if !size_note.is_empty() {
        summary.push_str("\nprepared: ");
        summary.push_str(&size_note);
    }
    if let Some(window) = mcp.autodraw.window_id {
        if let Err(warning) = ad_validate_canvas_surface(mcp, window) {
            summary.push_str("\nwarning: ");
            summary.push_str(&warning);
            summary.push_str(
                "\nautodraw_run will refuse to draw until the canvas is visible and uncovered.",
            );
        }
    }
    Ok(summary)
}

fn ad_resolve_image(mcp: &mut McpState, args: &Value) -> Result<std::path::PathBuf, String> {
    if let Some(path) = args.get("image_path").and_then(Value::as_str) {
        let path = std::path::PathBuf::from(path);
        if !path.is_file() {
            return Err(format!(
                "image_path does not exist or is not a file: {path:?}"
            ));
        }
        return Ok(path);
    }
    let Some(raw) = args.get("image_base64").and_then(Value::as_str) else {
        return Err("image_path or image_base64 is required".to_string());
    };
    let (payload, format) = match raw.split_once(',') {
        Some((header, rest)) if header.starts_with("data:image/") => {
            let format = header
                .trim_start_matches("data:image/")
                .split(';')
                .next()
                .unwrap_or("png");
            (rest, format.to_string())
        }
        _ => (
            raw,
            args.get("image_format")
                .and_then(Value::as_str)
                .unwrap_or("png")
                .to_string(),
        ),
    };
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(payload.trim())
        .map_err(|error| format!("image_base64 is not valid base64: {error}"))?;
    if bytes.is_empty() {
        return Err("image_base64 decoded to an empty image".to_string());
    }
    if bytes.len() > 20 * 1024 * 1024 {
        return Err(format!(
            "image_base64 is {} bytes; AutoDraw accepts at most 20 MiB",
            bytes.len()
        ));
    }
    let state = {
        let client = mcp.autodraw.client()?;
        client.state_dir().to_path_buf()
    };
    autodraw::upload_path(&state, &bytes, &format)
}

fn ad_canvas_from_args(
    app: &App,
    args: &Value,
    window_id: Option<i64>,
    image_width: i64,
    image_height: i64,
) -> Result<Option<autodraw::Canvas>, String> {
    let Some(canvas) = args.get("canvas") else {
        return Ok(None);
    };
    if canvas.is_null() {
        return Ok(None);
    }
    let x = canvas
        .get("x")
        .and_then(Value::as_f64)
        .ok_or("canvas.x is required")?;
    let y = canvas
        .get("y")
        .and_then(Value::as_f64)
        .ok_or("canvas.y is required")?;
    let width = canvas
        .get("width")
        .and_then(Value::as_f64)
        .ok_or("canvas.width is required")?;
    let height = canvas
        .get("height")
        .and_then(Value::as_f64)
        .ok_or("canvas.height is required")?;
    let space = args
        .get("coords")
        .and_then(Value::as_str)
        .unwrap_or(if window_id.is_some() {
            "screenshot"
        } else {
            "screen"
        });
    let (x, y, width, height) = if space == "screenshot" {
        let window =
            window_id.ok_or_else(|| "coords:\"screenshot\" requires window_id".to_string())?;
        app.shot_rect_to_screen(window, x, y, width, height)?
    } else {
        (
            ad_round(x, "canvas.x")?,
            ad_round(y, "canvas.y")?,
            ad_round(width, "canvas.width")?,
            ad_round(height, "canvas.height")?,
        )
    };
    if width <= 0 || height <= 0 {
        return Err("canvas width and height must be positive".to_string());
    }
    if x < 0 || y < 0 {
        return Err("canvas x and y must be non-negative screen coordinates".to_string());
    }
    if i64::from(width) < image_width || i64::from(height) < image_height {
        return Err(format!(
            "canvas is {width}x{height}, but the image is {image_width}x{image_height}; \
             AutoDraw requires a canvas at least as large as the image"
        ));
    }
    if i64::from(x) + i64::from(width) > 32767 || i64::from(y) + i64::from(height) > 32767 {
        return Err("canvas is outside AutoDraw's 16-bit screen coordinate range".to_string());
    }
    Ok(Some(autodraw::Canvas {
        x,
        y,
        width,
        height,
    }))
}

fn ad_round(value: f64, name: &str) -> Result<i32, String> {
    if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
        return Err(format!("{name} is not a finite 32-bit coordinate"));
    }
    Ok(value.round() as i32)
}

fn ad_store_session(mcp: &mut McpState, value: &Value) {
    if let Some(session) = value.get("session_id").and_then(Value::as_str) {
        mcp.autodraw.session_id = Some(session.to_string());
    }
    // Only image/session payloads carry the source dimensions. A set_canvas
    // response also has width/height, but those are canvas pixels.
    let image_payload = value.get("layers").is_some()
        || value.get("layer_count").is_some()
        || value.get("file_name").is_some();
    if image_payload {
        if let Some(width) = value.get("width").and_then(Value::as_i64) {
            if width > 0 {
                mcp.autodraw.image_width = width;
            }
        }
        if let Some(height) = value.get("height").and_then(Value::as_i64) {
            if height > 0 {
                mcp.autodraw.image_height = height;
            }
        }
    }
    if let Some(layers) = value.get("layers").and_then(Value::as_array) {
        mcp.autodraw.layers = layers.clone();
    }
    if let Some(job) = value
        .get("last_job")
        .and_then(|job| job.get("job_id"))
        .and_then(Value::as_str)
    {
        mcp.autodraw.last_job = Some(job.to_string());
    }
}

fn ad_summary(mcp: &McpState, headline: &str) -> String {
    let state = &mcp.autodraw;
    let mut out = headline.to_string();
    if let Some(session) = &state.session_id {
        out.push_str(&format!("\nsession: {session}"));
    }
    out.push_str(&format!(
        "\nimage: {}x{}, {} layer(s)",
        state.image_width,
        state.image_height,
        state.layers.len()
    ));
    if let Some(canvas) = state.canvas {
        out.push_str(&format!(
            "\ncanvas: ({}, {}) {}x{} screen px",
            canvas.x, canvas.y, canvas.width, canvas.height
        ));
    }
    if let Some(window) = state.window_id {
        out.push_str(&format!("\nwindow_id: {window}"));
    }

    let mut pending = 0usize;
    let mut review = 0usize;
    let mut approved = 0usize;
    let mut other = 0usize;
    for layer in &state.layers {
        match layer.get("state").and_then(Value::as_str).unwrap_or("") {
            "pending" => pending += 1,
            "awaiting_review" => review += 1,
            "approved" | "approved_after_manual_reconciliation" => approved += 1,
            _ => other += 1,
        }
    }
    out.push_str(&format!(
        "\nlayers: {pending} pending, {review} awaiting review, {approved} approved, {other} other"
    ));
    if !state.layers.is_empty() {
        out.push('\n');
        for layer in state.layers.iter().take(40) {
            let id = layer.get("layer_id").and_then(Value::as_str).unwrap_or("");
            let index = layer.get("index").and_then(Value::as_u64).unwrap_or(0);
            let color = layer
                .get("color_hex")
                .and_then(Value::as_str)
                .unwrap_or("?");
            let pixels = layer
                .get("pixel_count")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let state_text = layer.get("state").and_then(Value::as_str).unwrap_or("?");
            out.push_str(&format!(
                "  [{}] {} {} px {}{}\n",
                index + 1,
                color,
                pixels,
                state_text,
                if state_text == "awaiting_review" {
                    if let Some(job) = state.last_job.as_deref() {
                        format!(" (job {job})")
                    } else {
                        String::new()
                    }
                } else {
                    let _ = id;
                    String::new()
                }
            ));
        }
        if state.layers.len() > 40 {
            out.push_str(&format!("  ... {} more layers\n", state.layers.len() - 40));
        }
    }

    if review > 0 {
        out.push_str(
            "Next: screenshot the canvas and verify the completed layer, then call \
             autodraw_review {decision:\"approved\"} (or \"rejected\"). AutoDraw will not start \
             the next layer before that review.",
        );
    } else if pending > 0 {
        out.push_str(
            "Next: call autodraw_run {max_layers:1} to select the next color and draw it. \
             The target canvas window must be in the foreground.",
        );
    } else if approved > 0 {
        out.push_str("All prepared layers are approved.");
    }
    out
}

fn autodraw_status(mcp: &mut McpState, args: &Value) -> Result<Vec<Value>, String> {
    let (server, exe, state_dir, tool_count) = {
        let client = mcp.autodraw.client()?;
        (
            client.server().clone(),
            client.exe().to_path_buf(),
            client.state_dir().to_path_buf(),
            client.tool_names().len(),
        )
    };
    let name = server
        .get("serverInfo")
        .and_then(|info| info.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("AutoDraw");
    let version = server
        .get("serverInfo")
        .and_then(|info| info.get("version"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    let mut out = format!(
        "{name} {version} MCP is running ({tool_count} tools).\nexe: {}\nstate: {}",
        exe.display(),
        state_dir.display()
    );
    if let Some(requested) = args.get("session_id").and_then(Value::as_str) {
        mcp.autodraw.session_id = Some(requested.to_string());
    }
    let Some(session) = mcp.autodraw.session_id.clone() else {
        out.push_str(
            "\nNo image session yet. Call autodraw_begin with image_path or image_base64.",
        );
        return Ok(vec![text(out)]);
    };
    let session_state = {
        let client = mcp.autodraw.client()?;
        client.call("autodraw_get_session", json!({ "session_id": session }))?
    };
    ad_store_session(mcp, &session_state);
    out.push('\n');
    out.push_str(&ad_summary(mcp, "Current session:"));
    Ok(vec![text(out)])
}

fn autodraw_run(app: &mut App, mcp: &mut McpState, args: &Value) -> Result<Vec<Value>, String> {
    let has_image = args.get("image_path").and_then(Value::as_str).is_some()
        || args.get("image_base64").and_then(Value::as_str).is_some();
    if mcp.autodraw.session_id.is_none() || has_image {
        ad_begin_inner(app, mcp, args)?;
    }
    let session = mcp
        .autodraw
        .session_id
        .clone()
        .ok_or_else(|| "no AutoDraw session; prepare an image first".to_string())?;
    let max_layers = ad_i64(args, "max_layers", 1, 0, 100)?;
    let auto_approve = args
        .get("auto_approve")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if max_layers != 1 && !auto_approve {
        return Err(
            "AutoDraw requires a review after every layer. Use max_layers:1 and autodraw_review, \
             or set auto_approve:true to record approvals without visual review and continue."
                .to_string(),
        );
    }
    let wait_ms = ad_i64(args, "wait_ms", 60_000, 1_000, 600_000)? as u64;
    let skip_palette = args
        .get("skip_palette")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || args.get("palette").and_then(Value::as_str) == Some("none");

    let mut drawn = 0usize;
    let mut approved = 0usize;
    let mut notes: Vec<String> = Vec::new();

    loop {
        let session_state = ad_refresh_session(mcp, &session)?;
        let mut state = session_state
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if state == "recovery_required" {
            return Err(format!(
                "AutoDraw needs manual reconciliation before it will draw again. Inspect the \
                 canvas, then call autodraw_review with reconcile:true if the interrupted layer \
                 is complete.\n{}",
                ad_json(&session_state)
            ));
        }

        let job_state = session_state
            .get("last_job")
            .and_then(|job| job.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let session_state = if job_state == "drawing" {
            let job = session_state["last_job"]["job_id"]
                .as_str()
                .ok_or_else(|| "AutoDraw reports a drawing job without a job id".to_string())?
                .to_string();
            let progress = ad_wait_job(mcp, &session, &job, wait_ms)?;
            let progress_state = progress.get("state").and_then(Value::as_str).unwrap_or("");
            match progress_state {
                "awaiting_review" => {
                    notes.push(ad_job_note(&progress, mcp));
                    drawn += 1;
                }
                "drawing" => return Ok(vec![text(ad_still_drawing(&progress))]),
                _ => return Err(ad_job_problem(&progress)),
            }
            // The layer record, not the job record, tells whether this job still
            // needs a review.
            let refreshed = ad_refresh_session(mcp, &session)?;
            state = refreshed
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            refreshed
        } else {
            session_state
        };
        let job_state = session_state
            .get("last_job")
            .and_then(|job| job.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");

        // AutoDraw keeps `last_job.state` at "awaiting_review" even after the
        // layer is approved, so approving on the job state alone would retry
        // the same approval forever.
        if state == "awaiting_review" || job_state == "awaiting_review" {
            if let Some(job) = session_state["last_job"]["job_id"].as_str() {
                if !ad_job_reviewed(&session_state, job) {
                    if auto_approve {
                        ad_approve(mcp, &session, job)?;
                        approved += 1;
                        continue;
                    }
                    let progress = session_state
                        .get("last_job")
                        .cloned()
                        .unwrap_or_else(|| json!({ "job_id": job }));
                    return Ok(vec![text(ad_awaiting_review(&progress))]);
                }
            }
        }

        if max_layers != 0 && drawn >= max_layers as usize {
            break;
        }
        if crate::interrupt::requested() {
            return Err(crate::interrupt::STOP_MESSAGE.to_string());
        }

        let Some((index, layer)) = mcp
            .autodraw
            .layers
            .iter()
            .enumerate()
            .find(|(_, layer)| layer.get("state").and_then(Value::as_str) == Some("pending"))
            .map(|(index, layer)| (index, layer.clone()))
        else {
            break;
        };
        let layer_id = layer
            .get("layer_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "AutoDraw returned a layer without an id".to_string())?
            .to_string();
        let color = layer
            .get("color_hex")
            .and_then(Value::as_str)
            .unwrap_or("#000000")
            .to_string();
        let window_id = args
            .get("window_id")
            .and_then(Value::as_i64)
            .or(mcp.autodraw.window_id);
        let window_id = ad_ensure_foreground(mcp, window_id)?;
        ad_validate_canvas_surface(mcp, window_id)?;

        let palette_note = if skip_palette {
            String::new()
        } else {
            ad_select_palette(
                app,
                mcp,
                window_id,
                args,
                &layer,
                index,
                mcp.autodraw.layers.len(),
            )?
        };

        let started = {
            let client = mcp.autodraw.client()?;
            client.call(
                "autodraw_start_layer",
                json!({ "session_id": session, "layer_id": layer_id }),
            )?
        };
        let job = started
            .get("job_id")
            .and_then(Value::as_str)
            .ok_or_else(|| "AutoDraw did not return a job id".to_string())?
            .to_string();
        mcp.autodraw.last_job = Some(job.clone());
        let progress = ad_wait_job(mcp, &session, &job, wait_ms)?;
        let state = progress.get("state").and_then(Value::as_str).unwrap_or("");
        if state == "awaiting_review" {
            drawn += 1;
            let mut note = format!(
                "layer {} {} {} px",
                index + 1,
                color,
                layer
                    .get("pixel_count")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
            );
            if !palette_note.is_empty() {
                note.push_str(&format!(" via {palette_note}"));
            }
            note.push_str(": awaiting review");
            notes.push(note);
            if auto_approve {
                ad_approve(mcp, &session, &job)?;
                approved += 1;
            } else {
                return Ok(vec![text(ad_awaiting_review(&progress))]);
            }
        } else if state == "drawing" {
            return Ok(vec![text(ad_still_drawing(&progress))]);
        } else {
            return Err(ad_job_problem(&progress));
        }
    }

    let _ = ad_refresh_session(mcp, &session)?;
    let mut out =
        format!("AutoDraw finished: {drawn} layer(s) drawn, {approved} approved in this call.\n");
    for note in notes {
        out.push_str(&format!("  {note}\n"));
    }
    out.push_str(&ad_summary(mcp, "Current session:"));
    Ok(vec![text(out)])
}

fn autodraw_review(mcp: &mut McpState, args: &Value) -> Result<Vec<Value>, String> {
    let session = ad_session_arg(mcp, args)?;
    let job = args
        .get("job_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| mcp.autodraw.last_job.clone())
        .ok_or_else(|| "no job_id was supplied and no layer job is known".to_string())?;
    if args
        .get("reconcile")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        ad_apply_review(mcp, &session, &job, "approved", true)?;
        return Ok(vec![text(format!(
            "AutoDraw reconciled job {job} as complete after manual review.\n{}",
            ad_summary(mcp, "Current session:")
        ))]);
    }
    let decision = args
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("approved");
    if decision != "approved" && decision != "rejected" {
        return Err("decision must be \"approved\" or \"rejected\"".to_string());
    }
    ad_apply_review(mcp, &session, &job, decision, false)?;
    Ok(vec![text(format!(
        "AutoDraw recorded {decision} for job {job}.\n{}",
        ad_summary(mcp, "Current session:")
    ))])
}

fn autodraw_cancel(mcp: &mut McpState, args: &Value) -> Result<Vec<Value>, String> {
    let session = ad_session_arg(mcp, args)?;
    let job = args
        .get("job_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| mcp.autodraw.last_job.clone())
        .ok_or_else(|| "no job_id was supplied and no layer job is known".to_string())?;
    let response = {
        let client = mcp.autodraw.client()?;
        client.call(
            "autodraw_cancel",
            json!({ "session_id": session, "job_id": job }),
        )?
    };
    Ok(vec![text(format!(
        "AutoDraw cancellation requested for job {job}: {}",
        ad_json(&response)
    ))])
}

fn autodraw_call(mcp: &mut McpState, args: &Value) -> Result<Vec<Value>, String> {
    let tool = args
        .get("tool")
        .and_then(Value::as_str)
        .ok_or("tool is required")?;
    let inner = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let response = {
        let client = mcp.autodraw.client()?;
        client.call(tool, inner)?
    };
    ad_store_session(mcp, &response);
    Ok(vec![text(ad_json(&response))])
}

fn ad_refresh_session(mcp: &mut McpState, session: &str) -> Result<Value, String> {
    let state = {
        let client = mcp.autodraw.client()?;
        client.call("autodraw_get_session", json!({ "session_id": session }))?
    };
    ad_store_session(mcp, &state);
    Ok(state)
}

fn ad_wait_job(
    mcp: &mut McpState,
    session: &str,
    job: &str,
    wait_ms: u64,
) -> Result<Value, String> {
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    loop {
        if crate::interrupt::requested() {
            ad_cancel_job(mcp, session, job);
            return Err(crate::interrupt::STOP_MESSAGE.to_string());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let slice = remaining.min(Duration::from_millis(900));
        let timeout = slice.as_millis().min(1000) as u64;
        let progress = {
            let client = mcp.autodraw.client()?;
            client.call(
                "autodraw_wait_layer",
                json!({
                    "session_id": session,
                    "job_id": job,
                    "timeout_ms": timeout
                }),
            )?
        };
        let state = progress.get("state").and_then(Value::as_str).unwrap_or("");
        if state != "drawing" || Instant::now() >= deadline {
            return Ok(progress);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// The physical Escape key stops the whole request; AutoDraw is a separate
/// process, so ask it to release the mouse instead of leaving it drawing.
fn ad_cancel_job(mcp: &mut McpState, session: &str, job: &str) {
    if let Ok(client) = mcp.autodraw.client() {
        let _ = client.call(
            "autodraw_cancel",
            json!({ "session_id": session, "job_id": job }),
        );
    }
}

fn ad_approve(mcp: &mut McpState, session: &str, job: &str) -> Result<(), String> {
    ad_apply_review(mcp, session, job, "approved", false)
}

/// Record a review, retrying transient AutoDraw persistence failures. A failed
/// `SaveSession` surfaces as `operation_failed` even though the in-memory state
/// changed, so each attempt is verified through `get_session` instead of
/// assuming the RPC error means nothing happened.
fn ad_apply_review(
    mcp: &mut McpState,
    session: &str,
    job: &str,
    decision: &str,
    reconcile: bool,
) -> Result<(), String> {
    let (tool, arguments) = if reconcile {
        (
            "autodraw_reconcile_layer",
            json!({
                "session_id": session,
                "job_id": job,
                "disposition": "completed_and_reviewed"
            }),
        )
    } else {
        (
            "autodraw_approve_layer",
            json!({
                "session_id": session,
                "job_id": job,
                "decision": decision,
                "review_source": "manual"
            }),
        )
    };
    let mut last_error = String::new();
    for attempt in 0..4 {
        let outcome = {
            let client = mcp.autodraw.client()?;
            client.call(tool, arguments.clone())
        };
        if outcome.is_ok() {
            ad_refresh_session(mcp, session)?;
            return Ok(());
        }
        last_error = outcome.unwrap_err();
        if let Ok(state) = ad_refresh_session(mcp, session) {
            if ad_review_landed(&state, job, decision, reconcile) {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(250 * (attempt + 1)));
    }
    Err(format!(
        "{tool} could not be persisted after 4 attempts: {last_error}"
    ))
}

fn ad_layer_state_for_job<'a>(state: &'a Value, job: &str) -> Option<&'a str> {
    let last = state.get("last_job");
    if last
        .and_then(|last| last.get("job_id"))
        .and_then(Value::as_str)
        != Some(job)
    {
        return None;
    }
    let layer_id = last
        .and_then(|last| last.get("layer_id"))
        .and_then(Value::as_str)?;
    state
        .get("layers")
        .and_then(Value::as_array)?
        .iter()
        .find(|layer| layer.get("layer_id").and_then(Value::as_str) == Some(layer_id))?
        .get("state")?
        .as_str()
}

fn ad_job_reviewed(state: &Value, job: &str) -> bool {
    matches!(
        ad_layer_state_for_job(state, job),
        Some("approved") | Some("approved_after_manual_reconciliation")
    )
}

fn ad_review_landed(state: &Value, job: &str, decision: &str, reconcile: bool) -> bool {
    let expected = if reconcile {
        "approved_after_manual_reconciliation"
    } else {
        decision
    };
    ad_layer_state_for_job(state, job) == Some(expected)
}

fn ad_session_arg(mcp: &McpState, args: &Value) -> Result<String, String> {
    args.get("session_id")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| mcp.autodraw.session_id.clone())
        .ok_or_else(|| "no AutoDraw session; call autodraw_begin first".to_string())
}

fn ad_ensure_foreground(mcp: &mut McpState, requested: Option<i64>) -> Result<i64, String> {
    let window_id = match requested.or(mcp.autodraw.window_id) {
        Some(window) => window,
        None => {
            let canvas = mcp.autodraw.canvas.ok_or_else(|| {
                "cannot verify the drawing surface is in the foreground without a canvas or \
                 window_id"
                    .to_string()
            })?;
            let (x, y) = canvas.center();
            let window =
                sys::window_at_point_skipping(x, y, std::process::id()).ok_or_else(|| {
                    format!("no top-level window was found at the canvas centre ({x}, {y})")
                })?;
            window.id
        }
    };
    mcp.autodraw.window_id = Some(window_id);
    let window = sys::window_by_id_live(window_id)
        .ok_or_else(|| format!("window {window_id} is no longer available"))?;
    if !sys::is_foreground(window.hwnd) {
        sys::activate(window.hwnd).map_err(|error| {
            format!(
                "{error}. Bring the drawing window to the foreground, then retry; AutoDraw \
                 refuses to inject a stroke into an unknown window."
            )
        })?;
    }
    Ok(window_id)
}

/// Refuse to draw when another window covers the image rectangle. AutoDraw
/// injects raw mouse input at canvas + pixel offsets, so an overlapping window
/// would silently receive the strokes (and get dragged).
fn ad_validate_canvas_surface(mcp: &McpState, window_id: i64) -> Result<(), String> {
    let (Some(canvas), width, height) = (
        mcp.autodraw.canvas,
        mcp.autodraw.image_width,
        mcp.autodraw.image_height,
    ) else {
        return Ok(());
    };
    if width <= 0 || height <= 0 {
        return Ok(());
    }
    let width = i32::try_from(width)
        .unwrap_or(canvas.width)
        .min(canvas.width);
    let height = i32::try_from(height)
        .unwrap_or(canvas.height)
        .min(canvas.height);
    let inset = 2.min(width / 2).min(height / 2);
    let left = canvas.x + inset;
    let top = canvas.y + inset;
    let right = canvas.x + width - inset;
    let bottom = canvas.y + height - inset;
    let points = [
        (left, top),
        (right, top),
        (left, bottom),
        (right, bottom),
        (canvas.x + width / 2, canvas.y + height / 2),
    ];
    for (x, y) in points {
        let Some(window) = sys::window_at_point_skipping(x, y, std::process::id()) else {
            return Err(format!(
                "no window was found at ({x}, {y}) inside the drawing area; choose a canvas that \
                 is fully visible on screen"
            ));
        };
        if window.id != window_id {
            return Err(format!(
                "the drawing area ({}, {}) {}x{} is covered by window {} ({}) at ({x}, {y}); \
                 close, move or minimize that window, or choose a canvas inside the drawing window",
                canvas.x, canvas.y, width, height, window.id, window.title
            ));
        }
    }
    Ok(())
}

fn ad_select_palette(
    app: &mut App,
    mcp: &mut McpState,
    window_id: i64,
    args: &Value,
    layer: &Value,
    index: usize,
    total: usize,
) -> Result<String, String> {
    let color = layer
        .get("color_hex")
        .and_then(Value::as_str)
        .unwrap_or("#000000")
        .to_string();
    if args.get("palette_steps").is_some() || args.get("palette_file").is_some() {
        let steps = ad_palette_steps(mcp, args)?
            .ok_or_else(|| "palette_steps or palette_file did not contain a recipe".to_string())?;
        let run = PaletteRun {
            steps: &steps,
            color: &color,
            index,
            total,
        };
        return ad_run_palette_steps(app, mcp, window_id, args, &run);
    }
    match args
        .get("palette")
        .and_then(Value::as_str)
        .unwrap_or("auto")
    {
        "none" => Ok(String::new()),
        "paint_swatches" => ad_paint_swatch(app, mcp, window_id, &color),
        "auto" => {
            if let Some(steps) = ad_palette_steps(mcp, args)? {
                let run = PaletteRun {
                    steps: &steps,
                    color: &color,
                    index,
                    total,
                };
                ad_run_palette_steps(app, mcp, window_id, args, &run)
            } else if ad_is_paint(window_id) {
                ad_paint_swatch(app, mcp, window_id, &color)
            } else {
                Err(
                    "AutoDraw needs a palette recipe for this application. Pass palette_steps \
                     (click/key/type/wait actions that select the layer color) or palette_file, \
                     or use palette:\"paint_swatches\" for MS Paint."
                        .to_string(),
                )
            }
        }
        other => Err(format!(
            "unknown palette mode {other:?}; use auto, paint_swatches, none, or \
             palette_steps"
        )),
    }
}

fn ad_is_paint(window_id: i64) -> bool {
    sys::window_by_id_live(window_id)
        .map(|window| window.exe.to_ascii_lowercase().contains("mspaint"))
        .unwrap_or(false)
}

fn ad_palette_steps(mcp: &mut McpState, args: &Value) -> Result<Option<Vec<Value>>, String> {
    if let Some(steps) = args.get("palette_steps") {
        return ad_steps_from_value(steps).map(Some);
    }
    if let Some(path) = args.get("palette_file").and_then(Value::as_str) {
        return ad_steps_from_file(std::path::Path::new(path)).map(Some);
    }
    if let Some(path) = std::env::var_os("CUA_AUTODRAW_PALETTE") {
        let path = std::path::PathBuf::from(path);
        if path.is_file() {
            return ad_steps_from_file(&path).map(Some);
        }
    }
    let exe = {
        let client = mcp.autodraw.client()?;
        client.exe().to_path_buf()
    };
    let default = exe
        .parent()
        .and_then(std::path::Path::parent)
        .map(|root| root.join("palette.json"));
    if let Some(path) = default {
        if path.is_file() {
            return ad_steps_from_file(&path).map(Some);
        }
    }
    Ok(None)
}

fn ad_steps_from_file(path: &std::path::Path) -> Result<Vec<Value>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("could not read palette recipe {path:?}: {error}"))?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("palette recipe {path:?} is not valid JSON: {error}"))?;
    ad_steps_from_value(&value)
}

fn ad_steps_from_value(value: &Value) -> Result<Vec<Value>, String> {
    let steps = value
        .get("steps")
        .or_else(|| value.get("palette"))
        .unwrap_or(value);
    steps.as_array().cloned().ok_or_else(|| {
        "palette steps must be a JSON array or an object with a steps array".to_string()
    })
}

struct PaletteRun<'a> {
    steps: &'a [Value],
    color: &'a str,
    index: usize,
    total: usize,
}

fn ad_run_palette_steps(
    app: &mut App,
    mcp: &mut McpState,
    window_id: i64,
    args: &Value,
    run: &PaletteRun<'_>,
) -> Result<String, String> {
    let PaletteRun {
        steps,
        color,
        index,
        total,
    } = *run;
    if steps.is_empty() {
        return Ok(String::new());
    }
    let paint = ad_is_paint(window_id);
    let step_delay = ad_i64(
        args,
        "step_delay_ms",
        if paint { 350 } else { 200 },
        0,
        5_000,
    )? as u64;
    let settle = ad_i64(args, "settle_ms", if paint { 500 } else { 300 }, 0, 5_000)? as u64;
    let hex = color.trim_start_matches('#');
    for step in steps {
        if crate::interrupt::requested() {
            return Err(crate::interrupt::STOP_MESSAGE.to_string());
        }
        let action = step
            .get("action")
            .and_then(Value::as_str)
            .ok_or_else(|| "each palette step needs an action".to_string())?;
        match action {
            "click" => {
                ad_require_palette_foreground(mcp, window_id)?;
                let (x, y) = ad_step_point(app, window_id, args, step)?;
                let button = input::MouseButton::parse(step.get("button").and_then(Value::as_str))?;
                let count = step
                    .get("count")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .clamp(1, 3) as u32;
                input::click_at(x, y, button, count)?;
            }
            "move" => {
                ad_require_palette_foreground(mcp, window_id)?;
                let (x, y) = ad_step_point(app, window_id, args, step)?;
                input::move_to(x, y)?;
            }
            "key" => {
                ad_require_palette_foreground(mcp, window_id)?;
                let keys = step
                    .get("keys")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "key steps need a keys string".to_string())?;
                input::press_keys(keys)?;
            }
            "type" => {
                ad_require_palette_foreground(mcp, window_id)?;
                let text = step
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "type steps need a text string".to_string())?;
                let text = ad_bind_placeholders(text, hex, color, index, total);
                input::paste_text(&text)?;
            }
            "wait" => {
                let ms = step
                    .get("ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(250)
                    .min(5_000);
                thread::sleep(Duration::from_millis(ms));
            }
            other => return Err(format!("unknown palette step action: {other}")),
        }
        if step_delay > 0 {
            thread::sleep(Duration::from_millis(step_delay));
        }
    }
    if settle > 0 {
        thread::sleep(Duration::from_millis(settle));
    }
    Ok(format!("{} palette step(s)", steps.len()))
}

fn ad_bind_placeholders(text: &str, hex: &str, color: &str, index: usize, total: usize) -> String {
    text.replace("{hex_nohash}", hex)
        .replace("{hex}", hex)
        .replace("{color}", color)
        .replace("{index}", &(index + 1).to_string())
        .replace("{total}", &total.to_string())
}

fn ad_step_point(
    app: &App,
    window_id: i64,
    args: &Value,
    step: &Value,
) -> Result<(i32, i32), String> {
    let x = step
        .get("x")
        .and_then(Value::as_f64)
        .ok_or_else(|| "palette click/move steps need x and y".to_string())?;
    let y = step
        .get("y")
        .and_then(Value::as_f64)
        .ok_or_else(|| "palette click/move steps need x and y".to_string())?;
    let space = args
        .get("coords")
        .and_then(Value::as_str)
        .unwrap_or("screenshot");
    if space == "screen" {
        Ok((ad_round(x, "palette x")?, ad_round(y, "palette y")?))
    } else {
        app.screenshot_point(window_id, x, y)
    }
}

fn ad_require_palette_foreground(mcp: &mut McpState, window_id: i64) -> Result<(), String> {
    let window = sys::window_by_id_live(window_id)
        .ok_or_else(|| format!("window {window_id} is no longer available"))?;
    if !sys::is_foreground(window.hwnd) {
        return Err(
            "the drawing window lost the foreground while selecting a palette color; palette \
             input was stopped"
                .to_string(),
        );
    }
    mcp.autodraw.window_id = Some(window_id);
    Ok(())
}

fn ad_paint_swatch(
    app: &mut App,
    mcp: &mut McpState,
    window_id: i64,
    color: &str,
) -> Result<String, String> {
    let window_id = ad_ensure_foreground(mcp, Some(window_id))?;
    let found = call_helper(
        app,
        "find_elements",
        &json!({
            "window": { "id": window_id },
            "query": "list item",
            "roles": ["list item"],
            "limit": 100
        }),
    )?;
    let matches = found
        .get("matches")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut candidates: Vec<(i64, String, (u8, u8, u8))> = Vec::new();
    for item in &matches {
        let width = item.get("width").and_then(Value::as_i64).unwrap_or(0);
        let height = item.get("height").and_then(Value::as_i64).unwrap_or(0);
        if !(8..=80).contains(&width) || !(8..=80).contains(&height) {
            continue;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            continue;
        }
        let cx = item.get("center_x").and_then(Value::as_i64).unwrap_or(0) as i32;
        let cy = item.get("center_y").and_then(Value::as_i64).unwrap_or(0) as i32;
        let rgb = sys::pixel_color(cx, cy)
            .or_else(|| ad_static_swatch(&name))
            .unwrap_or((0, 0, 0));
        let index = item.get("index").and_then(Value::as_i64).unwrap_or(-1);
        if index >= 0 {
            candidates.push((index, name, rgb));
        }
    }
    if candidates.is_empty() {
        return Err(
            "Paint's color swatches were not found in the accessibility tree. Open the Colors \
             palette (or press the color picker button) and retry, or pass palette_steps."
                .to_string(),
        );
    }
    let target = autodraw::parse_hex(color).unwrap_or((0, 0, 0));
    let preferred = autodraw::nearest_paint_swatch(color).map(|(name, _)| name);
    let chosen = preferred
        .and_then(|name| candidates.iter().find(|candidate| candidate.1 == name))
        .or_else(|| {
            candidates
                .iter()
                .min_by_key(|candidate| ad_color_distance(candidate.2, target))
        })
        .expect("candidates is not empty");
    call_helper(
        app,
        "click_element",
        &json!({ "window": { "id": window_id }, "element_index": chosen.0 }),
    )?;
    thread::sleep(Duration::from_millis(450));
    Ok(format!("swatch \"{}\" ({})", chosen.1, ad_hex(chosen.2)))
}

fn ad_static_swatch(name: &str) -> Option<(u8, u8, u8)> {
    autodraw::PAINT_SWATCHES
        .iter()
        .find(|(candidate, _)| *candidate == name)
        .map(|(_, rgb)| *rgb)
}

fn ad_color_distance(left: (u8, u8, u8), right: (u8, u8, u8)) -> i32 {
    let dr = i32::from(left.0) - i32::from(right.0);
    let dg = i32::from(left.1) - i32::from(right.1);
    let db = i32::from(left.2) - i32::from(right.2);
    dr * dr + dg * dg + db * db
}

fn ad_hex(rgb: (u8, u8, u8)) -> String {
    format!("#{:02x}{:02x}{:02x}", rgb.0, rgb.1, rgb.2)
}

fn ad_job_note(progress: &Value, mcp: &McpState) -> String {
    let job = progress
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let state = progress.get("state").and_then(Value::as_str).unwrap_or("?");
    let progress_done = progress
        .get("progress")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = progress.get("total").and_then(Value::as_u64).unwrap_or(0);
    let layer = mcp.autodraw.last_job.as_deref().unwrap_or(job);
    format!("job {layer}: {state} ({progress_done}/{total})")
}

fn ad_awaiting_review(progress: &Value) -> String {
    let job = progress
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let done = progress
        .get("progress")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = progress.get("total").and_then(Value::as_u64).unwrap_or(0);
    format!(
        "AutoDraw finished a layer and is awaiting visual review.\njob: {job}\nprogress: {done}/{total}\n\
         Take a screenshot of the canvas and verify the layer, then call \
         autodraw_review {{decision:\"approved\"}} (or \"rejected\"). AutoDraw will not start the \
         next layer until this review is recorded."
    )
}

fn ad_still_drawing(progress: &Value) -> String {
    let job = progress
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let done = progress
        .get("progress")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let total = progress.get("total").and_then(Value::as_u64).unwrap_or(0);
    let percent = if total > 0 {
        (done as f64 / total as f64 * 100.0).round() as u64
    } else {
        0
    };
    format!(
        "AutoDraw is still drawing job {job} ({done}/{total}, {percent}%). Call autodraw_run or \
         autodraw_status again; do not start a new layer."
    )
}

fn ad_job_problem(progress: &Value) -> String {
    let job = progress
        .get("job_id")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let state = progress.get("state").and_then(Value::as_str).unwrap_or("?");
    let error = progress
        .get("error_code")
        .and_then(Value::as_str)
        .unwrap_or("");
    format!(
        "AutoDraw job {job} ended in state {state}{}. Inspect the canvas; if the layer is \
         actually complete, call autodraw_review with reconcile:true. Never replay a partial \
         layer.",
        if error.is_empty() {
            String::new()
        } else {
            format!(" ({error})")
        }
    )
}

fn ad_i64(args: &Value, name: &str, default: i64, min: i64, max: i64) -> Result<i64, String> {
    let value = match args.get(name) {
        Some(value) => value
            .as_i64()
            .ok_or_else(|| format!("{name} must be an integer"))?,
        None => default,
    };
    if value < min || value > max {
        return Err(format!("{name} must be between {min} and {max}"));
    }
    Ok(value)
}

fn ad_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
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
    let capture = stats
        .get("captureMsTotal")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let tree = stats
        .get("treeMsTotal")
        .and_then(Value::as_u64)
        .unwrap_or(0);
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

    out.push_str(&format!(
        "helper time: capture {capture}ms, tree {tree}ms\n"
    ));

    if let Some(last) = stats.get("last") {
        if !last.is_null() {
            out.push_str(&format!(
                "last call: {} {}ms (capture {}ms, tree {}ms, response {}B)\n",
                last.get("method").and_then(Value::as_str).unwrap_or("?"),
                last.get("totalMs").and_then(Value::as_u64).unwrap_or(0),
                last.get("captureMs").and_then(Value::as_u64).unwrap_or(0),
                last.get("treeMs").and_then(Value::as_u64).unwrap_or(0),
                last.get("responseBytes")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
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

fn find_text(found: &Value) -> String {
    let window = found.get("window").cloned().unwrap_or_else(|| json!({}));
    let window_id = window.get("id").and_then(Value::as_i64).unwrap_or(-1);
    let query = found.get("query").and_then(Value::as_str).unwrap_or("");
    let total = found
        .get("total_nodes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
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
        let role = item
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("element");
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

fn window_state_text(state: &Value) -> String {
    let mut out = header_text(state);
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
        tool(
            "autodraw_begin",
            "Prepare an image with the bundled AutoDraw MCP extension. It loads the image, \
             quantizes it into color layers, and optionally maps the target canvas. AutoDraw does \
             the drawing with optimized mouse strokes, unlike drag_path. Provide image_path or \
             image_base64 (data URLs are accepted). Canvas and palette coordinates are \
             screenshot-relative when window_id is set (default), or physical screen pixels with \
             coords='screen'. This call does not draw anything.",
            json!({
                "type": "object",
                "properties": {
                    "image_path": {
                        "type": "string",
                        "description": "Absolute path to a local image (PNG, JPEG, WebP, BMP, GIF, TIFF; up to 20 MiB and 4 megapixels)."
                    },
                    "image_base64": {
                        "type": "string",
                        "description": "Base64 image bytes or a data:image/...;base64 URL. Saved under the AutoDraw state directory."
                    },
                    "image_format": {
                        "type": "string",
                        "description": "Format for raw base64 input: png, jpg, webp, bmp, gif, tiff. Defaults to png."
                    },
                    "color_count": {
                        "type": "integer",
                        "minimum": 2,
                        "maximum": 32,
                        "description": "Number of quantized color layers. Defaults to 8."
                    },
                    "max_side": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 8192,
                        "description": "Downscale the image so its longest side is at most this many pixels before drawing. Time scales with pixel count, so 0.71x the side is roughly 2x faster. 0 disables it."
                    },
                    "window_id": {
                        "type": "integer",
                        "description": "Target drawing window from list_windows. Required to use screenshot-relative canvas coordinates."
                    },
                    "canvas": {
                        "type": "object",
                        "description": "Target drawing area on screen. Must be at least as large as the image. When window_id is set, coordinates are relative to its latest screenshot.",
                        "properties": {
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                            "width": { "type": "number" },
                            "height": { "type": "number" }
                        },
                        "required": ["x", "y", "width", "height"],
                        "additionalProperties": false
                    },
                    "coords": {
                        "type": "string",
                        "enum": ["screenshot", "screen"],
                        "description": "Coordinate space for canvas and palette. Defaults to 'screenshot' when window_id is present, otherwise 'screen'."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "autodraw_run",
            "Draw with AutoDraw. It selects each layer color, starts one layer at a time, and waits \
             for the strokes to finish. AutoDraw requires a review after every layer: leave \
             auto_approve=false to stop at awaiting_review and call autodraw_review after \
             verifying the canvas, or set auto_approve=true to record approval without visual \
             review and continue. max_layers defaults to 1; max_layers=0 draws every pending layer \
             and requires auto_approve=true. If no session exists, pass image_path/image_base64 \
             and the image is prepared first. The target canvas must be in the foreground; the \
             tool refuses to inject strokes into an unknown window.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "AutoDraw session id. Defaults to the current session."
                    },
                    "image_path": { "type": "string", "description": "Prepare this image first if no session exists (or to replace the current one)." },
                    "image_base64": { "type": "string", "description": "Base64 image or data URL; prepares it first." },
                    "image_format": { "type": "string" },
                    "color_count": { "type": "integer", "minimum": 2, "maximum": 32 },
                    "max_side": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 8192,
                        "description": "Downscale a freshly prepared image so its longest side is at most this many pixels. 0 disables it."
                    },
                    "window_id": {
                        "type": "integer",
                        "description": "Target drawing window. It is activated if needed and must own the foreground."
                    },
                    "canvas": {
                        "type": "object",
                        "description": "Target drawing area. Omit when the session already has a canvas.",
                        "properties": {
                            "x": { "type": "number" },
                            "y": { "type": "number" },
                            "width": { "type": "number" },
                            "height": { "type": "number" }
                        },
                        "required": ["x", "y", "width", "height"],
                        "additionalProperties": false
                    },
                    "coords": {
                        "type": "string",
                        "enum": ["screenshot", "screen"],
                        "description": "Coordinate space for canvas and palette coordinates."
                    },
                    "palette": {
                        "type": "string",
                        "enum": ["auto", "paint_swatches", "none"],
                        "description": "Color selection strategy. 'auto' uses palette_steps/palette_file, then Paint swatches when the target is mspaint. 'paint_swatches' finds Paint's accessible color swatches and clicks the nearest one. 'none' assumes the correct color and brush are already selected."
                    },
                    "palette_steps": {
                        "type": "array",
                        "description": "Custom color-selection recipe executed before each layer. Placeholders in text: {hex} (RRGGBB), {color} (#RRGGBB), {index}, {total}. Coordinates use the same coords space. Keep steps slow: Paint can freeze when UI events arrive too quickly.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "action": { "type": "string", "enum": ["click", "move", "key", "type", "wait"] },
                                "x": { "type": "number" },
                                "y": { "type": "number" },
                                "count": { "type": "integer", "minimum": 1, "maximum": 3 },
                                "button": { "type": "string", "enum": ["left", "right", "middle"] },
                                "keys": { "type": "string", "description": "X11-style chord, e.g. Control_L+a." },
                                "text": { "type": "string" },
                                "ms": { "type": "integer", "minimum": 0, "maximum": 5000 }
                            },
                            "required": ["action"],
                            "additionalProperties": false
                        }
                    },
                    "palette_file": {
                        "type": "string",
                        "description": "Path to a JSON recipe (array or {steps:[...]}). Defaults to extensions/autodraw/palette.json or CUA_AUTODRAW_PALETTE."
                    },
                    "max_layers": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 100,
                        "description": "Layers to draw in this call. 1 (default) draws one; 0 draws all pending layers and requires auto_approve=true."
                    },
                    "auto_approve": {
                        "type": "boolean",
                        "description": "Record 'approved' without visual verification after each layer. Required to draw more than one layer. Defaults to false."
                    },
                    "wait_ms": {
                        "type": "integer",
                        "minimum": 1000,
                        "maximum": 600000,
                        "description": "Maximum wait per layer before returning progress. Defaults to 60000."
                    },
                    "skip_palette": {
                        "type": "boolean",
                        "description": "Do not change the color before starting the layer. Defaults to false."
                    },
                    "step_delay_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 5000,
                        "description": "Delay after each palette action. Defaults to 350 ms for Paint and 200 ms otherwise; increase it if Paint is slow."
                    },
                    "settle_ms": {
                        "type": "integer",
                        "minimum": 0,
                        "maximum": 5000,
                        "description": "Delay after the palette recipe before starting the layer. Defaults to 500 ms for Paint and 300 ms otherwise."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "autodraw_status",
            "Return the AutoDraw MCP server version, executable, state directory, current session, \
             layer states and the next recommended step. Starts the bundled server if needed.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "Optional session id to inspect; defaults to the current session."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "autodraw_review",
            "Record the required review of a completed AutoDraw layer. Use decision='approved' \
             after visually verifying the canvas, or decision='rejected'. For an interrupted layer \
             that you confirmed is complete, set reconcile=true to clear recovery_required. \
             AutoDraw never replays a layer.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" },
                    "job_id": {
                        "type": "string",
                        "description": "Layer job id. Defaults to the most recent job."
                    },
                    "decision": {
                        "type": "string",
                        "enum": ["approved", "rejected"],
                        "description": "Review decision. Defaults to approved."
                    },
                    "reconcile": {
                        "type": "boolean",
                        "description": "Reconcile an interrupted/uncertain layer as manually reviewed and complete."
                    }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "autodraw_cancel",
            "Request cancellation of the running AutoDraw layer. AutoDraw also stops on its own \
             Left Alt hotkey (which leaves the layer partial). Cancellation releases the mouse in \
             a finally block; progress may remain uncertain and require reconciliation.",
            json!({
                "type": "object",
                "properties": {
                    "session_id": { "type": "string" },
                    "job_id": { "type": "string", "description": "Defaults to the most recent job." }
                },
                "additionalProperties": false
            }),
        ),
        tool(
            "autodraw_call",
            "Escape hatch for the underlying AutoDraw MCP server: call any autodraw_* tool directly \
             with its native arguments (for example set_canvas, get_layer, list_layers, get_session \
             or reconcile_layer). Prefer autodraw_begin/run/review for normal drawing.",
            json!({
                "type": "object",
                "properties": {
                    "tool": {
                        "type": "string",
                        "enum": [
                            "autodraw_load_image",
                            "autodraw_prepare_image",
                            "autodraw_list_layers",
                            "autodraw_get_layer",
                            "autodraw_set_canvas",
                            "autodraw_start_layer",
                            "autodraw_get_progress",
                            "autodraw_wait_layer",
                            "autodraw_approve_layer",
                            "autodraw_reconcile_layer",
                            "autodraw_cancel",
                            "autodraw_get_session"
                        ]
                    },
                    "arguments": {
                        "type": "object",
                        "description": "Native arguments for the AutoDraw tool."
                    }
                },
                "required": ["tool"],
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
    fn binds_palette_placeholders() {
        assert_eq!(
            ad_bind_placeholders(
                "color {color} hex {hex} raw {hex_nohash}",
                "ff8000",
                "#ff8000",
                0,
                4
            ),
            "color #ff8000 hex ff8000 raw ff8000"
        );
        assert_eq!(
            ad_bind_placeholders("layer {index}/{total}", "000000", "#000000", 2, 5),
            "layer 3/5"
        );
    }

    #[test]
    fn reviewed_job_detection_ignores_job_state() {
        let state = json!({
            "last_job": { "job_id": "j1", "layer_id": "l1", "state": "awaiting_review" },
            "layers": [{ "layer_id": "l1", "state": "approved" }]
        });
        assert!(ad_job_reviewed(&state, "j1"));
        assert!(!ad_job_reviewed(&state, "j2"));
        let pending = json!({
            "last_job": { "job_id": "j1", "layer_id": "l1", "state": "awaiting_review" },
            "layers": [{ "layer_id": "l1", "state": "awaiting_review" }]
        });
        assert!(!ad_job_reviewed(&pending, "j1"));
    }

    #[test]
    fn review_landing_tracks_persisted_states() {
        let approved = json!({
            "last_job": { "job_id": "j1", "layer_id": "l1", "state": "awaiting_review" },
            "layers": [
                { "layer_id": "l0", "state": "approved" },
                { "layer_id": "l1", "state": "approved" }
            ]
        });
        assert!(ad_review_landed(&approved, "j1", "approved", false));
        assert!(!ad_review_landed(&approved, "j2", "approved", false));
        assert!(!ad_review_landed(&approved, "j1", "approved", true));

        let reconciled = json!({
            "last_job": { "job_id": "j1", "layer_id": "l1" },
            "layers": [{ "layer_id": "l1", "state": "approved_after_manual_reconciliation" }]
        });
        assert!(ad_review_landed(&reconciled, "j1", "approved", true));
        assert!(!ad_review_landed(&reconciled, "j1", "approved", false));
    }

    #[test]
    fn accepts_palette_recipes_in_both_shapes() {
        let array = json!([{ "action": "wait", "ms": 10 }]);
        assert_eq!(ad_steps_from_value(&array).unwrap().len(), 1);

        let wrapped = json!({ "steps": [{ "action": "click", "x": 1, "y": 2 }] });
        assert_eq!(ad_steps_from_value(&wrapped).unwrap().len(), 1);

        let named =
            json!({ "name": "example", "palette": [{ "action": "key", "keys": "Return" }] });
        assert_eq!(ad_steps_from_value(&named).unwrap().len(), 1);

        assert!(ad_steps_from_value(&json!({ "steps": 3 })).is_err());
    }

    #[test]
    fn canvas_reports_an_image_too_large_for_it() {
        let args = json!({
            "canvas": { "x": 0, "y": 0, "width": 40, "height": 30 },
            "coords": "screen"
        });
        let error = ad_canvas_from_args(&App::new(), &args, None, 64, 48).unwrap_err();
        assert!(error.contains("at least as large as the image"), "{error}");
    }

    #[test]
    fn canvas_screen_coordinates_do_not_need_a_screenshot() {
        let args = json!({
            "canvas": { "x": 10, "y": 20, "width": 64, "height": 48 },
            "coords": "screen"
        });
        let canvas = ad_canvas_from_args(&App::new(), &args, None, 64, 48)
            .unwrap()
            .unwrap();
        assert_eq!(canvas.x, 10);
        assert_eq!(canvas.y, 20);
        assert_eq!(canvas.center(), (42, 44));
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
