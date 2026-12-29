//! UI-thread timeline. The document is committed atomically for editing/export.
//! Only the presentation cursor advances. No sleeps or speech calls on the paint path.
use super::*;
use crate::tts::SpeechReceipt;

pub(in crate::ui) const PLAY_TIMER: usize = 83;
#[derive(Clone, Copy, Default, Debug, PartialEq)]
enum Voice {
    #[default]
    Follow,
    On,
    Off,
}
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Control {
    Pause,
    Voice,
    Finish,
    Dismiss,
    Replay,
    Mode,
    VoicePref,
}

#[derive(Default)]
pub(super) struct Lesson {
    pub panel: transport::Panel,
    seq: u64,
    working: bool,
    pub started: Option<Instant>,
    pub first: bool,
    pub paused: bool,
    pub instant: bool,
    pub index: usize,
    pub fraction: f32,
    pub caption: String,
    pub cue_start: Option<Instant>,
    pub voice: bool,
    pub blocked: bool,
    pub finishing: Option<Instant>,
    pub speaking: bool,
    resume_speech: bool,
    active: bool,
    epoch: u64,
    timer_ms: u32,
    last_frame: Option<Instant>,
    prev_tick: Option<Instant>,
    elapsed: f32,
    paused_at: Option<Instant>,
    voice_pref: Voice,
    requested_mode: Option<bool>,
    requested_voice: Option<bool>,
    receipt: Option<(SpeechReceipt, Instant)>,
    group: Option<usize>,
    retain_caption_until: Option<Instant>,
    suppress_reply: bool,
    deferred: Vec<UiUpdate>,
    dismiss_turn: bool,
}
fn tts() -> Option<Arc<TtsController>> {
    GLOBAL_UI.get()?.state.lock().unwrap().tts.clone()
}
fn can_narrate(requested: Option<bool>, pref: Voice) -> bool {
    let Some(t) = tts() else { return false };
    let cfg = t.config();
    cfg.enabled
        && requested.unwrap_or(match pref {
            Voice::Follow => cfg.mode == "auto",
            Voice::On => true,
            Voice::Off => false,
        })
}
fn duration(m: &Mark, area: Box2) -> f32 {
    let b = area.corners(m);
    let length = match m.tool {
        Tool::Number => return 0.23,
        Tool::Text => return (0.20 + m.text.chars().count() as f32 * 0.020).min(0.92),
        Tool::Card => return 0.22,
        Tool::Rect => (b.w + b.h) * 2.,
        Tool::Ellipse | Tool::Arc => (b.w + b.h) * 1.57 * m.angles[1].abs() / 360.,
        Tool::Pen => m
            .points
            .windows(2)
            .map(|s| dist(area.map(s[0]), area.map(s[1])))
            .sum(),
        _ => b.w.hypot(b.h),
    };
    (0.17 + length / 1150.).min(1.12)
}

