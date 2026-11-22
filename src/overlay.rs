//! "Codex is using your computer" status pill and synthetic-cursor halo.
//!
//! Mirrors the shipped helper's overlay: a click-through, topmost, per-pixel
//! alpha window drawn with Direct2D/DirectWrite, plus a ring that follows the
//! cursor while an operation is in flight. The overlay appears when a request
//! starts, lingers briefly after it finishes, and fades out.
//!
//! Everything runs on a dedicated thread with a message pump. Rendering
//! failures are logged to stderr and never affect the protocol.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_numerics::Vector2;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{D2D1_GRADIENT_STOP,
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1CreateFactory, ID2D1Factory, ID2D1RenderTarget, D2D1_DRAW_TEXT_OPTIONS_NONE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
    D2D1_GAMMA_2_2, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
    D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_METRICS,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC, SelectObject,
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, DIB_RGB_COLORS,
    HBITMAP, HDC,
};
use windows::Win32::Graphics::Imaging::{
    IWICBitmap, IWICImagingFactory, CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA,
    WICBitmapCacheOnDemand, WICBitmapLockWrite, WICRect,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos, PeekMessageW,
    RegisterClassW, SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow, HWND_TOPMOST,
    MSG, PM_REMOVE, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const DEFAULT_HOLD_MS: u64 = 20_000;
const MIN_VISIBLE: Duration = Duration::from_millis(1500);
const FADE_IN: f32 = 0.18;
const FADE_OUT: f32 = 0.30;
const GLOW: f32 = 10.0;
const PILL_HEIGHT: f32 = 38.0;
const HALO_DIP: f32 = 64.0;

static LAST_ACTIVITY_MS: AtomicU64 = AtomicU64::new(0);
static PULSE_MS: AtomicU64 = AtomicU64::new(0);
static DISMISS: AtomicBool = AtomicBool::new(false);
static STARTED: AtomicBool = AtomicBool::new(false);
static EPOCH: OnceLock<Instant> = OnceLock::new();

fn now_ms() -> u64 {
    EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

/// Mark computer-use activity so the overlay appears (or stays) visible.
pub fn touch() {
    let now = now_ms();
    let previous = LAST_ACTIVITY_MS.swap(now, Ordering::Relaxed);
    if debug() && now.saturating_sub(previous) > 500 {
        eprintln!(
            "overlay: activity at {now}ms (gap {}ms)",
            now.saturating_sub(previous)
        );
    }
}

/// Play the click ripple on the cursor halo.
pub fn pulse() {
    PULSE_MS.store(now_ms(), Ordering::Relaxed);
}

/// Hide immediately, as if the user dismissed the pill. New activity shows it
/// again.
pub fn dismiss() {
    DISMISS.store(true, Ordering::SeqCst);
}

pub fn disabled() -> bool {
    matches!(std::env::var("CUA_NO_OVERLAY").as_deref(), Ok("1"))
}

fn debug() -> bool {
    matches!(std::env::var("CUA_OVERLAY_DEBUG").as_deref(), Ok("1"))
}

/// Start the overlay thread. Safe to call more than once.
pub fn start() {
    if disabled() || STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    EPOCH.get_or_init(Instant::now);
    std::thread::Builder::new()
        .name("computer-use-overlay".to_string())
        .spawn(|| {
            if let Err(error) = run() {
                eprintln!("computer-use overlay disabled: {error}");
            }
        })
        .ok();
}

fn hold_duration() -> u64 {
    std::env::var("CUA_OVERLAY_HOLD_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(DEFAULT_HOLD_MS)
        .clamp(600, 300_000)
}

fn run() -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let scale = unsafe { GetDpiForSystem() } as f32 / 96.0;
    let scale = if scale.is_finite() && scale >= 1.0 { scale } else { 1.0 };

    let gfx = Gfx::new(scale)?;
    if debug() {
        eprintln!(
            "overlay: started scale={scale:.2} pill={:.0}x{:.0}",
            gfx.pill_width, gfx.pill_height
        );
    }
    let class = register_class()?;
    let mut pill = Layer::new(&gfx.d2d, &class, (gfx.pill_width * scale).round() as i32, (gfx.pill_height * scale).round() as i32)?;
    let mut halo = Layer::new(&gfx.d2d, &class, (HALO_DIP * scale).round() as i32, (HALO_DIP * scale).round() as i32)?;

    let mut alpha = 0.0f32;
    let mut visible = false;
    let mut shown_at: Option<Instant> = None;
    let mut dismissed = false;
    let mut last_activity_seen = 0u64;
    let mut frozen_time: Option<f32> = None;
    let mut last_frame_key: Option<(u32, i32, i32, i32, u32)> = None;
    let hold = Duration::from_millis(hold_duration());
    let mut last_tick = Instant::now();
    let mut last_pulse = 0u64;
    let mut logged_frame = false;
    let mut message = MSG::default();

    loop {
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }

        let now = Instant::now();
        let dt = (now - last_tick).as_secs_f32().min(0.1);
        last_tick = now;

        let elapsed = now_ms();
        let alpha_before = alpha;
        let last_activity = LAST_ACTIVITY_MS.load(Ordering::Relaxed);
        if last_activity != last_activity_seen {
            last_activity_seen = last_activity;
            dismissed = false;
        }
        if DISMISS.swap(false, Ordering::SeqCst) {
            dismissed = true;
        }
        let idle = elapsed.saturating_sub(last_activity);
        let active = !dismissed && idle < hold.as_millis() as u64;
        let mut target = if active { 1.0 } else { 0.0 };
        // Never flash for a single fast call: stay up for a minimum duration.
        if target == 0.0 {
            if let Some(start) = shown_at {
                if now.duration_since(start) < MIN_VISIBLE {
                    target = 1.0;
                }
            }
        }
        let rate = if target > alpha { 1.0 / FADE_IN } else { 1.0 / FADE_OUT };
        let step = (dt * rate).max(0.0);
        if alpha < target {
            alpha = (alpha + step).min(target);
        } else if alpha > target {
            alpha = (alpha - step).max(target);
        }

        if alpha <= 0.001 {
            if visible {
                pill.hide();
                halo.hide();
                visible = false;
                shown_at = None;
                if debug() {
                    eprintln!("overlay: hidden at {elapsed}ms (idle {idle}ms)");
                }
            }
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }

        if !visible {
            pill.show();
            halo.show();
            visible = true;
            shown_at = Some(now);
            if debug() {
                eprintln!(
                    "overlay: shown at {elapsed}ms (idle {idle}ms) target={target} before={alpha_before:.6} after={alpha:.6} thread={:?}",
                    std::thread::current().id()
                );
            }
        }

        let pulse_at = PULSE_MS.load(Ordering::Relaxed);
        let pulse_age = if pulse_at > last_pulse {
            last_pulse = pulse_at;
            0.0f32
        } else {
            (elapsed.saturating_sub(pulse_at)) as f32 / 1000.0
        };
        let pulse_age = if pulse_age < 0.45 { pulse_age } else { 1.0 };

        let time = now.duration_since(*EPOCH.get().unwrap()).as_secs_f32();
        // Animate briefly after appearing, while fading and while a click
        // ripple plays; afterwards keep the frame static and stop presenting.
        let animating = (alpha - target).abs() > 0.0005
            || shown_at
                .map(|start| now.duration_since(start) < Duration::from_millis(2200))
                .unwrap_or(false)
            || pulse_age < 1.0;
        let frame_time = if animating {
            frozen_time = None;
            time
        } else {
            *frozen_time.get_or_insert(time)
        };

        let mut cursor = POINT::default();
        let _ = unsafe { GetCursorPos(&mut cursor) };
        let frame_key = (
            (frame_time * 1000.0) as u32,
            cursor.x,
            cursor.y,
            (alpha * 1000.0) as i32,
            (pulse_age * 1000.0) as u32,
        );
        if !animating && last_frame_key == Some(frame_key) {
            std::thread::sleep(Duration::from_millis(80));
            continue;
        }
        last_frame_key = Some(frame_key);

        let work = work_area();
        let pill_x = work.left + ((work.right - work.left) - pill.width) / 2;
        let pill_y = work.top + (12.0 * scale) as i32;
        gfx.draw_pill(&pill, frame_time, alpha)?;
        pill.present(pill_x, pill_y)?;
        if debug() && !logged_frame {
            logged_frame = true;
            eprintln!(
                "overlay: first frame at ({pill_x},{pill_y}) {}x{} alpha={alpha:.2} opaque_bytes={}",
                pill.width,
                pill.height,
                pill.opaque_bytes()
            );
        }

        gfx.draw_halo(&halo, frame_time, alpha, pulse_age)?;
        halo.present(
            cursor.x - halo.width / 2,
            cursor.y - halo.height / 2,
        )?;

        std::thread::sleep(Duration::from_millis(33));
    }
}

fn work_area() -> RECT {
    use windows::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETWORKAREA, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS};
    let mut rect = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            Some(&mut rect as *mut RECT as *mut core::ffi::c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    if rect.right <= rect.left || rect.bottom <= rect.top {
        rect = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
    }
    rect
}

fn register_class() -> Result<Vec<u16>, String> {
    let class: Vec<u16> = "CodexComputerUseStatusPill\0".encode_utf16().collect();
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
    let wc = WNDCLASSW {
        lpfnWndProc: Some(wndproc),
        hInstance: instance.into(),
        lpszClassName: PCWSTR(class.as_ptr()),
        ..Default::default()
    };
    let atom = unsafe { RegisterClassW(&wc) };
    if atom == 0 {
        return Err("RegisterClassW failed".to_string());
    }
    Ok(class)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// One layered window with a premultiplied BGRA surface.
struct Layer {
    hwnd: HWND,
    width: i32,
    height: i32,
    bitmap: IWICBitmap,
    target: ID2D1RenderTarget,
    dib: HBITMAP,
    memdc: HDC,
    bits: *mut u8,
    shown: bool,
    solid: std::cell::RefCell<Option<windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush>>,
    gradient: std::cell::RefCell<Option<windows::Win32::Graphics::Direct2D::ID2D1LinearGradientBrush>>,
}

impl Layer {
    fn new(d2d: &ID2D1Factory, class: &[u16], width: i32, height: i32) -> Result<Self, String> {
        let ex_style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST;
        let hwnd = unsafe {
            CreateWindowExW(
                ex_style,
                PCWSTR(class.as_ptr()),
                PCWSTR(class.as_ptr()),
                WS_POPUP,
                0,
                0,
                width,
                height,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW failed: {e}"))?;

        let factory: IWICImagingFactory = unsafe {
            CoCreateInstance(
                &CLSID_WICImagingFactory,
                None::<&windows::core::IUnknown>,
                CLSCTX_INPROC_SERVER,
            )
        }
        .map_err(|e| format!("WIC factory failed: {e}"))?;
        let bitmap = unsafe {
            factory.CreateBitmap(
                width as u32,
                height as u32,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapCacheOnDemand,
            )
        }
        .map_err(|e| format!("CreateBitmap failed: {e}"))?;

        let dpi = unsafe { GetDpiForSystem() } as f32;
        let props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi,
            dpiY: dpi,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
        };
        let target = unsafe { d2d.CreateWicBitmapRenderTarget(&bitmap, &props) }
            .map_err(|e| format!("CreateWicBitmapRenderTarget failed: {e}"))?;

        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return Err("GetDC failed".to_string());
        }
        let memdc = unsafe { CreateCompatibleDC(Some(screen)) };
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        let dib = unsafe {
            CreateDIBSection(Some(memdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
        }
        .map_err(|e| format!("CreateDIBSection failed: {e}"))?;
        unsafe { SelectObject(memdc, dib.into()) };
        let _ = unsafe { ReleaseDC(None, screen) };

        // Keep the overlay out of screenshots the model receives, matching the
        // shipped helper's "exclude display overlay from capture" behaviour.
        // CUA_OVERLAY_CAPTURE=1 keeps it visible in captures for troubleshooting.
        if std::env::var("CUA_OVERLAY_CAPTURE").as_deref() != Ok("1") {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowDisplayAffinity(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::WDA_EXCLUDEFROMCAPTURE,
                );
            }
        }

        Ok(Self {
            hwnd,
            width,
            height,
            bitmap,
            target,
            dib,
            memdc,
            bits: bits as *mut u8,
            shown: false,
            solid: std::cell::RefCell::new(None),
            gradient: std::cell::RefCell::new(None),
        })
    }

    /// Reuse a single solid brush and just change its colour.
    fn solid(&self, value: D2D1_COLOR_F) -> Option<windows::Win32::Graphics::Direct2D::ID2D1SolidColorBrush> {
        let mut cache = self.solid.borrow_mut();
        if cache.is_none() {
            *cache = unsafe {
                self.target
                    .CreateSolidColorBrush(&color(0.0, 0.0, 0.0, 0.0), None)
            }
            .ok();
        }
        let brush = cache.as_ref()?;
        unsafe { brush.SetColor(&value) };
        Some(brush.clone())
    }

    /// A fixed blue gradient reused across frames; only its endpoints and
    /// opacity change.
    fn gradient(&self) -> Option<windows::Win32::Graphics::Direct2D::ID2D1LinearGradientBrush> {
        if let Some(brush) = self.gradient.borrow().as_ref() {
            return Some(brush.clone());
        }
        let stops = [
            D2D1_GRADIENT_STOP { position: 0.0, color: color(0.137, 0.286, 0.757, 0.96) },
            D2D1_GRADIENT_STOP { position: 0.30, color: color(0.231, 0.510, 0.965, 0.98) },
            D2D1_GRADIENT_STOP { position: 0.55, color: color(0.376, 0.647, 1.0, 0.98) },
            D2D1_GRADIENT_STOP { position: 1.0, color: color(0.137, 0.286, 0.757, 0.96) },
        ];
        let collection = unsafe {
            self.target
                .CreateGradientStopCollection(&stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)
        }
        .ok()?;
        let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
            startPoint: windows_numerics::Vector2 { X: 0.0, Y: 0.0 },
            endPoint: windows_numerics::Vector2 { X: 1.0, Y: 0.0 },
        };
        let brush = unsafe { self.target.CreateLinearGradientBrush(&props, None, &collection) }.ok()?;
        *self.gradient.borrow_mut() = Some(brush.clone());
        Some(brush)
    }

    fn draw(&self, paint: impl FnOnce(&ID2D1RenderTarget)) {
        unsafe {
            self.target.BeginDraw();
            self.target.Clear(Some(&D2D1_COLOR_F { r: 0.0, g: 0.0, b: 0.0, a: 0.0 }));
        }
        paint(&self.target);
        let end = unsafe { self.target.EndDraw(None, None) };
        if debug() {
            if let Err(error) = &end {
                eprintln!("overlay: EndDraw failed: {error}");
            }
        }
        self.copy_pixels();
    }

    fn copy_pixels(&self) {
        let rect = WICRect { X: 0, Y: 0, Width: self.width, Height: self.height };
        let lock = unsafe { self.bitmap.Lock(&rect, WICBitmapLockWrite.0 as u32) };
        let lock = match lock {
            Ok(lock) => lock,
            Err(error) => {
                if debug() {
                    eprintln!("overlay: WIC Lock failed: {error}");
                }
                return;
            }
        };
        let mut size = 0u32;
        let mut data: *mut u8 = std::ptr::null_mut();
        if let Err(error) = unsafe { lock.GetDataPointer(&mut size, &mut data) } {
            if debug() {
                eprintln!("overlay: GetDataPointer failed: {error}");
            }
            return;
        }
        if data.is_null() || self.bits.is_null() {
            if debug() {
                eprintln!("overlay: null pixel buffer (data={data:?} bits={:?})", self.bits);
            }
            return;
        }
        let Ok(stride) = (unsafe { lock.GetStride() }) else { return };
        let row_bytes = self.width as usize * 4;
        if (stride as usize) < row_bytes {
            if debug() {
                eprintln!("overlay: stride {stride} < row bytes {row_bytes}");
            }
            return;
        }
        unsafe {
            for y in 0..self.height as usize {
                std::ptr::copy_nonoverlapping(
                    data.add(y * stride as usize),
                    self.bits.add(y * row_bytes),
                    row_bytes,
                );
            }
        }
    }

    fn present(&self, x: i32, y: i32) -> Result<(), String> {
        let screen = unsafe { GetDC(None) };
        if screen.is_invalid() {
            return Err("GetDC failed".to_string());
        }
        let dst = POINT { x, y };
        let size = SIZE { cx: self.width, cy: self.height };
        let src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let result = unsafe {
            UpdateLayeredWindow(
                self.hwnd,
                Some(screen),
                Some(&dst),
                Some(&size),
                Some(self.memdc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                windows::Win32::UI::WindowsAndMessaging::ULW_ALPHA,
            )
        };
        let _ = unsafe { ReleaseDC(None, screen) };
        result.map_err(|e| format!("UpdateLayeredWindow failed: {e}"))
    }

    fn show(&mut self) {
        if !self.shown {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER);
            }
            self.shown = true;
        }
    }

    fn opaque_bytes(&self) -> usize {
        if self.bits.is_null() {
            return 0;
        }
        let len = (self.width * self.height * 4) as usize;
        let bytes = unsafe { std::slice::from_raw_parts(self.bits, len) };
        bytes.iter().skip(3).step_by(4).filter(|alpha| **alpha > 0).count()
    }

    fn hide(&mut self) {
        if self.shown {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.shown = false;
        }
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
            let _ = DeleteObject(self.dib.into());
            let _ = DeleteDC(self.memdc);
        }
    }
}

