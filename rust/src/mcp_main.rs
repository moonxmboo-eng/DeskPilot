//! Standard Model Context Protocol (MCP) JSON-RPC 2.0 stdio server for DeskPilot (pure Rust).
//!
//! Compatible with any MCP client: Claude Code, Claude Desktop, Codex CLI, Cursor,
//! Windsurf, Cline, Gemini CLI, Cherry Studio, etc.
//!
//! Dual-mode execution:
//! - If DeskPilot.exe GUI daemon (`.daemon.json`) is running, proxies RPC calls to it
//!   so the floating HUD reflects live status and shares F9 pause state.
//! - Otherwise runs 100% standalone in-process with native Win32 GDI+ JPEG capture,
//!   IME-proof SendInput + clipboard paste, and global F9 / Double-Esc emergency pause.

mod capture;
mod input;
mod json;
mod win32;

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::capture::{capture_screen_png, desktop_context};
use crate::input::{execute_action, is_paused, set_paused};
use crate::json::{base64_encode, Json};

static STANDALONE_HOOK_STARTED: AtomicBool = AtomicBool::new(false);

fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn ensure_standalone_hook() {
    if !STANDALONE_HOOK_STARTED.swap(true, Ordering::SeqCst) {
        unsafe {
            let _ = win32::SetProcessDpiAwarenessContext(-4);
        }
        input::start_emergency_hook(Arc::new(|| {}));
    }
}

/// Try forwarding a tool call to a running DeskPilot.exe daemon via `.daemon.json`.
/// Returns `None` if no daemon is running or unreachable (caller falls back to standalone).
fn try_daemon_rpc(dir: &Path, tool: &str, args: &Json) -> Option<Result<Json, String>> {
    let raw = fs::read_to_string(dir.join(".daemon.json")).ok()?;
    let cfg = json::parse(&raw).ok()?;
    let port = cfg.get("port").and_then(|v| v.as_i64())? as u16;
    let token = cfg.get("token").and_then(|v| v.as_str())?.to_string();
    if port == 0 {
        return None;
    }

    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let payload = Json::obj(vec![
        ("tool", Json::Str(tool.into())),
        ("args", args.clone()),
    ])
    .to_string_compact();
    let req = format!(
        "POST /rpc HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        port,
        token,
        payload.len(),
        payload
    );
    stream.write_all(req.as_bytes()).ok()?;
    let _ = stream.flush();

    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).ok()?;
    let text = String::from_utf8_lossy(&resp);
    let (_, body) = text.split_once("\r\n\r\n")?;
    let parsed = json::parse(body.trim()).ok()?;
    if parsed.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        Some(Ok(parsed.get("result").cloned().unwrap_or(Json::Null)))
    } else {
        let err = parsed
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("DeskPilot daemon error")
            .to_string();
        Some(Err(err))
    }
}

fn call_backend(dir: &Path, tool: &str, args: &Json) -> Result<(Json, bool), String> {
    if let Some(res) = try_daemon_rpc(dir, tool, args) {
        return res.map(|v| (v, true));
    }
    ensure_standalone_hook();
    call_standalone(tool, args).map(|v| (v, false))
}

