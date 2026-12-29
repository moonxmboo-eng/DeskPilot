//! Native drawing primitives for the floating palette and its dialogs.
//! Coordinates are logical pixels. Text and hit testing share the same scale.
use super::*;
use std::ffi::c_void;

type Gp = *mut c_void;
#[link(name = "gdiplus")]
extern "system" {
    fn GdipCreateFromHDC(dc: HDC, g: *mut Gp) -> i32;
    fn GdipDeleteGraphics(g: Gp) -> i32;
    fn GdipSetSmoothingMode(g: Gp, mode: i32) -> i32;
    fn GdipScaleWorldTransform(g: Gp, x: f32, y: f32, order: i32) -> i32;
    fn GdipCreateSolidFill(argb: u32, brush: *mut Gp) -> i32;
    fn GdipDeleteBrush(brush: Gp) -> i32;
    fn GdipCreatePen1(argb: u32, width: f32, unit: i32, pen: *mut Gp) -> i32;
    fn GdipSetPenLineCap197819(pen: Gp, start: i32, end: i32, dash: i32) -> i32;
    fn GdipDeletePen(pen: Gp) -> i32;
    fn GdipDrawLine(g: Gp, pen: Gp, x: f32, y: f32, x2: f32, y2: f32) -> i32;
    fn GdipDrawArc(g: Gp, pen: Gp, x: f32, y: f32, w: f32, h: f32, a: f32, b: f32) -> i32;
    fn GdipFillEllipse(g: Gp, brush: Gp, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipCreatePath(mode: i32, path: *mut Gp) -> i32;
    fn GdipAddPathArc(path: Gp, x: f32, y: f32, w: f32, h: f32, a: f32, b: f32) -> i32;
    fn GdipClosePathFigure(path: Gp) -> i32;
    fn GdipFillPath(g: Gp, brush: Gp, path: Gp) -> i32;
    fn GdipDeletePath(path: Gp) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn CreateRoundRectRgn(l: i32, t: i32, r: i32, b: i32, w: i32, h: i32) -> HANDLE;
}
#[link(name = "user32")]
extern "system" {
    fn GetDpiForSystem() -> u32;
    fn SetWindowRgn(hwnd: HWND, rgn: HANDLE, redraw: BOOL) -> i32;
    fn TrackMouseEvent(event: *mut MouseTrack) -> BOOL;
    pub(super) fn GetFocus() -> HWND;
    fn AdjustWindowRectExForDpi(r: *mut RECT, style: DWORD, menu: BOOL, ex: DWORD, dpi: u32) -> BOOL;
}

#[repr(C)]
struct MouseTrack {
    size: u32,
    flags: u32,
    hwnd: HWND,
    time: u32,
}
pub(super) const WM_MOUSELEAVE: UINT = 0x02A3;
pub(super) unsafe fn track_leave(hwnd: HWND) {
    TrackMouseEvent(&mut MouseTrack {
        size: std::mem::size_of::<MouseTrack>() as u32,
        flags: 2,
        hwnd,
        time: 0,
    });
}

// Use RGB hex notation for both GDI and GDI+ drawing.
pub(super) const PAPER: u32 = 0xFFFFFF;
pub(super) const INK: u32 = 0x242439;
pub(super) const MUTED: u32 = 0x65677F;
pub(super) const IRIS: u32 = 0x6252DA;
pub(super) const FOG: u32 = 0xF1F0FD;
pub(super) const LINE: u32 = 0xDDDEEA;
pub(super) fn color(hex: u32) -> COLORREF {
    rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

static SCALE: OnceLock<f32> = OnceLock::new();
pub(super) fn scale() -> f32 {
    *SCALE.get_or_init(|| unsafe {
        let mut work = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut work as *mut _ as _, 0);
        let dpi = GetDpiForSystem().max(96) as f32 / 96.;
        let fit = ((work.bottom - work.top) as f32 / 590.).min((work.right - work.left) as f32 / 560.);
        dpi.min(fit.max(1.0))
    })
}
pub(super) fn px(n: i32) -> i32 {
    (n as f32 * scale()).round() as i32
}

pub(super) fn area(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT {
        left: px(x),
        top: px(y),
        right: px(x + w),
        bottom: px(y + h),
    }
}

pub(super) unsafe fn dialog_size(w: i32, h: i32) -> (i32, i32) {
    let mut r = area(0, 0, w, h);
    AdjustWindowRectExForDpi(
        &mut r,
        WS_CAPTION | WS_SYSMENU,
        FALSE,
        WS_EX_TOPMOST,
        GetDpiForSystem(),
    );
    (r.right - r.left, r.bottom - r.top)
}

pub(super) unsafe fn clip_corners(hwnd: HWND, w: i32, h: i32, r: i32) {
    let d = px(2 * r);
    let region = CreateRoundRectRgn(0, 0, w + 1, h + 1, d, d);
    // On success the region belongs to USER32.
    if !region.is_null() && SetWindowRgn(hwnd, region, TRUE) == 0 {
        DeleteObject(region);
    }
}

pub(super) fn motion_allowed() -> bool {
    let mut on: BOOL = FALSE;
    unsafe { SystemParametersInfoW(0x1042, 0, &mut on as *mut _ as _, 0) != 0 && on != FALSE }
}

pub(super) unsafe fn text_line(dc: HDC, font: HFONT, ink: u32, mut rect: RECT, text: &str, align: UINT) {
    let old = SelectObject(dc, font);
    SetBkMode(dc, TRANSPARENT);
    SetTextColor(dc, color(ink));
    let wide = to_wide(text);
    DrawTextW(
        dc,
        wide.as_ptr(),
        (wide.len() - 1) as i32,
        &mut rect,
        align | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
    );
    SelectObject(dc, old);
}

// Composite the graphics and ClearType text offscreen. Never delete a selected bitmap.
pub(super) unsafe fn buffered(dst: HDC, rc: RECT, paint: impl FnOnce(HDC)) {
    let dc = CreateCompatibleDC(dst);
    let bmp = CreateCompatibleBitmap(dst, rc.right, rc.bottom);
    if !dc.is_null() && !bmp.is_null() {
        let prev = SelectObject(dc, bmp);
        paint(dc);
        BitBlt(dst, 0, 0, rc.right, rc.bottom, dc, 0, 0, SRCCOPY);
        SelectObject(dc, prev);
    } else {
        paint(dst);
    }
    if !bmp.is_null() {
        DeleteObject(bmp);
    }
    if !dc.is_null() {
        DeleteDC(dc);
    }
}

// Short, interruptible transitions. All positions are derived from elapsed time,
// so a delayed paint jumps to the current pose instead of queuing old frames.
#[derive(Clone, Copy)]
struct Ease {
    from: f32,
    to: f32,
    start: Instant,
}
impl Ease {
    fn new(value: f32, now: Instant) -> Self {
        Self {
            from: value,
            to: value,
            start: now,
        }
    }
    fn sample(&self, now: Instant) -> f32 {
        let t = (now.saturating_duration_since(self.start).as_secs_f32() / 0.19).min(1.);
        self.from + (self.to - self.from) * (1. - (1. - t).powi(3))
    }
    fn aim(&mut self, value: f32, now: Instant, enabled: bool) {
        if self.to != value {
            self.from = if enabled { self.sample(now) } else { value };
            self.to = value;
            self.start = now;
        }
    }
    fn moving(&self, now: Instant) -> bool {
        self.from != self.to && now.saturating_duration_since(self.start).as_millis() < 190
    }
}

#[derive(Clone, Copy)]
pub(super) struct Motion {
    birth: Instant,
    step: Instant,
    mode: Tone,
    previous: [u32; 3],
    next_blink: Instant,
    success: Option<Instant>,
    bubble: Option<Instant>,
    gaze: Ease,
    focus: Ease,
    send: Ease,
    settings: Ease,
    mic: Ease,
    attention: Ease,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Tone {
    Ready,
    Run,
    Hear,
    Review,
    Sleep,
    Error,
    Happy,
}
impl Tone {
    fn of(s: &str) -> Self {
        match s {
            "listening" => Self::Hear,
            "running" => Self::Run,
            "waiting" => Self::Review,
            "error" => Self::Error,
            "paused" => Self::Sleep,
            _ => Self::Ready,
        }
    }
    // Sky, periwinkle and rose are the three stops of a continuous porcelain rim.
    fn colors(self) -> [u32; 3] {
        match self {
            Self::Ready => [0x90DDE6, 0xB6AEF7, 0xE8BCE1],
            Self::Run => [0x3AC7FA, 0x766AFF, 0xCC90F9],
            Self::Hear => [0xC4A0FF, 0xFF88B6, 0xFFAE81],
            Self::Review => [0xF5AF65, 0xF3C46A, 0xF2A981],
            Self::Sleep => [0xB6C4D6, 0xA2ACC5, 0xB9BFD1],
            Self::Error => [0xFB848F, 0xEF607F, 0xFFA276],
            Self::Happy => [0x58D6C5, 0x7FCCE6, 0xB5AFF6],
        }
    }
}
fn blend(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0., 1.);
    let c = |k: u32| {
        let x = ((a >> k) & 255) as f32;
        let y = ((b >> k) & 255) as f32;
        (x + (y - x) * t).round() as u32
    };
    (c(16) << 16) | (c(8) << 8) | c(0)
}
fn flag(b: bool) -> f32 {
    if b {
        1.
    } else {
        0.
    }
}

impl Motion {
    pub(super) fn new() -> Self {
        let now = Instant::now();
        let zero = Ease::new(0., now);
        Self {
            birth: now,
            step: now,
            mode: Tone::Ready,
            previous: Tone::Ready.colors(),
            next_blink: now + Duration::from_millis(3570),
            success: None,
            bubble: None,
            gaze: zero,
            focus: zero,
            send: zero,
            settings: zero,
            mic: zero,
            attention: zero,
        }
    }
    fn palette(&self, now: Instant, enabled: bool) -> [u32; 3] {
        let p = if enabled {
            (now.saturating_duration_since(self.step).as_secs_f32() / 0.28).min(1.)
        } else {
            1.
        };
        let end = self.mode.colors();
        std::array::from_fn(|i| blend(self.previous[i], end[i], p * p * (3. - 2. * p)))
    }
    pub(super) fn celebrate(&mut self) {
        self.success = Some(Instant::now());
    }
    pub(super) fn reveal(&mut self) {
        self.bubble = Some(Instant::now());
    }
    fn reveal_progress(&self, now: Instant, enabled: bool) -> f32 {
        if !enabled {
            return 1.;
        }
        self.bubble.map_or(1., |birth| {
            (now.saturating_duration_since(birth).as_secs_f32() / 0.32).min(1.)
        })
    }
    fn blink(&self, now: Instant) -> f32 {
        if now < self.next_blink {
            return 0.;
        }
        let t = now.duration_since(self.next_blink).as_secs_f32();
        ((t / 0.16).min(1.) * std::f32::consts::PI).sin().max(0.)
    }
}

pub(super) unsafe fn update_motion(hwnd: HWND, hub: &UiHub) {
    let now = Instant::now();
    let (ms, bubble, animate_bubble) = {
        let mut st = hub.state.lock().unwrap();
        let ui = &mut *st;
        let m = &mut ui.animation;
        let enabled = ui.motion;
        let focused = GetFocus() == ui.edit_hwnd as HWND && ui.edit_hwnd != 0;
        let aim = if ui.pilot_hover {
            -0.35
        } else if ui.btn_hover || ui.mic_hover || ui.set_hover || ui.pen_hover {
            1.
        } else if focused || ui.edit_hover {
            0.68
        } else {
            0.
        };
        m.gaze.aim(aim, now, enabled);
        m.focus.aim(flag(focused), now, enabled);
        m.send.aim(flag(ui.btn_hover), now, enabled);
        m.settings.aim(flag(ui.set_hover), now, enabled);
        m.mic.aim(flag(ui.mic_hover), now, enabled);
        m.attention.aim(flag(ui.pilot_hover), now, enabled);
        let mut mode = Tone::of(&ui.status_state);
        if let Some(at) = m.success {
            if now.duration_since(at).as_millis() >= 1550
                || matches!(mode, Tone::Error | Tone::Sleep | Tone::Review)
            {
                m.success = None;
            } else if mode == Tone::Ready {
                mode = Tone::Happy;
            }
        }
        if mode != m.mode {
            m.previous = m.palette(now, enabled);
            m.mode = mode;
            m.step = now;
        }
        if now >= m.next_blink + Duration::from_millis(360) {
            m.next_blink =
                now + Duration::from_millis(3400 + (now.duration_since(m.birth).as_millis() % 1800) as u64);
        }
        let since = now.duration_since(m.step).as_millis();
        let easing = [m.send, m.settings, m.mic, m.attention, m.focus, m.gaze]
            .iter()
            .any(|t| t.moving(now));
        let blinking = matches!(mode, Tone::Ready | Tone::Hear | Tone::Run);
        let bubble = m.bubble.is_some();
        if m.reveal_progress(now, enabled) >= 1. {
            m.bubble = None;
        }
        let mut ms = if enabled {
            if easing || since < 400 || m.bubble.is_some() || (blinking && now >= m.next_blink) {
                16
            } else if mode == Tone::Run || mode == Tone::Happy {
                32
            } else if blinking {
                m.next_blink.saturating_duration_since(now).as_millis().max(12) as u32
            } else {
                0
            }
        } else {
            0
        };
        if let Some(at) = m.success {
            let delay = (1550u128.saturating_sub(now.duration_since(at).as_millis())).max(12) as u32;
            if ms == 0 || ms > delay {
                ms = delay;
            }
        }
        (ms, ui.bubble_hwnd as HWND, bubble)
    };
    if ms == 0 {
        KillTimer(hwnd, TIMER_PILOT);
    } else {
        SetTimer(hwnd, TIMER_PILOT, ms, ptr::null());
    }
    InvalidateRect(hwnd, ptr::null(), FALSE);
    if animate_bubble && !bubble.is_null() && IsWindowVisible(bubble) != 0 {
        InvalidateRect(bubble, ptr::null(), FALSE);
    }
}

#[derive(Clone, Copy, Default)]
struct Pose {
    lift: f32,
    look: f32,
    ears: f32,
    blink: f32,
    spark: f32,
    tilt: f32,
}
fn pose(m: &Motion, now: Instant, active: bool, level: f32) -> Pose {
    if !active {
        return Pose::default();
    }
    let t = now.duration_since(m.step).as_secs_f32();
    let wave = (t * 4.7).sin();
    let nod = (t * std::f32::consts::PI / 0.38).min(std::f32::consts::PI).sin();
    let hover = m.attention.sample(now);
    let mut p = Pose {
        lift: -1.45 * nod - hover * 1.4,
        look: m.gaze.sample(now),
        ears: 1.5 * nod + hover * 2.3,
        blink: m.blink(now),
        spark: hover,
        tilt: hover * 1.6,
    };
    match m.mode {
        Tone::Run => {
            p.lift -= wave * 1.35;
            p.ears += (t * 8.4).sin() * 1.6;
            p.look += 0.65;
            p.tilt += 0.7 * wave;
        }
        Tone::Happy => {
            p.lift -= 1.9 * nod;
            p.ears += 2.;
            p.spark = (1. - t / 1.5).max(0.).sqrt();
            p.tilt -= 1.8 * nod;
        }
        Tone::Hear => {
            p.lift -= level * 1.5;
            p.ears += level * 3.;
            p.spark = level;
        }
        Tone::Sleep => {
            p.lift = 1.2;
            p.ears = -2.;
            p.blink = 1.;
        }
        Tone::Review => {
            p.tilt -= 1.3;
            p.look = 0.45;
        }
        _ => {}
    }
    p
}

pub(super) struct Art(pub(super) Gp);
impl Drop for Art {
    fn drop(&mut self) {
        unsafe {
            GdipDeleteGraphics(self.0);
        }
    }
}
impl Art {
    pub(super) unsafe fn init() {
        static INIT: OnceLock<usize> = OnceLock::new();
        INIT.get_or_init(|| {
            let mut token = 0;
            let input = GdiplusStartupInput {
                GdiplusVersion: 1,
                DebugEventCallback: ptr::null_mut(),
                SuppressBackgroundThread: FALSE,
                SuppressExternalCodecs: FALSE,
            };
            GdiplusStartup(&mut token, &input, ptr::null_mut());
            token
        });
    }
    unsafe fn new(dc: HDC) -> Self {
        Self::init();
        let mut g = ptr::null_mut();
        GdipCreateFromHDC(dc, &mut g);
        GdipSetSmoothingMode(g, 4);
        GdipScaleWorldTransform(g, scale(), scale(), 0);
        Self(g)
    }

    pub(super) fn brush(&self, ink: u32, draw: impl FnOnce(Gp)) {
        unsafe {
            let mut b = ptr::null_mut();
            if GdipCreateSolidFill(0xff000000 | ink, &mut b) == 0 {
                draw(b);
                GdipDeleteBrush(b);
            }
        }
    }
    pub(super) fn pen(&self, ink: u32, width: f32, draw: impl FnOnce(Gp)) {
        unsafe {
            let mut p = ptr::null_mut();
            if GdipCreatePen1(0xff000000 | ink, width, 0, &mut p) == 0 {
                GdipSetPenLineCap197819(p, 2, 2, 0);
                draw(p);
                GdipDeletePen(p);
            }
        }
    }
    pub(super) fn line(&self, ink: u32, width: f32, x: f32, y: f32, x2: f32, y2: f32) {
        self.pen(ink, width, |p| unsafe {
            GdipDrawLine(self.0, p, x, y, x2, y2);
        });
    }
    pub(super) fn arc(&self, ink: u32, width: f32, x: f32, y: f32, radius: f32, start: f32, sweep: f32) {
        self.pen(ink, width, |p| unsafe {
            GdipDrawArc(
                self.0,
                p,
                x - radius,
                y - radius,
                2. * radius,
                2. * radius,
                start,
                sweep,
            );
        });
    }
    pub(super) fn dot(&self, ink: u32, x: f32, y: f32, r: f32) {
        self.brush(ink, |b| unsafe {
            GdipFillEllipse(self.0, b, x - r, y - r, 2. * r, 2. * r);
        });
    }
    pub(super) fn round(&self, ink: u32, x: f32, y: f32, w: f32, h: f32, r: f32) {
        self.brush(ink, |b| self.fillet(b, x, y, w, h, r));
    }
    fn fillet(&self, b: Gp, x: f32, y: f32, w: f32, h: f32, r: f32) {
        let d = (r * 2.).min(w).min(h);
        unsafe {
            let mut path = ptr::null_mut();
            if GdipCreatePath(0, &mut path) != 0 {
                return;
            }
            for (dx, dy, angle) in [
                (0., 0., 180.),
                (w - d, 0., 270.),
                (w - d, h - d, 0.),
                (0., h - d, 90.),
            ] {
                GdipAddPathArc(path, x + dx, y + dy, d, d, angle, 90.);
            }
            GdipClosePathFigure(path);
            GdipFillPath(self.0, b, path);
            GdipDeletePath(path);
        }
    }
    fn mic(&self, ink: u32, x: f32, y: f32) {
        self.round(ink, x - 3.9, y - 10., 7.8, 13., 3.9);
        self.round(PAPER, x - 2.1, y - 8.2, 4.2, 9.4, 2.1);
        self.arc(ink, 1.9, x, y - 1., 7., 0., 180.);
        self.line(ink, 1.9, x, y + 6., x, y + 9.);
        self.line(ink, 1.9, x - 3., y + 9., x + 3., y + 9.);
    }
    fn sliders(&self, ink: u32, x: f32, y: f32, hover: f32) {
        for (dx, dy) in [(-3. + hover * 5., -4.5), (3. - hover * 5., 4.5)] {
            self.line(ink, 1.9, x - 8., y + dy, x + 8., y + dy);
            self.dot(ink, x + dx, y + dy, 3.6);
            self.dot(PAPER, x + dx, y + dy, 1.8);
        }
    }
}

#[link(name = "gdiplus")]
extern "system" {
    fn GdipCreateLineBrush(
        a: *const [f32; 2],
        b: *const [f32; 2],
        c0: u32,
        c1: u32,
        wrap: i32,
        brush: *mut Gp,
    ) -> i32;
    fn GdipSetLinePresetBlend(brush: Gp, colors: *const u32, positions: *const f32, count: i32) -> i32;
    fn GdipAddPathBezier(
        p: Gp,
        x1: f32,
        y1: f32,
        x2: f32,
        y2: f32,
        x3: f32,
        y3: f32,
        x4: f32,
        y4: f32,
    ) -> i32;
    fn GdipFillPolygon(g: Gp, brush: Gp, points: *const [f32; 2], n: i32, mode: i32) -> i32;
}
fn opaque(c: u32) -> u32 {
    0xFF000000 | c
}
impl Art {
    fn gradient(&self, from: [f32; 2], to: [f32; 2], colors: [u32; 3], draw: impl FnOnce(Gp)) {
        unsafe {
            let mut brush = ptr::null_mut();
            let colors = colors.map(opaque);
            if GdipCreateLineBrush(&from, &to, colors[0], colors[2], 1, &mut brush) == 0 {
                GdipSetLinePresetBlend(brush, colors.as_ptr(), [0., 0.5, 1.].as_ptr(), 3);
                draw(brush);
                GdipDeleteBrush(brush);
            } else {
                self.brush(colors[1], draw);
            }
        }
    }
    pub(super) fn wash(&self, colors: [u32; 3], rect: [f32; 4], radius: f32, across: bool) {
        let [x, y, w, h] = rect;
        let end = if across { [x + w, y] } else { [x, y + h] };
        self.gradient([x, y], end, colors, |brush| {
            self.fillet(brush, x, y, w, h, radius)
        });
    }
    pub(super) fn lens(&self, colors: [u32; 3], x: f32, y: f32, r: f32) {
        self.gradient([x - r * 0.42, y - r], [x + r * 0.42, y + r], colors, |b| unsafe {
            GdipFillEllipse(self.0, b, x - r, y - r, r * 2., r * 2.);
        });
    }
    pub(super) fn poly(&self, c: u32, pts: &[[f32; 2]]) {
        self.brush(c, |b| unsafe {
            GdipFillPolygon(self.0, b, pts.as_ptr(), pts.len() as i32, 0);
        });
    }
    pub(super) fn star(&self, x: f32, y: f32, r: f32, c: u32) {
        if r < 0.35 {
            return;
        }
        let a = r * 0.28;
        self.poly(
            c,
            &[
                [x, y - r * 1.17],
                [x + a, y - a],
                [x + r, y],
                [x + a, y + a],
                [x, y + r * 1.17],
                [x - a, y + a],
                [x - r, y],
                [x - a, y - a],
            ],
        );
    }
    fn wing(&self, x: f32, y: f32, side: f32, raise: f32, shade: u32, ice: u32) {
        let top = y - 6. - raise;
        let tip = x + side * 23.;
        let base = x + side * 13.;
        self.gradient(
            [x, top],
            [x, y + 8.],
            [ice, blend(ice, shade, 0.4), shade],
            |b| unsafe {
                let mut path = ptr::null_mut();
                if GdipCreatePath(0, &mut path) != 0 {
                    return;
                }
                GdipAddPathBezier(
                    path,
                    base,
                    y - 2.,
                    base + side * 4.,
                    y - 3.,
                    tip,
                    top - 3.,
                    tip,
                    top + 1.,
                );
                GdipAddPathBezier(
                    path,
                    tip,
                    top + 1.,
                    tip,
                    top + 5.,
                    tip - side * 1.,
                    y + 1.,
                    base + side * 5.,
                    y + 2.,
                );
                GdipAddPathBezier(
                    path,
                    base + side * 5.,
                    y + 2.,
                    tip,
                    y + 2.,
                    tip - side * 4.,
                    y + 9.,
                    base,
                    y + 8.,
                );
                GdipClosePathFigure(path);
                GdipFillPath(self.0, b, path);
                GdipDeletePath(path);
            },
        );
        self.line(ice, 1.3, x + side * 17., y + 0.8, x + side * 20.5, top + 3.6);
    }
    fn pilot(&self, x: f32, y: f32, mode: Tone, p: Pose) {
        let (ice, mid, shade, iris) = match mode {
            Tone::Run => (0x97FBFF, 0x799DFF, 0x5E46D3, 0x7DF6FF),
            Tone::Hear => (0xFFE7C5, 0xFF9DC9, 0xC95699, 0xFFDAAA),
            Tone::Review => (0xFFF1BA, 0xFFCB7F, 0xE78843, 0xFFE691),
            Tone::Sleep => (0xE4EBF7, 0xB9C6E5, 0x8490B6, 0xD9E3F7),
            Tone::Error => (0xFFE3D5, 0xFF939A, 0xDB4564, 0xFFB8AC),
            Tone::Happy => (0xCAFFF4, 0x61DCCA, 0x428DBA, 0x90FFE2),
            Tone::Ready => (0xADF3FF, 0xA29BFF, 0x7261DB, 0x7EFFE0),
        };
        let y = y + p.lift;
        let x = x + p.tilt * 0.62;
        self.line(shade, 1.65, x + 0.6, y - 11., x + 3. + p.tilt, y - 16.);
        self.star(x + 3.6 + p.tilt, y - 17., 4.15, 0xFFB133);
        self.star(x + 3.5 + p.tilt, y - 17.25, 2.1, 0xFFF1AC);
        for dir in [-1., 1.] {
            self.wing(x, y, dir, p.ears - dir * p.tilt, shade, ice);
        }
        self.wash([mid, shade, shade], [x - 16., y - 12.6, 32., 27.], 12.6, false);
        self.wash(
            [ice, mid, blend(mid, PAPER, 0.19)],
            [x - 15.65, y - 12.45, 31.3, 24.9],
            12.35,
            false,
        );
        self.wash(
            [blend(mid, PAPER, 0.65), mid, ice],
            [x - 14.15, y - 8.25, 28.3, 19.],
            9.5,
            false,
        );
        self.wash(
            [0x171630, 0x2A2950, 0x404378],
            [x - 13.65, y - 7.75, 27.3, 17.8],
            8.9,
            false,
        );
        self.line(PAPER, 1.45, x - 5.2, y - 10.1, x - 1.4, y - 10.5);
        self.dot(PAPER, x - 7.5, y - 9.2, 0.65);
        let face_y = y + 0.55 + p.tilt * 0.26;
        let gaze = p.look * 1.3;
        for dir in [-1., 1.] {
            let xx = x + 5.2 * dir + gaze;
            let yy = face_y + dir * p.tilt * 0.45;
            if mode == Tone::Error {
                self.line(iris, 2., xx - 1.8, yy - 1.8, xx + 1.8, yy + 1.8);
                self.line(iris, 2., xx + 1.8, yy - 1.8, xx - 1.8, yy + 1.8);
            } else if mode == Tone::Happy {
                self.arc(iris, 2.25, xx, yy + 1.3, 2.45, 192., 156.);
            } else if mode == Tone::Sleep || p.blink > 0.85 {
                self.arc(iris, 1.8, xx, yy - 0.3, 2.2, 30., 120.);
            } else {
                let h = if mode == Tone::Hear { 7.25 } else { 6.3 } * (1. - p.blink * 0.9);
                self.wash(
                    [PAPER, iris, blend(iris, 0x64CADF, 0.35)],
                    [xx - 1.83, yy - h / 2., 3.66, h],
                    1.83,
                    false,
                );
            }
            self.line(
                0xFF93B4,
                1.6,
                x + dir * 8.3 - 1. + gaze * 0.45,
                yy + 3.35,
                x + dir * 8.3 + 1. + gaze * 0.45,
                yy + 3.2,
            );
        }
        match mode {
            Tone::Review | Tone::Hear => self.dot(PAPER, x + gaze, face_y + 3.6, 1.08 + p.spark * 0.64),
            Tone::Error => self.arc(PAPER, 1.15, x, face_y + 5., 1.7, 206., 128.),
            Tone::Sleep => {}
            _ => self.arc(PAPER, 1.35, x + gaze, face_y + 2.7, 1.85, 22., 136.),
        }
        self.star(x + 18.8, y - 11.2, 2.9 * (0.5 + p.spark), 0xFFAD3C);
        self.star(x - 18.7, y - 12.3, 3.3 * p.spark, 0x8F7BF4);
    }
    fn plane(&self, x: f32, y: f32, k: f32, main: u32, fold: u32) {
        let pt = |a: f32, b: f32| [x + a * k, y + b * k];
        self.poly(
            main,
            &[
                pt(-10., -1.),
                pt(9.4, -9.2),
                pt(3.1, 10.2),
                pt(-1.8, 4.),
                pt(5.8, -5.9),
                pt(-4.1, 2.1),
            ],
        );
        self.poly(fold, &[pt(-4.1, 2.1), pt(5.8, -5.9), pt(-1.8, 4.), pt(-3.8, 8.3)]);
    }
    fn route(&self, w: f32) {
        for i in 0..24 {
            let t = i as f32 / 23.;
            let y = 33. + (t * 6.4).sin() * 7.5;
            self.dot(blend(PAPER, 0x9789EB, t * 0.86), w - 148. + t * 92., y, 1.);
        }
        self.star(w - 92., 23., 3.8, 0xFFC056);
        self.star(w - 64., 41., 3.1, 0x7DD3D9);
        self.plane(w - 38., 30., 1.13, 0x7A6AEB, 0xACABFF);
    }
}

pub(super) unsafe fn paint_pill(dc: HDC, hub: &UiHub, rc: RECT) {
    let running = hub.bridge.is_running();
    // Release the shared state before any GDI work, including animation frames.
    let (m, motion, active, bars, settle, started, elapsed, outcome, font, white, pen_hover) = {
        let st = hub.state.lock().unwrap();
        let frac = st.voice_settling_until.and_then(|until| {
            let rem = until.checked_duration_since(Instant::now())?;
            Some((rem.as_millis() as f32 / st.voice_settling_total_ms.max(1) as f32).clamp(0., 1.))
        });
        (
            st.animation,
            st.motion,
            st.voice_active,
            st.voice_level_bars,
            frac,
            st.task_started_at,
            st.last_task_elapsed,
            st.task_timer_outcome,
            st.font_timer as HFONT,
            st.bg_brush as HBRUSH,
            st.pen_hover,
        )
    };
    let now = Instant::now();
    let p = pose(&m, now, motion, bars[2]);
    let f = m.focus.sample(now);
    let mic = m.mic.sample(now);
    let settings = m.settings.sample(now);
    let send = m.send.sample(now);
    let mut rim = m.palette(now, motion);
    let t = if motion {
        now.duration_since(m.step).as_secs_f32()
    } else {
        0.
    };
    if m.mode == Tone::Run {
        let s = (t * 3.8).sin() * 0.5 + 0.5;
        rim[0] = blend(rim[0], 0x9C75FF, s);
        rim[2] = blend(rim[2], 0x5BD9FF, 1. - s);
    }
    for c in &mut rim {
        *c = blend(*c, 0x7958F6, f * 0.46);
    }
    let timed = started.map(|a| a.elapsed()).or(elapsed);
    buffered(dc, rc, |back| {
        FillRect(back, &rc, white);
        let g = Art::new(back);
        let w = PILL_W as f32 - 0.5;
        let h = PILL_H as f32 - 0.5;
        let y = h / 2.;
        let edge = 1.2 + f * 0.45 + if active { bars[2] * 0.65 } else { 0. };
        g.wash(rim, [0., 0., w, h], y, true);
        g.wash(
            [blend(PAPER, rim[0], 0.24), PAPER, blend(PAPER, rim[2], 0.28)],
            [edge, edge, w - 2. * edge, h - 2. * edge],
            y - edge,
            true,
        );
        // Pure white under the native edit, with a narrow opalescent lip around it.
        let margin = edge + 1.55;
        g.round(
            PAPER,
            margin,
            margin,
            w - margin * 2.,
            h - margin * 2.,
            y - margin,
        );
        g.wash(
            [blend(PAPER, rim[0], 0.17), blend(PAPER, rim[1], 0.07), PAPER],
            [margin, margin, 58. - margin, h - margin * 2.],
            y - margin,
            true,
        );
        g.pilot(32., y + 2.2, m.mode, p);

        let marked = ink::visible();
        let nib = (PEN_X + 18) as f32;
        if pen_hover || marked {
            g.dot(FOG, nib, y, 17.);
        }
        ink::pencil(&g, nib, y - flag(pen_hover), if pen_hover || marked { IRIS } else { 0x4D5067 });
        if marked {
            g.dot(PAPER, nib + 9., y + 8., 4.5);
            g.dot(0xEA4072, nib + 9., y + 8., 3.);
        }
        let mid = (TIMER_X + TIMER_W / 2) as f32;
        let wave = active && started.is_none();
        let mut time_text = None;
        if wave {
            // Reuse the five smoothed microphone levels. Silence stays quiet.
            for i in 0..15 {
                let a = i as f32 / 14.;
                let val = bars[((a * 4.).round() as usize).min(4)];
                let len = 1. + val * [5., 10., 6., 9., 4., 8., 12., 7., 10., 6., 11., 8., 4., 9., 5.][i];
                let dx = (i as f32 - 7.) * 4.15;
                g.line(
                    blend(0x926AE8, 0xFC6387, a),
                    2.6,
                    mid + dx,
                    y - len,
                    mid + dx,
                    y + len,
                );
            }
        } else if let Some(d) = timed {
            let (bg, fg) = if started.is_some() {
                (0xF2F0FF, 0x5944CA)
            } else {
                match outcome {
                    TaskTimerOutcome::Error => (0xFFE8EF, 0xBD2F4B),
                    TaskTimerOutcome::Stopped => (0xEFF0F6, MUTED),
                    _ => (0xE3F9F4, 0x127765),
                }
            };
            let label = format_task_elapsed(d);
            let compact = label.len() <= 5;
            g.round(bg, TIMER_X as f32, y - 12.5, TIMER_W as f32, 25., 12.5);
            if compact {
                let x = mid - 22.;
                if started.is_some() {
                    g.arc(0xD4CCF9, 1.8, x, y, 5., 0., 359.);
                    g.arc(fg, 1.8, x, y, 5., t * 235. - 90., 106. + (t * 5.).sin() * 36.);
                } else if outcome == TaskTimerOutcome::Done {
                    g.line(fg, 1.75, x - 3.8, y, x - 1., y + 2.8);
                    g.line(fg, 1.75, x - 1., y + 2.8, x + 4., y - 3.);
                } else {
                    g.dot(fg, x, y, 3.);
                }
            }
            time_text = Some((label, fg, if compact { 7 } else { 0 }));
        }
        let mx = (MIC_X + MIC_W / 2) as f32;
        if active {
            g.dot(0xFFE9F2, mx, y, 18. + 1.5 * bars[2]);
            let col = if settle.is_some() { 0xAC561A } else { 0xC42963 };
            if !wave {
                for (i, &level) in bars.iter().enumerate() {
                    let x = mx + (i as f32 - 2.) * 4.4;
                    let len = 1. + level * 8.;
                    g.line(col, 2.7, x, y - len, x, y + len);
                }
            } else {
                g.mic(col, mx, y);
            }
            if let Some(frac) = settle {
                g.arc(0xEF9E4C, 2.1, mx, y, 20., -90., frac * 360.);
            }
        } else {
            if mic > 0.01 {
                g.dot(blend(PAPER, 0xEEEAFE, mic), mx, y, 17.5);
            }
            g.mic(blend(0x4D5067, IRIS, mic), mx, y - mic * 1.2);
        }
        let sx = (SET_X + SET_W / 2) as f32;
        if settings > 0.01 {
            g.dot(blend(PAPER, FOG, settings), sx, y, 17.5);
        }
        g.sliders(blend(0x4D5067, IRIS, settings), sx, y, settings);

        let x = (BTN_X + BTN_W / 2) as f32;
        let radius = 19. + 1.55 * send;
        let colors = if running {
            [0xFF879D, 0xF04468, 0xCD2651]
        } else {
            [blend(0xA298FF, 0x75CEFA, send), 0x7566F5, 0x513CDA]
        };
        g.dot(
            blend(PAPER, colors[1], 0.14 + send * 0.08),
            x,
            y + 0.65,
            radius + 2.2,
        );
        g.lens(colors, x, y, radius);
        g.arc(blend(colors[0], PAPER, 0.35), 1., x, y, radius - 1.5, -144., 53.);
        if running {
            g.round(PAPER, x - 5.8, y - 5.8, 11.6, 11.6, 2.6);
        } else {
            g.plane(
                x - 0.7 + send * 1.35,
                y + 0.1 - send * 1.35,
                1. + send * 0.03,
                PAPER,
                0xC6BFFF,
            );
        }
        drop(g);
        if let Some((label, fg, pad)) = time_text {
            text_line(
                back,
                font,
                fg,
                area(TIMER_X + pad, TIMER_Y, TIMER_W, TIMER_H),
                &label,
                DT_CENTER,
            );
        }
    });
}

pub(super) fn rim_for(state: &str) -> u32 {
    match state {
        "running" => 0xAD9AFF,
        "waiting" => 0xF4C364,
        "paused" => 0x959BB0,
        "error" => 0xFA758E,
        "listening" => 0xFA9BBA,
        _ => 0xC9C9DC,
    }
}
pub(super) fn bubble_view(width: i32, height: i32, review: bool, speak: bool) -> RECT {
    RECT {
        left: px(48),
        top: px(15),
        right: width - px(if speak { 76 } else { 44 }),
        bottom: height - px(if review { 50 } else { 15 }),
    }
}
pub(super) fn review_buttons(rc: RECT) -> (RECT, RECT) {
    let at = |right, w| RECT {
        left: rc.right - px(right + w),
        right: rc.right - px(right),
        top: rc.bottom - px(41),
        bottom: rc.bottom - px(11),
    };
    (at(90, 68), at(14, 68))
}
pub(super) fn speak_area(rc: RECT) -> RECT {
    RECT {
        left: rc.right - px(70),
        right: rc.right - px(40),
        top: px(10),
        bottom: px(40),
    }
}
pub(super) fn inside(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

pub(super) unsafe fn paint_bubble(dc: HDC, hub: &UiHub, rc: RECT) {
    let st = hub.state.lock().unwrap();
    let kind = st.bubble_kind.as_str();
    let show = kind == "done" && st.last_speakable_turn.is_some();
    let review = kind == "review";
    let view = bubble_view(rc.right, rc.bottom, review, show);
    let w = rc.right as f32 / scale();
    let h = rc.bottom as f32 / scale();
    let enter = st.animation.reveal_progress(Instant::now(), st.motion);
    let (tint, accent, ink) = match kind {
        "error" => (0xFFE5ED, 0xCF3156, 0x9D2141),
        "review" => (0xFFF2D6, 0xAC640D, 0x684014),
        "partial" => (0xFFE7F1, 0xCD467A, 0x5B4D65),
        "done" => (0xDAF8F0, 0x087964, INK),
        _ => (FOG, IRIS, INK),
    };
    buffered(dc, rc, |back| {
        FillRect(back, &rc, st.bg_brush as HBRUSH);
        let g = Art::new(back);
        g.wash(
            [blend(tint, accent, 0.30), 0xD5D7EE, 0xD1CFE6],
            [0., 0., w - 0.5, h - 0.5],
            18.,
            true,
        );
        g.round(PAPER, 1., 1., w - 2.5, h - 2.5, 17.);
        let x = 26.;
        let y = 25.;
        let pop = (std::f32::consts::PI * enter).sin();
        g.dot(tint, x, y, 12. + pop * 2.0);
        if kind == "done" {
            g.star(x + 10., y - 9., 3.4 * pop, 0xFFA83D);
            g.star(x - 11., y + 8., 2.9 * pop, 0x48C8AD);
        }
        match kind {
            "error" | "review" => {
                g.line(accent, 2.4, x, y - 5., x, y + 1.);
                g.dot(accent, x, y + 5., 1.4);
            }
            "done" => {
                let first = (enter * 4.).min(1.);
                let second = ((enter - 0.25) * 2.8).clamp(0., 1.);
                g.line(accent, 2.2, x - 5., y, x - 5. + 3.5 * first, y + 3.6 * first);
                if second > 0. {
                    g.line(
                        accent,
                        2.2,
                        x - 1.5,
                        y + 3.6,
                        x - 1.5 + 7. * second,
                        y + 3.6 - 7.6 * second,
                    );
                }
            }
            "partial" => {
                for (dx, r) in [(-4., 2.), (0., 5.), (4., 3.)] {
                    g.line(accent, 2.3, x + dx, y - r, x + dx, y + r);
                }
            }
            _ => {
                for dx in [-5., 0., 5.] {
                    g.dot(accent, x + dx, y, 1.55);
                }
            }
        }
        let cx = w - 24.;
        g.line(MUTED, 1.8, cx - 4., y - 4., cx + 4., y + 4.);
        g.line(MUTED, 1.8, cx + 4., y - 4., cx - 4., y + 4.);
        if show {
            let sx = w - 55.;
            if st.tts_speaking {
                g.dot(FOG, sx, y, 13.);
                g.round(IRIS, sx - 4.5, y - 4.5, 9., 9., 2.);
            } else {
                g.round(MUTED, sx - 8., y - 2.8, 5., 5.6, 1.);
                for i in 0..4 {
                    let a = i as f32;
                    g.line(MUTED, 1.9, sx - 4. + a, y - 2.3 - a, sx - 4. + a, y + 2.3 + a);
                }
                for r in [4.5, 8.] {
                    g.arc(MUTED, 1.7, sx - 0.5, y, r, -44., 88.);
                }
            }
        }
        if st.bubble_max_scroll > 0 {
            let track = (view.bottom as f32 / scale() - 42.).max(18.);
            let thumb = (track * (view.bottom - view.top) as f32 / st.bubble_content_h.max(1) as f32)
                .clamp(18., track);
            let frac = (st.bubble_scroll_y / st.bubble_max_scroll as f32).clamp(0., 1.);
            g.round(0xEEEFF5, w - 10., 42., 3., track, 1.5);
            g.round(0xABA3E2, w - 10., 42. + (track - thumb) * frac, 3., thumb, 1.5);
        }
        if review {
            g.round(IRIS, w - 158., h - 41., 68., 30., 15.);
            g.round(0xEFF0F7, w - 82., h - 41., 68., 30., 15.);
        }
        drop(g);
        let saved = SaveDC(back);
        IntersectClipRect(back, view.left, view.top, view.right, view.bottom);
        let mut trc = view;
        trc.top -= st.bubble_scroll_y.round() as i32;
        trc.bottom = trc.top + st.bubble_content_h.max(view.bottom - view.top) + px(24);
        SelectObject(back, st.font_ui as HFONT);
        SetBkMode(back, TRANSPARENT);
        SetTextColor(back, color(ink));
        let wt = to_wide(&st.bubble_text);
        DrawTextW(
            back,
            wt.as_ptr(),
            (wt.len() - 1) as i32,
            &mut trc,
            DT_LEFT | DT_WORDBREAK | DT_NOPREFIX,
        );
        RestoreDC(back, saved);
        if review {
            let (send, cancel) = review_buttons(rc);
            let small = st.font_small as HFONT;
            text_line(back, small, PAPER, send, "发送", DT_CENTER);
            text_line(back, small, INK, cancel, "取消", DT_CENTER);
            text_line(
                back,
                small,
                MUTED,
                RECT {
                    left: px(19),
                    right: send.left - px(8),
                    ..send
                },
                "可在下方修改，按 Enter 发送",
                DT_LEFT,
            );
        }
    });
}

pub(super) const WM_DRAWITEM: UINT = 0x002B;
#[repr(C)]
struct DrawItem {
    kind: UINT,
    id: UINT,
    item: UINT,
    action: UINT,
    state: UINT,
    hwnd: HWND,
    dc: HDC,
    bounds: RECT,
    data: usize,
}
pub(super) unsafe fn paint_button(hub: &UiHub, lparam: LPARAM) -> LRESULT {
    if lparam == 0 {
        return 0;
    }
    let d = &*(lparam as *const DrawItem);
    if d.kind != 4 {
        return 0;
    }
    let label = get_window_text_string(d.hwnd);
    let (font, paper) = {
        let st = hub.state.lock().unwrap();
        (st.font_small as HFONT, st.bg_brush as HBRUSH)
    };
    let disabled = d.state & 4 != 0;
    let down = d.state & 1 != 0;
    let focused = d.state & 0x10 != 0;
    let (bg, ink) = if disabled {
        (0xF3F4F8, 0x9294A4)
    } else {
        match d.id as usize {
            SET_ID_SAVE | PROV_ID_SAVE => (if down { IRIS } else { INK }, PAPER),
            SET_ID_MANAGE_PROVIDERS | SET_ID_TTS_TOGGLE | timbre::APPLY => (if down { 0xDBD5FA } else { FOG }, IRIS),
            PROV_ID_DELETE => (if down { 0xFAD9E2 } else { 0xFFF0F4 }, 0xB43253),
            _ => (if down { 0xDEDFED } else { 0xF1F2F8 }, INK),
        }
    };
    buffered(d.dc, d.bounds, |back| {
        FillRect(back, &d.bounds, paper);
        let g = Art::new(back);
        let w = d.bounds.right as f32 / scale() - 0.5;
        let h = d.bounds.bottom as f32 / scale() - 0.5;
        if focused {
            g.round(0x9388F1, 0., 0., w, h, 11.);
        }
        let p = if focused { 2. } else { 0. };
        if !disabled && !down && matches!(d.id as usize, SET_ID_SAVE | PROV_ID_SAVE) {
            g.wash(
                [0x6752DA, 0x725DE8, 0x5B58D8],
                [p, p, w - 2. * p, h - 2. * p],
                10. - p,
                true,
            );
        } else {
            g.round(bg, p, p, w - 2. * p, h - 2. * p, 10. - p);
        }
        drop(g);
        text_line(back, font, ink, d.bounds, &label, DT_CENTER);
    });
    1
}

pub(super) unsafe fn dialog_paint(hwnd: HWND, hub: &UiHub, provider: bool) -> LRESULT {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let dc = BeginPaint(hwnd, &mut ps);
    let mut rc = RECT::default();
    GetClientRect(hwnd, &mut rc);
    let (font, paper) = {
        let st = hub.state.lock().unwrap();
        (st.font_bold as HFONT, st.bg_brush as HBRUSH)
    };
    buffered(dc, rc, |back| {
        FillRect(back, &rc, paper);
        let g = Art::new(back);
        g.pilot(41., 33., Tone::Ready, Pose::default());
        g.route(rc.right as f32 / scale());
        let w = rc.right as f32 / scale();
        if !provider {
            g.line(LINE, 1., 24., 236., w - 24., 236.);
            g.dot(FOG, 40., 265., 16.);
            g.mic(IRIS, 40., 265.);
        }
        let footer = if provider { 407. } else { 493. };
        g.line(LINE, 1., 24., footer, w - 24., footer);
        // Borderless native edits sit inside these rounded outlines.
        let fields: &[(f32, f32)] = if provider {
            &[(103., 380.), (145., 380.), (187., 380.), (313., 380.)]
        } else {
            &[(187., 340.)]
        };
        for &(y, width) in fields {
            g.round(0xD4D5E3, 124., y, width, 32., 8.);
            g.round(PAPER, 125., y + 1., width - 2., 30., 7.);
        }
        drop(g);
        text_line(
            back,
            font,
            INK,
            area(72, 14, 310, 36),
            if provider {
                "模型供应商"
            } else {
                "模型与会话"
            },
            DT_LEFT,
        );
        if !provider {
            text_line(back, font, INK, area(72, 247, 310, 36), "语音与播报", DT_LEFT);
        }
    });
    EndPaint(hwnd, &ps);
    0
}

// Leave Windows in charge of text editing, IME, list navigation and selection.
// Only the closed field's frame and arrow are painted here.
#[repr(C)]
struct ComboInfo {
    size: DWORD,
    item: RECT,
    button: RECT,
    state: DWORD,
    combo: HWND,
    edit: HWND,
    list: HWND,
}
type SubclassProc = unsafe extern "system" fn(HWND, UINT, WPARAM, LPARAM, usize, usize) -> LRESULT;
#[link(name = "comctl32")]
extern "system" {
    pub(super) fn SetWindowSubclass(hwnd: HWND, proc: SubclassProc, id: usize, data: usize) -> BOOL;
    pub(super) fn DefSubclassProc(hwnd: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT;
}
#[link(name = "user32")]
extern "system" {
    fn GetComboBoxInfo(hwnd: HWND, info: *mut ComboInfo) -> BOOL;
}
#[link(name = "gdi32")]
extern "system" {
    fn ExcludeClipRect(dc: HDC, l: i32, t: i32, r: i32, b: i32) -> i32;
}
unsafe fn combo_info(hwnd: HWND) -> Option<ComboInfo> {
    let mut info: ComboInfo = std::mem::zeroed();
    info.size = std::mem::size_of::<ComboInfo>() as DWORD;
    (GetComboBoxInfo(hwnd, &mut info) != FALSE).then_some(info)
}

pub(super) unsafe fn style_combo(hwnd: HWND, font: HFONT) {
    if hwnd.is_null() {
        return;
    }
    const CB_SETITEMHEIGHT: UINT = 0x0153;
    SendMessageW(hwnd, CB_SETITEMHEIGHT, usize::MAX, (px(32) - 6) as LPARAM);
    SendMessageW(hwnd, CB_SETITEMHEIGHT, 0, px(26) as LPARAM);
    if let Some(info) = combo_info(hwnd).filter(|i| !i.edit.is_null() && i.edit != hwnd) {
        let mut rc = RECT::default();
        GetClientRect(hwnd, &mut rc);
        SetWindowPos(
            info.edit,
            ptr::null_mut(),
            px(9),
            (rc.bottom - px(21)) / 2,
            rc.right - px(38),
            px(21),
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
    SetWindowSubclass(hwnd, combo_frame, 1, font as usize);
    InvalidateRect(hwnd, ptr::null(), FALSE);
}

unsafe extern "system" fn combo_frame(
    hwnd: HWND,
    msg: UINT,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    font: usize,
) -> LRESULT {
    let result = DefSubclassProc(hwnd, msg, w, l);
    if matches!(
        msg,
        WM_PAINT | WM_SETFOCUS | WM_KILLFOCUS | WM_LBUTTONUP | WM_KEYUP | CB_SETCURSEL
    ) && IsWindow(hwnd) != FALSE
    {
        let Some(info) = combo_info(hwnd) else {
            return result;
        };
        let mut r = RECT::default();
        GetClientRect(hwnd, &mut r);
        let dc = GetDC(hwnd);
        if dc.is_null() {
            return result;
        }
        let saved = SaveDC(dc);
        let editable = !info.edit.is_null() && info.edit != hwnd;
        if editable {
            let mut edit = RECT::default();
            let mut parent = RECT::default();
            GetWindowRect(info.edit, &mut edit);
            GetWindowRect(hwnd, &mut parent);
            ExcludeClipRect(
                dc,
                edit.left - parent.left,
                edit.top - parent.top,
                edit.right - parent.left,
                edit.bottom - parent.top,
            );
        }
        let focused = GetFocus() == hwnd || (editable && GetFocus() == info.edit);
        let width = r.right as f32 / scale() - 0.5;
        let height = r.bottom as f32 / scale() - 0.5;
        buffered(dc, r, |back| {
            FillRect(back, &r, GetStockObject(0));
            let g = Art::new(back);
            g.round(if focused { IRIS } else { 0xD4D5E3 }, 0., 0., width, height, 8.);
            g.round(PAPER, 1., 1., width - 2., height - 2., 7.);
            let x = width - 15.;
            let y = height / 2.;
            g.line(MUTED, 1.7, x - 4., y - 1.8, x, y + 2.);
            g.line(MUTED, 1.7, x, y + 2., x + 4., y - 1.8);
            drop(g);
            if !editable {
                let label = combo_selected_text(hwnd).unwrap_or_default();
                text_line(
                    back,
                    font as HFONT,
                    INK,
                    RECT {
                        left: px(9),
                        right: r.right - px(29),
                        ..r
                    },
                    &label,
                    DT_LEFT,
                );
            }
        });
        RestoreDC(dc, saved);
        ReleaseDC(hwnd, dc);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reversal_preserves_position_and_reduced_motion_skips_tween() {
        let now = Instant::now();
        let mut e = Ease::new(0., now);
        e.aim(1., now, true);
        let mid = now + Duration::from_millis(75);
        let value = e.sample(mid);
        assert!(value > 0. && value < 1.);
        e.aim(0., mid, true);
        assert_eq!(e.sample(mid), value);
        assert_eq!(e.sample(mid + Duration::from_millis(200)), 0.);
        e.aim(1., mid, false);
        assert_eq!(e.sample(mid), 1.);
        assert!(!e.moving(mid));
    }
}
