//! Desktop ink and a separate illustration board. Only the UI thread owns HWNDs
//! and GDI+ resources. RPC callers submit validated, bounded scene updates.
mod paint;
mod playback;
mod transport;
pub(super) use playback::{
    begin, cycle_mode, cycle_voice, defer_finish, end, owns_feedback, preferences, replay, tick,
    PLAY_TIMER,
};
mod scene;
use super::*;
use crate::json::Json;
pub(super) use paint::pencil;
use paint::{render, Button, Surface, BAR_W};
use scene::*;
use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::mpsc;

// Only share the preference with the prompt builder. The playing scene stays on the UI thread.
static DEFAULT_INSTANT: AtomicBool = AtomicBool::new(false);
pub(crate) fn default_instant() -> bool {
    DEFAULT_INSTANT.load(Ordering::Acquire)
}
static EDITING: AtomicBool = AtomicBool::new(false);
static VISIBLE: AtomicBool = AtomicBool::new(false);
pub(crate) fn editing() -> bool {
    EDITING.load(Ordering::Acquire)
}
pub(crate) fn visible() -> bool {
    VISIBLE.load(Ordering::Acquire)
}
pub struct Request {
    cmd: Command,
    epoch: u64,
    deadline: Instant,
    ack: mpsc::SyncSender<Result<Json, String>>,
}
pub(crate) fn request(action: &Json) -> Result<Json, String> {
    if is_paused() {
        return Err("桌面控制已暂停".into());
    }
    let epoch = crate::input::pause_epoch();
    let cmd = parse(action)?;
    let hub = GLOBAL_UI.get().ok_or("画笔需要 DeskPilot 悬浮条")?;
    let (ack, rx) = mpsc::sync_channel(1);
    hub.push_update(UiUpdate::Ink(Request {
        cmd,
        epoch,
        deadline: Instant::now() + Duration::from_secs(3),
        ack,
    }));
    rx.recv_timeout(Duration::from_secs(5))
        .map_err(|_| "画笔暂时未响应".to_string())?
}

const BASE: DWORD = WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW;
const TIMER: usize = 71;
const LABEL_DONE: UINT = WM_APP + 132;
const WM_CAPTURECHANGED: UINT = 0x0215;
const WM_DISPLAYCHANGE: UINT = 0x007E;
thread_local! {static STUDIO: RefCell<Studio>=RefCell::new(Studio::default());}

struct Layout {
    k: f32,
    screen: Box2,
    paper: Box2,
    bar: Box2,
}
impl Layout {
    fn new(w: i32, h: i32, dpi: f32, bottom: bool) -> Self {
        let k = dpi
            .min(w as f32 / (BAR_W + 24.))
            .min(h as f32 / 560.)
            .max(0.25);
        let (w, h) = (w as f32 / k, h as f32 / k);
        let pw = (w - 96.).min(1120.);
        let ph = (h - 220.).min(710.);
        let screen = Box2::new(0., 0., w - 1. / k, h - 1. / k);
        let paper = Box2::new((w - pw) / 2., (h - ph) / 2. - 2., pw, ph);
        let bar = Box2::new(
            (w - BAR_W) / 2.,
            if bottom { h - 76. } else { 18. },
            BAR_W,
            56.,
        );
        Self {
            k,
            screen,
            paper,
            bar,
        }
    }
    fn area(&self, board: bool) -> Box2 {
        let b = self.paper;
        if board {
            Box2::new(b.x + 22., b.y + 58., b.w - 44., b.h - 79.)
        } else {
            self.screen
        }
    }
}

struct Studio {
    hwnd: HWND,
    surface: Option<Surface>,
    width: i32,
    height: i32,
    pages: [History; 2],
    board: bool,
    editing: bool,
    bottom: bool,
    tool: Tool,
    color: usize,
    weight: usize,
    hover: Option<Button>,
    draft: Option<Mark>,
    typing: Option<(HWND, Pt)>,
    pending: bool,
    lesson: playback::Lesson,
}
impl Default for Studio {
    fn default() -> Self {
        Self {
            hwnd: ptr::null_mut(),
            surface: None,
            width: 0,
            height: 0,
            pages: Default::default(),
            board: false,
            editing: false,
            bottom: false,
            tool: Tool::Pen,
            color: 0,
            weight: 1,
            hover: None,
            draft: None,
            typing: None,
            pending: false,
            lesson: Default::default(),
        }
    }
}