fn call_standalone(tool: &str, args: &Json) -> Result<Json, String> {
    match tool {
        "desktop_status" => Ok(Json::obj(vec![
            ("mode", Json::Str("standalone-mcp".into())),
            ("armed", Json::Bool(!is_paused())),
            (
                "reason",
                Json::Str(if is_paused() { "Paused (F9/Double-Esc)" } else { "Armed" }.into()),
            ),
            ("build", Json::Str("DeskPilot-Rust-MCP-3.0".into())),
            ("os_context", desktop_context()),
        ])),
        "desktop_stop" => {
            set_paused(true);
            Ok(Json::obj(vec![
                ("armed", Json::Bool(false)),
                ("reason", Json::Str("Paused".into())),
            ]))
        }
        "desktop_request_control" => {
            set_paused(false);
            Ok(Json::obj(vec![
                ("armed", Json::Bool(true)),
                ("reason", Json::Str("Armed".into())),
            ]))
        }
        "desktop_observe" => {
            let frame = capture_screen_png()?;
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
            Ok(Json::obj(vec![
                ("meta", meta),
                ("png_b64", Json::Str(base64_encode(&frame.png))),
            ]))
        }
        "desktop_act_batch" => {
            let actions = args
                .get("actions")
                .and_then(|v| v.as_arr())
                .ok_or("actions must be a non-empty array")?;
            if actions.is_empty() {
                return Err("actions must be a non-empty array".into());
            }
            let mut results = Vec::with_capacity(actions.len());
            for (idx, act) in actions.iter().enumerate() {
                results.push(execute_action(act)?);
                if idx + 1 < actions.len() {
                    thread::sleep(Duration::from_millis(20));
                }
            }
            let want_image = args
                .get("include_image")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let os_ctx = desktop_context();
            let mut out = Json::obj(vec![
                ("ok", Json::Bool(true)),
                ("steps", Json::Num(results.len() as f64)),
                ("results", Json::Arr(results)),
            ]);
            if want_image {
                let frame = capture_screen_png()?;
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
                out.insert(
                    "after",
                    Json::obj(vec![
                        ("coordinates", Json::Str("normalized 0..1000".into())),
                        ("os_context", os_ctx),
                    ]),
                );
            }
            Ok(out)
        }
        _ => Err(format!("Unknown backend tool: {}", tool)),
    }
}

