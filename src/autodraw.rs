//! AutoDraw MCP extension.
//!
//! The bundled `AutoDraw.exe` ships a real MCP stdio server that quantizes an
//! image into color layers and injects the mouse strokes itself. This module
//! supervises that child process and exposes a small client the computer-use
//! MCP server can drive.
//!
//! AutoDraw deliberately does not choose colors: the caller must select the
//! layer color and brush in the target drawing application before each
//! `autodraw_start_layer` call. That is why the high-level tools live in
//! `mcp.rs` (they can also drive the mouse and the accessibility tree) while
//! this module only speaks JSON-RPC.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// Every tool the bundled AutoDraw MCP server implements.
pub const TOOLS: &[&str] = &[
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
    "autodraw_get_session",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Canvas {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Canvas {
    pub fn center(&self) -> (i32, i32) {
        (self.x + self.width / 2, self.y + self.height / 2)
    }
}

/// Mouse timing AutoDraw uses while drawing. `gap_ms` is the pause between
/// disconnected strokes and `pixel_ms` the pause after each pixel of a
/// continuous one. AutoDraw reads them once at startup, so changing them means
/// restarting the helper process.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Speed {
    pub gap_ms: f64,
    pub pixel_ms: f64,
}

impl Speed {
    /// Desktop paint apps keep up with this; verified in Paint.
    pub const FAST: Speed = Speed {
        gap_ms: 2.0,
        pixel_ms: 0.5,
    };
    /// Safe default: still fast, but leaves the target room to catch up.
    pub const BALANCED: Speed = Speed {
        gap_ms: 12.0,
        pixel_ms: 2.0,
    };
    /// Games and engines that drop input when strokes arrive too fast.
    pub const CAREFUL: Speed = Speed {
        gap_ms: 40.0,
        pixel_ms: 6.0,
    };

    pub fn preset(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "fast" => Some(Self::FAST),
            "balanced" | "default" => Some(Self::BALANCED),
            "careful" | "slow" => Some(Self::CAREFUL),
            _ => None,
        }
    }

    /// Timing from AUTODRAW_GAP_MS/AUTODRAW_PIXEL_MS, when both are set.
    pub fn from_env() -> Option<Self> {
        let parse = |name: &str| {
            std::env::var(name)
                .ok()
                .and_then(|raw| raw.trim().parse::<f64>().ok())
                .filter(|value| value.is_finite() && *value >= 0.0)
        };
        Some(Self {
            gap_ms: parse("AUTODRAW_GAP_MS")?,
            pixel_ms: parse("AUTODRAW_PIXEL_MS")?,
        })
    }

    pub fn describe(&self) -> String {
        format!("gap {} ms, pixel {} ms", self.gap_ms, self.pixel_ms)
    }
}

/// Per-connection AutoDraw state. The MCP server is single threaded, so a
/// plain owned client is enough.
#[derive(Default)]
pub struct Integration {
    pub client: Option<Client>,
    pub session_id: Option<String>,
    pub image_width: i64,
    pub image_height: i64,
    pub canvas: Option<Canvas>,
    pub window_id: Option<i64>,
    pub last_job: Option<String>,
    pub layers: Vec<Value>,
    /// Speed requested by the caller. `None` means "whatever the helper
    /// inherits from the environment".
    pub requested_speed: Option<Speed>,
}

impl Integration {
    /// Forget everything tied to the previous image while keeping the running
    /// MCP server. Called when a new session id appears.
    pub fn reset_session(&mut self) {
        self.session_id = None;
        self.image_width = 0;
        self.image_height = 0;
        self.canvas = None;
        self.window_id = None;
        self.last_job = None;
        self.layers.clear();
    }

    pub fn client(&mut self) -> Result<&mut Client, String> {
        if self.client.is_none() {
            // Nobody asked for a specific timing: honour the environment, then
            // fall back to balanced so the helper is never left at AutoDraw's
            // 250 ms inter-stroke default.
            let speed = self
                .requested_speed
                .or_else(Speed::from_env)
                .or(Some(Speed::BALANCED));
            self.client = Some(Client::start_with(speed)?);
        }
        Ok(self.client.as_mut().expect("client was just created"))
    }

    /// Timing the running helper reported, when its build reports it.
    pub fn speed(&self) -> Option<Speed> {
        self.client.as_ref().and_then(|client| client.speed)
    }

