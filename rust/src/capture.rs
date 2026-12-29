//! Ultra-fast native Windows screen capture (GDI BitBlt + GDI+ JPEG encoder) & OS context.
use std::ffi::c_void;
use std::ptr;
use std::sync::Once;

use crate::json::Json;
use crate::win32::*;

static GDIPLUS_INIT: Once = Once::new();

fn ensure_gdiplus() {
    GDIPLUS_INIT.call_once(|| unsafe {
        let mut token: usize = 0;
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: ptr::null_mut(),
            SuppressBackgroundThread: FALSE,
            SuppressExternalCodecs: FALSE,
        };
        let _ = GdiplusStartup(&mut token, &input, ptr::null_mut());
    });
}

// GDI+ EncoderParameter / EncoderParameters for JPEG quality control.
// EncoderParameterValueTypeLong = 4
#[repr(C)]
struct EncoderParameter {
    Guid: GUID,
    NumberOfValues: u32,
    Type: u32,
    Value: *mut c_void,
}

#[repr(C)]
struct EncoderParameters {
    Count: u32,
    Parameter: [EncoderParameter; 1],
}

// Image quality encoder GUID: {1D5BE4B5-FA4A-452D-9CDD-5DB35105E7EB}
const ENCODER_QUALITY: GUID = GUID {
    Data1: 0x1D5BE4B5,
    Data2: 0xFA4A,
    Data3: 0x452D,
    Data4: [0x9C, 0xDD, 0x5D, 0xB3, 0x51, 0x05, 0xE7, 0xEB],
};

const JPEG_QUALITY: i64 = 75;

#[derive(Debug, Clone)]
pub struct ScreenBounds {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

pub fn virtual_screen_bounds() -> ScreenBounds {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(-4);
        let left = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let top = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let width = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let height = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        ScreenBounds { left, top, width, height }
    }
}

pub fn primary_screen_bounds() -> ScreenBounds {
    unsafe {
        let _ = SetThreadDpiAwarenessContext(-4);
        let width = GetSystemMetrics(SM_CXSCREEN).max(1);
        let height = GetSystemMetrics(SM_CYSCREEN).max(1);
        ScreenBounds { left: 0, top: 0, width, height }
    }
}

pub struct CapturedFrame {
    pub png: Vec<u8>,
    pub width: i32,
    pub height: i32,
    pub orig_width: i32,
    pub orig_height: i32,
}

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

static ACTION_TRIGGER_SEQ: AtomicU64 = AtomicU64::new(0);
static OBSERVED_FRAME_SEQ: AtomicU64 = AtomicU64::new(0);
static LAST_OBSERVED_THUMB: Mutex<Option<[u8; 160]>> = Mutex::new(None);

/// Record that a desktop input action completed.
/// If `returned_image` is false, bumps `ACTION_TRIGGER_SEQ` so the live-frame
/// loop can immediately verify screen diff and inject a fresh frame if needed.
/// If `returned_image` is true, updates the observed thumb baseline instead so
/// the live-frame loop does not redundantly re-inject the same frame.
pub fn notify_desktop_action(returned_image: bool) {
    if returned_image {
        record_current_observed_thumb();
    } else {
        ACTION_TRIGGER_SEQ.fetch_add(1, Ordering::SeqCst);
    }
}

/// Current monotonic sequence of image-less desktop actions.
pub fn action_trigger_seq() -> u64 {
    ACTION_TRIGGER_SEQ.load(Ordering::SeqCst)
}

/// Current monotonic sequence of explicit screen observations already sent to the model.
pub fn observed_frame_seq() -> u64 {
    OBSERVED_FRAME_SEQ.load(Ordering::SeqCst)
}

/// Snapshot the current 16x10 thumbnail as the latest baseline already seen by the model.
pub fn record_current_observed_thumb() {
    if let Some(thumb) = capture_screen_thumb() {
        record_observed_thumb(thumb);
    }
}

pub fn record_observed_thumb(thumb: [u8; 160]) {
    if let Ok(mut guard) = LAST_OBSERVED_THUMB.lock() {
        *guard = Some(thumb);
    }
    OBSERVED_FRAME_SEQ.fetch_add(1, Ordering::SeqCst);
}

pub fn latest_observed_thumb() -> Option<[u8; 160]> {
    LAST_OBSERVED_THUMB.lock().ok().and_then(|g| *g)
}

