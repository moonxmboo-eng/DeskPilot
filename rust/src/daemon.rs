//! High-speed local loopback HTTP JSON-RPC daemon server (.daemon.json) for DeskPilot.
use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::capture::{
    capture_contact_sheet, capture_screen_compact, capture_screen_overview, capture_screen_png,
    capture_screen_roi, desktop_context, notify_desktop_action, record_current_observed_thumb,
};
use crate::input::{execute_action, is_paused, release_all_modifiers, set_paused};
use crate::json::{self, base64_encode, Json};

pub type ActivityCb = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub struct DaemonState {
    pub app_dir: PathBuf,
    pub token: String,
    pub on_activity: ActivityCb,
    desktop_lock: Mutex<()>,
}

// Drawing is a visual operation. It must never enter the input injector.
fn is_drawing(action: &Json) -> bool {
    action.get("kind").and_then(Json::as_str) == Some("draw")
}

fn dispatch_action(action: &Json) -> Result<Json, String> {
    if is_drawing(action) {
        return crate::ui::ink::request(action);
    }
    if crate::ui::ink::editing() {
        return Err("请先完成或收起画图，再操作桌面".into());
    }
    execute_action(action).map_err(|err| {
        release_all_modifiers();
        err
    })
}

impl DaemonState {
    pub fn new(app_dir: PathBuf, on_activity: ActivityCb) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(1);
        let pid = std::process::id() as u128;
        let token = format!(
            "{:016x}{:016x}",
            nanos ^ (pid << 32),
            nanos.wrapping_mul(6364136223846793005)
        );
        Self {
            app_dir,
            token,
            on_activity,
            desktop_lock: Mutex::new(()),
        }
    }



    pub fn call_tool(&self, tool: &str, args: &Json) -> Result<Json, String> {
        match tool {
            "desktop_status" => Ok(Json::obj(vec![
                ("mode", Json::Str("live".into())),
                ("scope", Json::Str("desktop".into())),
                ("armed", Json::Bool(!is_paused())),
                (
                    "reason",
                    Json::Str(if is_paused() { "Paused" } else { "Armed" }.into()),
                ),
                ("build", Json::Str("DeskPilot-Rust-3.0".into())),
                ("pid", Json::Num(std::process::id() as f64)),
                ("bridge", Json::Str("rust-daemon".into())),
            ])),
            "desktop_stop" => {
                set_paused(true);
                release_all_modifiers();
                (self.on_activity)("paused", "已暂停桌面控制");
                Ok(Json::obj(vec![
                    ("armed", Json::Bool(false)),
                    ("reason", Json::Str("Paused".into())),
                ]))
            }
            "desktop_request_control" => {
                set_paused(false);
                (self.on_activity)("ready", "桌面控制已就绪");
                Ok(Json::obj(vec![
                    ("armed", Json::Bool(true)),
                    ("reason", Json::Str("Armed".into())),
                ]))
            }
            "desktop_observe" => {
                let _guard = self.desktop_lock.lock().unwrap();
                (self.on_activity)("running", "正在截屏观察…");
                let compact = args
                    .get("compact")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let frame = if compact {
                    capture_screen_compact()?
                } else {
                    capture_screen_png()?
                };
                record_current_observed_thumb();
                let os_ctx = desktop_context();
                let meta = Json::obj(vec![
                    ("width", Json::Num(frame.width as f64)),
                    ("height", Json::Num(frame.height as f64)),
                    (
                        "original_size",
                        Json::Arr(vec![
                            Json::Num(frame.orig_width as f64),
                            Json::Num(frame.orig_height as f64),
                        ]),
                    ),
                    ("coordinates", Json::Str("normalized 0..1000".into())),
                    ("os_context", os_ctx),
                ]);
                (self.on_activity)(
                    "ready",
                    &format!("已截屏 ({}×{})", frame.width, frame.height),
                );
                Ok(Json::obj(vec![
                    ("meta", meta),
                    ("png_b64", Json::Str(base64_encode(&frame.png))),
                ]))
            }
            "desktop_observe_roi" => {
                let _guard = self.desktop_lock.lock().unwrap();
                (self.on_activity)("running", "正在局部高清裁剪…");
                let cx = args.get("x").and_then(|v| v.as_f64());
                let cy = args.get("y").and_then(|v| v.as_f64());
                let crop_w = args
                    .get("width")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(480) as i32;
                let crop_h = args
                    .get("height")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(360) as i32;
                let quality = args
                    .get("quality")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(82);
                let include_overview = args
                    .get("overview")
                    .or_else(|| args.get("include_overview"))
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let overview = if include_overview {
                    Some(capture_screen_overview()?)
                } else {
                    None
                };
                let roi = capture_screen_roi(cx, cy, crop_w, crop_h, quality)?;
                record_current_observed_thumb();
                let os_ctx = desktop_context();

                let meta = Json::obj(vec![
                    ("mode", Json::Str("roi".into())),
                    ("width", Json::Num(roi.frame.width as f64)),
                    ("height", Json::Num(roi.frame.height as f64)),
                    (
                        "original_size",
                        Json::Arr(vec![
                            Json::Num(roi.frame.orig_width as f64),
                            Json::Num(roi.frame.orig_height as f64),
                        ]),
                    ),
                    (
                        "roi_center_norm",
                        Json::Arr(vec![
                            Json::Num(roi.center_norm[0]),
                            Json::Num(roi.center_norm[1]),
                        ]),
                    ),
                    (
                        "roi_bounds_norm",
                        Json::Arr(vec![
                            Json::Num(roi.bounds_norm[0]),
                            Json::Num(roi.bounds_norm[1]),
                            Json::Num(roi.bounds_norm[2]),
                            Json::Num(roi.bounds_norm[3]),
                        ]),
                    ),
                    ("coordinates", Json::Str("normalized 0..1000".into())),
                    ("os_context", os_ctx),
                ]);
                let mut out = Json::obj(vec![
                    ("meta", meta),
                    ("png_b64", Json::Str(base64_encode(&roi.frame.png))),
                ]);
                if let Some(ov) = overview {
                    out.insert("overview_png_b64", Json::Str(base64_encode(&ov.png)));
                }
                (self.on_activity)(
                    "ready",
                    &format!("已局部放大 ({}×{})", roi.frame.width, roi.frame.height),
                );
                Ok(out)
            }
            "desktop_observe_burst" => {
                let _guard = self.desktop_lock.lock().unwrap();
                let frames = args
                    .get("frames")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(4)
                    .clamp(2, 4) as usize;
                let duration_ms = args
                    .get("duration_ms")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(500)
                    .clamp(100, 5000) as u64;
                let quality = args
                    .get("quality")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(70);
                (self.on_activity)(
                    "running",
                    &format!("正在连续采帧 ({}帧/{}ms)…", frames, duration_ms),
                );
                let sheet = capture_contact_sheet(frames, duration_ms, quality)?;
                record_current_observed_thumb();
                let os_ctx = desktop_context();
                let ts_arr = sheet
                    .timestamps_ms
                    .iter()
                    .map(|&ms| Json::Num(ms as f64))
                    .collect();
                let meta = Json::obj(vec![
                    ("mode", Json::Str("contact_sheet".into())),
                    ("width", Json::Num(sheet.frame.width as f64)),
                    ("height", Json::Num(sheet.frame.height as f64)),
                    (
                        "original_size",
                        Json::Arr(vec![
                            Json::Num(sheet.frame.orig_width as f64),
                            Json::Num(sheet.frame.orig_height as f64),
                        ]),
                    ),
                    ("frames", Json::Num(sheet.timestamps_ms.len() as f64)),
                    ("duration_ms", Json::Num(duration_ms as f64)),
                    (
                        "layout",
                        Json::Str(format!("{}x{}", sheet.cols, sheet.rows)),
                    ),
                    (
                        "tile_size",
                        Json::Arr(vec![
                            Json::Num(sheet.tile_width as f64),
                            Json::Num(sheet.tile_height as f64),
                        ]),
                    ),
                    ("timestamps_ms", Json::Arr(ts_arr)),
                    ("coordinates", Json::Str("normalized 0..1000".into())),
                    ("os_context", os_ctx),
                ]);
                (self.on_activity)(
                    "ready",
                    &format!("已生成 {}×{} 拼图", sheet.cols, sheet.rows),
                );
                Ok(Json::obj(vec![
                    ("meta", meta),
                    ("png_b64", Json::Str(base64_encode(&sheet.frame.png))),
                ]))
            }
            "desktop_act" => {
                let _guard = self.desktop_lock.lock().unwrap();
                let action = args.get("action").ok_or("Missing action")?;
                let res = dispatch_action(action)?;
                notify_desktop_action(false);
                Ok(res)
            }
            "desktop_act_batch" => {
                let _guard = self.desktop_lock.lock().unwrap();
                let actions = args
                    .get("actions")
                    .and_then(|v| v.as_arr())
                    .ok_or("actions must be a non-empty list")?;
                if actions.is_empty() {
                    return Err("actions must be a non-empty list".into());
                }
                // A pure scene update neither claims the mouse nor releases held keys.
                let _session = if actions.iter().all(is_drawing) {
                    None
                } else {
                    Some(crate::input::ActionSession::begin()?)
                };
                let mut results = Vec::with_capacity(actions.len());
                for (idx, act) in actions.iter().enumerate() {
                    let kind = act
                        .get("kind")
                        .or_else(|| act.get("action"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("action");
                    (self.on_activity)(
                        "running",
                        &format!("执行 {}/{}：{}", idx + 1, actions.len(), kind),
                    );
                    let res = match dispatch_action(act) {
                        Ok(r) => r,
                        Err(e) => {
                            if is_drawing(act) || crate::ui::ink::editing() {
                                (self.on_activity)("error", &e);
                            }
                            return Err(e);
                        }
                    };
                    results.push(res);
                    if idx + 1 < actions.len() {
                        thread::sleep(Duration::from_millis(12));
                    }
                }
                drop(_session);

                let want_image = args
                    .get("include_image")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let os_ctx = desktop_context();
                let mut out = Json::obj(vec![
                    ("ok", Json::Bool(true)),
                    ("steps", Json::Num(results.len() as f64)),
                    ("results", Json::Arr(results)),
                ]);
                if want_image {
                    let last_was_wait = actions
                        .last()
                        .and_then(|a| {
                            ["kind", "action", "type", "op"]
                                .into_iter()
                                .find_map(|k| a.get(k))
                                .and_then(|v| v.as_str())
                        })
                        .is_some_and(|k| matches!(k.trim().to_ascii_lowercase().as_str(), "wait" | "sleep"));
                    if !last_was_wait {
                        thread::sleep(Duration::from_millis(50));
                    }
                    let frame = capture_screen_png()?;
                    notify_desktop_action(true);
                    let meta = Json::obj(vec![
                        ("width", Json::Num(frame.width as f64)),
                        ("height", Json::Num(frame.height as f64)),
                        (
                            "original_size",
                            Json::Arr(vec![
                                Json::Num(frame.orig_width as f64),
                                Json::Num(frame.orig_height as f64),
                            ]),
                        ),
                        ("coordinates", Json::Str("normalized 0..1000".into())),
                        ("os_context", os_ctx),
                    ]);
                    out.insert("after", meta);
                    out.insert("png_b64", Json::Str(base64_encode(&frame.png)));
                } else {
                    notify_desktop_action(false);
                    let meta = Json::obj(vec![
                        ("coordinates", Json::Str("normalized 0..1000".into())),
                        ("os_context", os_ctx),
                    ]);
                    out.insert("after", meta);
                }
                (self.on_activity)("ready", "批量完成");
                Ok(out)
            }
            "memory_list" => Ok(crate::memory::list_memories_json(&self.app_dir)),
            "memory_read" => {
                let key = args
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing memory key")?;
                let (canonical, content) = crate::memory::read_memory(&self.app_dir, key)?;
                Ok(Json::obj(vec![
                    ("ok", Json::Bool(true)),
                    ("key", Json::Str(canonical)),
                    ("content", Json::Str(content)),
                ]))
            }
            "memory_save" => {
                let key = args
                    .get("key")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing memory key")?;
                let content = args
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or("Missing memory content")?;
                let append = args
                    .get("mode")
                    .and_then(|v| v.as_str())
                    .is_some_and(|m| m.eq_ignore_ascii_case("append"))
                    || args
                        .get("append")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                let (canonical, bytes) =
                    crate::memory::save_memory(&self.app_dir, key, content, append)?;
                (self.on_activity)("ready", &format!("已更新记忆：{}", canonical));
                Ok(Json::obj(vec![
                    ("ok", Json::Bool(true)),
                    ("key", Json::Str(canonical)),
                    ("bytes", Json::Num(bytes as f64)),
                    ("mode", Json::Str(if append { "append" } else { "replace" }.into())),
                ]))
            }
            _ => Err(format!("Unknown tool: {}", tool)),
        }
    }
}

pub fn start_daemon_server(state: Arc<DaemonState>) -> Result<u16, String> {
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    let listener = TcpListener::bind(addr).map_err(|e| format!("bind failed: {}", e))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("local_addr failed: {}", e))?
        .port();

    let scheme = "http";
    let host = Ipv4Addr::LOCALHOST.to_string();
    let url = format!("{}://{}:{}", scheme, host, port);
    let state_payload = Json::obj(vec![
        ("url", Json::Str(url)),
        ("token", Json::Str(state.token.clone())),
        ("pid", Json::Num(std::process::id() as f64)),
        ("build", Json::Str("DeskPilot-Rust-3.0".into())),
        ("scope", Json::Str("desktop".into())),
    ]);
    let state_file = state.app_dir.join(".daemon.json");
    let tmp_file = state.app_dir.join(".daemon.tmp");
    let _ = fs::write(&tmp_file, state_payload.to_string_pretty());
    let _ = fs::rename(&tmp_file, &state_file);

    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let st = Arc::clone(&state);
            thread::spawn(move || handle_http_client(stream, st));
        }
    });

    Ok(port)
}

