//! Local persistent Markdown memory store (`memory/`) and Codex session resume tracker (`.last_session.json`).
//!
//! Keeps game guides, keybinds, app shortcuts, and user habits outside volatile LLM context
//! so switching models/efforts or resetting sessions never loses learned knowledge.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::json::{self, Json};

const MAX_PER_ENTRY_CHARS: usize = 2400;
const MAX_TOTAL_INJECT_CHARS: usize = 4200;
const MAX_RECENT_SESSIONS: usize = 12;

#[derive(Debug, Clone)]
pub struct MemoryEntry {
    pub key: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub aliases: Vec<String>,
    pub preview: String,
}

pub fn memory_root(app_dir: &Path) -> PathBuf {
    app_dir.join("memory")
}

fn is_invalid_win_char(c: char) -> bool {
    c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
}

fn sanitize_segment(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('.');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        return Err("记忆名称不能为空或包含路径穿越字符".into());
    }
    if trimmed.chars().any(is_invalid_win_char) {
        return Err(format!("记忆名称包含非法字符：{}", trimmed));
    }
    if trimmed.chars().count() > 64 {
        return Err("记忆名称过长（最多 64 字符）".into());
    }
    Ok(trimmed.to_string())
}

/// Resolve a memory key (e.g. `"global"`, `"games/示例游戏"`, `"apps/blender"`, `"示例游戏"`)
/// into `(canonical_key, absolute_md_path)`.
pub fn resolve_memory_path(app_dir: &Path, raw_key: &str) -> Result<(String, PathBuf), String> {
    let normalized = raw_key
        .trim()
        .replace('\\', "/")
        .trim_matches('/')
        .to_string();
    let without_ext = normalized
        .strip_suffix(".md")
        .or_else(|| normalized.strip_suffix(".MD"))
        .unwrap_or(&normalized);
    if without_ext.is_empty() {
        return Err("记忆 key 不能为空".into());
    }

    let parts: Vec<&str> = without_ext.split('/').filter(|s| !s.is_empty()).collect();
    let root = memory_root(app_dir);

    match parts.len() {
        1 => {
            let name = sanitize_segment(parts[0])?;
            if name.eq_ignore_ascii_case("global") {
                Ok(("global".into(), root.join("global.md")))
            } else {
                Ok((format!("topics/{}", name), root.join("topics").join(format!("{}.md", name))))
            }
        }
        2 => {
            let cat = sanitize_segment(parts[0])?.to_ascii_lowercase();
            if !matches!(cat.as_str(), "games" | "apps" | "topics" | "workflows") {
                return Err(format!(
                    "不支持的记忆分类 `{}`（仅支持 games / apps / topics / workflows 或 global）",
                    cat
                ));
            }
            let name = sanitize_segment(parts[1])?;
            Ok((
                format!("{}/{}", cat, name),
                root.join(&cat).join(format!("{}.md", name)),
            ))
        }
        _ => Err("记忆 key 最多支持两级路径，例如 `games/示例游戏` 或 `global`".into()),
    }
}

fn extract_aliases(content: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in content.lines().take(12) {
        let trimmed = line.trim().trim_start_matches('>').trim();
        let rest = trimmed
            .strip_prefix("aliases:")
            .or_else(|| trimmed.strip_prefix("Aliases:"))
            .or_else(|| trimmed.strip_prefix("别名:"))
            .or_else(|| trimmed.strip_prefix("别名："))
            .or_else(|| trimmed.strip_prefix("关键词:"))
            .or_else(|| trimmed.strip_prefix("关键词："));
        if let Some(val) = rest {
            for item in val.split(|c| matches!(c, ',' | '，' | ';' | '；' | '|')) {
                let t = item.trim();
                if !t.is_empty() {
                    out.push(t.to_string());
                }
            }
        }
    }
    out
}

fn make_preview(content: &str) -> String {
    let mut parts = Vec::new();
    for line in content.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        parts.push(t);
        if parts.len() >= 2 {
            break;
        }
    }
    truncate_chars(&parts.join(" | "), 120)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut iter = s.chars();
    let collected: String = iter.by_ref().take(max_chars).collect();
    if iter.next().is_some() {
        format!("{}…", collected)
    } else {
        collected
    }
}