fn report(text: String) {
    if let Some(hub) = GLOBAL_UI.get() {
        hub.push_update(UiUpdate::Bubble {
            text,
            kind: "error".into(),
        });
    }
}
unsafe fn bring_pill(focus: bool) {
    if let Some(hub) = GLOBAL_UI.get() {
        let (pill, edit) = {
            let s = hub.state.lock().unwrap();
            (s.pill_hwnd as HWND, s.edit_hwnd as HWND)
        };
        if !pill.is_null() {
            SetWindowPos(
                pill,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            InvalidateRect(pill, ptr::null(), FALSE);
            if !edit.is_null() {
                InvalidateRect(edit, ptr::null(), TRUE);
            }
            if focus {
                SetForegroundWindow(pill);
                SetFocus(edit);
            }
        }
    }
}

impl Studio {
    fn hist(&self) -> &History {
        &self.pages[self.board as usize]
    }
    fn history(&mut self) -> &mut History {
        &mut self.pages[self.board as usize]
    }
    fn layout(&self) -> Layout {
        Layout::new(self.width, self.height, scale(), self.bottom)
    }
    fn ensure(&mut self) -> Result<(), String> {
        unsafe {
            let s = crate::capture::primary_screen_bounds();
            if s.width < 480 || s.height < 320 {
                return Err("屏幕过小，无法显示标注工具栏".into());
            }
            if self.hwnd.is_null() {
                let cls = to_wide("DeskPilotInkClass");
                let h = GetModuleHandleW(ptr::null());
                let mut wc: WNDCLASSEXW = std::mem::zeroed();
                wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as UINT;
                wc.hInstance = h;
                wc.lpfnWndProc = Some(ink_proc);
                wc.lpszClassName = cls.as_ptr();
                RegisterClassExW(&wc);
                self.hwnd = CreateWindowExW(
                    BASE,
                    cls.as_ptr(),
                    to_wide("DeskPilot 画图说明").as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    s.width,
                    s.height,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    h,
                    ptr::null_mut(),
                );
                if self.hwnd.is_null() {
                    return Err("无法创建标注窗口".into());
                }
            }
            if self.surface.is_none() || (self.width, self.height) != (s.width, s.height) {
                self.surface = Some(Surface::new(s.width, s.height)?);
                self.width = s.width;
                self.height = s.height;
            }
            Ok(())
        }
    }
    fn repaint(&self) -> Result<(), String> {
        let surface = self.surface.as_ref().ok_or("画板已关闭")?;
        let l = self.layout();
        {
            let g = surface.art(l.k)?;
            render(&g, self, &l, false);
        }
        surface.show(self.hwnd)
    }
    fn schedule(&mut self) {
        if !self.pending {
            self.pending = unsafe { SetTimer(self.hwnd, TIMER, 16, ptr::null()) != 0 };
            if !self.pending {
                if let Err(e) = self.repaint() {
                    report(e)
                }
            }
        }
    }
    fn cancel_drag(&mut self) {
        if self.draft.take().is_some() {
            unsafe {
                ReleaseCapture();
            }
        }
    }
    fn hide(&mut self) {
        self.stop_lesson();
        unsafe {
            self.cancel_drag();
            if let Some((h, _)) = self.typing.take() {
                DestroyWindow(h);
            }
            if !self.hwnd.is_null() {
                KillTimer(self.hwnd, TIMER);
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.pending = false;
            self.editing = false;
            self.surface = None;
            VISIBLE.store(false, Ordering::Release);
            EDITING.store(false, Ordering::Release);
            bring_pill(false);
        }
    }
    fn present(&mut self, edit: bool) -> Result<(), String> {
        unsafe {
            if edit {
                self.stop_lesson();
            }
            let was_editing = self.editing;
            self.ensure()?;
            self.hover = None;
            self.editing = edit;
            let ex = if edit {
                BASE
            } else if self.board {
                BASE | WS_EX_NOACTIVATE
            } else {
                BASE | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT
            };
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, ex as isize);
            if GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as DWORD
                & (WS_EX_NOACTIVATE | WS_EX_TRANSPARENT)
                != ex & (WS_EX_NOACTIVATE | WS_EX_TRANSPARENT)
            {
                self.hide();
                return Err("无法设置画笔交互模式".into());
            }
            if let Err(e) = self.repaint() {
                self.hide();
                return Err(e);
            }
            EDITING.store(edit, Ordering::Release);
            VISIBLE.store(true, Ordering::Release);
            if SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            ) == FALSE
            {
                self.hide();
                return Err("无法显示标注窗口".into());
            }
            if edit {
                SetForegroundWindow(self.hwnd);
                SetFocus(self.hwnd);
            } else {
                bring_pill(was_editing);
            }
            Ok(())
        }
    }
    fn apply(&mut self, cmd: Command) -> Result<Json, String> {
        if self.editing {
            return Err("用户正在画图，请等用户完成".into());
        }
        match cmd {
            Command::Hide => {
                // A model may clear an old layer before drawing a fresh one in this turn.
                let dismissed = !self.lesson.accept();
                self.hide();
                self.lesson.set_dismissed(dismissed);
            }
            Command::Show {
                board,
                append,
                instant,
                mut page,
            } => {
                if !self.lesson.accept() {
                    return Err("本轮标注已收起".into());
                }
                self.ensure()?;
                let h = &mut self.pages[board as usize];
                let offset = if append { h.page.items.len() } else { 0 };
                if append {
                    let mut next = h.page.clone();
                    if !page.title.is_empty() {
                        next.title = page.title
                    }
                    next.items.append(&mut page.items);
                    page = next;
                }
                h.commit(page)?;
                self.start_batch(board, append, offset, instant);
                self.board = board;
                if self.hist().page.items.is_empty() && !board {
                    self.hide()
                } else {
                    self.present(false)?;
                    self.tick_lesson()?;
                }
            }
        }
        Ok(Json::obj(vec![
            ("visible", Json::Bool(visible())),
            ("items", Json::Num(self.hist().page.items.len() as f64)),
        ]))
    }
    fn add(&mut self, m: Mark) -> Result<(), String> {
        if !m.valid() {
            return Ok(());
        }
        let mut next = self.hist().page.clone();
        next.items.push(Arc::new(m));
        self.history().commit(next)
    }
    fn down(&mut self, pos: Pt) -> Result<(), String> {
        let l = self.layout();
        let paper = l.paper;
        if !self.editing {
            if self.board && pos[1] < paper.y + 44. {
                if pos[0] > paper.x + paper.w - 46. {
                    self.hide();
                } else if pos[0] > paper.x + paper.w - 90. {
                    self.present(true)?;
                }
            }
            return Ok(());
        }
        if self.typing.is_some() {
            self.finish_text(true)?;
            if !l.bar.inside(pos) {
                return self.repaint();
            }
        }
        if let Some(b) = l.button(pos) {
            return self.action(b);
        }
        let area = l.area(self.board);
        if l.bar.inside(pos) || !area.inside(pos) {
            return Ok(());
        }
        let point = area.norm(pos);
        let mut m = Mark::new(self.tool, point, COLORS[self.color], WIDTHS[self.weight]);
        match self.tool {
            Tool::Erase => {
                let mut next = self.hist().page.clone();
                let g = self.surface.as_ref().ok_or("未打开画板")?.art(l.k)?;
                let found = next
                    .items
                    .iter()
                    .rposition(|m| area.hit(m, pos, || paint::label(&g, area, m)));
                drop(g);
                if let Some(i) = found {
                    next.items.remove(i);
                    self.history().commit(next)?;
                }
            }
            Tool::Text => self.input_text(pos, point)?,
            Tool::Number => {
                let n = self
                    .hist()
                    .page
                    .items
                    .iter()
                    .filter(|s| s.tool == Tool::Number)
                    .filter_map(|s| s.text.parse::<usize>().ok())
                    .filter(|&n| n < 999)
                    .max()
                    .unwrap_or(0);
                m.text = (n + 1).to_string();
                self.add(m)?;
            }
            _ => {
                self.draft = Some(m);
                unsafe {
                    SetCapture(self.hwnd);
                }
            }
        }
        self.repaint()
    }
    fn action(&mut self, b: Button) -> Result<(), String> {
        self.cancel_drag();
        use Button::*;
        match b {
            Screen | Board => {
                self.board = b == Board;
                self.hover = None;
            }
            Pick(t) => self.tool = t,
            Weight => self.weight = (self.weight + 1) % WIDTHS.len(),
            Color(c) => self.color = c,
            Undo => self.history().undo(),
            Redo => self.history().redo(),
            Clear => {
                if !self.hist().page.items.is_empty() {
                    self.history().commit(Page::default())?;
                }
            }
            Done => {
                if !self.board && self.hist().page.items.is_empty() {
                    self.hide();
                    return Ok(());
                }
                return self.present(false);
            }
            Hide => {
                self.hide();
                return Ok(());
            }
            Save => {
                if let Some(path) = unsafe { save_path(self.hwnd)? } {
                    let l = self.layout();
                    let surface = self.surface.as_ref().ok_or("画板已关闭")?;
                    {
                        let g = surface.art(l.k)?;
                        render(&g, self, &l, true);
                    }
                    surface.save(&path, self.board.then_some(l.paper), l.k)?;
                }
            }
        }
        self.repaint()
    }
    fn motion(&mut self, pos: Pt) {
        if !self.editing {
            return;
        }
        let l = self.layout();
        if let Some(d) = self.draft.as_mut() {
            d.push(l.area(self.board).norm(pos));
            self.schedule();
        } else {
            let h = l.button(pos);
            if self.hover != h {
                self.hover = h;
                self.schedule();
            }
        }
    }
    fn up(&mut self, pos: Pt) -> Result<(), String> {
        if let Some(mut d) = self.draft.take() {
            unsafe {
                ReleaseCapture();
            }
            d.push(self.layout().area(self.board).norm(pos));
            self.add(d)?;
            self.schedule();
        }
        Ok(())
    }
    fn key(&mut self, w: WPARAM) -> Result<(), String> {
        if !self.editing {
            return Ok(());
        }
        if self.typing.is_some() {
            return Ok(());
        }
        let ctrl = unsafe { GetKeyState(0x11) < 0 };
        match w {
            0x1b if self.draft.is_some() => {
                self.cancel_drag();
                self.repaint()
            }
            0x1b => self.action(Button::Hide),
            0x0D => self.action(Button::Done),
            0x09 => {
                self.bottom = !self.bottom;
                self.hover = None;
                self.repaint()
            }
            0x5A if ctrl => self.action(Button::Undo),
            0x59 if ctrl => self.action(Button::Redo),
            0x53 if ctrl => self.action(Button::Save),
            _ => Ok(()),
        }
    }

    fn input_text(&mut self, pos: Pt, point: Pt) -> Result<(), String> {
        unsafe {
            // Native EDIT preserves the system IME, composition window and paste behavior.
            let k = self.layout().k;
            let w = (350. * k).round() as i32;
            let h = px(36);
            let x = ((pos[0] * k) as i32).min(self.width - w - 4);
            let y = ((pos[1] * k) as i32).min(self.height - h - 4);
            let edit = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                to_wide("EDIT").as_ptr(),
                to_wide("").as_ptr(),
                WS_POPUP | WS_BORDER | ES_AUTOHSCROLL,
                x,
                y,
                w,
                h,
                self.hwnd,
                ptr::null_mut(),
                GetModuleHandleW(ptr::null()),
                ptr::null_mut(),
            );
            if edit.is_null() {
                return Err("无法创建文字输入框".into());
            }
            if let Some(hub) = GLOBAL_UI.get() {
                let font = hub.state.lock().unwrap().font_bold;
                SendMessageW(edit, WM_SETFONT, font as usize, 1);
            }
            SendMessageW(edit, 0x00C5, 200, 0); // EM_SETLIMITTEXT
            if SetWindowSubclass(edit, text_proc, 1, self.hwnd as usize) == 0 {
                DestroyWindow(edit);
                return Err("无法打开文字输入框".into());
            }
            self.typing = Some((edit, point));
            ShowWindow(edit, SW_SHOW);
            SetForegroundWindow(edit);
            SetFocus(edit);
            Ok(())
        }
    }
    fn finish_text(&mut self, commit: bool) -> Result<(), String> {
        unsafe {
            if let Some((hwnd, p)) = self.typing.take() {
                let text = get_window_text_string(hwnd);
                DestroyWindow(hwnd);
                SetForegroundWindow(self.hwnd);
                SetFocus(self.hwnd);
                if commit && !text.trim().is_empty() {
                    let mut m = Mark::new(Tool::Text, p, COLORS[self.color], WIDTHS[self.weight]);
                    m.size = [15., 18., 24.][self.weight];
                    m.text = text.trim().to_string();
                    self.add(m)?;
                }
            }
            Ok(())
        }
    }
}

