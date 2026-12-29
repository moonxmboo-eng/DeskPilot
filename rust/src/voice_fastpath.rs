//! Local deterministic fast-path for high-frequency desktop navigation voice commands.
//!
//! Executes unambiguous navigation commands (scroll, page up/down, top/bottom, zoom,
//! switch window, next/prev tab, undo/redo) directly via Win32 `SendInput` in <5ms,
//! bypassing the LLM round-trip. Any negation, compound sentence, or uncertain phrasing
//! falls through (`None`) to the Codex agent so we never mis-execute complex instructions.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::input;

const NUDGE_WINDOW: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FastAction {
    Scroll(i32),
    Hotkey(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FastCommand {
    pub action: FastAction,
    pub label: &'static str,
    pub repeatable: bool,
}

#[derive(Debug, Clone)]
struct LastFastState {
    cmd: FastCommand,
    at: Instant,
}

static LAST_CMD: Mutex<Option<LastFastState>> = Mutex::new(None);

/// Strip punctuation, whitespace, and polite filler prefixes/suffixes for matching.
fn normalize(raw: &str) -> String {
    let mut s = raw.trim().to_lowercase();
    // Strip common punctuation & whitespace
    s = s
        .chars()
        .filter(|c| {
            !c.is_whitespace()
                && !matches!(
                    c,
                    '。' | '，' | '、' | '！' | '？' | '.' | ',' | '!' | '?' | '；' | ';' | '：' | ':' | '“' | '”' | '"' | '\'' | '…'
                )
        })
        .collect();

    // Strip polite prefixes
    const PREFIXES: &[&str] = &[
        "请帮我", "帮我", "请你", "麻烦你", "麻烦", "给我", "把页面", "把网页", "把屏幕", "请", "稍微", "再稍微",
    ];
    for p in PREFIXES {
        if let Some(rest) = s.strip_prefix(p) {
            if !rest.is_empty() {
                s = rest.to_string();
            }
        }
    }

    // Strip polite suffixes
    const SUFFIXES: &[&str] = &["一下下", "一下", "一点点", "一点", "吧", "啊", "呀", "呗", "好吗", "可以吗"];
    for suf in SUFFIXES {
        if let Some(rest) = s.strip_suffix(suf) {
            if !rest.is_empty() {
                s = rest.to_string();
            }
        }
    }
    s
}

/// Apply in-utterance self-correction: e.g. "往上滚不对往下滚" -> "往下滚".
pub fn apply_self_correction(raw: &str) -> String {
    const MARKERS: &[&str] = &[
        "不对，", "不对,", "不对", "错了，", "错了,", "错了", "不是，", "不是,", "不是",
        "算了，", "算了,", "算了", "改成", "改为", "换成", "wait,", "no,", "actually,",
    ];
    let mut best_tail: Option<&str> = None;
    for marker in MARKERS {
        if let Some(idx) = raw.rfind(marker) {
            let tail = raw[idx + marker.len()..].trim();
            if !tail.is_empty() {
                match best_tail {
                    Some(prev) if prev.len() <= tail.len() => {}
                    _ => best_tail = Some(tail),
                }
            }
        }
    }
    best_tail.unwrap_or(raw).to_string()
}

/// Reject negated or compound multi-step utterances so they fall through to the LLM.
fn is_rejected_or_compound(norm: &str) -> bool {
    if norm.is_empty() || norm.chars().count() > 14 {
        return true;
    }
    const NEGATIONS: &[&str] = &["不要", "别", "不用", "不能", "不想", "没必要", "千万别", "停止"];
    for neg in NEGATIONS {
        if norm.contains(neg) {
            return true;
        }
    }
    const COMPOUNDS: &[&str] = &["然后", "再把", "并且", "顺便", "同时", "接着", "之后", "再去", "还要", "以及", "打开", "搜索", "点击", "输入", "关闭"];
    for cmp in COMPOUNDS {
        if norm.contains(cmp) {
            return true;
        }
    }
    false
}

/// Parse a normalized utterance into a deterministic `FastCommand`, or `None` to fall through.
pub fn parse_command(raw: &str, last_cmd: Option<&FastCommand>) -> Option<FastCommand> {
    let corrected = apply_self_correction(raw);
    let norm = normalize(&corrected);
    if is_rejected_or_compound(&norm) {
        return None;
    }

    // 8-second nudge / repeat / reverse of the last repeatable fast command
    if let Some(prev) = last_cmd {
        if prev.repeatable {
            match norm.as_str() {
                "再来" | "再来一次" | "再滚" | "再往下" | "再往上" | "继续" | "再大" | "再小" | "更多" | "再来点" | "再多" => {
                    // Direction-specific repeat only if compatible with previous direction
                    if norm == "再往下" && !matches!(prev.action, FastAction::Scroll(d) if d < 0) {
                        return Some(FastCommand { action: FastAction::Scroll(-360), label: "向下滚动", repeatable: true });
                    }
                    if norm == "再往上" && !matches!(prev.action, FastAction::Scroll(d) if d > 0) {
                        return Some(FastCommand { action: FastAction::Scroll(360), label: "向上滚动", repeatable: true });
                    }
                    return Some(prev.clone());
                }
                "反过来" | "反向" | "滚回去" | "回去" => {
                    return match prev.action {
                        FastAction::Scroll(d) => Some(FastCommand {
                            action: FastAction::Scroll(-d),
                            label: if d < 0 { "向上滚动" } else { "向下滚动" },
                            repeatable: true,
                        }),
                        FastAction::Hotkey("ctrl+tab") => Some(FastCommand {
                            action: FastAction::Hotkey("ctrl+shift+tab"),
                            label: "上一标签页",
                            repeatable: true,
                        }),
                        FastAction::Hotkey("ctrl+shift+tab") => Some(FastCommand {
                            action: FastAction::Hotkey("ctrl+tab"),
                            label: "下一标签页",
                            repeatable: true,
                        }),
                        FastAction::Hotkey("ctrl+=") => Some(FastCommand {
                            action: FastAction::Hotkey("ctrl+-"),
                            label: "缩小",
                            repeatable: true,
                        }),
                        FastAction::Hotkey("ctrl+-") => Some(FastCommand {
                            action: FastAction::Hotkey("ctrl+="),
                            label: "放大",
                            repeatable: true,
                        }),
                        FastAction::Hotkey("pagedown") => Some(FastCommand {
                            action: FastAction::Hotkey("pageup"),
                            label: "上一页",
                            repeatable: true,
                        }),
                        FastAction::Hotkey("pageup") => Some(FastCommand {
                            action: FastAction::Hotkey("pagedown"),
                            label: "下一页",
                            repeatable: true,
                        }),
                        _ => None,
                    };
                }
                _ => {}
            }
        }
    }

    match norm.as_str() {
        // Scroll down / up
        "往下滚" | "向下滚" | "往下滚动" | "向下滚动" | "往下滑" | "下滑" | "往下拉" | "下拉" | "滚下去" | "下滚" | "scrolldown" => {
            Some(FastCommand { action: FastAction::Scroll(-420), label: "向下滚动", repeatable: true })
        }
        "往上滚" | "向上滚" | "往上滚动" | "向上滚动" | "往上滑" | "上滑" | "往上拉" | "上拉" | "滚上去" | "上滚" | "scrollup" => {
            Some(FastCommand { action: FastAction::Scroll(420), label: "向上滚动", repeatable: true })
        }
        // Page down / up
        "下一页" | "往下翻页" | "向下翻页" | "翻页" | "下翻页" | "pagedown" => {
            Some(FastCommand { action: FastAction::Hotkey("pagedown"), label: "下一页", repeatable: true })
        }
        "上一页" | "往上翻页" | "向上翻页" | "上翻页" | "pageup" => {
            Some(FastCommand { action: FastAction::Hotkey("pageup"), label: "上一页", repeatable: true })
        }
        // Top / Bottom
        "回到顶部" | "回顶部" | "到顶部" | "最上面" | "滑到顶" | "滚到顶" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+home"), label: "回到顶部", repeatable: false })
        }
        "到底部" | "去底部" | "最下面" | "滑到底" | "滚到底" | "拉到底" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+end"), label: "跳到底部", repeatable: false })
        }
        // Zoom
        "放大" | "放大页面" | "放大网页" | "字大" | "zoomin" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+="), label: "放大", repeatable: true })
        }
        "缩小" | "缩小页面" | "缩小网页" | "字小" | "zoomout" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+-"), label: "缩小", repeatable: true })
        }
        "重置缩放" | "恢复缩放" | "默认大小" | "恢复大小" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+0"), label: "重置缩放", repeatable: false })
        }
        // Window & Tab navigation
        "切换窗口" | "换个窗口" | "切窗口" | "切回上一个窗口" | "上一个窗口" => {
            Some(FastCommand { action: FastAction::Hotkey("alt+tab"), label: "切换窗口", repeatable: true })
        }
        "下一个标签" | "下一标签" | "下一个标签页" | "下一标签页" | "右边标签" | "切到右边" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+tab"), label: "下一标签页", repeatable: true })
        }
        "上一个标签" | "上一标签" | "上一个标签页" | "上一标签页" | "左边标签" | "切到左边" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+shift+tab"), label: "上一标签页", repeatable: true })
        }
        // Undo / Redo / Refresh
        "撤销" | "撤回" | "undo" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+z"), label: "撤销", repeatable: true })
        }
        "重做" | "恢复撤销" | "redo" => {
            Some(FastCommand { action: FastAction::Hotkey("ctrl+y"), label: "重做", repeatable: true })
        }
        "刷新" | "刷新页面" | "刷新网页" | "reload" => {
            Some(FastCommand { action: FastAction::Hotkey("f5"), label: "刷新", repeatable: false })
        }
        _ => None,
    }
}