fn collect_md_in_dir(dir: &Path, prefix: &str, out: &mut Vec<MemoryEntry>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_md = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("md"));
        if !is_md {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let key = if prefix.is_empty() {
            stem.to_string()
        } else {
            format!("{}/{}", prefix, stem)
        };
        let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
        let content = fs::read_to_string(&path).unwrap_or_default();
        let aliases = extract_aliases(&content);
        let preview = make_preview(&content);
        out.push(MemoryEntry {
            key,
            path,
            size_bytes,
            aliases,
            preview,
        });
    }
}

pub fn list_memories(app_dir: &Path) -> Vec<MemoryEntry> {
    let root = memory_root(app_dir);
    let mut out = Vec::new();
    let global_path = root.join("global.md");
    if global_path.is_file() {
        let size_bytes = fs::metadata(&global_path).map(|m| m.len()).unwrap_or(0);
        let content = fs::read_to_string(&global_path).unwrap_or_default();
        out.push(MemoryEntry {
            key: "global".into(),
            path: global_path,
            size_bytes,
            aliases: Vec::new(),
            preview: make_preview(&content),
        });
    }
    for cat in ["games", "apps", "topics", "workflows"] {
        collect_md_in_dir(&root.join(cat), cat, &mut out);
    }
    out.sort_by(|a, b| a.key.cmp(&b.key));
    out
}

pub fn read_memory(app_dir: &Path, raw_key: &str) -> Result<(String, String), String> {
    let (key, path) = resolve_memory_path(app_dir, raw_key)?;
    if !path.is_file() {
        return Err(format!("记忆 `{}` 不存在", key));
    }
    let content = fs::read_to_string(&path)
        .map_err(|e| format!("读取记忆 `{}` 失败：{}", key, e))?;
    Ok((key, content))
}

pub fn save_memory(
    app_dir: &Path,
    raw_key: &str,
    content: &str,
    append: bool,
) -> Result<(String, usize), String> {
    let (key, path) = resolve_memory_path(app_dir, raw_key)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建记忆目录失败：{}", e))?;
    }
    let final_text = if append && path.is_file() {
        let existing = fs::read_to_string(&path).unwrap_or_default();
        if existing.trim().is_empty() {
            content.to_string()
        } else if existing.ends_with('\n') {
            format!("{}\n{}", existing, content)
        } else {
            format!("{}\n\n{}", existing, content)
        }
    } else {
        content.to_string()
    };

    let tmp = path.with_extension("md.tmp");
    if fs::write(&tmp, final_text.as_bytes()).is_ok() {
        if fs::rename(&tmp, &path).is_err() {
            fs::write(&path, final_text.as_bytes())
                .map_err(|e| format!("写入记忆 `{}` 失败：{}", key, e))?;
            let _ = fs::remove_file(&tmp);
        }
    } else {
        fs::write(&path, final_text.as_bytes())
            .map_err(|e| format!("写入记忆 `{}` 失败：{}", key, e))?;
    }
    Ok((key, final_text.len()))
}

fn keyword_matches(haystack_lower: &str, needle: &str) -> bool {
    let n = needle.trim().to_ascii_lowercase();
    if n.is_empty() {
        return false;
    }
    // Avoid noisy 1-char ASCII matches (e.g. "a" or "1")
    if n.is_ascii() && n.len() < 2 {
        return false;
    }
    haystack_lower.contains(&n)
}

