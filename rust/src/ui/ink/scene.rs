//! Model coordinates match dp.run. The desktop and the whiteboard keep independent history.
use crate::json::Json;
use std::sync::Arc;

pub(super) type Pt = [f32; 2];
pub(super) const COLORS: [u32; 6] = [0xEC385B, 0xF58A19, 0x079783, 0x2567E8, 0x7050DB, 0x253154];
pub(super) const WIDTHS: [f32; 3] = [2.5, 4., 7.];
pub(super) const MAX_POINTS: usize = 4096;
const MAX_ITEMS: usize = 384;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tool {
    Pen,
    Line,
    Arrow,
    Rect,
    Ellipse,
    Text,
    Number,
    Erase,
    Card,
    Arc,
}
#[derive(Debug, Clone)]
pub(super) struct Mark {
    pub tool: Tool,
    pub points: Vec<Pt>,
    pub color: u32,
    pub fill: Option<u32>,
    pub width: f32,
    pub text: String,
    pub size: f32,
    pub angles: Pt,
    pub say: String,
}
impl Mark {
    pub fn new(tool: Tool, p: Pt, color: u32, width: f32) -> Self {
        Self {
            tool,
            points: vec![p],
            color,
            fill: None,
            width,
            text: String::new(),
            size: 18.,
            angles: [0., 360.],
            say: String::new(),
        }
    }
    pub fn push(&mut self, p: Pt) {
        if self.tool == Tool::Pen {
            if self.points.len() < MAX_POINTS && dist(*self.points.last().unwrap(), p) > 0.25 {
                self.points.push(p)
            }
        } else {
            self.points.truncate(1);
            self.points.push(p);
        }
    }
    pub fn valid(&self) -> bool {
        match self.tool {
            Tool::Text | Tool::Number => !self.text.trim().is_empty(),
            Tool::Pen => !self.points.is_empty(),
            Tool::Rect | Tool::Ellipse | Tool::Card | Tool::Arc => {
                self.points.len() == 2
                    && (0..2).all(|i| (self.points[0][i] - self.points[1][i]).abs() > 0.01)
            }
            _ => self.points.len() == 2 && self.points[0] != self.points[1],
        }
    }
}
pub(super) fn dist(a: Pt, b: Pt) -> f32 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}
fn edge(p: Pt, a: Pt, b: Pt) -> f32 {
    let dx = b[0] - a[0];
    let dy = b[1] - a[1];
    let t =
        (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / (dx * dx + dy * dy).max(0.0001)).clamp(0., 1.);
    dist(p, [a[0] + t * dx, a[1] + t * dy])
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Box2 {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Box2 {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn map(self, p: Pt) -> Pt {
        [
            self.x + self.w * p[0] / 1000.,
            self.y + self.h * p[1] / 1000.,
        ]
    }
    pub fn norm(self, p: Pt) -> Pt {
        [
            ((p[0] - self.x) * 1000. / self.w).clamp(0., 1000.),
            ((p[1] - self.y) * 1000. / self.h).clamp(0., 1000.),
        ]
    }
    pub fn inside(self, [x, y]: Pt) -> bool {
        x >= self.x && x <= self.x + self.w && y >= self.y && y <= self.y + self.h
    }
    pub fn corners(self, m: &Mark) -> Self {
        let [x, y] = self.map(m.points[0]);
        let [u, v] = self.map(*m.points.last().unwrap());
        Self::new(x.min(u), y.min(v), (x - u).abs(), (y - v).abs())
    }
    pub fn hit(self, m: &Mark, p: Pt, label: impl Fn() -> Box2) -> bool {
        let a = self.map(m.points[0]);
        let b = self.corners(m);
        let r = 6. + m.width * 0.5;
        match m.tool {
            Tool::Number => dist(p, a) < 21.,
            Tool::Text => label().inside(p),
            Tool::Card => b.inside(p),
            Tool::Rect => {
                let dx = (p[0] - b.x - b.w / 2.).abs() - b.w / 2.;
                let dy = (p[1] - b.y - b.h / 2.).abs() - b.h / 2.;
                let d = dx.max(dy);
                d <= r && (m.fill.is_some() || d >= -r)
            }
            Tool::Ellipse | Tool::Arc => {
                let dx = p[0] - b.x - b.w / 2.;
                let dy = p[1] - b.y - b.h / 2.;
                let n = (2. * dx / b.w).hypot(2. * dy / b.h);
                let d = (n - 1.) * b.w.min(b.h) / 2.;
                if m.tool == Tool::Arc {
                    let angle = (dy / b.h).atan2(dx / b.w).to_degrees();
                    if ((angle - m.angles[0]) * m.angles[1].signum()).rem_euclid(360.)
                        > m.angles[1].abs()
                    {
                        return false;
                    }
                }
                d <= r && (m.fill.is_some() || d >= -r)
            }
            _ => {
                dist(p, a) <= r
                    || m.points
                        .windows(2)
                        .any(|pair| edge(p, self.map(pair[0]), self.map(pair[1])) <= r)
            }
        }
    }
}

#[derive(Default, Clone, Debug)]
pub(super) struct Page {
    pub title: String,
    pub items: Vec<Arc<Mark>>,
}
#[derive(Default)]
pub(super) struct History {
    pub page: Page,
    pub past: Vec<Page>,
    pub future: Vec<Page>,
}
impl History {
    pub fn commit(&mut self, next: Page) -> Result<(), String> {
        if next.items.len() > MAX_ITEMS
            || next.items.iter().map(|s| s.points.len()).sum::<usize>() > 32768
        {
            return Err("笔迹已满，请先导出或清空当前页".into());
        }
        if self.past.len() >= 48 {
            self.past.remove(0);
        }
        self.past.push(std::mem::replace(&mut self.page, next));
        self.future.clear();
        Ok(())
    }
    pub fn undo(&mut self) {
        if let Some(p) = self.past.pop() {
            self.future.push(std::mem::replace(&mut self.page, p));
        }
    }
    pub fn redo(&mut self) {
        if let Some(p) = self.future.pop() {
            self.past.push(std::mem::replace(&mut self.page, p));
        }
    }
}

pub(super) enum Command {
    Hide,
    Show {
        board: bool,
        append: bool,
        instant: Option<bool>,
        page: Page,
    },
}
fn numeric(j: &Json, key: &str, min: f64, max: f64, default: Option<f32>) -> Result<f32, String> {
    if j.get(key).is_none() {
        if let Some(d) = default {
            return Ok(d);
        }
    }
    j.get(key)
        .and_then(Json::as_f64)
        .filter(|v| (min..=max).contains(v))
        .map(|v| v as f32)
        .ok_or_else(|| format!("{key} 必须在 {min}..{max} 之间"))
}
fn color(j: &Json, key: &str) -> Result<Option<u32>, String> {
    let Some(v) = j.get(key) else { return Ok(None) };
    let raw = v.as_str().unwrap_or("").trim_start_matches('#');
    if raw.len() != 6 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{key} 请使用 #RRGGBB"));
    }
    Ok(u32::from_str_radix(raw, 16).ok())
}
fn short(j: &Json, key: &str, limit: usize) -> Result<String, String> {
    let s = j.get(key).and_then(Json::as_str).unwrap_or("").trim();
    if s.is_empty() || s.chars().count() > limit || s.chars().any(|c| c.is_control() && c != '\n') {
        return Err(format!("{key} 需为 1 到 {limit} 字的文字"));
    }
    Ok(s.to_string())
}
fn parse_item(j: &Json) -> Result<Mark, String> {
    let tool = match j.get("type").and_then(Json::as_str).unwrap_or("") {
        "pen" | "polyline" | "stroke" => Tool::Pen,
        "line" => Tool::Line,
        "arrow" => Tool::Arrow,
        "ellipse" | "circle" => Tool::Ellipse,
        "rect" | "rectangle" => Tool::Rect,
        "arc" => Tool::Arc,
        "card" | "platter" => Tool::Card,
        "label" | "text" => Tool::Text,
        "number" => Tool::Number,
        _ => return Err("未知图形 type".into()),
    };
    let coord = |key: &str| numeric(j, key, 0., 1000., None);
    let mut m = Mark::new(
        tool,
        [0., 0.],
        color(j, "color")?.unwrap_or(COLORS[0]),
        numeric(j, "width", 1., 24., Some(4.))?,
    );
    m.fill = color(j, "fill")?;
    match tool {
        Tool::Pen => {
            let ps = j
                .get("points")
                .and_then(Json::as_arr)
                .filter(|a| (2..=MAX_POINTS).contains(&a.len()))
                .ok_or("points 需要 2 到 4096 个坐标对")?;
            m.points.clear();
            for p in ps {
                let a = p
                    .as_arr()
                    .filter(|a| a.len() == 2)
                    .ok_or("points 格式为 [[x,y],...]")?;
                let val = |v: &Json| {
                    v.as_f64()
                        .filter(|n| (0.0..=1000.).contains(n))
                        .map(|n| n as f32)
                        .ok_or("坐标范围为 0..1000")
                };
                m.points.push([val(&a[0])?, val(&a[1])?]);
            }
        }
        Tool::Text | Tool::Number => {
            m.points[0] = [coord("x")?, coord("y")?];
            m.text = if tool == Tool::Number {
                match j.get("text") {
                    Some(Json::Num(n)) if n.fract() == 0. && (0.0..=999.).contains(n) => {
                        n.to_string()
                    }
                    _ => short(j, "text", 3)?,
                }
            } else {
                short(j, "text", 200)?
            };
            m.size = numeric(j, "size", 12., 48., Some(18.))?;
        }
        _ => {
            m.points = vec![[coord("x")?, coord("y")?], [coord("x2")?, coord("y2")?]];
            if tool == Tool::Arc {
                m.angles = [
                    numeric(j, "start", -360., 360., Some(0.))?,
                    numeric(j, "sweep", -360., 360., Some(180.))?,
                ];
                if m.angles[1] == 0. {
                    return Err("弧线 sweep 不能为零".into());
                }
            }
        }
    }
    if !m.valid() {
        return Err("图形端点不能重合，矩形和椭圆要有宽高".into());
    }
    Ok(m)
}
pub(super) fn parse(j: &Json) -> Result<Command, String> {
    let target = match j.get("target") {
        None => "screen",
        Some(t) => t.as_str().ok_or("target 必须是字符串")?,
    };
    let board = match target {
        "hide" => return Ok(Command::Hide),
        "screen" => false,
        "canvas" => true,
        _ => return Err("target 应为 screen、canvas 或 hide".into()),
    };
    let append = match j.get("append") {
        None => false,
        Some(b) => b.as_bool().ok_or("append 必须为布尔值")?,
    };
    let instant = match j.get("mode").map(|m| m.as_str().unwrap_or("")) {
        None | Some("auto") => None,
        Some("instant") => Some(true),
        Some("step") => Some(false),
        _ => return Err("mode 应为 step、instant 或 auto".into()),
    };
    let title = if j.get("title").is_some() {
        short(j, "title", 40)?.replace('\n', " ")
    } else {
        String::new()
    };
    let data = j
        .get("items")
        .and_then(Json::as_arr)
        .filter(|v| v.len() <= MAX_ITEMS)
        .ok_or("items 需要图形数组（最多 384 项）")?;
    let mut items = Vec::with_capacity(data.len());
    let mut points = 0;
    for (i, v) in data.iter().enumerate() {
        let mut mark = parse_item(v).map_err(|e| format!("图形 {}：{}", i + 1, e))?;
        // Cues are attached to strokes so append, undo and replay share the same order.
        let source = if i == 0 && v.get("say").is_none() {
            j
        } else {
            v
        };
        if source.get("say").is_some() {
            mark.say = short(source, "say", 100)?.replace('\n', " ");
        }
        points += mark.points.len();
        if points > 32768 {
            return Err("单页最多 32768 个点".into());
        }
        items.push(Arc::new(mark));
    }
    Ok(Command::Show {
        board,
        append,
        instant,
        page: Page { title, items },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;
    #[test]
    fn reject_invalid_without_partial_scene() {
        for item in [
            r#"{"type":"line","x":4,"y":3,"x2":1001,"y2":5}"#,
            r#"{"type":"rect","x":1,"x2":1,"y":3,"y2":4}"#,
            r##"{"type":"text","x":2,"y":3,"text":"oops","color":"#ab%d00"}"##,
            r#"{"type":"pen","points":[[1,2],[3]]}"#,
            r#"{"type":"label","text":"","x":2,"y":3}"#,
        ] {
            let s = format!(
                r#"{{"items":[{{"type":"number","x":1,"y":2,"text":1}},{}]}}"#,
                item
            );
            assert!(parse(&json::parse(&s).unwrap()).is_err());
        }
    }
    #[test]
    fn normalized_geometry_and_eraser() {
        let b = Box2::new(40., 100., 1200., 800.);
        assert_eq!(b.map([1000., 1000.]), [1240., 900.]);
        assert_eq!(b.norm([640., 500.]), [500., 500.]);
        let mut m = Mark::new(Tool::Rect, [750., 750.], 0, 4.);
        m.push([250., 250.]);
        assert!(b.hit(&m, [340., 490.], || b));
        assert!(!b.hit(&m, [640., 500.], || b));
        m.tool = Tool::Arrow;
        assert!(b.hit(&m, [640., 500.], || b));
        assert!(!b.hit(&m, [340., 490.], || b));
    }
    #[test]
    fn history_restores_clear_and_drops_redo_after_edit() {
        let mut h = History::default();
        let Command::Show { board, page, .. } = parse(
            &json::parse(
                r#"{"target":"canvas","items":[{"type":"text","text":"说明","x":1,"y":2}]}"#,
            )
            .unwrap(),
        )
        .unwrap() else {
            panic!()
        };
        assert!(board);
        h.commit(page).unwrap();
        h.commit(Page::default()).unwrap();
        h.undo();
        assert_eq!(h.page.items[0].text, "说明");
        h.redo();
        assert!(h.page.items.is_empty());
        h.undo();
        h.commit(Page::default()).unwrap();
        assert!(h.future.is_empty());
    }
}