/// Try to match and immediately execute a deterministic local fast-path command.
/// Returns `Some(Ok(label))` if executed, `Some(Err(err))` if matched but failed,
/// or `None` if the utterance should be routed to the Codex LLM agent.
pub fn try_execute(raw: &str) -> Option<Result<&'static str, String>> {
    let recent = {
        let guard = LAST_CMD.lock().unwrap();
        guard.as_ref().and_then(|st| {
            if st.at.elapsed() <= NUDGE_WINDOW {
                Some(st.cmd.clone())
            } else {
                None
            }
        })
    };
    let cmd = parse_command(raw, recent.as_ref())?;
    let res = match cmd.action {
        FastAction::Scroll(delta) => input::fastpath_scroll(delta),
        FastAction::Hotkey(keys) => input::fastpath_hotkey(keys),
    };
    if res.is_ok() {
        *LAST_CMD.lock().unwrap() = Some(LastFastState {
            cmd: cmd.clone(),
            at: Instant::now(),
        });
    }
    Some(res.map(|()| cmd.label))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_core_navigation_commands() {
        assert_eq!(
            parse_command("帮我往下滚一下。", None).map(|c| c.action),
            Some(FastAction::Scroll(-420))
        );
        assert_eq!(
            parse_command("往上滑一点", None).map(|c| c.action),
            Some(FastAction::Scroll(420))
        );
        assert_eq!(
            parse_command("下一页", None).map(|c| c.action),
            Some(FastAction::Hotkey("pagedown"))
        );
        assert_eq!(
            parse_command("回到顶部", None).map(|c| c.action),
            Some(FastAction::Hotkey("ctrl+home"))
        );
        assert_eq!(
            parse_command("切换窗口", None).map(|c| c.action),
            Some(FastAction::Hotkey("alt+tab"))
        );
        assert_eq!(
            parse_command("放大一点", None).map(|c| c.action),
            Some(FastAction::Hotkey("ctrl+="))
        );
        assert_eq!(
            parse_command("撤销", None).map(|c| c.action),
            Some(FastAction::Hotkey("ctrl+z"))
        );
    }

    #[test]
    fn self_correction_picks_final_intent() {
        assert_eq!(
            parse_command("往上滚不对往下滚", None).map(|c| c.action),
            Some(FastAction::Scroll(-420))
        );
        assert_eq!(
            parse_command("放大，错了，缩小一下", None).map(|c| c.action),
            Some(FastAction::Hotkey("ctrl+-"))
        );
    }

    #[test]
    fn rejects_negations_and_compound_sentences() {
        assert!(parse_command("不要往下滚", None).is_none());
        assert!(parse_command("别撤销", None).is_none());
        assert!(parse_command("往下滚然后点击登录按钮", None).is_none());
        assert!(parse_command("帮我打开Edge搜索反应力测试", None).is_none());
        assert!(parse_command("刷新页面并把内容总结给我看", None).is_none());
    }

    #[test]
    fn supports_nudge_repeat_and_reverse() {
        let prev = FastCommand {
            action: FastAction::Scroll(-420),
            label: "向下滚动",
            repeatable: true,
        };
        assert_eq!(
            parse_command("再来一点", Some(&prev)).map(|c| c.action),
            Some(FastAction::Scroll(-420))
        );
        assert_eq!(
            parse_command("反过来", Some(&prev)).map(|c| c.action),
            Some(FastAction::Scroll(420))
        );
    }
}