/// Build a compact auto-injected memory block for the current turn.
/// Only injects entries not yet present in `injected_keys` to avoid duplicating context.
pub fn build_auto_memory_context(
    app_dir: &Path,
    os_line: &str,
    user_text: &str,
    injected_keys: &mut Vec<String>,
    include_index: bool,
) -> String {
    let entries = list_memories(app_dir);
    if entries.is_empty() {
        return String::new();
    }

    let haystack_lower = format!("{} {}", os_line, user_text).to_ascii_lowercase();
    let mut blocks: Vec<String> = Vec::new();
    let mut total_chars: usize = 0;

    for entry in &entries {
        if injected_keys.iter().any(|k| k == &entry.key) {
            continue;
        }
        let should_inject = if entry.key == "global" {
            true
        } else {
            let stem = entry.key.split('/').last().unwrap_or(&entry.key);
            keyword_matches(&haystack_lower, stem)
                || entry
                    .aliases
                    .iter()
                    .any(|a| keyword_matches(&haystack_lower, a))
        };
        if !should_inject {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&entry.path) else {
            continue;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let budget = MAX_TOTAL_INJECT_CHARS.saturating_sub(total_chars);
        if budget < 120 {
            break;
        }
        let snippet = truncate_chars(trimmed, MAX_PER_ENTRY_CHARS.min(budget));
        total_chars += snippet.chars().count();
        injected_keys.push(entry.key.clone());
        blocks.push(format!("### [{}]\n{}", entry.key, snippet));
    }

    let mut sections: Vec<String> = Vec::new();
    if !blocks.is_empty() {
        sections.push(format!(
            "[DeskPilot 本地长期记忆（已自动载入，可直接复用，无需重复查攻略）]\n{}",
            blocks.join("\n\n")
        ));
    }
    if include_index {
        let keys: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        if !keys.is_empty() {
            sections.push(format!(
                "[本地记忆索引] 可用主题：{}（可用 `dp.memRead(key)` 按需读取，学会新攻略/键位/习惯后用 `dp.memSave(key, md)` 持久化）",
                keys.join(", ")
            ));
        }
    }

    if sections.is_empty() {
        String::new()
    } else {
        format!("\n{}\n", sections.join("\n"))
    }
}

pub fn list_memories_json(app_dir: &Path) -> Json {
    let entries = list_memories(app_dir);
    let arr: Vec<Json> = entries
        .into_iter()
        .map(|e| {
            Json::obj(vec![
                ("key", Json::Str(e.key)),
                ("size_bytes", Json::Num(e.size_bytes as f64)),
                (
                    "aliases",
                    Json::Arr(e.aliases.into_iter().map(Json::Str).collect()),
                ),
                ("preview", Json::Str(e.preview)),
            ])
        })
        .collect();
    Json::obj(vec![
        ("ok", Json::Bool(true)),
        ("root", Json::Str(memory_root(app_dir).to_string_lossy().to_string())),
        ("items", Json::Arr(arr)),
    ])
}

// ---------------------------------------------------------------------------
// Codex Session Resume Tracker (`.last_session.json` + `~/.codex/sessions`)
// ---------------------------------------------------------------------------

fn last_session_path(app_dir: &Path) -> PathBuf {
    app_dir.join(".last_session.json")
}

/// Record a newly started or resumed Codex `thread_id` into `.last_session.json`.
pub fn record_session_id(app_dir: &Path, thread_id: &str, label: &str) {
    let tid = thread_id.trim();
    if tid.is_empty() {
        return;
    }
    let path = last_session_path(app_dir);
    let mut items: Vec<(String, String, u64)> = Vec::new();
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(v) = json::parse(&raw) {
            if let Some(arr) = v.get("recent").and_then(|x| x.as_arr()) {
                for it in arr {
                    if let Some(id) = it.get("id").and_then(|x| x.as_str()) {
                        let lbl = it
                            .get("label")
                            .and_then(|x| x.as_str())
                            .unwrap_or("")
                            .to_string();
                        let ts = it
                            .get("updated_at")
                            .and_then(|x| x.as_i64())
                            .unwrap_or(0) as u64;
                        if id != tid {
                            items.push((id.to_string(), lbl, ts));
                        }
                    }
                }
            }
        }
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    items.insert(0, (tid.to_string(), label.to_string(), now));
    items.truncate(MAX_RECENT_SESSIONS);

    let recent_json: Vec<Json> = items
        .iter()
        .map(|(id, lbl, ts)| {
            Json::obj(vec![
                ("id", Json::Str(id.clone())),
                ("label", Json::Str(lbl.clone())),
                ("updated_at", Json::Num(*ts as f64)),
            ])
        })
        .collect();
    let payload = Json::obj(vec![
        ("last_thread_id", Json::Str(tid.to_string())),
        ("recent", Json::Arr(recent_json)),
    ]);
    let tmp = app_dir.join(".last_session.tmp");
    if fs::write(&tmp, payload.to_string_pretty()).is_ok() {
        if fs::rename(&tmp, &path).is_err() {
            let _ = fs::write(&path, payload.to_string_pretty());
            let _ = fs::remove_file(&tmp);
        }
    }
}

/// Extract a 36-char UUID suffix from a Codex rollout filename like
/// `rollout-2000-01-01T00-00-00-00000000-0000-4000-8000-000000000001.jsonl`.
fn extract_uuid_from_rollout_name(file_name: &str) -> Option<String> {
    let stem = file_name.strip_suffix(".jsonl")?;
    if stem.len() < 36 {
        return None;
    }
    let tail = &stem[stem.len() - 36..];
    let bytes = tail.as_bytes();
    let dash_pos = [8usize, 13, 18, 23];
    for (idx, &b) in bytes.iter().enumerate() {
        if dash_pos.contains(&idx) {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(tail.to_string())
}

fn scan_codex_sessions_latest(exclude_tid: Option<&str>) -> Option<String> {
    let profile = std::env::var("USERPROFILE").ok()?;
    let sessions_root = PathBuf::from(profile).join(".codex").join("sessions");
    if !sessions_root.is_dir() {
        return None;
    }
    let mut best: Option<(SystemTime, String)> = None;
    let mut stack = vec![sessions_root];
    let mut visited_dirs = 0usize;
    while let Some(dir) = stack.pop() {
        if visited_dirs > 200 {
            break;
        }
        visited_dirs += 1;
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !fname.starts_with("rollout-") || !fname.ends_with(".jsonl") {
                    continue;
                }
                let Some(uuid) = extract_uuid_from_rollout_name(fname) else {
                    continue;
                };
                if exclude_tid.is_some_and(|ex| ex == uuid) {
                    continue;
                }
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                if best.as_ref().is_none_or(|(bt, _)| mtime > *bt) {
                    best = Some((mtime, uuid));
                }
            }
        }
    }
    best.map(|(_, id)| id)
}

/// Pick the best previous Codex `thread_id` to resume.
/// Prefers the most recent saved session different from `current_tid`, then falls back
/// to scanning `%USERPROFILE%\.codex\sessions\`.
pub fn pick_resume_thread_id(app_dir: &Path, current_tid: Option<&str>) -> Option<String> {
    let path = last_session_path(app_dir);
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(v) = json::parse(&raw) {
            if let Some(arr) = v.get("recent").and_then(|x| x.as_arr()) {
                for it in arr {
                    if let Some(id) = it.get("id").and_then(|x| x.as_str()) {
                        let t = id.trim();
                        if !t.is_empty() && current_tid.map_or(true, |cur| cur != t) {
                            return Some(t.to_string());
                        }
                    }
                }
            }
            if let Some(last) = v.get("last_thread_id").and_then(|x| x.as_str()) {
                let t = last.trim();
                if !t.is_empty() && current_tid.map_or(true, |cur| cur != t) {
                    return Some(t.to_string());
                }
            }
        }
    }
    scan_codex_sessions_latest(current_tid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_save_read_and_auto_inject() {
        let base = std::env::temp_dir().join(format!("dp_mem_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let (k1, _) = save_memory(&base, "global", "录屏快捷键：Win+Alt+R", false).unwrap();
        assert_eq!(k1, "global");
        let (k2, _) = save_memory(
            &base,
            "games/示例游戏",
            "aliases: Example Game, 示例别名\n- 互动：E\n- 加速：Shift",
            false,
        )
        .unwrap();
        assert_eq!(k2, "games/示例游戏");

        let mut injected = Vec::new();
        let ctx = build_auto_memory_context(
            &base,
            "[前台窗口] Example Game",
            "开始练习",
            &mut injected,
            true,
        );
        assert!(ctx.contains("录屏快捷键"));
        assert!(ctx.contains("互动：E"));
        assert!(ctx.contains("games/示例游戏"));
        assert_eq!(injected.len(), 2);

        // Second call in same session should not duplicate already-injected memories
        let ctx2 = build_auto_memory_context(
            &base,
            "[前台窗口] Example Game",
            "继续练习",
            &mut injected,
            false,
        );
        assert!(ctx2.is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn reject_path_traversal_keys() {
        let base = std::env::temp_dir();
        assert!(resolve_memory_path(&base, "../secret").is_err());
        assert!(resolve_memory_path(&base, "games/../../evil").is_err());
        assert!(resolve_memory_path(&base, "unknown/foo").is_err());
    }

    #[test]
    fn parse_rollout_uuid() {
        let id = extract_uuid_from_rollout_name(
            "rollout-2000-01-01T00-00-00-00000000-0000-4000-8000-000000000001.jsonl",
        );
        assert_eq!(
            id.as_deref(),
            Some("00000000-0000-4000-8000-000000000001")
        );
    }
}