impl Lesson {
    fn arm(&mut self, ms: u32) {
        if ms == self.timer_ms {
            return;
        }
        let Some(hub) = GLOBAL_UI.get() else { return };
        let h = hub.state.lock().unwrap().pill_hwnd as HWND;
        if h.is_null() {
            return;
        }
        unsafe {
            if ms == 0 {
                KillTimer(h, PLAY_TIMER);
            } else if SetTimer(h, PLAY_TIMER, ms, ptr::null()) == 0 {
                return;
            }
        }
        self.timer_ms = ms;
    }
    fn silence(&mut self) {
        if let Some((receipt, _)) = self.receipt.take() {
            if let Some(t) = tts() {
                receipt.stop(&t);
            }
        }
        self.speaking = false;
    }
    fn reset_cursor(&mut self, start: usize) {
        self.silence();
        self.fraction = 0.;
        self.elapsed = 0.;
        self.index = start;
        self.group = None;
        self.retain_caption_until = None;
        self.caption.clear();
        self.cue_start = None;
        self.prev_tick = None;
        self.finishing = None;
        self.paused = false;
        self.paused_at = None;
        self.resume_speech = false;
        self.blocked = false;
    }
    fn pause_caption(&mut self, now: Instant) {
        if self.paused {
            self.paused_at = Some(now);
        } else if let Some(start) = self.paused_at.take() {
            let gap = now.saturating_duration_since(start);
            if let Some(t) = &mut self.cue_start {
                *t += gap;
            }
            if let Some(t) = &mut self.retain_caption_until {
                *t += gap;
            }
        }
    }
    fn poll_audio(&mut self, now: Instant) {
        let Some((receipt, when)) = &self.receipt else {
            return;
        };
        let Some(t) = tts() else {
            self.silence();
            return;
        };
        // The pen moves immediately. Keep the first caption page visible while
        // MiMo connects, then time subsequent pages from the first queued PCM.
        let audio_start = receipt.first_audio();
        self.cue_start = Some(audio_start.unwrap_or(now));
        let status = receipt.poll(&t);
        if status.is_none()
            && now.duration_since(*when) < Duration::from_secs(38)
            && t.config().enabled
        {
            return;
        }
        if status.is_none() {
            receipt.stop(&t)
        }
        self.receipt = None;
        self.speaking = false;
        if status == Some(true) {
            // The end of actual playback takes priority over estimated reading time.
            self.retain_caption_until = None;
        } else {
            let hold = (self.caption.chars().count() as u64 * transport::CAPTION_MS).max(1050);
            self.retain_caption_until =
                Some(audio_start.unwrap_or(now) + Duration::from_millis(hold));
            // Includes microphone takeover: never start the next utterance after barge-in.
            self.voice = false;
            self.blocked = true;
        }
    }
    fn speak(&mut self, now: Instant) {
        if self.voice && !self.caption.is_empty() && self.receipt.is_none() {
            if let Some(r) =
                tts().and_then(|t| t.narrate(self.caption.clone(), crate::ui::timbre::selected()))
            {
                self.receipt = Some((r, now));
                self.speaking = true;
            } else {
                self.blocked = true;
                self.voice = false;
            }
        }
    }
    fn step(&mut self, now: Instant, items: &[Arc<Mark>], area: Box2) -> bool {
        let dt = self
            .prev_tick
            .replace(now)
            .map(|t| now.saturating_duration_since(t).as_secs_f32().min(0.12))
            .unwrap_or(0.);
        self.poll_audio(now);
        if self.paused || self.finishing.is_some() {
            return false;
        }
        let before = (self.index, self.fraction);
        while let Some(m) = items.get(self.index) {
            // The first mark of a group owns its cue. Wait only between groups.
            if self.group != Some(self.index) && !m.say.is_empty() {
                if self.receipt.is_some() || self.retain_caption_until.is_some_and(|t| now < t) {
                    break;
                }
                self.caption = m.say.clone();
                self.cue_start = Some(now);
                self.group = Some(self.index);
                self.speak(now);
                if !self.instant || self.voice {
                    // Leave time to read the final page even when speech is off.
                    let hold =
                        (self.caption.chars().count() as u64 * transport::CAPTION_MS).max(1050);
                    self.retain_caption_until = Some(now + Duration::from_millis(hold));
                }
            }
            if self.instant {
                self.index += 1;
                continue;
            }
            self.elapsed += dt;
            let u = (self.elapsed / duration(m, area)).clamp(0., 1.);
            self.fraction = u * u * (3. - 2. * u);
            if u >= 1. {
                self.index += 1;
                self.fraction = 0.;
                self.elapsed = 0.;
            }
            break;
        }
        if self.index >= items.len()
            && self.receipt.is_none()
            && !self.working
            && !self.retain_caption_until.is_some_and(|t| now < t)
        {
            self.finishing = Some(now);
        }
        before != (self.index, self.fraction) && !self.instant
    }
    pub fn frame(&self) -> Option<(usize, f32)> {
        (self.active && !self.instant && !self.first).then_some((self.index, self.fraction))
    }
    pub fn waiting(&self, total: usize) -> bool {
        self.working && (self.first || self.index >= total) && !self.speaking
    }
    pub fn set_dismissed(&mut self, value: bool) {
        self.dismiss_turn = value;
    }
    pub fn accept(&self) -> bool {
        !self.dismiss_turn || !self.working
    }
}