fn tool_definitions() -> Json {
    let coord_x = Json::obj(vec![
        ("type", Json::Str("number".into())),
        ("minimum", Json::Num(0.0)),
        ("maximum", Json::Num(1000.0)),
        ("description", Json::Str("Normalized X coordinate (0=left, 1000=right)".into())),
    ]);
    let coord_y = Json::obj(vec![
        ("type", Json::Str("number".into())),
        ("minimum", Json::Num(0.0)),
        ("maximum", Json::Num(1000.0)),
        ("description", Json::Str("Normalized Y coordinate (0=top, 1000=bottom)".into())),
    ]);
    let inc_img = Json::obj(vec![
        ("type", Json::Str("boolean".into())),
        (
            "description",
            Json::Str("Return a post-action JPEG screenshot (default true). Set false for fast chained bursts.".into()),
        ),
    ]);

    Json::Arr(vec![
        Json::obj(vec![
            ("name", Json::Str("desktop_screen".into())),
            (
                "description",
                Json::Str(
                    "Capture the current Windows desktop as a compact JPEG (1280x800 max) with live OS context (foreground window title, cursor position in 0..1000, hover window)."
                        .into(),
                ),
            ),
            (
                "inputSchema",
                Json::obj(vec![
                    ("type", Json::Str("object".into())),
                    ("properties", Json::obj(vec![])),
                ]),
            ),
        ]),
        Json::obj(vec![
            ("name", Json::Str("desktop_run".into())),
            (
                "description",
                Json::Str(
                    "Execute a batch of Windows desktop actions in one fast call (click, double_click, right_click, move, drag, scroll, key, type, wait). Coordinates are normalized 0..1000. Captures at most ONE screenshot at the end."
                        .into(),
                ),
            ),
            (
                "inputSchema",
                Json::obj(vec![
                    ("type", Json::Str("object".into())),
                    (
                        "properties",
                        Json::obj(vec![
                            (
                                "actions",
                                Json::obj(vec![
                                    ("type", Json::Str("array".into())),
                                    (
                                        "description",
                                        Json::Str(
                                            "Ordered list of action objects, e.g. [{\"kind\":\"click\",\"x\":500,\"y\":500}, {\"kind\":\"type\",\"text\":\"hello\"}, {\"kind\":\"key\",\"keys\":\"enter\"}, {\"kind\":\"drag\",\"x\":100,\"y\":100,\"x2\":400,\"y2\":400}, {\"kind\":\"scroll\",\"x\":500,\"y\":500,\"delta\":-360}, {\"kind\":\"wait\",\"seconds\":0.5}]"
                                                .into(),
                                        ),
                                    ),
                                    ("items", Json::obj(vec![("type", Json::Str("object".into()))])),
                                ]),
                            ),
                            ("include_image", inc_img.clone()),
                        ]),
                    ),
                    ("required", Json::Arr(vec![Json::Str("actions".into())])),
                ]),
            ),
        ]),
        Json::obj(vec![
            ("name", Json::Str("desktop_click".into())),
            (
                "description",
                Json::Str("Click, double-click, or right-click at normalized (x, y) coordinates (0..1000).".into()),
            ),
            (
                "inputSchema",
                Json::obj(vec![
                    ("type", Json::Str("object".into())),
                    (
                        "properties",
                        Json::obj(vec![
                            ("x", coord_x),
                            ("y", coord_y),
                            (
                                "button",
                                Json::obj(vec![
                                    ("type", Json::Str("string".into())),
                                    ("enum", Json::Arr(vec![Json::Str("left".into()), Json::Str("right".into())])),
                                    ("description", Json::Str("Mouse button (default left)".into())),
                                ]),
                            ),
                            (
                                "double",
                                Json::obj(vec![
                                    ("type", Json::Str("boolean".into())),
                                    ("description", Json::Str("Double-click when true (default false)".into())),
                                ]),
                            ),
                            ("include_image", inc_img.clone()),
                        ]),
                    ),
                    (
                        "required",
                        Json::Arr(vec![Json::Str("x".into()), Json::Str("y".into())]),
                    ),
                ]),
            ),
        ]),
        Json::obj(vec![
            ("name", Json::Str("desktop_type".into())),
            (
                "description",
                Json::Str("Type text instantly via IME-proof clipboard paste (preserves clipboard; supports Chinese/Unicode/code).".into()),
            ),
            (
                "inputSchema",
                Json::obj(vec![
                    ("type", Json::Str("object".into())),
                    (
                        "properties",
                        Json::obj(vec![
                            (
                                "text",
                                Json::obj(vec![
                                    ("type", Json::Str("string".into())),
                                    ("description", Json::Str("Text to input".into())),
                                ]),
                            ),
                            (
                                "press_enter",
                                Json::obj(vec![
                                    ("type", Json::Str("boolean".into())),
                                    ("description", Json::Str("Press Enter after typing (default false)".into())),
                                ]),
                            ),
                            ("include_image", inc_img.clone()),
                        ]),
                    ),
                    ("required", Json::Arr(vec![Json::Str("text".into())])),
                ]),
            ),
        ]),
        Json::obj(vec![
            ("name", Json::Str("desktop_key".into())),
            (
                "description",
                Json::Str("Press a key or key chord, e.g. 'enter', 'esc', 'ctrl+s', 'alt+f4', 'win+r', 'shift', 'alt+shift'.".into()),
            ),
            (
                "inputSchema",
                Json::obj(vec![
                    ("type", Json::Str("object".into())),
                    (
                        "properties",
                        Json::obj(vec![
                            (
                                "keys",
                                Json::obj(vec![
                                    ("type", Json::Str("string".into())),
                                    ("description", Json::Str("Key or chord joined with '+'".into())),
                                ]),
                            ),
                            ("include_image", inc_img),
                        ]),
                    ),
                    ("required", Json::Arr(vec![Json::Str("keys".into())])),
                ]),
            ),
        ]),
        Json::obj(vec![
            ("name", Json::Str("desktop_status".into())),
            (
                "description",
                Json::Str("Check DeskPilot armed/paused status and live foreground window context.".into()),
            ),
            (
                "inputSchema",
                Json::obj(vec![
                    ("type", Json::Str("object".into())),
                    ("properties", Json::obj(vec![])),
                ]),
            ),
        ]),
    ])
}

