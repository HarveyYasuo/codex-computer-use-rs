//! Screen capture: Windows.Graphics.Capture (WGC) with a GDI BitBlt fallback,
//! encoded as JPEG data URLs. This mirrors the observed capture pipeline of
//! `codex-computer-use.exe` (GraphicsCaptureItem → Direct3D11CaptureFramePool →
//! BGRA surface → JPEG, `data:image/jpeg;base64,…`).

use std::sync::OnceLock;
use std::time::Duration;

use base64::Engine;
use image::codecs::jpeg::JpegEncoder;
use image::ExtendedColorType;
use windows::core::{factory, Interface};
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::{IDirect3DDevice, IDirect3DSurface};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, SRCCOPY,
};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

pub struct Capture {
    pub width: i32,
    pub height: i32,
    /// Dimensions before any downscale, used to map model coordinates back to
    /// screen coordinates.
    pub source_width: i32,
    pub source_height: i32,
    /// Coarse 64x36 luminance thumbnail used to detect visual changes.
    pub signature: Vec<u8>,
    pub jpeg: Vec<u8>,
}

pub const SIGNATURE_COLS: usize = 128;
pub const SIGNATURE_ROWS: usize = 72;

/// Box-average luminance thumbnail.
pub fn signature(rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
    let mut out = vec![0u8; SIGNATURE_COLS * SIGNATURE_ROWS];
    if width == 0 || height == 0 {
        return out;
    }
    let w = width as usize;
    let h = height as usize;
    for row in 0..SIGNATURE_ROWS {
        let y0 = row * h / SIGNATURE_ROWS;
        let y1 = (((row + 1) * h) / SIGNATURE_ROWS).max(y0 + 1).min(h);
        for col in 0..SIGNATURE_COLS {
            let x0 = col * w / SIGNATURE_COLS;
            let x1 = (((col + 1) * w) / SIGNATURE_COLS).max(x0 + 1).min(w);
            let mut sum = 0u64;
            let mut count = 0u64;
            for y in y0..y1 {
                let base = y * w;
                for x in x0..x1 {
                    let offset = (base + x) * 3;
                    let luma = (rgb[offset] as u32 * 299
                        + rgb[offset + 1] as u32 * 587
                        + rgb[offset + 2] as u32 * 114)
                        / 1000;
                    sum += luma as u64;
                    count += 1;
                }
            }
            out[row * SIGNATURE_COLS + col] = (sum / count.max(1)) as u8;
        }
    }
    out
}

/// Fraction of thumbnail cells whose luminance moved more than 2/255.
pub fn change_ratio(previous: &[u8], current: &[u8]) -> f32 {
    if previous.len() != current.len() || previous.is_empty() {
        return 1.0;
    }
    let changed = previous
        .iter()
        .zip(current)
        .filter(|(a, b)| a.abs_diff(**b) > 2)
        .count();
    changed as f32 / previous.len() as f32
}

impl Capture {
    pub fn data_url(&self) -> String {
        let encoded = base64::engine::general_purpose::STANDARD.encode(&self.jpeg);
        format!("data:image/jpeg;base64,{encoded}")
    }

    pub fn scale(&self) -> f64 {
        if self.width > 0 {
            self.source_width as f64 / self.width as f64
        } else {
            1.0
        }
    }
}

struct Graphics {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    rt_device: IDirect3DDevice,
}

// D3D11 device objects are agile and safe to share; REA-style single-threaded
// use is the norm, but the OnceLock keeps initialization cheap.
unsafe impl Send for Graphics {}
unsafe impl Sync for Graphics {}

