//! Small, non-activating transport. Only this strip is interactive over desktop ink.
use super::*;
use playback::{Control, Lesson};
const W: f32 = 558.;
const H: f32 = 66.;
pub(super) const CAPTION_MS: u64 = 225;
#[derive(Default)]
pub(super) struct Panel {
    hwnd: HWND,
    surface: Option<Surface>,
    dims: (i32, i32),
}
pub(super) struct View {
    title: String,
    detail: String,
    elapsed: f32,
    cue_time: f32,
    progress: Option<f32>,
    paused: bool,
    done: bool,
    voice: bool,
    instant: bool,
    blocked: bool,
}

impl View {
    pub fn new(l: &Lesson, total: usize, now: Instant) -> Self {
        let elapsed = l
            .started
            .map(|t| now.saturating_duration_since(t).as_secs_f32())
            .unwrap_or(0.);
        let done = l.finishing.is_some();
        let waiting = l.waiting(total);
        let muted = l.blocked;
        let pos = (l.index + 1).min(total);
        let title = if done {
            "绘制完成".to_string()
        } else if l.paused {
            "已暂停".into()
        } else if l.first {
            "等待第一笔".into()
        } else if waiting {
            format!("已画 {total} 笔，等待下一组")
        } else if l.instant {
            "一次显示".into()
        } else {
            format!("第 {pos} / {total} 笔")
        };
        let title = if muted && !l.voice && !l.paused && !l.first && !done {
            "语音不可用，已切换字幕".into()
        } else {
            title
        };
        let title = format!(
            "{title}    {:02}:{:02}",
            elapsed as u64 / 60,
            elapsed as u64 % 60
        );
        let detail = if l.paused {
            "点继续，从这里接着画".into()
        } else if muted && !l.voice && l.caption.is_empty() {
            "语音未开启，继续显示图文".into()
        } else if l.first {
            "正在等模型生成图形".into()
        } else if !l.caption.is_empty() {
            l.caption.clone()
        } else if done {
            "点重播可以再看一遍".into()
        } else if waiting {
            "当前笔迹已显示".into()
        } else if l.instant {
            "图形已全部显示".into()
        } else {
            "逐笔绘制中".into()
        };
        let progress = if l.first || (waiting && !l.paused) {
            None
        } else if l.instant || done {
            Some(1.)
        } else {
            Some(((l.index as f32 + l.fraction) / total.max(1) as f32).min(1.))
        };
        Self {
            title,
            detail,
            elapsed,
            cue_time: l
                .cue_start
                .map(|t| now.saturating_duration_since(t).as_secs_f32())
                .unwrap_or(0.),
            progress,
            paused: l.paused,
            done,
            voice: l.voice,
            instant: l.instant,
            blocked: muted,
        }
    }
}
fn k() -> f32 {
    scale().min(crate::capture::primary_screen_bounds().width as f32 / (W + 12.))
}
fn control(x: f32, y: f32) -> Option<Control> {
    if !(8.0..=58.).contains(&y) {
        return None;
    }
    match x {
        x if (288.0..350.).contains(&x) => Some(Control::Pause),
        x if (352.0..424.).contains(&x) => Some(Control::Voice),
        x if (426.0..516.).contains(&x) => Some(Control::Finish),
        x if (518.0..552.).contains(&x) => Some(Control::Dismiss),
        _ => None,
    }
}
impl Panel {
    pub fn hide(&mut self) {
        if !self.hwnd.is_null() {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        self.surface = None;
    }
    pub fn update(&mut self, v: &View) -> Result<(), String> {
        unsafe {
            let bounds = crate::capture::primary_screen_bounds();
            let scale = k();
            let dims = ((W * scale).ceil() as i32, (H * scale).ceil() as i32);
            if self.surface.is_none() || self.dims != dims {
                self.surface = Some(Surface::new(dims.0, dims.1)?);
                self.dims = dims;
            }
            if self.hwnd.is_null() {
                let cls = to_wide("DeskPilotLessonClass");
                let h = GetModuleHandleW(ptr::null());
                let mut wc: WNDCLASSEXW = std::mem::zeroed();
                wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as UINT;
                wc.hInstance = h;
                wc.lpfnWndProc = Some(proc);
                wc.lpszClassName = cls.as_ptr();
                RegisterClassExW(&wc);
                self.hwnd = CreateWindowExW(
                    BASE | WS_EX_NOACTIVATE,
                    cls.as_ptr(),
                    to_wide("DeskPilot 讲解").as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    dims.0,
                    dims.1,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    h,
                    ptr::null_mut(),
                );
                if self.hwnd.is_null() {
                    return Err("无法创建讲解控制栏".into());
                }
                SetWindowDisplayAffinity(self.hwnd, WDA_EXCLUDEFROMCAPTURE);
            }
            let surf = self.surface.as_ref().unwrap();
            {
                let g = surf.art(scale)?;
                draw(&g, v);
            }
            let pos = POINT {
                x: (bounds.width - dims.0) / 2,
                y: (12. * scale) as i32,
            };
            surf.show_at(self.hwnd, pos)?;
            SetWindowTextW(self.hwnd, to_wide(&v.title).as_ptr());
            SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            Ok(())
        }
    }
}

// Break at punctuation, keep the final phrase visible, and restart the caption
// clock with each new group rather than using time since the request began.
fn caption(s: &str, time: f32) -> String {
    let mut text = s;
    let mut seconds = time;
    while text.chars().count() > 16 {
        let head = text.char_indices().take(16);
        let split = head
            .clone()
            .enumerate()
            .filter(|(n, (_, c))| *n >= 4 && "，。！？、；,.;!? ".contains(*c))
            .map(|(_, (i, c))| i + c.len_utf8())
            .last()
            .unwrap_or_else(|| text.char_indices().nth(16).unwrap().0);
        let phrase = &text[..split];
        let duration = (phrase.chars().count() as f32 * CAPTION_MS as f32 / 1000.).clamp(1.0, 3.6);
        if seconds < duration {
            return phrase.to_owned();
        }
        seconds -= duration;
        text = text[split..].trim_start();
    }
    text.to_owned()
}
fn draw(g: &Art, v: &View) {
    use paint::Font;
    paint::clear(g);
    g.round(0xC4BEEE, 0., 0., W - 1., H - 2., 21.);
    g.round(PAPER, 1., 1., W - 3., H - 4., 20.);
    let c = if v.done { 0x05846F } else { IRIS };
    g.dot(FOG, 31., 30., 17.);
    let progress = v.progress.unwrap_or(0.22);
    let start = if v.progress.is_some() || v.paused {
        -90.
    } else {
        (v.elapsed * 160.) % 360.
    };
    g.arc(c, 2.4, 31., 30., 16., start, 360. * progress.max(0.018));
    if v.done {
        g.line(c, 2.4, 24., 30., 29., 35.);
        g.line(c, 2.4, 29., 35., 38., 25.);
    } else {
        pencil(g, 31., 30., c);
    }
    let bold = Font::new(13., true);
    let small = Font::new(13., false);
    bold.put(g, &v.title, Box2::new(56., 6., 231., 21.), c, false);
    let detail = if small.measure(g, &v.detail, 1000.)[0] <= 222. {
        v.detail.clone()
    } else {
        caption(&v.detail, v.cue_time)
    };
    small.put(g, &detail, Box2::new(56., 27., 230., 24.), INK, false);
    g.round(0xEBE9FB, 58., 53., 217., 2.8, 1.4);
    if let Some(p) = v.progress {
        g.round(c, 58., 53., (217. * p).max(3.), 2.8, 1.4);
    } else {
        g.round(
            c,
            58. + 172. * (0.5 - 0.5 * (v.elapsed * 3.).cos()),
            53.,
            45.,
            2.8,
            1.4,
        );
    }
    let chip = |x, w, label: &str, bg, c| {
        g.round(bg, x, 13., w, 37., 13.);
        bold.put(g, label, Box2::new(x, 13., w, 37.), c, true);
    };
    chip(
        289.,
        60.,
        if v.done {
            "重播"
        } else if v.paused {
            "继续"
        } else {
            "暂停"
        },
        FOG,
        IRIS,
    );
    chip(
        353.,
        70.,
        if v.voice { "语音 开" } else { "语音 关" },
        if v.voice { 0xE0F8F2 } else { 0xF1F2F6 },
        if v.voice {
            0x087666
        } else if v.blocked {
            0xB75138
        } else {
            MUTED
        },
    );
    chip(
        427.,
        88.,
        if v.instant {
            "逐笔画"
        } else {
            "一次显示"
        },
        IRIS,
        PAPER,
    );
    g.line(MUTED, 1.9, 529., 26., 540., 37.);
    g.line(MUTED, 1.9, 529., 37., 540., 26.);
}
unsafe extern "system" fn proc(h: HWND, msg: UINT, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_SETCURSOR => {
            SetCursor(LoadCursorW(ptr::null_mut(), IDC_HAND));
            1
        }
        WM_LBUTTONUP => {
            let k = k();
            if let Some(c) = control(l as i16 as f32 / k, (l >> 16) as i16 as f32 / k) {
                playback::handle(c)
            }
            0
        }
        WM_CLOSE => {
            playback::handle(Control::Dismiss);
            0
        }
        _ => DefWindowProcW(h, msg, w, l),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn whole_phrases_and_button_targets() {
        let t = "先看时域。三角脉冲从零上升，再回到零。";
        assert_eq!(caption(t, 0.), "先看时域。三角脉冲从零上升，");
        assert_eq!(caption(t, 9.), "再回到零。");
        assert_eq!(control(315., 35.), Some(Control::Pause));
        assert_eq!(control(386., 34.), Some(Control::Voice));
        assert_eq!(control(482., 33.), Some(Control::Finish));
        assert_eq!(control(536., 30.), Some(Control::Dismiss));
        assert_eq!(control(260., 35.), None);
    }
}
