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

/// Capture primary screen, downscale to max 1280x800 with HALFTONE, encode as compact JPEG via native GDI+.
/// Typical total time: ~15-25ms; output ~70-100KB.
pub fn capture_screen_png() -> Result<CapturedFrame, String> {
    capture_scaled(1280.0, 800.0, JPEG_QUALITY)
}

/// Smaller preview frame (960x600, q60) used for automatic live-feed: ~half the vision tokens.
pub fn capture_screen_compact() -> Result<CapturedFrame, String> {
    capture_scaled(960.0, 600.0, 60)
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
        if out_w == orig_w && out_h == orig_h {
            BitBlt(mem_dc, 0, 0, out_w, out_h, screen_dc, bounds.left, bounds.top, SRCCOPY | CAPTUREBLT);
        } else {
            SetStretchBltMode(mem_dc, HALFTONE);
            StretchBlt(
                mem_dc, 0, 0, out_w, out_h,
                screen_dc, bounds.left, bounds.top, orig_w, orig_h,
                SRCCOPY | CAPTUREBLT,
            );
        }
        SelectObject(mem_dc, old);
        DeleteDC(mem_dc);
        ReleaseDC(ptr::null_mut(), screen_dc);

        // Encode HBITMAP -> JPEG in memory via GDI+ IStream
        let mut gp_bitmap: *mut c_void = ptr::null_mut();
        let st1 = GdipCreateBitmapFromHBITMAP(hbm, ptr::null_mut(), &mut gp_bitmap);
        DeleteObject(hbm);
        if st1 != 0 || gp_bitmap.is_null() {
            return Err(format!("GdipCreateBitmapFromHBITMAP failed: {}", st1));
        }

        let mut stream: *mut c_void = ptr::null_mut();
        let hr = CreateStreamOnHGlobal(ptr::null_mut(), TRUE, &mut stream);
        if hr != 0 || stream.is_null() {
            GdipDisposeImage(gp_bitmap);
            return Err(format!("CreateStreamOnHGlobal failed: 0x{:x}", hr));
        }

        let mut quality = quality;
        let mut params = EncoderParameters {
            Count: 1,
            Parameter: [EncoderParameter {
                Guid: ENCODER_QUALITY,
                NumberOfValues: 1,
                Type: 4, // EncoderParameterValueTypeLong
                Value: &mut quality as *mut i64 as *mut c_void,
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
        Ok(CapturedFrame {
            png: jpeg,
            width: out_w,
            height: out_h,
            orig_width: orig_w,
            orig_height: orig_h,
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
        SetStretchBltMode(mem_dc, HALFTONE);
        StretchBlt(
            mem_dc,
            0,
            0,
            TW,
            TH,
            screen_dc,
            bounds.left,
            bounds.top,
            bounds.width,
            bounds.height,
            SRCCOPY | CAPTUREBLT,
        );
        SelectObject(mem_dc, old);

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