fn graphics() -> Result<&'static Graphics, String> {
    static GRAPHICS: OnceLock<Result<Graphics, String>> = OnceLock::new();
    GRAPHICS
        .get_or_init(|| {
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let mut level = D3D_FEATURE_LEVEL::default();
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    7,
                    Some(&mut device),
                    Some(&mut level),
                    Some(&mut context),
                )
                .map_err(|e| format!("D3D11CreateDevice failed: {e}"))?;
            }
            let device =
                device.ok_or_else(|| "D3D11CreateDevice did not return a device".to_string())?;
            let context =
                context.ok_or_else(|| "D3D11CreateDevice did not return a context".to_string())?;
            let dxgi_device: windows::Win32::Graphics::Dxgi::IDXGIDevice = device
                .cast()
                .map_err(|e| format!("cast D3D device to IDXGIDevice: {e}"))?;
            let inspectable = unsafe {
                CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)
                    .map_err(|e| format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))?
            };
            let rt_device: IDirect3DDevice = inspectable
                .cast()
                .map_err(|e| format!("cast WinRT Direct3D device: {e}"))?;
            Ok(Graphics {
                device,
                context,
                rt_device,
            })
        })
        .as_ref()
        .map_err(Clone::clone)
}

fn interop() -> Result<IGraphicsCaptureItemInterop, String> {
    factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|e| format!("capture factory: {e}"))
}

fn frame_to_jpeg(
    frame: &Direct3D11CaptureFrame,
    g: &Graphics,
    quality: u8,
    max_dimension: u32,
) -> Result<Capture, String> {
    let surface: IDirect3DSurface = frame
        .Surface()
        .map_err(|e| format!("Direct3D11CaptureFrame.Surface failed: {e}"))?;
    let access: IDirect3DDxgiInterfaceAccess = surface
        .cast()
        .map_err(|e| format!("cast surface to DXGI access: {e}"))?;
    let texture: ID3D11Texture2D =
        unsafe { access.GetInterface() }.map_err(|e| format!("surface has no texture parent: {e}"))?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut desc) };
    if desc.Width == 0 || desc.Height == 0 {
        return Err("capture frame has invalid size".to_string());
    }
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    unsafe {
        g.device
            .CreateTexture2D(&staging_desc, None, Some(&mut staging))
    }
    .map_err(|e| format!("create staging texture: {e}"))?;
    let staging = staging.ok_or_else(|| "D3D11 did not return a staging texture".to_string())?;
    unsafe { g.context.CopyResource(&staging, &texture) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        g.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
    }
    .map_err(|e| format!("map staging texture: {e}"))?;

    let width = desc.Width as usize;
    let height = desc.Height as usize;
    let mut rgb = vec![0u8; width * height * 3];
    unsafe {
        let src = mapped.pData as *const u8;
        let pitch = mapped.RowPitch as usize;
        for y in 0..height {
            let row = src.add(y * pitch);
            for x in 0..width {
                let o = (y * width + x) * 3;
                rgb[o] = *row.add(x * 4 + 2);
                rgb[o + 1] = *row.add(x * 4 + 1);
                rgb[o + 2] = *row.add(x * 4);
            }
        }
        g.context.Unmap(&staging, 0);
    }

    let (jpeg, out_width, out_height, signature) =
        encode_scaled(&rgb, width as u32, height as u32, quality, max_dimension)?;
    Ok(Capture {
        width: out_width as i32,
        height: out_height as i32,
        source_width: width as i32,
        source_height: height as i32,
        signature,
        jpeg,
    })
}

fn encode_scaled(
    rgb: &[u8],
    width: u32,
    height: u32,
    quality: u8,
    max_dimension: u32,
) -> Result<(Vec<u8>, u32, u32, Vec<u8>), String> {
    let longest = width.max(height);
    if max_dimension > 0 && longest > max_dimension {
        let factor = max_dimension as f32 / longest as f32;
        let new_width = ((width as f32 * factor).round() as u32).max(1);
        let new_height = ((height as f32 * factor).round() as u32).max(1);
        let source = image::RgbImage::from_raw(width, height, rgb.to_vec())
            .ok_or_else(|| "capture buffer has the wrong size".to_string())?;
        let resized = image::imageops::resize(
            &source,
            new_width,
            new_height,
            image::imageops::FilterType::Lanczos3,
        );
        let signature = signature(resized.as_raw(), new_width, new_height);
        let jpeg = encode_jpeg(resized.as_raw(), new_width, new_height, quality)?;
        Ok((jpeg, new_width, new_height, signature))
    } else {
        let signature = signature(rgb, width, height);
        Ok((
            encode_jpeg(rgb, width, height, quality)?,
            width,
            height,
            signature,
        ))
    }
}