    /// Restart the helper so it starts with another timing. Returns whether a
    /// restart was needed; the next `client()` call spawns the new process.
    pub fn request_speed(&mut self, speed: Option<Speed>) -> bool {
        if speed.is_none() || speed == self.requested_speed {
            return false;
        }
        self.client = None;
        self.requested_speed = speed;
        true
    }
}

pub struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<Value>,
    next_id: u64,
    exe: PathBuf,
    state_dir: PathBuf,
    server: Value,
    tool_names: Vec<String>,
    speed: Option<Speed>,
    logs: Arc<Mutex<VecDeque<String>>>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    _job: KillOnClose,
}

/// A Windows job object that kills AutoDraw if the MCP server dies without
/// running its destructors. Without it, a force-killed server can leave an
/// orphaned AutoDraw mid-layer, still injecting mouse input.
struct KillOnClose(Option<windows::Win32::Foundation::HANDLE>);

impl KillOnClose {
    fn new() -> Self {
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        unsafe {
            let Ok(job) = CreateJobObjectW(None, None) else {
                return Self(None);
            };
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let configured = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if configured.is_err() {
                let _ = windows::Win32::Foundation::CloseHandle(job);
                return Self(None);
            }
            Self(Some(job))
        }
    }

    fn assign(&self, child: &Child) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        if let Some(job) = self.0 {
            unsafe {
                let _ = AssignProcessToJobObject(job, HANDLE(child.as_raw_handle()));
            }
        }
    }
}

impl Drop for KillOnClose {
    fn drop(&mut self) {
        if let Some(job) = self.0.take() {
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(job);
            }
        }
    }
}

impl Client {
    pub fn start_with(speed: Option<Speed>) -> Result<Self, String> {
        let exe = locate_exe()?;
        let state_dir = state_dir()?;
        Self::spawn(exe, state_dir, speed)
    }