/// Fast (~0.05ms) foreground window signature `(hwnd, title)` for detecting window switches.
pub fn foreground_window_signature() -> (isize, String) {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return (0, String::new());
        }
        let mut buf = [0u16; 160];
        let len = GetWindowTextW(fg, buf.as_mut_ptr(), buf.len() as i32);
        let title = if len > 0 {
            from_wide(&buf[..len as usize]).trim().to_string()
        } else {
            String::new()
        };
        (fg as isize, title)
    }
}

/// Capture primary screen, downscale to max 1280x800 with HALFTONE, encode as compact JPEG via native GDI+.
/// Typical total time: ~15-25ms; output ~70-100KB.
pub fn capture_screen_png() -> Result<CapturedFrame, String> {
    capture_scaled(1280.0, 800.0, JPEG_QUALITY)
}

/// Smaller preview frame (960x600, q60) used for automatic live-feed: ~half the vision tokens.
pub fn capture_screen_compact() -> Result<CapturedFrame, String> {
    capture_scaled(960.0, 600.0, 60)
}

/// Fast low-resolution global overview (800x500, q55) paired with HD ROI crops.
pub fn capture_screen_overview() -> Result<CapturedFrame, String> {
    capture_scaled(800.0, 500.0, 55)
}

unsafe fn encode_hbitmap_jpeg(hbm: HBITMAP, quality: i64) -> Result<Vec<u8>, String> {
    let mut gp_bitmap: *mut c_void = ptr::null_mut();
    let st1 = GdipCreateBitmapFromHBITMAP(hbm, ptr::null_mut(), &mut gp_bitmap);
    if st1 != 0 || gp_bitmap.is_null() {
        return Err(format!("GdipCreateBitmapFromHBITMAP failed: {}", st1));
    }

    let mut stream: *mut c_void = ptr::null_mut();
    let hr = CreateStreamOnHGlobal(ptr::null_mut(), TRUE, &mut stream);
    if hr != 0 || stream.is_null() {
        GdipDisposeImage(gp_bitmap);
        return Err(format!("CreateStreamOnHGlobal failed: 0x{:x}", hr));
    }

    let mut q = quality.clamp(30, 95);
    let mut params = EncoderParameters {
        Count: 1,
        Parameter: [EncoderParameter {
            Guid: ENCODER_QUALITY,
            NumberOfValues: 1,
            Type: 4, // EncoderParameterValueTypeLong
            Value: &mut q as *mut i64 as *mut c_void,
        }],
    };
    let st2 = GdipSaveImageToStream(
        gp_bitmap,
        stream,
        &CLSID_JPEG,
        &mut params as *mut EncoderParameters as *const c_void,
    );
    GdipDisposeImage(gp_bitmap);
    if st2 != 0 {
        com_release(stream);
        return Err(format!("GdipSaveImageToStream failed: {}", st2));
    }

    let mut hglobal: HGLOBAL = ptr::null_mut();
    let hr2 = GetHGlobalFromStream(stream, &mut hglobal);
    if hr2 != 0 || hglobal.is_null() {
        com_release(stream);
        return Err(format!("GetHGlobalFromStream failed: 0x{:x}", hr2));
    }

    let size = GlobalSize(hglobal);
    let ptr_data = GlobalLock(hglobal);
    let jpeg = if !ptr_data.is_null() && size > 0 {
        std::slice::from_raw_parts(ptr_data as *const u8, size).to_vec()
    } else {
        Vec::new()
    };
    if !ptr_data.is_null() {
        GlobalUnlock(hglobal);
    }
    com_release(stream);

    if jpeg.is_empty() {
        return Err("Encoded JPEG buffer is empty".into());
    }
    Ok(jpeg)
}

// Only the model's bitmap is edited. Never toggle the visible window or its
// display affinity during a capture: a concurrent recorder must see every frame.
#[link(name = "user32")]
extern "system" {
    fn FindWindowExW(parent: HWND, after: HWND, class: *const u16, title: *const u16) -> HWND;
}

unsafe fn command_bars() -> Option<Vec<RECT>> {
    let class = to_wide("DeskPilotPillClass");
    let mut result = Vec::new();
    let mut hwnd = ptr::null_mut();
    loop {
        hwnd = FindWindowExW(ptr::null_mut(), hwnd, class.as_ptr(), ptr::null());
        if hwnd.is_null() { return Some(result); }
        if IsWindowVisible(hwnd) == 0 { continue; }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r) == 0 { return None; }
        result.push(r);
    }
}