fn encode_jpeg(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>, String> {
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, quality)
        .encode(rgb, width, height, ExtendedColorType::Rgb8)
        .map_err(|e| format!("encode JPEG: {e}"))?;
    Ok(jpeg)
}

fn capture_item(
    item: &GraphicsCaptureItem,
    g: &Graphics,
    max_dimension: u32,
) -> Result<Capture, String> {
    let size = item
        .Size()
        .map_err(|e| format!("GraphicsCaptureItem.Size failed: {e}"))?;
    if size.Width <= 0 || size.Height <= 0 {
        return Err("capture item has invalid size".to_string());
    }
    let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
        &g.rt_device,
        DirectXPixelFormat::B8G8R8A8UIntNormalized,
        2,
        size,
    )
    .map_err(|e| format!("Direct3D11CaptureFramePool.CreateFreeThreaded failed: {e}"))?;
    let session: GraphicsCaptureSession = pool
        .CreateCaptureSession(item)
        .map_err(|e| format!("CreateCaptureSession failed: {e}"))?;
    let _ = session.SetIsCursorCaptureEnabled(false);
    // Windows 11 only; older builds reject the call and keep the border.
    let _ = session.SetIsBorderRequired(false);

    session
        .StartCapture()
        .map_err(|e| format!("StartCapture failed: {e}"))?;
    // Free-threaded pools support TryGetNextFrame, which avoids depending on
    // delegate marshalling for the FrameArrived event.
    let mut frame: Option<Direct3D11CaptureFrame> = None;
    for _ in 0..150 {
        if let Ok(candidate) = pool.TryGetNextFrame() {
            frame = Some(candidate);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let result = frame.ok_or_else(|| "no capture frame was produced".to_string()).and_then(|frame| frame_to_jpeg(&frame, g, 80, max_dimension)); let _ = session.Close(); let _ = pool.Close(); result
}

/// Capture a window through WGC, falling back to GDI when WGC is unavailable
/// (for example, minimized windows or unsupported compositions).
pub fn capture_window(hwnd: HWND, rect: RECT, max_dimension: u32) -> Result<Capture, String> {
    let g = graphics()?;
    let result = (|| -> Result<Capture, String> {
        let interop = interop()?;
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
            .map_err(|e| format!("IGraphicsCaptureItemInterop.CreateForWindow failed: {e}"))?;
        capture_item(&item, g, max_dimension)
    })();
    match result {
        Ok(capture) => Ok(capture),
        Err(wgc_error) => {
            eprintln!("codex-computer-use: WGC window capture failed: {wgc_error}");
            // GDI copies screen pixels, so a covered window would show another app.
            for fx in 1..4 {
                for fy in 1..4 {
                    let x = rect.left + (rect.right - rect.left) * fx / 4;
                    let y = rect.top + (rect.bottom - rect.top) * fy / 4;
                    if crate::sys::ensure_point_on(hwnd, x, y).is_err() {
                        return Err(format!(
                            "cannot capture this window while it is covered ({wgc_error}); call activate_window first, or use detail=\"tree\""
                        ));
                    }
                }
            }
            capture_rect_gdi(rect, max_dimension).map_err(|gdi_error| {
                format!("WGC capture failed: {wgc_error}; GDI capture failed: {gdi_error}")
            })
        }
    }
}

/// Capture a monitor (used by the full-desktop API).
pub fn capture_monitor(monitor: isize, max_dimension: u32) -> Result<Capture, String> {
    let g = graphics()?;
    let result = (|| -> Result<Capture, String> {
        let interop = interop()?;
        let item: GraphicsCaptureItem = unsafe {
            interop.CreateForMonitor(windows::Win32::Graphics::Gdi::HMONITOR(
                monitor as *mut core::ffi::c_void,
            ))
        }
        .map_err(|e| format!("IGraphicsCaptureItemInterop.CreateForMonitor failed: {e}"))?;
        capture_item(&item, g, max_dimension)
    })();
    match result {
        Ok(capture) => Ok(capture),
        Err(wgc_error) => {
            let rect = monitor_rect(monitor);
            capture_rect_gdi(rect, max_dimension).map_err(|gdi_error| {
                format!("WGC monitor capture failed: {wgc_error}; GDI capture failed: {gdi_error}")
            })
        }
    }
}

/// Capture the whole virtual desktop (all monitors). Uses WGC when the desktop
/// matches the primary monitor, otherwise a GDI BitBlt over the virtual screen
/// so coordinates stay aligned with `GetSystemMetrics(SM_*VIRTUALSCREEN)`.
pub fn capture_desktop(max_dimension: u32) -> Result<Capture, String> {
    let virtual_rect = crate::sys::virtual_screen_rect();
    if let Ok(capture) = capture_monitor(crate::sys::primary_monitor(), max_dimension) {
        let width = virtual_rect.right - virtual_rect.left;
        let height = virtual_rect.bottom - virtual_rect.top;
        if capture.width == width && capture.height == height {
            return Ok(capture);
        }
    }
    capture_rect_gdi(virtual_rect, max_dimension)
}

fn monitor_rect(monitor: isize) -> RECT {
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let _ = GetMonitorInfoW(
            windows::Win32::Graphics::Gdi::HMONITOR(monitor as *mut core::ffi::c_void),
            &mut info,
        );
    }
    info.rcMonitor
}