    pub fn spawn(exe: PathBuf, state_dir: PathBuf, speed: Option<Speed>) -> Result<Self, String> {
        std::fs::create_dir_all(&state_dir).map_err(|error| {
            format!("could not create AutoDraw state directory {state_dir:?}: {error}")
        })?;
        let mut command = Command::new(&exe);
        command
            .arg("--mcp")
            .arg("--mcp-state-dir")
            .arg(&state_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(speed) = speed {
            command
                .env("AUTODRAW_GAP_MS", speed.gap_ms.to_string())
                .env("AUTODRAW_PIXEL_MS", speed.pixel_ms.to_string());
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // 0x08000000 = CREATE_NO_WINDOW. AutoDraw is a GUI app and hides its
            // own window in --mcp mode; this also keeps a console from flashing.
            command.creation_flags(0x0800_0000);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("could not launch AutoDraw MCP ({exe:?}): {error}"))?;
        let job = KillOnClose::new();
        job.assign(&child);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "AutoDraw MCP stdin was not piped".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "AutoDraw MCP stdout was not piped".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "AutoDraw MCP stderr was not piped".to_string())?;

        let (tx, rx) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("autodraw-stdout".to_string())
            .spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if line.trim().is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(&line) {
                        Ok(value) => {
                            if tx.send(value).is_err() {
                                break;
                            }
                        }
                        Err(_) => eprintln!("[autodraw] non-JSON stdout: {line}"),
                    }
                }
            })
            .map_err(|error| format!("could not start the AutoDraw stdout reader: {error}"))?;

        let logs = Arc::new(Mutex::new(VecDeque::<String>::new()));
        let stderr_logs = logs.clone();
        let stderr_thread = std::thread::Builder::new()
            .name("autodraw-stderr".to_string())
            .spawn(move || {
                for line in BufReader::new(stderr).lines() {
                    let Ok(line) = line else { break };
                    let line = line.trim_end().to_string();
                    if line.is_empty() {
                        continue;
                    }
                    eprintln!("[autodraw] {line}");
                    if let Ok(mut logs) = stderr_logs.lock() {
                        if logs.len() >= 40 {
                            logs.pop_front();
                        }
                        logs.push_back(line);
                    }
                }
            })
            .map_err(|error| format!("could not start the AutoDraw stderr reader: {error}"))?;

        let mut client = Self {
            child,
            stdin: Some(stdin),
            rx,
            next_id: 1,
            exe,
            state_dir,
            server: json!({}),
            tool_names: Vec::new(),
            speed: None,
            logs,
            reader: Some(reader),
            stderr: Some(stderr_thread),
            _job: job,
        };

        let initialized = client.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {
                    "name": "codex-computer-use-rs",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
            Duration::from_secs(90),
        )?;
        client.server = initialized;
        // Builds that honour the overrides report the timing they ended up
        // using; older builds omit it and silently keep their own defaults.
        client.speed = client
            .server
            .get("serverInfo")
            .and_then(|info| info.get("speed"))
            .and_then(|speed| {
                Some(Speed {
                    gap_ms: speed.get("gap_ms")?.as_f64()?,
                    pixel_ms: speed.get("pixel_ms")?.as_f64()?,
                })
            });
        client.notify("notifications/initialized", json!({}))?;
        let listed = client.request("tools/list", json!({}), Duration::from_secs(30))?;
        if let Some(tools) = listed.get("tools").and_then(Value::as_array) {
            client.tool_names = tools
                .iter()
                .filter_map(|tool| tool.get("name").and_then(Value::as_str))
                .map(ToOwned::to_owned)
                .collect();
        }
        Ok(client)
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn server(&self) -> &Value {
        &self.server
    }

    pub fn tool_names(&self) -> &[String] {
        &self.tool_names
    }

    pub fn call(&mut self, tool: &str, arguments: Value) -> Result<Value, String> {
        if !TOOLS.contains(&tool) {
            return Err(format!("unknown AutoDraw MCP tool: {tool}"));
        }
        let response = self.request(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
            Duration::from_secs(90),
        )?;
        if response.get("isError").and_then(Value::as_bool) == Some(true) {
            let message = response
                .get("content")
                .and_then(Value::as_array)
                .and_then(|content| content.first())
                .and_then(|block| block.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("AutoDraw reported an error");
            return Err(format!("{tool}: {message}"));
        }
        if let Some(value) = response.get("structuredContent") {
            return Ok(value.clone());
        }
        if let Some(text) = response
            .get("content")
            .and_then(Value::as_array)
            .and_then(|content| content.first())
            .and_then(|block| block.get("text"))
            .and_then(Value::as_str)
        {
            if let Ok(value) = serde_json::from_str::<Value>(text) {
                return Ok(value);
            }
            return Ok(json!({ "text": text }));
        }
        Ok(response)
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<(), String> {
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        }))
    }

    fn request(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))?;
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "AutoDraw MCP did not answer {method} within {} ms{}",
                    timeout.as_millis(),
                    self.log_tail()
                ));
            }
            match self.rx.recv_timeout(remaining) {
                Ok(message) => {
                    if message.get("id").and_then(Value::as_u64) != Some(id) {
                        // Notification or a late response to a timed-out call.
                        continue;
                    }
                    if let Some(error) = message.get("error") {
                        let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
                        let text = error
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown error");
                        return Err(format!("AutoDraw MCP {method} failed ({code}): {text}"));
                    }
                    return Ok(message.get("result").cloned().unwrap_or(Value::Null));
                }
                Err(RecvTimeoutError::Timeout) => {
                    return Err(format!(
                        "AutoDraw MCP did not answer {method} within {} ms{}",
                        timeout.as_millis(),
                        self.log_tail()
                    ));
                }
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(format!(
                        "AutoDraw MCP exited while answering {method}{}",
                        self.log_tail()
                    ));
                }
            }
        }
    }

    fn write_frame(&mut self, frame: &Value) -> Result<(), String> {
        let line = serde_json::to_string(frame)
            .map_err(|error| format!("could not encode an AutoDraw MCP frame: {error}"))?;
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "AutoDraw MCP stdin is closed".to_string())?;
        stdin
            .write_all(line.as_bytes())
            .and_then(|_| stdin.write_all(b"\n"))
            .and_then(|_| stdin.flush())
            .map_err(|error| {
                format!(
                    "could not write to AutoDraw MCP: {error}{}",
                    self.log_tail()
                )
            })
    }

    fn log_tail(&self) -> String {
        let Ok(logs) = self.logs.lock() else {
            return String::new();
        };
        if logs.is_empty() {
            return String::new();
        }
        let tail = logs
            .iter()
            .rev()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join(" | ");
        format!(" (AutoDraw stderr: {tail})")
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Closing stdin makes AutoDraw stop its ServeAsync loop, cancel an active
        // layer and release the mouse in its finally block before exiting.
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.flush();
            drop(stdin);
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut exited = false;
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => {
                    exited = true;
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }
        if !exited {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if let Some(stderr) = self.stderr.take() {
            let _ = stderr.join();
        }
    }
}