impl Studio {
    pub(super) fn stop_lesson(&mut self) {
        let l = &mut self.lesson;
        l.silence();
        l.arm(0);
        if !l.deferred.is_empty() {
            // Editing or dismissing a diagram must not discard the completed answer.
            l.suppress_reply = true;
            if let Some(hub) = GLOBAL_UI.get() {
                for update in l.deferred.drain(..) {
                    hub.push_update(update);
                }
            }
        }
        l.panel.hide();
        l.active = false;
        l.paused = false;
        l.started = None;
        l.finishing = None;
        l.dismiss_turn = l.working;
    }
    pub(super) fn start_batch(
        &mut self,
        board: bool,
        append: bool,
        offset: usize,
        mode: Option<bool>,
    ) {
        let total = self.pages[board as usize].page.items.len();
        let l = &mut self.lesson;
        let now = Instant::now();
        let extend = append && board == self.board && l.active && !l.first && l.finishing.is_none();
        if !extend {
            let keep_pause = l.paused && l.first;
            l.reset_cursor(offset);
            l.paused = keep_pause;
            l.started = Some(if l.working {
                l.started.unwrap_or(now)
            } else {
                now
            });
            l.instant = l.requested_mode.or(mode).unwrap_or_else(default_instant);
            l.voice = can_narrate(l.requested_voice, l.voice_pref);
            l.blocked = l.requested_voice == Some(true) && !l.voice;
        }
        l.first = false;
        l.epoch = crate::input::pause_epoch();
        let batch = &mut self.pages[board as usize].page.items[offset..];
        let mut has_cue = batch.iter().any(|m| !m.say.is_empty());
        // Older clients send plain shapes. When narration was explicitly requested,
        // use their short text labels as captions instead of inventing explanations.
        if !has_cue
            && (l.requested_voice == Some(true)
                || (l.voice_pref == Voice::On && l.requested_voice != Some(false)))
        {
            for m in batch
                .iter_mut()
                .filter(|m| m.tool == Tool::Text && m.text.chars().count() <= 60)
                .take(12)
            {
                let m = Arc::make_mut(m);
                m.say = m.text.clone();
                has_cue = true;
            }
        }
        l.suppress_reply |=
            has_cue || l.requested_voice == Some(false) || l.voice_pref == Voice::Off;
        l.active = total > 0 && (!l.instant || (has_cue && l.voice) || extend || l.working);
        if !l.active {
            l.panel.hide();
            l.arm(0);
        }
        l.last_frame = None;
    }
    pub(super) fn tick_lesson(&mut self) -> Result<(), String> {
        if !self.lesson.active {
            return Ok(());
        }
        if self.editing || is_paused() || self.lesson.epoch != crate::input::pause_epoch() {
            self.interrupt();
            return Ok(());
        }
        let now = Instant::now();
        if self
            .lesson
            .finishing
            .is_some_and(|t| now.duration_since(t) > Duration::from_millis(1450))
        {
            self.stop_lesson();
            return Ok(());
        }
        let total = self.hist().page.items.len();
        let area = self.layout().area(self.board);
        if !self.lesson.first
            && self
                .lesson
                .step(now, &self.pages[self.board as usize].page.items, area)
        {
            self.repaint()?;
        }
        let l = &mut self.lesson;
        if l.finishing.is_some() && !l.deferred.is_empty() {
            if let Some(hub) = GLOBAL_UI.get() {
                for update in l.deferred.drain(..) {
                    hub.push_update(update);
                }
            }
        }
        let drawing =
            !l.first && !l.paused && !l.instant && l.index < total && l.finishing.is_none();
        let interval = if drawing { 24 } else { 100 };
        l.arm(interval);
        if l.last_frame
            .is_none_or(|t| now.duration_since(t) >= Duration::from_millis(85))
        {
            l.last_frame = Some(now);
            let view = transport::View::new(l, total, now);
            l.panel.update(&view)?;
        }
        Ok(())
    }
    fn interrupt(&mut self) {
        // Hide unfinished playback on emergency stop. Never truncate user marks
        // or destroy the completed document when a replay is interrupted.
        if self.lesson.frame().is_some() {
            self.hide();
        } else {
            self.stop_lesson();
        }
    }
    fn control(&mut self, cmd: Control) -> Result<(), String> {
        let now = Instant::now();
        let l = &mut self.lesson;
        l.last_frame = None;
        match cmd {
            Control::Mode => {
                let next = !DEFAULT_INSTANT.fetch_xor(true, Ordering::AcqRel);
                if l.active && l.first {
                    l.instant = next;
                    l.requested_mode = Some(l.instant);
                }
                return Ok(());
            }
            Control::VoicePref => {
                l.voice_pref = match l.voice_pref {
                    Voice::Follow => Voice::On,
                    Voice::On => Voice::Off,
                    Voice::Off => Voice::Follow,
                };
                if !l.active {
                    return Ok(());
                }
                l.requested_voice = None;
                l.voice = can_narrate(None, l.voice_pref);
                l.blocked = l.voice_pref == Voice::On && !l.voice;
                if !l.voice {
                    l.silence();
                } else if !l.paused && l.finishing.is_none() {
                    l.speak(now);
                }
            }
            Control::Voice => {
                l.silence();
                l.requested_voice = Some(!l.voice);
                l.voice = can_narrate(l.requested_voice, l.voice_pref);
                l.blocked = !l.voice && l.requested_voice == Some(true);
                if l.voice && !l.paused {
                    l.cue_start = Some(now);
                    l.speak(now);
                }
                l.suppress_reply = true;
                if l.finishing.is_some() && l.speaking {
                    l.finishing = None;
                }
            }
            Control::Pause => {
                if l.finishing.is_some() {
                    return self.control(Control::Replay);
                }
                l.paused = !l.paused;
                l.pause_caption(now);
                l.prev_tick = None;
                if l.paused {
                    l.resume_speech = l.receipt.is_some();
                    l.silence()
                } else if l.voice && l.resume_speech {
                    l.cue_start = Some(now);
                    l.speak(now);
                }
            }
            Control::Finish => {
                l.requested_mode = Some(!l.instant);
                l.instant = !l.instant;
                if !l.first {
                    l.silence();
                    if !l.instant {
                        return self.control(Control::Replay);
                    }
                    l.index = self.pages[self.board as usize].page.items.len();
                    l.fraction = 0.;
                    l.paused = false;
                    l.retain_caption_until = None;
                    l.caption.clear();
                    l.finishing = None;
                    self.repaint()?;
                }
            }
            Control::Replay => {
                if is_paused() {
                    return Err("桌面控制已暂停，请先恢复再重播".into());
                }
                if self.editing
                    || !visible()
                    || self.pages[self.board as usize].page.items.is_empty()
                {
                    return Ok(());
                }
                l.reset_cursor(0);
                l.epoch = crate::input::pause_epoch();
                l.instant = false;
                l.active = true;
                l.first = false;
                l.started = Some(now);
                l.voice = can_narrate(l.requested_voice, l.voice_pref);
                self.repaint()?;
            }
            Control::Dismiss => {
                self.hide();
                return Ok(());
            }
        }
        self.tick_lesson()
    }
}