fn build_tool_content(res: &Json, daemon_connected: bool) -> Json {
    let mut content = Vec::new();
    if let Some(img_b64) = res.get("png_b64").and_then(|v| v.as_str()) {
        if !img_b64.is_empty() {
            content.push(Json::obj(vec![
                ("type", Json::Str("image".into())),
                ("data", Json::Str(img_b64.to_string())),
                ("mimeType", Json::Str("image/jpeg".into())),
            ]));
        }
    }
    // Strip base64 blob from the text metadata so we don't waste tokens
    let mut meta = Json::obj(vec![("daemon_connected", Json::Bool(daemon_connected))]);
    if let Some(m) = res.get("meta") {
        meta.insert("meta", m.clone());
    }
    if let Some(a) = res.get("after") {
        meta.insert("after", a.clone());
    }
    if let Some(ok) = res.get("ok") {
        meta.insert("ok", ok.clone());
    }
    if let Some(steps) = res.get("steps") {
        meta.insert("steps", steps.clone());
    }
    if let Some(armed) = res.get("armed") {
        meta.insert("armed", armed.clone());
    }
    if let Some(reason) = res.get("reason") {
        meta.insert("reason", reason.clone());
    }
    if let Some(os) = res.get("os_context") {
        meta.insert("os_context", os.clone());
    }
    content.push(Json::obj(vec![
        ("type", Json::Str("text".into())),
        ("text", Json::Str(meta.to_string_compact())),
    ]));
    Json::Arr(content)
}

fn handle_tool_call(dir: &Path, name: &str, args: &Json) -> Json {
    let outcome: Result<(Json, bool), String> = match name {
        "desktop_screen" => call_backend(dir, "desktop_observe", &Json::obj(vec![])),
        "desktop_status" => call_backend(dir, "desktop_status", &Json::obj(vec![])),
        "desktop_run" => {
            let mut batch_args = args.clone();
            if batch_args.get("include_image").is_none() {
                batch_args.insert("include_image", Json::Bool(true));
            }
            call_backend(dir, "desktop_act_batch", &batch_args)
        }
        "desktop_click" => {
            let x = args.get("x").and_then(|v| v.as_f64()).unwrap_or(500.0);
            let y = args.get("y").and_then(|v| v.as_f64()).unwrap_or(500.0);
            let btn = args.get("button").and_then(|v| v.as_str()).unwrap_or("left");
            let dbl = args.get("double").and_then(|v| v.as_bool()).unwrap_or(false);
            let kind = if btn.eq_ignore_ascii_case("right") {
                "right_click"
            } else if dbl {
                "double_click"
            } else {
                "click"
            };
            let inc = args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(true);
            let batch = Json::obj(vec![
                (
                    "actions",
                    Json::Arr(vec![Json::obj(vec![
                        ("kind", Json::Str(kind.into())),
                        ("x", Json::Num(x)),
                        ("y", Json::Num(y)),
                    ])]),
                ),
                ("include_image", Json::Bool(inc)),
            ]);
            call_backend(dir, "desktop_act_batch", &batch)
        }
        "desktop_type" => {
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let enter = args.get("press_enter").and_then(|v| v.as_bool()).unwrap_or(false);
            let inc = args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(true);
            let mut acts = vec![Json::obj(vec![
                ("kind", Json::Str("type".into())),
                ("text", Json::Str(text)),
            ])];
            if enter {
                acts.push(Json::obj(vec![
                    ("kind", Json::Str("key".into())),
                    ("keys", Json::Str("enter".into())),
                ]));
            }
            let batch = Json::obj(vec![
                ("actions", Json::Arr(acts)),
                ("include_image", Json::Bool(inc)),
            ]);
            call_backend(dir, "desktop_act_batch", &batch)
        }
        "desktop_key" => {
            let keys = args.get("keys").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let inc = args.get("include_image").and_then(|v| v.as_bool()).unwrap_or(true);
            let batch = Json::obj(vec![
                (
                    "actions",
                    Json::Arr(vec![Json::obj(vec![
                        ("kind", Json::Str("key".into())),
                        ("keys", Json::Str(keys)),
                    ])]),
                ),
                ("include_image", Json::Bool(inc)),
            ]);
            call_backend(dir, "desktop_act_batch", &batch)
        }
        _ => Err(format!("Unknown MCP tool: {}", name)),
    };

    match outcome {
        Ok((res, daemon_connected)) => Json::obj(vec![
            ("content", build_tool_content(&res, daemon_connected)),
            ("isError", Json::Bool(false)),
        ]),
        Err(err) => Json::obj(vec![
            (
                "content",
                Json::Arr(vec![Json::obj(vec![
                    ("type", Json::Str("text".into())),
                    ("text", Json::Str(err)),
                ])]),
            ),
            ("isError", Json::Bool(true)),
        ]),
    }
}

