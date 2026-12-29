//! Wire protocol shared with the Codex computer-use client.
//!
//! The helper reads newline-delimited JSON requests from stdin and writes
//! newline-delimited JSON responses to stdout:
//!
//! ```text
//! -> {"id":1,"method":"list_windows","params":{},"meta":{"x-oai-cua-request-budget-ms":10000}}
//! <- {"id":1,"ok":true,"result":[...]}
//! <- {"id":1,"ok":false,"error":"..."}
//! ```
//!
//! `meta` is optional. The observed budget key is `x-oai-cua-request-budget-ms`.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Deserialize)]
pub struct Request {
    #[serde(default)]
    pub id: Option<u64>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    #[serde(default)]
    pub meta: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(rename = "approvalRequest", skip_serializing_if = "Option::is_none")]
    pub approval_request: Option<Value>,
}

impl Response {
    pub fn ok(id: u64, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
            approval_request: None,
        }
    }

    pub fn err(id: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(error.into()),
            approval_request: None,
        }
    }
}

/// A targetable top-level window.
#[derive(Debug, Clone, Serialize)]
pub struct Window {
    pub app: String,
    pub id: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// One bounded screenshot returned by `get_window_state`.
#[derive(Debug, Clone, Serialize)]
pub struct Screenshot {
    pub id: String,
    #[serde(rename = "zIndex")]
    pub z_index: i64,
    pub url: String,
    #[serde(rename = "originX")]
    pub origin_x: i64,
    #[serde(rename = "originY")]
    pub origin_y: i64,
    pub width: i64,
    pub height: i64,
    /// Extension: fraction of thumbnail cells that changed since the previous
    /// capture of this window. Ignored by the Codex client.
    #[serde(rename = "visualChange", skip_serializing_if = "Option::is_none")]
    pub visual_change: Option<f32>,
    /// Stable fingerprint of the fine-grained perceptual signature.
    #[serde(rename = "visualHash", skip_serializing_if = "Option::is_none")]
    pub visual_hash: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AccessibilityState {
    pub tree: String,
    #[serde(rename = "focused_element", skip_serializing_if = "Option::is_none")]
    pub focused_element: Option<String>,
    #[serde(rename = "selected_text", skip_serializing_if = "Option::is_none")]
    pub selected_text: Option<String>,
    #[serde(rename = "selected_elements", skip_serializing_if = "Option::is_none")]
    pub selected_elements: Option<Vec<String>>,
    #[serde(rename = "document_text", skip_serializing_if = "Option::is_none")]
    pub document_text: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowState {
    pub window: Window,
    pub screenshots: Vec<Screenshot>,
    pub accessibility: Option<AccessibilityState>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppEntry {
    pub id: String,
    #[serde(rename = "displayName", skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub windows: Vec<Window>,
    #[serde(rename = "isRunning", skip_serializing_if = "Option::is_none")]
    pub is_running: Option<bool>,
}

/// Parsed helper arguments.
#[derive(Debug, Default)]
pub struct Args {
    pub parent_pid: Option<u32>,
    pub system_cursor_manager: bool,
    pub previous_notify: Option<String>,
    pub help: bool,
    pub version: bool,
    pub mcp: bool,
}

pub fn parse_args() -> Args {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--parent-pid" => {
                if let Some(value) = it.next() {
                    args.parent_pid = value.parse().ok();
                }
            }
            "--system-cursor-manager" => args.system_cursor_manager = true,
            "--previous-notify" => args.previous_notify = it.next(),
            "-h" | "--help" => args.help = true,
            "-V" | "--version" => args.version = true,
            "--mcp" => args.mcp = true,
            _ => {}
        }
    }
    args
}

fn obj(params: &Value) -> Option<&Map<String, Value>> {
    params.as_object()
}

pub fn arg_str(params: &Value, key: &str) -> Option<String> {
    obj(params)
        .and_then(|o| o.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub fn req_str(params: &Value, key: &str) -> Result<String, String> {
    arg_str(params, key).ok_or_else(|| format!("{key} is required"))
}

pub fn arg_i64(params: &Value, key: &str) -> Option<i64> {
    obj(params).and_then(|o| o.get(key)).and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_u64().and_then(|n| i64::try_from(n).ok()))
            .or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.round() as i64)
            })
    })
}

pub fn arg_f64(params: &Value, key: &str) -> Option<f64> {
    obj(params).and_then(|o| o.get(key)).and_then(Value::as_f64)
}

pub fn arg_bool(params: &Value, key: &str) -> Option<bool> {
    obj(params)
        .and_then(|o| o.get(key))
        .and_then(Value::as_bool)
}

pub fn req_i64(params: &Value, key: &str) -> Result<i64, String> {
    arg_i64(params, key).ok_or_else(|| format!("{key} is required"))
}

pub fn req_f64(params: &Value, key: &str) -> Result<f64, String> {
    arg_f64(params, key).ok_or_else(|| format!("{key} is required"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn reads_typed_arguments() {
        let params = json!({ "text": "hi", "count": 3, "ratio": 1.5, "flag": true });
        assert_eq!(arg_str(&params, "text").as_deref(), Some("hi"));
        assert_eq!(arg_i64(&params, "count"), Some(3));
        assert_eq!(arg_i64(&params, "ratio"), Some(2));
        assert_eq!(arg_f64(&params, "ratio"), Some(1.5));
        assert_eq!(arg_bool(&params, "flag"), Some(true));
        assert_eq!(arg_str(&params, "missing"), None);
        assert!(req_str(&params, "missing").is_err());
        assert!(req_i64(&params, "missing").is_err());
    }

    #[test]
    fn serializes_success_and_error_envelopes() {
        let ok = serde_json::to_value(Response::ok(7, json!({ "a": 1 }))).unwrap();
        assert_eq!(ok, json!({ "id": 7, "ok": true, "result": { "a": 1 } }));
        let err = serde_json::to_value(Response::err(8, "boom")).unwrap();
        assert_eq!(err, json!({ "id": 8, "ok": false, "error": "boom" }));
    }

    #[test]
    fn serializes_click_outcome_as_json_lines_object() {
        let line = serde_json::to_string(&Response::ok(
            9,
            json!({ "method": "mouse", "changed": true }),
        ))
        .unwrap();
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            response,
            json!({ "id": 9, "ok": true, "result": { "method": "mouse", "changed": true } })
        );
    }
}