struct Gfx {
    d2d: ID2D1Factory,
    title: IDWriteTextFormat,
    hint: IDWriteTextFormat,
    title_text: Vec<u16>,
    hint_text: Vec<u16>,
    scale: f32,
    pill_width: f32,
    pill_height: f32,
    title_width: f32,
}

impl Gfx {
    fn new(scale: f32) -> Result<Self, String> {
        let d2d: ID2D1Factory = unsafe {
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
        }
        .map_err(|e| format!("D2D1CreateFactory failed: {e}"))?;
        let dwrite: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
            .map_err(|e| format!("DWriteCreateFactory failed: {e}"))?;
        let family = windows::core::HSTRING::from("Segoe UI");
        let locale = windows::core::HSTRING::from("en-us");
        let title = unsafe {
            dwrite.CreateTextFormat(
                &family,
                None,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                12.5,
                &locale,
            )
        }
        .map_err(|e| format!("CreateTextFormat(title) failed: {e}"))?;
        let hint = unsafe {
            dwrite.CreateTextFormat(
                &family,
                None,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                11.0,
                &locale,
            )
        }
        .map_err(|e| format!("CreateTextFormat(hint) failed: {e}"))?;
        for format in [&title, &hint] {
            let _ = unsafe { format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP) };
        }

        let title_text: Vec<u16> = std::env::var("CUA_OVERLAY_TITLE")
            .unwrap_or_else(|_| "Codex is using your computer".to_string())
            .encode_utf16()
            .collect();
        let hint_text: Vec<u16> = std::env::var("CUA_OVERLAY_HINT")
            .unwrap_or_else(|_| "Esc to cancel".to_string())
            .encode_utf16()
            .collect();
        let title_width = measure(&dwrite, &title, &title_text)?;
        let hint_width = measure(&dwrite, &hint, &hint_text)?;
        // padding + dot + gap + title + gap + separator + hint + padding
        let pill_width = 15.0 + 8.0 + 9.0 + title_width + 13.0 + 1.0 + 12.0 + hint_width + 22.0;
        let pill_width = pill_width.max(240.0);
        Ok(Self {
            d2d,
            title,
            hint,
            title_text,
            hint_text,
            scale,
            pill_width,
            pill_height: PILL_HEIGHT,
            title_width,
        })
    }

    fn draw_pill(&self, layer: &Layer, time: f32, alpha: f32) -> Result<(), String> {
        let w = layer.width as f32 / self.scale;
        let h = layer.height as f32 / self.scale;
        let dpi = 96.0 * self.scale;
        let pill = D2D_RECT_F {
            left: GLOW,
            top: GLOW,
            right: w - GLOW,
            bottom: h - GLOW,
        };
        let radius = (pill.bottom - pill.top) / 2.0;
        let baseline = (pill.top + pill.bottom) / 2.0;

        layer.draw(|target| {
            unsafe { target.SetDpi(dpi, dpi) };

            // Soft glow behind the pill: three concentric fills, no geometry objects.
            for step in (1..=3).rev() {
                let spread = step as f32 * 2.4;
                let glow = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: pill.left - spread,
                        top: pill.top - spread,
                        right: pill.right + spread,
                        bottom: pill.bottom + spread,
                    },
                    radiusX: radius + spread,
                    radiusY: radius + spread,
                };
                if let Some(brush) =
                    layer.solid(color(0.231, 0.510, 0.965, 0.055 * alpha / step as f32))
                {
                    unsafe { target.FillRoundedRectangle(&glow, &brush) };
                }
            }

            // Animated blue gradient: one cached brush, moved and faded.
            let band = 0.5 + 0.22 * (time * 1.1).sin();
            if let Some(brush) = layer.gradient() {
                let width = pill.right - pill.left;
                let start = pill.left + (band - 0.5) * width * 0.5;
                unsafe {
                    let _ = brush.SetStartPoint(windows_numerics::Vector2 { X: start, Y: baseline });
                    let _ = brush.SetEndPoint(windows_numerics::Vector2 {
                        X: start + width,
                        Y: baseline,
                    });
                    let _ = brush.SetOpacity(alpha);
                }
                let rounded = D2D1_ROUNDED_RECT { rect: pill, radiusX: radius, radiusY: radius };
                unsafe { target.FillRoundedRectangle(&rounded, &brush) };
            }

            let rounded = D2D1_ROUNDED_RECT { rect: pill, radiusX: radius, radiusY: radius };
            if let Some(brush) = layer.solid(color(1.0, 1.0, 1.0, 0.22 * alpha)) {
                unsafe { target.DrawRoundedRectangle(&rounded, &brush, 1.0, None) };
            }

            let mut x = pill.left + 15.0;

            // Pulsing status dot.
            let pulse = 0.5 + 0.5 * (time * 3.2).sin();
            if let Some(brush) = layer.solid(color(0.749, 0.859, 1.0, 0.18 * alpha)) {
                unsafe {
                    target.FillEllipse(
                        &ellipse(Vector2 { X: x + 4.0, Y: baseline }, 7.0 + pulse * 1.5),
                        &brush,
                    )
                };
            }
            if let Some(brush) =
                layer.solid(color(0.749, 0.859, 1.0, (0.55 + 0.4 * pulse) * alpha))
            {
                unsafe {
                    target.FillEllipse(&ellipse(Vector2 { X: x + 4.0, Y: baseline }, 4.0), &brush)
                };
            }
            x += 8.0 + 9.0;

            if let Some(brush) = layer.solid(color(1.0, 1.0, 1.0, 0.97 * alpha)) {
                let rect = D2D_RECT_F {
                    left: x,
                    top: baseline - 10.0,
                    right: pill.right - 20.0,
                    bottom: baseline + 10.0,
                };
                unsafe {
                    target.DrawText(
                        &self.title_text,
                        &self.title,
                        &rect,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        DWRITE_MEASURING_MODE_NATURAL,
                    )
                };
            }
            x += self.title_width + 13.0;

            if let Some(brush) = layer.solid(color(1.0, 1.0, 1.0, 0.35 * alpha)) {
                let rect = D2D_RECT_F {
                    left: x,
                    top: baseline - 7.0,
                    right: x + 1.0,
                    bottom: baseline + 7.0,
                };
                unsafe { target.FillRectangle(&rect, &brush) };
            }
            x += 1.0 + 12.0;

            if let Some(brush) = layer.solid(color(1.0, 1.0, 1.0, 0.74 * alpha)) {
                let rect = D2D_RECT_F {
                    left: x,
                    top: baseline - 9.0,
                    right: pill.right - 12.0,
                    bottom: baseline + 9.0,
                };
                unsafe {
                    target.DrawText(
                        &self.hint_text,
                        &self.hint,
                        &rect,
                        &brush,
                        D2D1_DRAW_TEXT_OPTIONS_NONE,
                        DWRITE_MEASURING_MODE_NATURAL,
                    )
                };
            }
        });
        Ok(())
    }

    fn draw_halo(&self, layer: &Layer, _time: f32, alpha: f32, pulse_age: f32) -> Result<(), String> {
        let w = layer.width as f32 / self.scale;
        let h = layer.height as f32 / self.scale;
        let center = Vector2 { X: w / 2.0, Y: h / 2.0 };
        let dpi = 96.0 * self.scale;
        layer.draw(|target| {
            unsafe { target.SetDpi(dpi, dpi) };
            if let Some(brush) = layer.solid(color(0.231, 0.510, 0.965, 0.20 * alpha)) {
                unsafe { target.FillEllipse(&ellipse(center, 16.0), &brush) };
            }
            if let Some(brush) = layer.solid(color(0.376, 0.647, 1.0, 0.95 * alpha)) {
                unsafe { target.DrawEllipse(&ellipse(center, 15.0), &brush, 2.4, None) };
            }
            if pulse_age < 0.45 {
                let t = (pulse_age / 0.45).clamp(0.0, 1.0);
                if let Some(brush) =
                    layer.solid(color(0.376, 0.647, 1.0, (1.0 - t) * 0.7 * alpha))
                {
                    unsafe {
                        target.DrawEllipse(&ellipse(center, 16.0 + 14.0 * t), &brush, 2.0, None)
                    };
                }
            }
        });
        Ok(())
    }
}

fn measure(factory: &IDWriteFactory, format: &IDWriteTextFormat, text: &[u16]) -> Result<f32, String> {
    let layout = unsafe { factory.CreateTextLayout(text, format, 500.0, 100.0) }
        .map_err(|e| format!("CreateTextLayout failed: {e}"))?;
    let mut metrics = DWRITE_TEXT_METRICS::default();
    unsafe { layout.GetMetrics(&mut metrics) }
        .map_err(|e| format!("GetMetrics failed: {e}"))?;
    Ok(metrics.width)
}

fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

fn ellipse(center: Vector2, radius: f32) -> windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
    windows::Win32::Graphics::Direct2D::D2D1_ELLIPSE {
        point: center,
        radiusX: radius,
        radiusY: radius,
    }
}

/// Keep the keyboard-state import referenced for future interrupt integration.
#[allow(dead_code)]
fn _escape_is_down() -> bool {
    unsafe { (GetAsyncKeyState(0x1B) as u16 & 0x8000) != 0 }
}