fn write_rpc(stdout: &mut io::StdoutLock, msg: &Json) {
    let line = format!("{}\n", msg.to_string_compact());
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.flush();
}

fn main() {
    let dir = app_dir();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let reader = BufReader::new(stdin.lock());

    for line in reader.lines().flatten() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req = match json::parse(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = Json::obj(vec![
                    ("jsonrpc", Json::Str("2.0".into())),
                    ("id", Json::Null),
                    (
                        "error",
                        Json::obj(vec![
                            ("code", Json::Num(-32700.0)),
                            ("message", Json::Str(format!("Parse error: {}", e))),
                        ]),
                    ),
                ]);
                write_rpc(&mut out, &err_resp);
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| Json::obj(vec![]));

        // Notifications have no `id` and must not receive a response
        let Some(req_id) = id else {
            continue;
        };

        let result_or_err: Result<Json, (i32, String)> = match method {
            "initialize" => {
                let proto = params
                    .get("protocolVersion")
                    .and_then(|v| v.as_str())
                    .unwrap_or("2025-03-26")
                    .to_string();
                Ok(Json::obj(vec![
                    ("protocolVersion", Json::Str(proto)),
                    ("capabilities", Json::obj(vec![("tools", Json::obj(vec![]))])),
                    (
                        "serverInfo",
                        Json::obj(vec![
                            ("name", Json::Str("deskpilot".into())),
                            ("version", Json::Str("3.0.0".into())),
                        ]),
                    ),
                    (
                        "instructions",
                        Json::Str(
                            "DeskPilot native Rust Windows desktop controller (zero overlay, 0..1000 normalized coordinates, compact JPEG screenshots, IME-proof clipboard typing, F9/Double-Esc emergency pause). Batch multiple actions in desktop_run to minimize round-trips."
                                .into(),
                        ),
                    ),
                ]))
            }
            "ping" => Ok(Json::obj(vec![])),
            "tools/list" => Ok(Json::obj(vec![("tools", tool_definitions())])),
            "tools/call" => {
                let tname = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let targs = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| Json::obj(vec![]));
                Ok(handle_tool_call(&dir, tname, &targs))
            }
            "resources/list" => Ok(Json::obj(vec![("resources", Json::Arr(vec![]))])),
            "prompts/list" => Ok(Json::obj(vec![("prompts", Json::Arr(vec![]))])),
            _ => Err((-32601, format!("Method not found: {}", method))),
        };

        let resp = match result_or_err {
            Ok(res) => Json::obj(vec![
                ("jsonrpc", Json::Str("2.0".into())),
                ("id", req_id),
                ("result", res),
            ]),
            Err((code, msg)) => Json::obj(vec![
                ("jsonrpc", Json::Str("2.0".into())),
                ("id", req_id),
                (
                    "error",
                    Json::obj(vec![
                        ("code", Json::Num(code as f64)),
                        ("message", Json::Str(msg)),
                    ]),
                ),
            ]),
        };
        write_rpc(&mut out, &resp);
    }
}