fn update(f: impl FnOnce(&mut Studio) -> Result<(), String>) {
    STUDIO.with(|s| {
        if let Ok(mut st) = s.try_borrow_mut() {
            if let Err(e) = f(&mut st) {
                st.stop_lesson();
                if visible() {
                    let _ = st.repaint();
                }
                report(e);
            }
        }
    })
}
pub(super) fn handle(c: Control) {
    update(|st| st.control(c))
}
pub(in crate::ui) fn replay() {
    handle(Control::Replay)
}
pub(in crate::ui) fn tick() {
    update(Studio::tick_lesson)
}
pub(in crate::ui) fn cycle_mode() {
    handle(Control::Mode)
}
pub(in crate::ui) fn cycle_voice() {
    handle(Control::VoicePref)
}
pub(in crate::ui) fn preferences() -> (&'static str, &'static str) {
    STUDIO.with(|s| {
        let st = s.borrow();
        let l = &st.lesson;
        (
            if default_instant() {
                "画图方式：一次显示（切到逐笔）"
            } else {
                "画图方式：逐笔绘制（切到一次显示）"
            },
            match l.voice_pref {
                Voice::Follow => "画图讲解：跟随播报（切到开启）",
                Voice::On => "画图讲解：开启（切到关闭）",
                Voice::Off => "画图讲解：关闭（切到跟随播报）",
            },
        )
    })
}
// A quick model response may arrive several sentences before playback finishes.
// Keep the completion bubble and its TTS action together, without blocking the UI.
pub(in crate::ui) fn defer_finish(upd: UiUpdate) -> Option<UiUpdate> {
    STUDIO.with(|cell| {
        let Ok(mut st) = cell.try_borrow_mut() else {
            return Some(upd);
        };
        let l = &mut st.lesson;
        if l.active && !l.first && l.finishing.is_none() && !l.working && l.deferred.len() < 2 {
            l.deferred.push(upd);
            None
        } else {
            Some(upd)
        }
    })
}
pub(in crate::ui) fn owns_feedback() -> bool {
    STUDIO.with(|s| {
        s.try_borrow()
            .is_ok_and(|st| st.lesson.suppress_reply || st.lesson.speaking)
    })
}
pub(in crate::ui) fn begin(seq: u64, drawing: bool, instant: Option<bool>, voice: Option<bool>) {
    update(|st| {
        if seq <= st.lesson.seq {
            return Ok(());
        }
        let was_active = st.lesson.frame().is_some();
        // A newer request owns the reply bubble from here on.
        st.lesson.deferred.clear();
        st.stop_lesson();
        if was_active && visible() {
            st.repaint()?;
        }
        let l = &mut st.lesson;
        l.reset_cursor(0);
        l.seq = seq;
        l.working = true;
        l.first = true;
        l.dismiss_turn = false;
        l.requested_mode = instant;
        l.requested_voice = voice;
        l.suppress_reply = drawing && voice == Some(false);
        l.epoch = crate::input::pause_epoch();
        if drawing && !st.editing {
            l.active = true;
            l.started = Some(Instant::now());
            l.last_frame = None;
            l.instant = instant.unwrap_or_else(default_instant);
            l.voice = can_narrate(voice, l.voice_pref);
            l.blocked = voice == Some(true) && !l.voice;
            st.tick_lesson()?;
        }
        Ok(())
    })
}
pub(in crate::ui) fn end(seq: u64, success: bool) {
    update(|st| {
        if st.lesson.seq != seq {
            return Ok(());
        }
        st.lesson.working = false;
        if !success {
            st.interrupt();
        } else if st.lesson.first {
            st.stop_lesson();
        } else {
            st.tick_lesson()?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn marks() -> Vec<Arc<Mark>> {
        let mut m = Mark::new(Tool::Line, [0., 0.], 0, 4.);
        m.push([1000., 0.]);
        vec![Arc::new(m.clone()), Arc::new(m)]
    }
    #[test]
    fn first_frame_partial_then_pause_and_finish() {
        let now = Instant::now();
        let v = marks();
        let area = Box2::new(0., 0., 420., 420.);
        let mut l = Lesson {
            active: true,
            ..Default::default()
        };
        l.step(now, &v, area);
        l.step(now + Duration::from_millis(100), &v, area);
        assert!(l.fraction > 0.0 && l.fraction < 1. && l.index == 0);
        let saved = l.fraction;
        l.paused = true;
        l.step(now + Duration::from_secs(2), &v, area);
        assert_eq!(l.fraction, saved);
        l.paused = false;
        for i in 21..=37 {
            l.step(now + Duration::from_millis(i * 100), &v, area);
        }
        assert!(l.finishing.is_some());
        assert_eq!(l.index, 2);
    }
    #[test]
    fn append_keeps_cursor_and_advances_instant_mode_without_delay() {
        let mut s = Studio::default();
        s.pages[0].page.items = marks();
        s.start_batch(false, false, 0, Some(false));
        s.lesson.index = 1;
        s.lesson.fraction = 0.33;
        s.pages[0].page.items.extend(marks());
        s.start_batch(false, true, 2, None);
        assert_eq!(s.lesson.frame(), Some((1, 0.33)));
        s.start_batch(false, false, 0, Some(true));
        assert_eq!(s.lesson.frame(), None);
        assert!(!s.lesson.active);
    }
    #[test]
    fn narration_cues_are_spaced_and_not_overwritten() {
        let mut v = marks();
        Arc::make_mut(&mut v[0]).say = "第一步".into();
        Arc::make_mut(&mut v[1]).say = "第二步".into();
        let now = Instant::now();
        let area = Box2::new(0., 0., 20., 20.);
        let mut l = Lesson {
            active: true,
            ..Default::default()
        };
        for i in 0..=9 {
            l.step(now + Duration::from_millis(i * 100), &v, area);
        }
        assert_eq!(l.index, 1);
        assert_eq!(l.caption, "第一步");
        l.step(now + Duration::from_millis(1300), &v, area);
        assert_eq!(l.caption, "第二步");
        assert!(l.finishing.is_none());
    }
    #[test]
    fn long_silent_captions_survive_pause() {
        let mut v = marks();
        Arc::make_mut(&mut v[0]).say = "图".repeat(60);
        Arc::make_mut(&mut v[1]).say = "下一组".into();
        let now = Instant::now();
        let area = Box2::new(0., 0., 20., 20.);
        let mut l = Lesson {
            active: true,
            ..Default::default()
        };
        for i in 0..=9 {
            l.step(now + Duration::from_millis(i * 100), &v, area);
        }
        l.paused = true;
        l.pause_caption(now + Duration::from_secs(1));
        l.paused = false;
        l.pause_caption(now + Duration::from_secs(31));
        l.step(now + Duration::from_secs(40), &v, area);
        assert_eq!(l.index, 1);
        assert_eq!(l.caption.chars().count(), 60);
        assert_eq!(l.cue_start, Some(now + Duration::from_secs(30)));
        l.step(now + Duration::from_secs(44), &v, area);
        assert_eq!(l.caption, "下一组");
    }
    #[test]
    fn parser_handles_batch_and_item_cues() {
        let raw = r#"{"mode":"step","say":"先画直线","items":[{"type":"line","x":0,"y":42,"x2":83,"y2":97},{"type":"text","x":10,"y":50,"text":"说明","say":"这是第二步"}]}"#;
        let Command::Show { page, instant, .. } = parse(&crate::json::parse(raw).unwrap()).unwrap()
        else {
            panic!()
        };
        assert_eq!(instant, Some(false));
        assert_eq!(page.items[0].say, "先画直线");
        assert_eq!(page.items[1].say, "这是第二步");
        assert!(parse(&crate::json::parse(&raw.replace("step", "junk")).unwrap()).is_err());
        assert!(
            parse(&crate::json::parse(&raw.replace("先画直线", &"啊".repeat(101))).unwrap())
                .is_err()
        );
    }
}