pub fn cleanup_daemon_state(app_dir: &Path) {
    let path = app_dir.join(".daemon.json");
    if let Ok(raw) = fs::read_to_string(&path) {
        if let Ok(parsed) = json::parse(&raw) {
            if parsed.get("pid").and_then(|v| v.as_i64()) == Some(std::process::id() as i64) {
                let _ = fs::remove_file(&path);
            }
        }
    }
}

fn send_http_json(stream: &mut TcpStream, status: u16, body: &Json) {
    let text = body.to_string_compact();
    let status_text = match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Bad Request",
    };
    let resp = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        status_text,
        text.len(),
        text
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn handle_http_client(mut stream: TcpStream, state: Arc<DaemonState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
                if buf.len() > 65536 {
                    return;
                }
            }
            Err(_) => return,
        }
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = header_str.lines();
    let first_line = lines.next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");

    let mut content_len: usize = 0;
    let mut auth_header = String::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let kl = k.trim().to_ascii_lowercase();
            if kl == "content-length" {
                content_len = v.trim().parse().unwrap_or(0);
            } else if kl == "authorization" {
                auth_header = v.trim().to_string();
            }
        }
    }

    let expected_auth = format!("Bearer {}", state.token);
    if auth_header != expected_auth {
        send_http_json(
            &mut stream,
            401,
            &Json::obj(vec![
                ("ok", Json::Bool(false)),
                ("error", Json::Str("Unauthorized".into())),
            ]),
        );
        return;
    }

    if method == "GET" && path == "/health" {
        let resp = Json::obj(vec![
            ("ok", Json::Bool(true)),
            ("pid", Json::Num(std::process::id() as f64)),
            ("build", Json::Str("DeskPilot-Rust-3.0".into())),
            ("scope", Json::Str("desktop".into())),
        ]);
        send_http_json(&mut stream, 200, &resp);
        return;
    }

    if method != "POST" || path != "/rpc" {
        send_http_json(
            &mut stream,
            404,
            &Json::obj(vec![
                ("ok", Json::Bool(false)),
                ("error", Json::Str("Not found".into())),
            ]),
        );
        return;
    }

    while buf.len() < header_end + content_len {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }

    let body_bytes = &buf[header_end..buf.len().min(header_end + content_len)];
    let body_str = String::from_utf8_lossy(body_bytes);
    let parsed = match json::parse(&body_str) {
        Ok(v) => v,
        Err(e) => {
            send_http_json(
                &mut stream,
                200,
                &Json::obj(vec![("ok", Json::Bool(false)), ("error", Json::Str(e))]),
            );
            return;
        }
    };

    let tool = parsed.get("tool").and_then(|v| v.as_str()).unwrap_or("");
    let args = parsed.get("arguments").cloned().unwrap_or(Json::obj(vec![]));
    match state.call_tool(tool, &args) {
        Ok(result) => {
            send_http_json(
                &mut stream,
                200,
                &Json::obj(vec![("ok", Json::Bool(true)), ("result", result)]),
            );
        }
        Err(err) => {
            send_http_json(
                &mut stream,
                200,
                &Json::obj(vec![
                    ("ok", Json::Bool(false)),
                    ("refused", Json::Bool(true)),
                    ("error", Json::Str(err)),
                ]),
            );
        }
    }
}