pub(super) fn edit(board: Option<bool>) {
    STUDIO.with(|s| {
        let Ok(mut st) = s.try_borrow_mut() else {
            return;
        };
        if let Some(b) = board {
            st.board = b;
        }
        if let Err(e) = st.present(true) {
            report(e)
        }
    })
}
pub(super) fn hide() {
    STUDIO.with(|s| {
        if let Ok(mut st) = s.try_borrow_mut() {
            st.hide()
        }
    })
}
pub(super) fn receive(req: Request) {
    let result =
        if Instant::now() > req.deadline || is_paused() || req.epoch != crate::input::pause_epoch()
        {
            Err("画图请求已取消或过期".to_string())
        } else {
            STUDIO.with(|s| {
                s.try_borrow_mut()
                    .map_err(|_| "画笔正忙".to_string())?
                    .apply(req.cmd)
            })
        };
    let _ = req.ack.send(result);
}

unsafe extern "system" fn ink_proc(h: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            let mut pt = POINT::default();
            GetCursorPos(&mut pt);
            let cursor = STUDIO.with(|s| {
                let Ok(st) = s.try_borrow() else {
                    return IDC_ARROW;
                };
                let layout = st.layout();
                let p = [pt.x as f32 / layout.k, pt.y as f32 / layout.k];
                if st.editing && layout.bar.inside(p) {
                    IDC_HAND
                } else if st.editing && layout.area(st.board).inside(p) {
                    32515 as *const u16
                } else if !st.editing
                    && st.board
                    && p[1] < layout.paper.y + 44.
                    && p[0] > layout.paper.x + layout.paper.w - 90.
                {
                    IDC_HAND
                } else {
                    IDC_ARROW
                }
            });
            SetCursor(LoadCursorW(ptr::null_mut(), cursor));
            return 1;
        }
        WM_TIMER | WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_KEYDOWN | WM_CLOSE
        | WM_RBUTTONUP | WM_CAPTURECHANGED | LABEL_DONE | WM_DISPLAYCHANGE => {}
        _ => return DefWindowProcW(h, msg, w, l),
    }
    let r = STUDIO.with(|s| -> Result<(), String> {
        // Win32 can synchronously re-enter during focus, capture and shell dialogs.
        let Ok(mut st) = s.try_borrow_mut() else {
            return Ok(());
        };
        if !visible() {
            return Ok(());
        }
        let k = st.layout().k;
        let pos = [(l as i16) as f32 / k, ((l >> 16) as i16) as f32 / k];
        match msg {
            WM_CLOSE | WM_DISPLAYCHANGE => st.hide(),
            WM_TIMER if w == TIMER => {
                KillTimer(h, TIMER);
                st.pending = false;
                st.repaint()?;
            }
            WM_MOUSEMOVE => st.motion(pos),
            WM_LBUTTONDOWN => st.down(pos)?,
            WM_LBUTTONUP => st.up(pos)?,
            WM_RBUTTONUP if st.editing => {
                st.finish_text(false)?;
                st.action(Button::Done)?;
            }
            WM_KEYDOWN => st.key(w)?,
            WM_CAPTURECHANGED if st.draft.is_some() => {
                st.draft = None;
                st.schedule();
            }
            LABEL_DONE if st.typing.map(|t| t.0) == Some(l as HWND) => {
                st.finish_text(w != 0)?;
                st.repaint()?;
            }
            _ => {}
        }
        Ok(())
    });
    if let Err(e) = r {
        report(e)
    }
    0
}

