//! Per-pixel alpha. The bitmap is owned by the UI thread and reused while drawing.
use super::*;
use std::ffi::c_void;
type Gp = *mut c_void;

#[link(name = "gdiplus")]
extern "system" {
    fn GdipCreateBitmapFromScan0(
        w: i32,
        h: i32,
        stride: i32,
        format: i32,
        data: *mut u8,
        image: *mut Gp,
    ) -> i32;
    fn GdipGetImageGraphicsContext(image: Gp, g: *mut Gp) -> i32;
    fn GdipGraphicsClear(g: Gp, c: u32) -> i32;
    fn GdipSetClipRect(g: Gp, x: f32, y: f32, w: f32, h: f32, combine: i32) -> i32;
    fn GdipResetClip(g: Gp) -> i32;
    fn GdipSetSmoothingMode(g: Gp, m: i32) -> i32;
    fn GdipSetTextRenderingHint(g: Gp, m: i32) -> i32;
    fn GdipScaleWorldTransform(g: Gp, x: f32, y: f32, order: i32) -> i32;
    fn GdipCreateFontFamilyFromName(name: *const u16, c: Gp, f: *mut Gp) -> i32;
    fn GdipDeleteFontFamily(f: Gp) -> i32;
    fn GdipCreateFont(f: Gp, size: f32, style: i32, unit: i32, font: *mut Gp) -> i32;
    fn GdipDeleteFont(font: Gp) -> i32;
    fn GdipMeasureString(
        g: Gp,
        text: *const u16,
        n: i32,
        font: Gp,
        b: *const [f32; 4],
        fmt: Gp,
        out: *mut [f32; 4],
        chars: *mut i32,
        lines: *mut i32,
    ) -> i32;
    fn GdipDrawString(
        g: Gp,
        text: *const u16,
        n: i32,
        font: Gp,
        b: *const [f32; 4],
        fmt: Gp,
        brush: Gp,
    ) -> i32;
    fn GdipDrawEllipse(g: Gp, pen: Gp, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipDrawArc(g: Gp, pen: Gp, x: f32, y: f32, w: f32, h: f32, start: f32, sweep: f32) -> i32;
    fn GdipDrawRectangle(g: Gp, pen: Gp, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipFillEllipse(g: Gp, brush: Gp, x: f32, y: f32, w: f32, h: f32) -> i32;
    fn GdipDrawLines(g: Gp, pen: Gp, pts: *const Pt, n: i32) -> i32;
    fn GdipSetPenLineJoin(p: Gp, join: i32) -> i32;
    fn GdipSaveImageToFile(bmp: Gp, path: *const u16, clsid: *const GUID, params: Gp) -> i32;
    fn GdipCloneBitmapAreaI(
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        format: i32,
        src: Gp,
        dst: *mut Gp,
    ) -> i32;
}

const PARGB: i32 = 0x000E200B;
pub(super) struct Surface {
    w: i32,
    h: i32,
    dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    image: Gp,
}
impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            if !self.image.is_null() {
                GdipDisposeImage(self.image);
            }
            if !self.old.is_null() {
                SelectObject(self.dc, self.old);
            }
            if !self.dib.is_null() {
                DeleteObject(self.dib);
            }
            if !self.dc.is_null() {
                DeleteDC(self.dc);
            }
        }
    }
}
impl Surface {
    pub fn new(w: i32, h: i32) -> Result<Self, String> {
        unsafe {
            if w < 1 || h < 1 || w as i64 * h as i64 > 40_000_000 {
                return Err("屏幕尺寸超出画板范围".into());
            }
            Art::init();
            let null = ptr::null_mut();
            let mut s = Self {
                w,
                h,
                dc: CreateCompatibleDC(null),
                dib: null,
                old: null,
                image: null,
            };
            if s.dc.is_null() {
                return Err("无法建立绘图环境".into());
            }
            let mut bmi = BITMAPINFO::default();
            bmi.bmiHeader = BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            };
            let mut bits = null;
            s.dib = CreateDIBSection(s.dc, &bmi, DIB_RGB_COLORS, &mut bits, null, 0);
            if s.dib.is_null() || bits.is_null() {
                return Err("无法分配画布".into());
            }
            s.old = SelectObject(s.dc, s.dib);
            if s.old.is_null()
                || GdipCreateBitmapFromScan0(w, h, w * 4, PARGB, bits.cast(), &mut s.image) != 0
            {
                return Err("无法建立透明图层".into());
            }
            Ok(s)
        }
    }
    pub fn art(&self, k: f32) -> Result<Art, String> {
        unsafe {
            let mut g = ptr::null_mut();
            if GdipGetImageGraphicsContext(self.image, &mut g) != 0 {
                return Err("画板不可用".into());
            }
            GdipSetSmoothingMode(g, 4);
            GdipSetTextRenderingHint(g, 4);
            GdipScaleWorldTransform(g, k, k, 0);
            Ok(Art(g))
        }
    }
    pub fn show(&self, hwnd: HWND) -> Result<(), String> {
        self.show_at(hwnd, POINT::default())
    }
    pub fn show_at(&self, hwnd: HWND, p: POINT) -> Result<(), String> {
        unsafe {
            let size = SIZE {
                cx: self.w,
                cy: self.h,
            };
            let src = POINT::default();
            let alpha = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA,
            };
            if UpdateLayeredWindow(
                hwnd,
                ptr::null_mut(),
                &p,
                &size,
                self.dc,
                &src,
                0,
                &alpha,
                ULW_ALPHA,
            ) == 0
            {
                return Err(format!(
                    "无法显示画图窗口：{}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }
    pub fn save(&self, path: &[u16], crop: Option<Box2>, k: f32) -> Result<(), String> {
        unsafe {
            let enc = GUID {
                Data1: 0x557CF406,
                ..CLSID_JPEG
            };
            let mut img = self.image;
            if let Some(b) = crop {
                let q = |a: f32| (a * k).round() as i32;
                if GdipCloneBitmapAreaI(q(b.x), q(b.y), q(b.w), q(b.h), PARGB, self.image, &mut img)
                    != 0
                {
                    return Err("无法截取画布".into());
                }
            }
            let status = GdipSaveImageToFile(img, path.as_ptr(), &enc, ptr::null_mut());
            if crop.is_some() {
                GdipDisposeImage(img);
            }
            if status != 0 {
                Err(format!("保存 PNG 失败（{status}）"))
            } else {
                Ok(())
            }
        }
    }
}

pub(super) fn clear(g: &Art) {
    unsafe {
        GdipGraphicsClear(g.0, 0);
    }
}
pub(super) struct Font(Gp);
impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            if !self.0.is_null() {
                GdipDeleteFont(self.0);
            }
        }
    }
}
impl Font {
    pub(super) fn new(size: f32, bold: bool) -> Self {
        unsafe {
            let mut family = ptr::null_mut();
            let mut f = ptr::null_mut();
            for name in ["Microsoft YaHei UI", "Microsoft YaHei", "Segoe UI"] {
                if GdipCreateFontFamilyFromName(
                    to_wide(name).as_ptr(),
                    ptr::null_mut(),
                    &mut family,
                ) == 0
                {
                    GdipCreateFont(family, size, bold as i32, 2, &mut f);
                    GdipDeleteFontFamily(family);
                    if !f.is_null() {
                        break;
                    }
                }
            }
            Self(f)
        }
    }
    pub(super) fn measure(&self, g: &Art, s: &str, max_w: f32) -> Pt {
        unsafe {
            let mut b = [0.; 4];
            let null = ptr::null_mut();
            GdipMeasureString(
                g.0,
                to_wide(s).as_ptr(),
                -1,
                self.0,
                &[0., 0., max_w, 4096.],
                null,
                &mut b,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            [b[2].ceil(), b[3].ceil()]
        }
    }
    pub(super) fn put(&self, g: &Art, s: &str, b: Box2, c: u32, center: bool) {
        let [w, h] = self.measure(g, s, b.w);
        let x = if center { b.x + (b.w - w) / 2. } else { b.x };
        let y = b.y + (b.h - h.min(b.h)) / 2.;
        g.brush(c, |brush| unsafe {
            GdipDrawString(
                g.0,
                to_wide(s).as_ptr(),
                -1,
                self.0,
                &[x, y, b.w + 1., b.h + 1.],
                ptr::null_mut(),
                brush,
            );
        });
    }
}
fn contrast(c: u32) -> u32 {
    if ((c >> 16) * 299 + ((c >> 8) & 255) * 587 + (c & 255) * 114) > 151000 {
        INK
    } else {
        PAPER
    }
}

pub(super) fn label(g: &Art, area: Box2, m: &Mark) -> Box2 {
    let [x, y] = area.map(m.points[0]);
    let [w, h] = Font::new(m.size, true).measure(g, &m.text, (area.w - 28.).min(540.));
    let w = (w + 24.).min(area.w);
    let h = (h + 13.).min(area.h);
    Box2::new(
        x.clamp(area.x, area.x + (area.w - w)),
        y.clamp(area.y, area.y + (area.h - h)),
        w,
        h,
    )
}
fn outline(g: &Art, c: u32, width: f32, b: Box2, tool: Tool, angles: Pt) {
    g.pen(c, width, |p| unsafe {
        match tool {
            Tool::Ellipse => GdipDrawEllipse(g.0, p, b.x, b.y, b.w, b.h),
            Tool::Arc => GdipDrawArc(g.0, p, b.x, b.y, b.w, b.h, angles[0], angles[1]),
            _ => GdipDrawRectangle(g.0, p, b.x, b.y, b.w, b.h),
        };
    });
}
fn arrow(g: &Art, c: u32, w: f32, [x, y]: Pt, [u, v]: Pt) {
    let a = (v - y).atan2(u - x);
    let l = (w * 3.3 + 5.).min((v - y).hypot(u - x) * 0.6);
    g.line(c, w, x, y, u, v);
    for ang in [a + 0.53, a - 0.53] {
        g.line(c, w, u, v, u - l * ang.cos(), v - l * ang.sin());
    }
}
pub(in crate::ui) fn pencil(g: &Art, x: f32, y: f32, c: u32) {
    g.line(c, 6.1, x - 4., y + 3., x + 5.8, y - 6.8);
    g.line(PAPER, 2.1, x - 4., y + 3., x + 5.8, y - 6.8);
    g.line(c, 1.5, x + 2., y - 6.8, x + 5.7, y - 3.1);
    g.poly(
        c,
        &[[x - 8.5, y + 7.5], [x - 6.8, y + 1.5], [x - 2.4, y + 6.]],
    );
    g.line(0x9D83F7, 2., x - 0.5, y + 7., x + 7.7, y + 7.);
    g.star(x - 6.5, y - 6.4, 3.6, 0x9D83F7);
}
fn mark(g: &Art, m: &Mark, a: Box2, board: bool) {
    let p = a.map(m.points[0]);
    let last = a.map(*m.points.last().unwrap());
    let b = a.corners(m);
    let c = m.color;
    let halo = if contrast(c) == INK { 0x394063 } else { PAPER };
    match m.tool {
        Tool::Text => {
            let r = label(g, a, m);
            g.round(0xE7E7F5, r.x - 1., r.y - 1., r.w + 2., r.h + 2., 11.);
            g.round(m.fill.unwrap_or(c), r.x, r.y, r.w, r.h, 10.);
            Font::new(m.size, true).put(
                g,
                &m.text,
                Box2::new(r.x + 11., r.y + 4., r.w - 22., r.h - 8.),
                contrast(m.fill.unwrap_or(c)),
                false,
            );
        }
        Tool::Number => {
            g.dot(PAPER, p[0], p[1], 17.);
            g.dot(c, p[0], p[1], 15.);
            Font::new(if m.text.len() > 2 { 12. } else { 16. }, true).put(
                g,
                &m.text,
                Box2::new(p[0] - 15., p[1] - 15., 30., 30.),
                contrast(c),
                true,
            );
        }
        Tool::Card => g.round(m.fill.unwrap_or(c), b.x, b.y, b.w, b.h, 14.),
        Tool::Erase => {}
        _ => {
            if let Some(fill) = m.fill {
                if m.tool == Tool::Ellipse {
                    g.brush(fill, |br| unsafe {
                        GdipFillEllipse(g.0, br, b.x, b.y, b.w, b.h);
                    });
                } else if m.tool == Tool::Rect {
                    g.round(fill, b.x, b.y, b.w, b.h, 0.5);
                }
            }
            let pts: Vec<_> = if m.tool == Tool::Pen {
                m.points.iter().map(|&v| a.map(v)).collect()
            } else {
                Vec::new()
            };
            let stroke = |color, width| match m.tool {
                Tool::Line => g.line(color, width, p[0], p[1], last[0], last[1]),
                Tool::Arrow => arrow(g, color, width, p, last),
                Tool::Pen if pts.len() == 1 => g.dot(color, p[0], p[1], width / 2.),
                Tool::Pen => g.pen(color, width, |pen| unsafe {
                    GdipSetPenLineJoin(pen, 2);
                    GdipDrawLines(g.0, pen, pts.as_ptr(), pts.len() as i32);
                }),
                _ => outline(g, color, width, b, m.tool, m.angles),
            };
            if !board {
                stroke(halo, m.width + 2.6);
            }
            stroke(c, m.width);
        }
    }
}

// Logical coordinates for paint, hover and pointer handling share one layout.
pub(super) const BAR_W: f32 = 910.;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Button {
    Screen,
    Board,
    Pick(Tool),
    Weight,
    Color(usize),
    Undo,
    Redo,
    Clear,
    Save,
    Done,
    Hide,
}
pub(super) fn buttons() -> Vec<(Button, f32, f32, &'static str)> {
    use Button::*;
    let mut v = vec![
        (Screen, 10., 52., "在桌面上标注"),
        (Board, 62., 52., "在白板上画图说明"),
    ];
    for (i, (tool, tip)) in [
        (Tool::Pen, "画笔"),
        (Tool::Line, "直线"),
        (Tool::Arrow, "箭头"),
        (Tool::Rect, "矩形"),
        (Tool::Ellipse, "椭圆"),
        (Tool::Number, "自动编号"),
        (Tool::Text, "添加文字，回车确认"),
        (Tool::Erase, "点击擦除一笔"),
    ]
    .into_iter()
    .enumerate()
    {
        v.push((Pick(tool), 124. + 38. * i as f32, 38., tip));
    }
    v.push((Weight, 430., 40., "切换笔画粗细"));
    for (i, t) in ["莓红", "橘黄", "青绿", "海蓝", "鸢紫", "深蓝"]
        .into_iter()
        .enumerate()
    {
        v.push((Color(i), 480. + i as f32 * 26., 26., t))
    }
    v.extend([
        (Undo, 646., 36., "撤销   Ctrl+Z"),
        (Redo, 682., 36., "重做   Ctrl+Y"),
        (Clear, 718., 36., "清空此页，可撤销"),
        (Save, 754., 40., "导出 PNG，仅画布或透明笔迹"),
        (Done, 801., 62., "展示画面，回到桌面"),
        (Hide, 867., 36., "收起画面   Esc"),
    ]);
    v
}
impl Layout {
    pub fn button(&self, p: Pt) -> Option<Button> {
        let [x, y] = [p[0] - self.bar.x, p[1] - self.bar.y];
        if !(6.0..=50.).contains(&y) {
            return None;
        }
        buttons()
            .iter()
            .find(|(_, left, w, _)| x >= *left && x < *left + *w)
            .map(|v| v.0)
    }
}
fn toolbar(g: &Art, st: &Studio, l: &Layout) {
    use Button::*;
    let r = l.bar;
    let x = r.x;
    let y = r.y + 28.;
    let normal = Font::new(14., true);
    let small = Font::new(13., false);
    g.round(0xCECEE9, x - 1., r.y - 1., r.w + 2., r.h + 3., 21.);
    g.round(PAPER, x, r.y, r.w, r.h, 20.);
    g.round(0xF3F3FA, x + 9., y - 18., 106., 36., 13.);
    for n in [475., 641., 797.] {
        g.line(LINE, 1., x + n, y - 11., x + n, y + 11.);
    }
    let current = st.hist();
    let mut tip = None;
    for (button, left, w, hint) in buttons() {
        let cx = x + left + w / 2.;
        let hover = st.hover == Some(button);
        let selected = match button {
            Screen => !st.board,
            Board => st.board,
            Pick(t) => t == st.tool,
            _ => false,
        };
        let disabled = match button {
            Undo => current.past.is_empty(),
            Redo => current.future.is_empty(),
            Clear => current.page.items.is_empty(),
            _ => false,
        };
        if hover {
            tip = Some((hint, cx));
        }
        if button == Done {
            g.wash(
                if hover {
                    [0x947EFF, 0x6957EF, 0x5843D9]
                } else {
                    [0x8470FA, 0x6952E7, 0x563DD5]
                },
                [cx - 30., y - 18., 60., 36.],
                13.,
                true,
            );
        } else if selected || (hover && !disabled && !matches!(button, Color(_))) {
            g.round(
                if selected {
                    if matches!(button, Board | Screen) {
                        IRIS
                    } else {
                        0xEAE6FF
                    }
                } else {
                    FOG
                },
                cx - w / 2. + 1.,
                y - 17.,
                w - 2.,
                34.,
                11.,
            );
        }
        let c = if disabled {
            0xBCBDCD
        } else if selected || hover {
            IRIS
        } else {
            0x45465F
        };
        let loc = Box2::new(cx - w / 2., y - 16., w, 32.);
        let ln = |a: f32, b: f32, d: f32, e: f32| g.line(c, 1.9, cx + a, y + b, cx + d, y + e);
        let box_at = |dx: f32, dy: f32, w, h| {
            outline(
                g,
                c,
                1.85,
                Box2::new(cx + dx, y + dy, w, h),
                Tool::Rect,
                [0., 360.],
            )
        };
        match button {
            Screen | Board => normal.put(
                g,
                if button == Screen { "屏幕" } else { "画布" },
                loc,
                if selected { PAPER } else { MUTED },
                true,
            ),
            Pick(Tool::Pen) => pencil(g, cx, y, c),
            Pick(Tool::Line) => {
                ln(-7., 7., 7., -7.);
                g.dot(c, cx - 7., y + 7., 2.);
                g.dot(c, cx + 7., y - 7., 2.);
            }
            Pick(Tool::Arrow) => arrow(g, c, 2., [cx - 7., y + 7.], [cx + 7., y - 7.]),
            Pick(Tool::Rect) => box_at(-8., -6., 16., 12.),
            Pick(Tool::Ellipse) => outline(
                g,
                c,
                1.85,
                Box2::new(cx - 8.6, y - 7., 17.2, 14.),
                Tool::Ellipse,
                [0., 360.],
            ),
            Pick(Tool::Text) => {
                ln(-7., -7., 7., -7.);
                ln(0., -7., 0., 7.);
                ln(-3., 7., 3., 7.);
            }
            Pick(Tool::Number) => {
                g.arc(c, 1.75, cx, y, 9., 0., 360.);
                ln(-2.2, -2., 0., -4.);
                ln(0., -4., 0., 4.);
            }
            Pick(Tool::Erase) => {
                ln(-8., 2., 2., -8.);
                ln(2., -8., 8., -2.);
                ln(8., -2., -1., 7.);
                ln(-8., 2., -3., 7.);
                ln(-3., 7., 8., 7.);
                ln(-4., -2., 2., 4.);
            }
            Pick(_) => {}
            Weight => {
                for (i, size) in [1.6, 2.6, 3.8].iter().enumerate() {
                    g.dot(
                        if i == st.weight { IRIS } else { 0xB6B6CC },
                        cx + (i as f32 - 1.) * 9.,
                        y,
                        *size,
                    );
                }
            }
            Color(i) => {
                if i == st.color || hover {
                    g.arc(COLORS[i], 1.6, cx, y, 10.8, 0., 360.);
                }
                g.dot(COLORS[i], cx, y, 8.);
                if i == st.color {
                    g.line(PAPER, 1.6, cx - 3.6, y, cx - 1., y + 2.6);
                    g.line(PAPER, 1.6, cx - 1., y + 2.6, cx + 3.9, y - 2.9);
                }
            }
            Undo | Redo => {
                let d = if button == Undo { 1. } else { -1. };
                g.arc(c, 2., cx, y + 2., 6., if d > 0. { -90. } else { 90. }, 180.);
                ln(-d * 7., -4., 0., -4.);
                ln(-d * 7., -4., -d * 3., -8.);
                ln(-d * 7., -4., -d * 3., 0.);
                ln(0., 8., -d * 3., 8.);
            }
            Clear => {
                ln(-8., -6., 8., -6.);
                ln(-2., -9., 2., -9.);
                ln(-6., -5., -5., 7.);
                ln(6., -5., 5., 7.);
                ln(-5., 7., 5., 7.);
                ln(-2., -2., -2., 4.);
                ln(2., -2., 2., 4.);
            }
            Save => {
                ln(0., -8., 0., 3.);
                ln(-4., -1., 0., 3.);
                ln(4., -1., 0., 3.);
                ln(-8., 3., -8., 8.);
                ln(-8., 8., 8., 8.);
                ln(8., 8., 8., 3.);
            }
            Done => normal.put(g, "完成", loc, PAPER, true),
            Hide => {
                ln(-5.6, -5.6, 5.6, 5.6);
                ln(-5.6, 5.6, 5.6, -5.6);
            }
        }
    }
    let hint = if st.typing.is_some() {
        Some(("输入文字，Enter 确认，Esc 取消", x + r.w / 2.))
    } else if tip.is_some() {
        tip
    } else if current.page.items.is_empty() && st.draft.is_none() {
        Some((
            "拖动画图，Tab 移动工具栏，完成后可在输入框提问",
            x + r.w / 2.,
        ))
    } else {
        None
    };
    if let Some((text, cx)) = hint {
        let w = small.measure(g, text, 500.)[0] + 26.;
        let b = Box2::new(
            (cx - w / 2.).clamp(6., l.screen.w - w - 6.),
            if st.bottom { r.y - 36. } else { r.y + 64. },
            w,
            28.,
        );
        g.round(INK, b.x, b.y, b.w, b.h, 12.);
        small.put(g, text, b, PAPER, true);
    }
}

pub(super) fn render(g: &Art, st: &Studio, l: &Layout, export: bool) {
    let active = st.editing && !export;
    unsafe {
        GdipGraphicsClear(g.0, if active { 0x01000000 } else { 0 });
    }
    let pg = &st.hist().page;
    if st.board {
        let r = l.paper;
        if !export {
            g.round(0xC9C7EE, r.x - 1.5, r.y - 1.5, r.w + 3., r.h + 3., 23.);
        }
        g.round(PAPER, r.x, r.y, r.w, r.h, 22.);
        g.wash(
            [0xEEEAFF, 0xF7F6FF, 0xEDF8FF],
            [r.x + 1., r.y + 1., r.w - 2., 54.],
            21.,
            true,
        );
        g.round(PAPER, r.x + 0.5, r.y + 42., r.w - 1., 15., 1.);
        let x = r.x + 29.;
        let y = r.y + 22.;
        g.lens([0xA898FF, 0x7562EE, 0x4D3ACD], x, y, 12.);
        g.star(x - 1., y, 6.5, PAPER);
        g.star(x + 10., y - 8., 4., 0xF6AA43);
        let title = if pg.title.is_empty() {
            "画图说明"
        } else {
            &pg.title
        };
        Font::new(17., true).put(
            g,
            title,
            Box2::new(x + 19., y - 16., r.w - 152., 32.),
            INK,
            false,
        );
        if !active && !export {
            pencil(g, r.x + r.w - 68., y, IRIS);
            let u = r.x + r.w - 26.;
            g.line(MUTED, 1.9, u - 5., y - 5., u + 5., y + 5.);
            g.line(MUTED, 1.9, u - 5., y + 5., u + 5., y - 5.);
        }
        // The dotted paper uses one brush for the entire grid, even during a stroke.
        g.brush(0xE6E6F4, |dot| unsafe {
            let mut v = r.y + 64.;
            while v < r.y + r.h - 12. {
                let mut u = r.x + 20.;
                while u < r.x + r.w - 12. {
                    GdipFillEllipse(g.0, dot, u - 0.9, v - 0.9, 1.8, 1.8);
                    u += 24.;
                }
                v += 24.;
            }
        });
    }
    let area = l.area(st.board);
    let frame = if export || active {
        None
    } else {
        st.lesson.frame()
    };
    let count = frame.map_or(pg.items.len(), |v| v.0);
    for item in pg.items.iter().take(count) {
        mark(g, item, area, st.board);
    }
    if let Some((i, f)) = frame {
        if let Some(m) = pg.items.get(i) {
            partial(g, m, area, st.board, f);
        }
    }
    if let Some(m) = &st.draft {
        if m.valid() {
            mark(g, m, area, st.board);
        }
    }
    if active {
        toolbar(g, st, l);
    }
}

// Cut a physical path by arc length, not by point count. Dense handwriting and
// sparsely sampled curves therefore travel at the same apparent pen speed.
fn trace(points: &[Pt], fraction: f32) -> Vec<Pt> {
    if points.len() < 2 || fraction >= 1. {
        return points.to_vec();
    }
    let length = points.windows(2).map(|s| dist(s[0], s[1])).sum::<f32>();
    let mut left = length * fraction.max(0.);
    let mut out = vec![points[0]];
    for p in points.windows(2) {
        let len = dist(p[0], p[1]);
        if len <= f32::EPSILON {
            continue;
        }
        if left < len {
            let t = left / len;
            out.push([
                p[0][0] + (p[1][0] - p[0][0]) * t,
                p[0][1] + (p[1][1] - p[0][1]) * t,
            ]);
            break;
        }
        left -= len;
        out.push(p[1]);
    }
    out
}
fn partial(g: &Art, m: &Mark, a: Box2, board: bool, f: f32) {
    let p = a.map(m.points[0]);
    let r = a.corners(m);
    let tip = match m.tool {
        Tool::Text | Tool::Number | Tool::Card => {
            let b = match m.tool {
                Tool::Text => label(g, a, m),
                Tool::Number => Box2::new(p[0] - 17., p[1] - 17., 34., 34.),
                _ => r,
            };
            // Reveal the original, fully laid-out label. Glyphs never reflow.
            unsafe {
                GdipSetClipRect(g.0, b.x - 2., b.y - 2., (b.w + 4.) * f, b.h + 4., 0);
                mark(g, m, a, board);
                GdipResetClip(g.0);
            }
            [b.x + b.w * f, b.y + b.h / 2.]
        }
        Tool::Ellipse | Tool::Arc => {
            let start = if m.tool == Tool::Ellipse {
                -90.
            } else {
                m.angles[0]
            };
            let sweep = m.angles[1] * f;
            if !board {
                outline(g, PAPER, m.width + 2.6, r, Tool::Arc, [start, sweep]);
            }
            outline(g, m.color, m.width, r, Tool::Arc, [start, sweep]);
            let theta = (start + sweep).to_radians();
            [
                r.x + r.w * 0.5 * (1. + theta.cos()),
                r.y + r.h * 0.5 * (1. + theta.sin()),
            ]
        }
        _ => {
            let path = if m.tool == Tool::Rect {
                let q = a.map(m.points[1]);
                vec![p, [q[0], p[1]], q, [p[0], q[1]], p]
            } else {
                m.points.iter().map(|&v| a.map(v)).collect()
            };
            let cut = trace(&path, f);
            let tip = *cut.last().unwrap();
            if cut.len() > 1 {
                let stroke = |c, w| {
                    g.pen(c, w, |pen| unsafe {
                        GdipSetPenLineJoin(pen, 2);
                        GdipDrawLines(g.0, pen, cut.as_ptr(), cut.len() as i32);
                    })
                };
                if !board {
                    stroke(PAPER, m.width + 2.6);
                }
                stroke(m.color, m.width);
                if m.tool == Tool::Arrow && f > 0.79 {
                    let t = ((f - 0.79) / 0.21).min(1.);
                    let start = [tip[0] + (p[0] - tip[0]) * t, tip[1] + (p[1] - tip[1]) * t];
                    arrow(g, m.color, m.width, start, tip);
                }
            }
            tip
        }
    };
    let radius = m.width * 0.5 + 3.;
    g.dot(PAPER, tip[0], tip[1], radius + 1.8);
    g.dot(m.color, tip[0], tip[1], radius);
    g.dot(PAPER, tip[0], tip[1], 1.5);
}

#[cfg(test)]
mod step_tests {
    use super::*;
    #[test]
    fn distance_based_path() {
        let path = [[2., 2.], [2., 2.], [3., 2.], [3., 11.]];
        assert_eq!(trace(&path, 0.5).last(), Some(&[3., 6.]));
        assert_eq!(trace(&path, 1.), path);
        assert_eq!(trace(&path, 0.).last(), Some(&[2., 2.]));
    }
}