// Round outwards to cover fractional pixels after HALFTONE scaling, clamped
// to this tile. Areas outside the source crop must not affect its neighbours.
fn model_mask(bar: RECT, src: RECT, dst: RECT) -> Option<RECT> {
    let project = |lo: i32, hi: i32, a: i32, b: i32, x: i32, y: i32| {
        let (lo, hi) = (lo.max(a), hi.min(b));
        if lo >= hi || x >= y { return None; }
        let den = i64::from(b - a);
        let num = i64::from(y - x);
        let pad = if num < den && y - x > 32 { 1 } else { 0 };
        let start = (i64::from(lo - a) * num / den) as i32;
        let end = ((i64::from(hi - a) * num + den - 1) / den) as i32;
        Some(((x + start - pad).max(x), (x + end + pad).min(y)))
    };
    let (left, right) = project(bar.left, bar.right, src.left, src.right, dst.left, dst.right)?;
    let (top, bottom) = project(bar.top, bar.bottom, src.top, src.bottom, dst.top, dst.bottom)?;
    Some(RECT { left, top, right, bottom })
}

fn frame_rect(x: i32, y: i32, width: i32, height: i32) -> RECT {
    RECT { left: x, top: y, right: x + width, bottom: y + height }
}

unsafe fn model_blit(screen: HDC, out: HDC, src: RECT, dst: RECT) -> bool {
    let Some(before) = command_bars() else { return false; };
    let (sw, sh) = (src.right - src.left, src.bottom - src.top);
    let (dw, dh) = (dst.right - dst.left, dst.bottom - dst.top);
    let copied = if (sw, sh) == (dw, dh) {
        BitBlt(out, dst.left, dst.top, dw, dh, screen, src.left, src.top, SRCCOPY | CAPTUREBLT)
    } else {
        SetStretchBltMode(out, HALFTONE);
        StretchBlt(out, dst.left, dst.top, dw, dh, screen, src.left, src.top, sw, sh, SRCCOPY | CAPTUREBLT)
    };
    if copied == 0 { return false; }
    let Some(after) = command_bars() else { return false; };
    // Redact both positions if a drag overlaps the blit. A mask is deliberately
    // opaque: a model must never interpret an invented background as real UI.
    let brush = GetStockObject(4); // BLACK_BRUSH, owned by GDI
    for bar in before.into_iter().chain(after) {
        if let Some(r) = model_mask(bar, src, dst) {
            if FillRect(out, &r, brush) == 0 { return false; }
        }
    }
    true
}


fn capture_scaled(max_w: f64, max_h: f64, quality: i64) -> Result<CapturedFrame, String> {
    ensure_gdiplus();
    let bounds = primary_screen_bounds();
    let orig_w = bounds.width;
    let orig_h = bounds.height;
    let scale = (max_w / orig_w as f64).min(max_h / orig_h as f64).min(1.0);
    let out_w = ((orig_w as f64 * scale).round() as i32).max(1);
    let out_h = ((orig_h as f64 * scale).round() as i32).max(1);

    unsafe {
        let _ = SetThreadDpiAwarenessContext(-4);
        let screen_dc = GetDC(ptr::null_mut());
        if screen_dc.is_null() {
            return Err("GetDC(NULL) failed".into());
        }

        let mem_dc = CreateCompatibleDC(screen_dc);
        let hbm = CreateCompatibleBitmap(screen_dc, out_w, out_h);
        if mem_dc.is_null() || hbm.is_null() {
            if !hbm.is_null() {
                DeleteObject(hbm);
            }
            if !mem_dc.is_null() {
                DeleteDC(mem_dc);
            }
            ReleaseDC(ptr::null_mut(), screen_dc);
            return Err("CreateCompatibleBitmap failed".into());
        }

        let old = SelectObject(mem_dc, hbm);
        let ok = model_blit(
            screen_dc, mem_dc,
            frame_rect(bounds.left, bounds.top, orig_w, orig_h),
            frame_rect(0, 0, out_w, out_h),
        );
        SelectObject(mem_dc, old);
        DeleteDC(mem_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);

        if !ok {
            DeleteObject(hbm);
            return Err("Model screen capture or overlay redaction failed".into());
        }
        let jpeg_res = encode_hbitmap_jpeg(hbm, quality);
        DeleteObject(hbm);
        let jpeg = jpeg_res?;

        Ok(CapturedFrame {
            png: jpeg,
            width: out_w,
            height: out_h,
            orig_width: orig_w,
            orig_height: orig_h,
        })
    }
}