unsafe extern "system" fn text_proc(
    h: HWND,
    msg: UINT,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    parent: usize,
) -> LRESULT {
    if msg == WM_CLOSE {
        PostMessageW(parent as HWND, LABEL_DONE, 0, h as isize);
        return 0;
    }
    if matches!(w, 0x0d | 0x1b) {
        if msg == WM_KEYDOWN {
            PostMessageW(parent as HWND, LABEL_DONE, (w == 0x0d) as usize, h as isize);
            return 0;
        }
        if msg == WM_CHAR {
            return 0;
        }
    }
    DefSubclassProc(h, msg, w, l)
}

#[repr(C)]
struct FileDialog {
    size: u32,
    owner: HWND,
    instance: HINSTANCE,
    filter: *const u16,
    custom: *mut u16,
    custom_len: u32,
    filter_index: u32,
    file: *mut u16,
    file_len: u32,
    file_title: *mut u16,
    title_len: u32,
    dir: *const u16,
    title: *const u16,
    flags: u32,
    offset: u16,
    extension: u16,
    default_ext: *const u16,
    data: LPARAM,
    hook: *mut c_void,
    template: *const u16,
    reserved: *mut c_void,
    reserved_dw: u32,
    flags_ex: u32,
}
#[link(name = "comdlg32")]
extern "system" {
    fn GetSaveFileNameW(f: *mut FileDialog) -> BOOL;
    fn CommDlgExtendedError() -> DWORD;
}
unsafe fn save_path(hwnd: HWND) -> Result<Option<Vec<u16>>, String> {
    let mut file = vec![0u16; 32768];
    let name = to_wide("DeskPilot 画图说明.png");
    file[..name.len()].copy_from_slice(&name);
    let ext = to_wide("png");
    let filter = to_wide("PNG 图片 (*.png)\0*.png\0");
    let title = to_wide("导出画布或透明笔迹（不含桌面）");
    let mut dlg: FileDialog = std::mem::zeroed();
    dlg.size = std::mem::size_of::<FileDialog>() as DWORD;
    dlg.owner = hwnd;
    dlg.filter = filter.as_ptr();
    dlg.default_ext = ext.as_ptr();
    dlg.title = title.as_ptr();
    dlg.file = file.as_mut_ptr();
    dlg.file_len = file.len() as DWORD;
    dlg.flags = 0x2 | 0x8 | 0x800 | 0x80000 | 0x02000000; // prompt overwrite, no directory change, path exists, Explorer, no Recent entry
    if GetSaveFileNameW(&mut dlg) == 0 {
        let err = CommDlgExtendedError();
        if err != 0 {
            return Err(format!("无法打开保存窗口（{err}）"));
        }
        return Ok(None);
    }
    if !from_wide(&file).to_ascii_lowercase().ends_with(".png") {
        return Err("请使用 .png 文件名".into());
    }
    Ok(Some(file))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn toolbar_hits_match_paint_at_each_scale() {
        for (w, h, dpi) in [
            (1280, 720, 1.),
            (1920, 1080, 1.25),
            (2560, 1600, 1.5),
            (3840, 2160, 2.),
            (800, 600, 2.),
        ] {
            for bottom in [false, true] {
                let l = Layout::new(w, h, dpi, bottom);
                assert!(l.bar.x > 0. && l.bar.y > 0. && l.bar.x + l.bar.w < l.screen.w);
                assert!(l.bar.y + l.bar.h < l.paper.y || l.bar.y > l.paper.y + l.paper.h);
                for (b, left, bw, _) in paint::buttons() {
                    assert_eq!(l.button([l.bar.x + left + bw / 2., l.bar.y + 28.]), Some(b));
                }
            }
        }
    }
}