/// Locate the bundled AutoDraw MCP runtime.
pub fn locate_exe() -> Result<PathBuf, String> {
    if let Some(explicit) = std::env::var_os("CUA_AUTODRAW_EXE") {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Ok(path);
        }
        return Err(format!(
            "CUA_AUTODRAW_EXE points to {path:?}, but that file does not exist"
        ));
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
            if let Some(parent) = dir.parent() {
                roots.push(parent.to_path_buf());
                if let Some(grandparent) = parent.parent() {
                    roots.push(grandparent.to_path_buf());
                }
            }
        }
    }
    roots.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }

    for root in roots {
        // runtime-fast is the same AutoDraw build with the 1 ms timer, high
        // process priority and AUTODRAW_*GAP timing overrides applied. Prefer
        // it when it has been built, so every MCP client gets the fast path.
        for relative in [
            "extensions/autodraw/runtime-fast/AutoDraw.exe",
            "extensions/autodraw/runtime/AutoDraw.exe",
            "extensions/autodraw/AutoDraw.exe",
            "AutoDraw.exe",
        ] {
            let candidate = root.join(relative);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }

    Err(
        "AutoDraw MCP runtime not found. Run extensions/autodraw/sync-runtime.ps1 or set \
         CUA_AUTODRAW_EXE to extensions\\autodraw\\runtime\\AutoDraw.exe."
            .to_string(),
    )
}

/// Per-server state directory. AutoDraw persists sessions there; keeping one
/// directory per process prevents two MCP clients from fighting over
/// `active-session.txt`. Set CUA_AUTODRAW_STATE_DIR to share/resume instead.
pub fn state_dir() -> Result<PathBuf, String> {
    if let Some(explicit) = std::env::var_os("CUA_AUTODRAW_STATE_DIR") {
        let path = PathBuf::from(explicit);
        std::fs::create_dir_all(&path).map_err(|error| {
            format!("could not create CUA_AUTODRAW_STATE_DIR {path:?}: {error}")
        })?;
        return Ok(path);
    }
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    Ok(base
        .join("codex-computer-use-rs")
        .join("autodraw")
        .join(format!("session-{}", std::process::id())))
}

/// Downscale a source image so AutoDraw has fewer pixels to draw. Time scales
/// with pixel count, so a 0.71x side is roughly 2x faster.
pub fn resize_for_speed(
    state_dir: &Path,
    source: &Path,
    max_side: u32,
) -> Result<Option<(PathBuf, u32, u32)>, String> {
    if max_side == 0 {
        return Ok(None);
    }
    let bytes = std::fs::read(source)
        .map_err(|error| format!("could not read {source:?} for max_side: {error}"))?;
    let image = image::load_from_memory(&bytes).map_err(|error| {
        format!(
            "could not decode {source:?} to apply max_side ({error}); supported formats are PNG \
             and JPEG when resizing"
        )
    })?;
    let (width, height) = (image.width(), image.height());
    let longest = width.max(height);
    if longest <= max_side {
        return Ok(None);
    }
    let scale = f64::from(max_side) / f64::from(longest);
    let new_width = ((f64::from(width) * scale).round() as u32).max(1);
    let new_height = ((f64::from(height) * scale).round() as u32).max(1);
    // AutoDraw removes alpha with its own background color, which turns a
    // transparent PNG black. Flatten onto white, matching the Paint canvas.
    let rgba = image.to_rgba8();
    let mut flattened = image::RgbImage::new(rgba.width(), rgba.height());
    for (source, target) in rgba.pixels().zip(flattened.pixels_mut()) {
        let alpha = u16::from(source.0[3]);
        let blend = |channel: u8| -> u8 {
            ((u16::from(channel) * alpha + 255 * (255 - alpha)) / 255) as u8
        };
        *target = image::Rgb([blend(source.0[0]), blend(source.0[1]), blend(source.0[2])]);
    }
    let resized = image::DynamicImage::ImageRgb8(flattened).resize_exact(
        new_width,
        new_height,
        image::imageops::FilterType::Triangle,
    );
    let directory = state_dir.join("uploads");
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
    let path = directory.join(format!(
        "{:016x}-{}x{}.png",
        fnv1a(&bytes) ^ u64::from(max_side),
        new_width,
        new_height
    ));
    resized
        .save_with_format(&path, image::ImageFormat::Png)
        .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    Ok(Some((path, new_width, new_height)))
}