pub struct RoiFrame {
    pub frame: CapturedFrame,
    pub center_norm: [f64; 2],
    pub bounds_norm: [f64; 4], // [x1, y1, x2, y2] in 0..1000
}

/// Pure geometry helper: clamp native-pixel ROI crop around normalized `(cx_norm, cy_norm)`
/// within `[0..orig_w, 0..orig_h]` and compute exact `[x1, y1, x2, y2]` in 0..1000 coordinates.
pub fn compute_roi_rect(
    orig_w: i32,
    orig_h: i32,
    cx_norm: f64,
    cy_norm: f64,
    req_w: i32,
    req_h: i32,
) -> (i32, i32, i32, i32, [f64; 4]) {
    let ow = orig_w.max(1);
    let oh = orig_h.max(1);
    let w = req_w.clamp(120, 1280).min(ow);
    let h = req_h.clamp(90, 960).min(oh);
    let cx = (cx_norm.clamp(0.0, 1000.0) / 1000.0 * (ow - 1) as f64).round() as i32;
    let cy = (cy_norm.clamp(0.0, 1000.0) / 1000.0 * (oh - 1) as f64).round() as i32;
    let x = (cx - w / 2).clamp(0, (ow - w).max(0));
    let y = (cy - h / 2).clamp(0, (oh - h).max(0));

    let norm_x = |px: i32| -> f64 {
        if ow <= 1 {
            0.0
        } else {
            ((px as f64 * 1000.0 / (ow - 1) as f64) * 10.0).round() / 10.0
        }
    };
    let norm_y = |py: i32| -> f64 {
        if oh <= 1 {
            0.0
        } else {
            ((py as f64 * 1000.0 / (oh - 1) as f64) * 10.0).round() / 10.0
        }
    };
    let x1 = norm_x(x).clamp(0.0, 1000.0);
    let y1 = norm_y(y).clamp(0.0, 1000.0);
    let x2 = norm_x((x + w - 1).min(ow - 1)).clamp(0.0, 1000.0);
    let y2 = norm_y((y + h - 1).min(oh - 1)).clamp(0.0, 1000.0);
    (x, y, w, h, [x1, y1, x2, y2])
}