/// GDI BitBlt capture of an on-screen rectangle. Returns BGRA pixels encoded as JPEG.
pub fn capture_rect_gdi(rect: RECT, max_dimension: u32) -> Result<Capture, String> {
    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    unsafe {
        let screen: HDC = GetDC(None);
        if screen.is_invalid() {
            return Err("GetDC failed".to_string());
        }
        let mem = CreateCompatibleDC(Some(screen));
        let bitmap = CreateCompatibleBitmap(screen, width, height);
        if bitmap.is_invalid() {
            let _ = ReleaseDC(None, screen);
            return Err("CreateCompatibleBitmap failed".to_string());
        }
        let old = SelectObject(mem, bitmap.into());
        let blt = BitBlt(
            mem,
            0,
            0,
            width,
            height,
            Some(screen),
            rect.left,
            rect.top,
            SRCCOPY,
        );
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        let mut info = BITMAPINFO {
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
        let lines = GetDIBits(
            mem,
            bitmap,
            0,
            height as u32,
            Some(pixels.as_mut_ptr() as *mut core::ffi::c_void),
            &mut info,
            DIB_RGB_COLORS,
        );
        let _ = SelectObject(mem, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem);
        let _ = ReleaseDC(None, screen);
        blt.map_err(|e| format!("BitBlt failed: {e}"))?;
        if lines == 0 {
            return Err("GetDIBits failed".to_string());
        }
        let mut rgb = vec![0u8; (width * height * 3) as usize];
        for i in (0..pixels.len()).step_by(4) {
            let o = (i / 4) * 3;
            rgb[o] = pixels[i + 2];
            rgb[o + 1] = pixels[i + 1];
            rgb[o + 2] = pixels[i];
        }
        let (jpeg, out_width, out_height, signature) =
            encode_scaled(&rgb, width as u32, height as u32, 80, max_dimension)?;
        Ok(Capture {
            width: out_width as i32,
            height: out_height as i32,
            source_width: width,
            source_height: height,
            signature,
            jpeg,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signature_detects_visual_change() {
        let (w, h) = (64usize, 36usize);
        let mut rgb = vec![0u8; w * h * 3];
        let before = signature(&rgb, w as u32, h as u32);
        let same = signature(&rgb, w as u32, h as u32);
        assert_eq!(change_ratio(&before, &same), 0.0);

        // Change a small control-sized patch; it should occupy only a few
        // cells in the finer thumbnail and still be detected.
        for y in 10..14 {
            for x in 10..14 {
                let offset = (y * w + x) * 3;
                rgb[offset] = 255;
                rgb[offset + 1] = 255;
                rgb[offset + 2] = 255;
            }
        }
        let after = signature(&rgb, w as u32, h as u32);
        let ratio = change_ratio(&before, &after);
        assert!(ratio > 0.0 && ratio < 0.01, "ratio was {ratio}");
        assert_eq!(change_ratio(&before, &after[..10]), 1.0);
    }
}