/// Stable, content-addressed file name for an image supplied as base64.
pub fn upload_path(state_dir: &Path, bytes: &[u8], extension: &str) -> Result<PathBuf, String> {
    let extension = sanitize_extension(extension);
    let directory = state_dir.join("uploads");
    std::fs::create_dir_all(&directory)
        .map_err(|error| format!("could not create {}: {error}", directory.display()))?;
    let path = directory.join(format!("{:016x}.{extension}", fnv1a(bytes)));
    if !path.is_file() {
        std::fs::write(&path, bytes)
            .map_err(|error| format!("could not write {}: {error}", path.display()))?;
    }
    Ok(path)
}

pub fn sanitize_extension(value: &str) -> &str {
    match value
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "jpg" | "jpeg" => "jpg",
        "webp" => "webp",
        "bmp" => "bmp",
        "gif" => "gif",
        "tif" | "tiff" => "tiff",
        _ => "png",
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_extensions() {
        assert_eq!(sanitize_extension("JPEG"), "jpg");
        assert_eq!(sanitize_extension(".webp"), "webp");
        assert_eq!(sanitize_extension("exe"), "png");
    }

    #[test]
    fn uploads_are_content_addressed_and_reused() {
        let root = std::env::temp_dir().join(format!("cua-autodraw-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let first = upload_path(&root, b"\x89PNG\r\n\x1a\nfakepixels", "PNG").unwrap();
        let second = upload_path(&root, b"\x89PNG\r\n\x1a\nfakepixels", ".png").unwrap();
        assert_eq!(first, second);
        assert_eq!(first.extension().unwrap(), "png");
        assert_eq!(
            std::fs::read(&first).unwrap(),
            b"\x89PNG\r\n\x1a\nfakepixels"
        );

        let other = upload_path(&root, b"\x89PNG\r\n\x1a\nother", "png").unwrap();
        assert_ne!(first, other);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resizing_keeps_aspect_and_writes_png() {
        let root = std::env::temp_dir().join(format!("cua-autodraw-resize-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("source.png");
        let image = image::RgbImage::from_pixel(100, 50, image::Rgb([0x12, 0x34, 0x56]));
        image.save(&source).unwrap();

        let (path, width, height) = resize_for_speed(&root, &source, 25).unwrap().unwrap();
        assert_eq!((width, height), (25, 13));
        let decoded = image::open(&path).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (25, 13));

        assert!(resize_for_speed(&root, &source, 500).unwrap().is_none());
        assert!(resize_for_speed(&root, &source, 0).unwrap().is_none());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resizing_flattens_transparency_onto_white() {
        let root = std::env::temp_dir().join(format!("cua-autodraw-alpha-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let source = root.join("alpha.png");
        let mut image = image::RgbaImage::new(20, 20);
        image.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
        image.save(&source).unwrap();

        let (path, width, height) = resize_for_speed(&root, &source, 10).unwrap().unwrap();
        assert_eq!((width, height), (10, 10));
        let decoded = image::open(&path).unwrap().to_rgba8();
        assert_eq!(decoded.get_pixel(9, 9).0, [255, 255, 255, 255]);
        assert_eq!(decoded.get_pixel(0, 0).0[3], 255);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resetting_a_session_keeps_the_client_slot() {
        let mut integration = Integration {
            session_id: Some("abc".to_string()),
            canvas: Some(Canvas {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            }),
            window_id: Some(99),
            requested_speed: None,
            last_job: Some("job".to_string()),
            layers: vec![json!({ "layer_id": "l" })],
            image_width: 10,
            image_height: 20,
            client: None,
        };
        integration.reset_session();
        assert!(integration.session_id.is_none());
        assert!(integration.canvas.is_none());
        assert!(integration.window_id.is_none());
        assert!(integration.last_job.is_none());
        assert!(integration.layers.is_empty());
        assert_eq!(integration.image_width, 0);
        assert_eq!(integration.image_height, 0);
    }
}