/// Capture a 1:1 native-resolution ROI crop around normalized `(cx_norm, cy_norm)`
/// (or around the current mouse cursor when `cx_norm`/`cy_norm` are `None`).
pub fn capture_screen_roi(
    cx_norm: Option<f64>,
    cy_norm: Option<f64>,
    crop_w: i32,
    crop_h: i32,
    quality: i64,
) -> Result<RoiFrame, String> {
    ensure_gdiplus();
    let bounds = primary_screen_bounds();
    let (cx, cy) = match (cx_norm, cy_norm) {
        (Some(x), Some(y)) => (x.clamp(0.0, 1000.0), y.clamp(0.0, 1000.0)),
        _ => current_cursor_norm(&bounds).unwrap_or((500.0, 500.0)),
    };
    let (src_x, src_y, out_w, out_h, bounds_norm) =
        compute_roi_rect(bounds.width, bounds.height, cx, cy, crop_w, crop_h);

    unsafe {
        let _ = SetThreadDpiAwarenessContext(-4);
        let screen_dc = GetDC(ptr::null_mut());
        if screen_dc.is_null() {
            return Err("GetDC(NULL) failed".into());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let hbm = CreateCompatibleBitmap(screen_dc, out_w, out_h);
        if mem_dc.is_null() || hbm.is_null() {
            if !hbm.is_null() {
                DeleteObject(hbm);
            }
            if !mem_dc.is_null() {
                DeleteDC(mem_dc);
            }
            ReleaseDC(ptr::null_mut(), screen_dc);
            return Err("CreateCompatibleBitmap failed for ROI".into());
        }

        let old = SelectObject(mem_dc, hbm);
        let ok = model_blit(
            screen_dc, mem_dc,
            frame_rect(bounds.left + src_x, bounds.top + src_y, out_w, out_h),
            frame_rect(0, 0, out_w, out_h),
        );
        SelectObject(mem_dc, old);
        DeleteDC(mem_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);

        if !ok {
            DeleteObject(hbm);
            return Err("Model screen capture or overlay redaction failed".into());
        }
        let jpeg_res = encode_hbitmap_jpeg(hbm, quality);
        DeleteObject(hbm);
        let jpeg = jpeg_res?;

        Ok(RoiFrame {
            frame: CapturedFrame {
                png: jpeg,
                width: out_w,
                height: out_h,
                orig_width: bounds.width,
                orig_height: bounds.height,
            },
            center_norm: [(cx * 10.0).round() / 10.0, (cy * 10.0).round() / 10.0],
            bounds_norm,
        })
    }
}

fn current_cursor_norm(bounds: &ScreenBounds) -> Option<(f64, f64)> {
    unsafe {
        let mut pt = POINT::default();
        if (GetPhysicalCursorPos(&mut pt) != 0 || GetCursorPos(&mut pt) != 0)
            && bounds.width > 1
            && bounds.height > 1
        {
            let nx = (((pt.x - bounds.left) as f64) * 1000.0 / ((bounds.width - 1) as f64))
                .clamp(0.0, 1000.0);
            let ny = (((pt.y - bounds.top) as f64) * 1000.0 / ((bounds.height - 1) as f64))
                .clamp(0.0, 1000.0);
            return Some((nx, ny));
        }
    }
    None
}

pub struct ContactSheetFrame {
    pub frame: CapturedFrame,
    pub timestamps_ms: Vec<u64>,
    pub cols: usize,
    pub rows: usize,
    pub tile_width: i32,
    pub tile_height: i32,
}

/// Compute distortion-free 2x2 (or 2x1) contact sheet layout within a 1-image token budget.
pub fn compute_contact_sheet_layout(orig_w: i32, orig_h: i32, frames: usize) -> (usize, usize, i32, i32, i32, i32, i32) {
    let cols: usize = 2;
    let rows: usize = if frames <= 2 { 1 } else { 2 };
    let gap: i32 = 4;
    let ow = orig_w.max(1) as f64;
    let oh = orig_h.max(1) as f64;
    let scale = (640.0 / ow).min(400.0 / oh).min(1.0);
    let tile_w = ((ow * scale).round() as i32).max(160);
    let tile_h = ((oh * scale).round() as i32).max(100);
    let canvas_w = tile_w * cols as i32 + gap * (cols as i32 - 1);
    let canvas_h = tile_h * rows as i32 + gap * (rows as i32 - 1);
    (cols, rows, tile_w, tile_h, gap, canvas_w, canvas_h)
}

/// Capture `frames` (2..=4, default 4) screen frames spaced across `duration_ms` (default 500ms)
/// and stitch them into a single timestamped 2x2 contact sheet JPEG (same token budget as 1 frame).
pub fn capture_contact_sheet(
    frames: usize,
    duration_ms: u64,
    quality: i64,
) -> Result<ContactSheetFrame, String> {
    ensure_gdiplus();
    let count = frames.clamp(2, 4);
    let dur = duration_ms.clamp(100, 5000);
    let bounds = primary_screen_bounds();
    let (cols, rows, tile_w, tile_h, gap, canvas_w, canvas_h) =
        compute_contact_sheet_layout(bounds.width, bounds.height, count);

    unsafe {
        let _ = SetThreadDpiAwarenessContext(-4);
        let screen_dc = GetDC(ptr::null_mut());
        if screen_dc.is_null() {
            return Err("GetDC(NULL) failed".into());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let hbm = CreateCompatibleBitmap(screen_dc, canvas_w, canvas_h);
        if mem_dc.is_null() || hbm.is_null() {
            if !hbm.is_null() {
                DeleteObject(hbm);
            }
            if !mem_dc.is_null() {
                DeleteDC(mem_dc);
            }
            ReleaseDC(ptr::null_mut(), screen_dc);
            return Err("CreateCompatibleBitmap failed for contact sheet".into());
        }

        let old_bm = SelectObject(mem_dc, hbm);

        // Fill dark background/dividers
        let bg_brush = CreateSolidBrush(rgb(20, 24, 32));
        let full_rc = RECT {
            left: 0,
            top: 0,
            right: canvas_w,
            bottom: canvas_h,
        };
        FillRect(mem_dc, &full_rc, bg_brush);
        DeleteObject(bg_brush);

        // Prepare badge resources (dark pill + crisp bold font)
        let pill_brush = CreateSolidBrush(rgb(16, 20, 28));
        let pill_pen = CreatePen(PS_SOLID, 1, rgb(88, 166, 255));
        let font_face = to_wide("Segoe UI");
        let font = CreateFontW(
            18,
            0,
            0,
            0,
            700,
            0,
            0,
            0,
            1, // DEFAULT_CHARSET
            0,
            0,
            5, // CLEARTYPE_QUALITY
            0,
            font_face.as_ptr(),
        );

        let mut ok = true;
        let t0 = Instant::now();
        let mut timestamps_ms = Vec::with_capacity(count);

        for i in 0..count {
            let target_ms = if count > 1 {
                (dur * i as u64) / (count as u64 - 1)
            } else {
                0
            };
            let elapsed_now = t0.elapsed().as_millis() as u64;
            if target_ms > elapsed_now {
                std::thread::sleep(Duration::from_millis(target_ms - elapsed_now));
            }
            let actual_ms = t0.elapsed().as_millis() as u64;
            timestamps_ms.push(actual_ms);

            let col = (i % cols) as i32;
            let row = (i / cols) as i32;
            let dx = col * (tile_w + gap);
            let dy = row * (tile_h + gap);

            if !model_blit(
                screen_dc, mem_dc,
                frame_rect(bounds.left, bounds.top, bounds.width, bounds.height),
                frame_rect(dx, dy, tile_w, tile_h),
            ) {
                ok = false;
                break;
            }

            // Stamp timestamp badge in top-left corner of each tile: "#1 t+0ms"
            let label = format!("#{} t+{}ms", i + 1, actual_ms);
            let label_w = to_wide(&label);
            let badge_w = 116;
            let badge_h = 26;
            let bx1 = dx + 8;
            let by1 = dy + 8;
            let bx2 = (bx1 + badge_w).min(dx + tile_w - 4);
            let by2 = (by1 + badge_h).min(dy + tile_h - 4);

            let old_brush = SelectObject(mem_dc, pill_brush);
            let old_pen = SelectObject(mem_dc, pill_pen);
            RoundRect(mem_dc, bx1, by1, bx2, by2, 8, 8);
            SelectObject(mem_dc, old_pen);
            SelectObject(mem_dc, old_brush);

            let old_font = if !font.is_null() {
                SelectObject(mem_dc, font)
            } else {
                ptr::null_mut()
            };
            SetBkMode(mem_dc, TRANSPARENT);
            SetTextColor(mem_dc, rgb(245, 248, 255));
            let mut text_rc = RECT {
                left: bx1 + 8,
                top: by1,
                right: bx2 - 4,
                bottom: by2,
            };
            DrawTextW(
                mem_dc,
                label_w.as_ptr(),
                -1,
                &mut text_rc,
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
            );
            if !old_font.is_null() {
                SelectObject(mem_dc, old_font);
            }
        }

        if !font.is_null() {
            DeleteObject(font);
        }
        DeleteObject(pill_pen);
        DeleteObject(pill_brush);

        SelectObject(mem_dc, old_bm);
        DeleteDC(mem_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);

        if !ok {
            DeleteObject(hbm);
            return Err("Model screen capture or overlay redaction failed".into());
        }
        let jpeg_res = encode_hbitmap_jpeg(hbm, quality);
        DeleteObject(hbm);
        let jpeg = jpeg_res?;

        Ok(ContactSheetFrame {
            frame: CapturedFrame {
                png: jpeg,
                width: canvas_w,
                height: canvas_h,
                orig_width: bounds.width,
                orig_height: bounds.height,
            },
            timestamps_ms,
            cols,
            rows,
            tile_width: tile_w,
            tile_height: tile_h,
        })
    }
}

/// Ultra-fast (~2ms) 16x10 grayscale thumbnail via GDI StretchBlt + GetDIBits for perceptual frame diff.
pub fn capture_screen_thumb() -> Option<[u8; 160]> {
    const TW: i32 = 16;
    const TH: i32 = 10;
    let bounds = primary_screen_bounds();
    unsafe {
        let _ = SetThreadDpiAwarenessContext(-4);
        let screen_dc = GetDC(ptr::null_mut());
        if screen_dc.is_null() {
            return None;
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let hbm = CreateCompatibleBitmap(screen_dc, TW, TH);
        if mem_dc.is_null() || hbm.is_null() {
            if !hbm.is_null() {
                DeleteObject(hbm);
            }
            if !mem_dc.is_null() {
                DeleteDC(mem_dc);
            }
            ReleaseDC(ptr::null_mut(), screen_dc);
            return None;
        }
        let old = SelectObject(mem_dc, hbm);
        let ok = model_blit(
            screen_dc, mem_dc,
            frame_rect(bounds.left, bounds.top, bounds.width, bounds.height),
            frame_rect(0, 0, TW, TH),
        );
        SelectObject(mem_dc, old);

        if !ok {
            DeleteObject(hbm);
            DeleteDC(mem_dc);
            ReleaseDC(ptr::null_mut(), screen_dc);
            return None;
        }
        let mut bmi = BITMAPINFO::default();
        bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as DWORD;
        bmi.bmiHeader.biWidth = TW;
        bmi.bmiHeader.biHeight = -TH;
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = 0; // BI_RGB

        let mut bgra = [0u8; (TW * TH * 4) as usize];
        let lines = GetDIBits(
            mem_dc,
            hbm,
            0,
            TH as UINT,
            bgra.as_mut_ptr() as *mut c_void,
            &mut bmi,
            0, // DIB_RGB_COLORS
        );
        DeleteObject(hbm);
        DeleteDC(mem_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);
        if lines == 0 {
            return None;
        }
        let mut out = [0u8; 160];
        for i in 0..160 {
            let b = bgra[i * 4] as u32;
            let g = bgra[i * 4 + 1] as u32;
            let r = bgra[i * 4 + 2] as u32;
            out[i] = ((r * 77 + g * 150 + b * 29) >> 8) as u8;
        }
        Some(out)
    }
}

/// Returns true only when the screen actually changed perceptually (ignores blinking carets/clocks).
pub fn thumb_changed(a: &[u8; 160], b: &[u8; 160]) -> bool {
    let mut sum: u32 = 0;
    let mut hot: u32 = 0;
    for i in 0..160 {
        let d = a[i].abs_diff(b[i]) as u32;
        sum += d;
        if d >= 10 {
            hot += 1;
        }
    }
    // Mean luma diff >= 3.5 (sum >= 560) OR >= 8 tiles changed significantly
    sum >= 560 || hot >= 8
}

/// Live OS ground truth: foreground window title, normalized cursor (0..1000), hover window title.
pub fn desktop_context() -> Json {
    let bounds = primary_screen_bounds();
    let mut fg_title = String::new();
    let mut hover_title = String::new();
    let mut cursor_json = Json::Null;

    unsafe {
        let _ = SetThreadDpiAwarenessContext(-4);
        let fg = GetForegroundWindow();
        if !fg.is_null() {
            let mut buf = [0u16; 200];
            let len = GetWindowTextW(fg, buf.as_mut_ptr(), buf.len() as i32);
            if len > 0 {
                fg_title = from_wide(&buf[..len as usize]).trim().to_string();
            }
        }
        let mut pt = POINT::default();
        if GetPhysicalCursorPos(&mut pt) != 0 || GetCursorPos(&mut pt) != 0 {
            if bounds.width > 1 && bounds.height > 1 {
                let nx = (((pt.x - bounds.left) as f64) * 1000.0 / ((bounds.width - 1) as f64))
                    .round()
                    .clamp(0.0, 1000.0) as i64;
                let ny = (((pt.y - bounds.top) as f64) * 1000.0 / ((bounds.height - 1) as f64))
                    .round()
                    .clamp(0.0, 1000.0) as i64;
                cursor_json = Json::Arr(vec![Json::Num(nx as f64), Json::Num(ny as f64)]);
            }
            let h = WindowFromPoint(pt);
            if !h.is_null() {
                let root = GetAncestor(h, GA_ROOT);
                let target = if !root.is_null() { root } else { h };
                let mut buf = [0u16; 200];
                let len = GetWindowTextW(target, buf.as_mut_ptr(), buf.len() as i32);
                if len > 0 {
                    hover_title = from_wide(&buf[..len as usize]).trim().to_string();
                }
            }
        }
    }

    Json::obj(vec![
        ("foreground_title", Json::Str(fg_title)),
        ("cursor", cursor_json),
        ("hover_title", Json::Str(hover_title)),
    ])
}

/// Concise 1-line OS context summary for zero-cost prompt grounding.
pub fn desktop_context_line() -> String {
    let ctx = desktop_context();
    let fg = ctx
        .get("foreground_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let hover = ctx
        .get("hover_title")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let cur = match ctx.get("cursor").and_then(|v| v.as_arr()) {
        Some(a) if a.len() == 2 => format!(
            "({:.0},{:.0})",
            a[0].as_f64().unwrap_or(0.0),
            a[1].as_f64().unwrap_or(0.0)
        ),
        _ => "?".into(),
    };
    let fg_disp = if fg.is_empty() { "桌面/无标题" } else { fg };
    if !hover.is_empty() && hover != fg {
        format!("[当前窗口] 前台=\"{}\" | 悬停=\"{}\" | 光标={}", fg_disp, hover, cur)
    } else {
        format!("[当前窗口] 前台=\"{}\" | 光标={}", fg_disp, cur)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_bar_mask_clips_and_scales_inside_each_model_tile() {
        let screen = frame_rect(0, 0, 2560, 1600);
        let bar = frame_rect(887, 1460, 786, 84);
        let tile = frame_rect(644, 404, 640, 400);
        let r = model_mask(bar, screen, tile).unwrap();
        assert_eq!((r.left, r.top, r.right, r.bottom), (864, 768, 1064, 791));
        let roi = frame_rect(1530, 1400, 240, 120);
        let dst = frame_rect(0, 0, 240, 120);
        let r = model_mask(bar, roi, dst).unwrap();
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 60, 143, 120));
        assert!(model_mask(bar, frame_rect(0, 0, 300, 150), dst).is_none());
        let r = model_mask(frame_rect(-200, 200, 350, 100), screen, tile).unwrap();
        assert_eq!(r.left, tile.left);
        assert_eq!(r.right, 683);
    }

    #[test]
    fn roi_rect_centers_and_clamps_to_screen_bounds() {
        // Center of 2560x1600 screen
        let (x, y, w, h, norm) = compute_roi_rect(2560, 1600, 500.0, 500.0, 480, 360);
        assert_eq!((w, h), (480, 360));
        assert!((x - 1040).abs() <= 1);
        assert!((y - 620).abs() <= 1);
        assert!(norm[0] < 500.0 && norm[2] > 500.0);
        assert!(norm[1] < 500.0 && norm[3] > 500.0);

        // Top-left corner clamping
        let (x0, y0, w0, h0, norm0) = compute_roi_rect(2560, 1600, 0.0, 0.0, 480, 360);
        assert_eq!((x0, y0, w0, h0), (0, 0, 480, 360));
        assert_eq!(norm0[0], 0.0);
        assert_eq!(norm0[1], 0.0);

        // Bottom-right corner clamping
        let (x1, y1, w1, h1, norm1) = compute_roi_rect(2560, 1600, 1000.0, 1000.0, 480, 360);
        assert_eq!((x1, y1, w1, h1), (2560 - 480, 1600 - 360, 480, 360));
        assert_eq!(norm1[2], 1000.0);
        assert_eq!(norm1[3], 1000.0);
    }

    #[test]
    fn contact_sheet_layout_fits_single_frame_budget() {
        let (cols, rows, tw, th, gap, cw, ch) = compute_contact_sheet_layout(2560, 1600, 4);
        assert_eq!((cols, rows, tw, th, gap), (2, 2, 640, 400, 4));
        assert_eq!((cw, ch), (1284, 804));

        let (cols2, rows2, tw2, th2, _, cw2, ch2) = compute_contact_sheet_layout(1920, 1080, 2);
        assert_eq!((cols2, rows2), (2, 1));
        assert_eq!((tw2, th2), (640, 360));
        assert_eq!((cw2, ch2), (1284, 360));
    }

    #[test]
    fn thumb_diff_suppresses_static_and_detects_real_change() {
        let base = [120u8; 160];
        let mut tiny_jitter = base;
        tiny_jitter[0] = 123;
        tiny_jitter[1] = 118;
        assert!(!thumb_changed(&base, &tiny_jitter));

        let mut changed = base;
        for i in 0..10 {
            changed[i] = 140;
        }
        assert!(thumb_changed(&base, &changed));
    }
}
