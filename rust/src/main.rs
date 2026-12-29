#![windows_subsystem = "windows"]

mod capture;
mod codex_bridge;
mod daemon;
mod input;
mod json;
mod memory;
mod tts;
mod tts_mimo;
mod ui;
mod voice;
mod voice_fastpath;
mod win32;

use std::path::{Path, PathBuf};

use crate::codex_bridge::BridgeConfig;

fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
}

fn resolve_resource_root(app_dir: &Path, explicit: Option<PathBuf>) -> PathBuf {
    if let Some(p) = explicit {
        return p;
    }
    if app_dir.join(".venv-voice").is_dir() {
        return app_dir.to_path_buf();
    }
    if let Some(parent) = app_dir.parent() {
        if parent.join(".venv-voice").is_dir() && parent.join("models").is_dir() {
            return parent.to_path_buf();
        }
    }
    app_dir.to_path_buf()
}

fn parse_cli_args() -> (Option<PathBuf>, Option<PathBuf>, bool, Option<PathBuf>) {
    let mut resource_root: Option<PathBuf> = None;
    let mut diag_recorder: Option<PathBuf> = None;
    let mut diag_tts_probe = false;
    let mut diag_tts_out: Option<PathBuf> = None;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        if a == "--resource-root" {
            if let Some(v) = args.next() {
                resource_root = Some(PathBuf::from(v));
            }
        } else if a == "--diag-voice-recorder" {
            if let Some(v) = args.next() {
                diag_recorder = Some(PathBuf::from(v));
            }
        } else if a == "--diag-tts-probe" {
            diag_tts_probe = true;
        } else if a == "--diag-tts-out" {
            if let Some(v) = args.next() {
                diag_tts_out = Some(PathBuf::from(v));
            }
        }
    }
    (resource_root, diag_recorder, diag_tts_probe, diag_tts_out)
}

fn main() {
    let dir = app_dir();
    let (res_root_opt, diag_recorder, diag_tts_probe, diag_tts_out) = parse_cli_args();
    if diag_tts_probe {
        use std::io::Write;
        match tts::run_diag_tts_probe() {
            Ok(out) => {
                if let Some(p) = diag_tts_out {
                    let _ = std::fs::write(&p, format!("{}\n", out));
                }
                let _ = writeln!(std::io::stdout(), "{}", out);
                let _ = std::io::stdout().flush();
                std::process::exit(0);
            }
            Err(err) => {
                let payload = json::Json::obj(vec![
                    ("ok", json::Json::Bool(false)),
                    ("error", json::Json::Str(err)),
                ])
                .to_string_compact();
                if let Some(p) = diag_tts_out {
                    let _ = std::fs::write(&p, format!("{}\n", payload));
                }
                let _ = writeln!(std::io::stdout(), "{}", payload);
                let _ = std::io::stdout().flush();
                std::process::exit(1);
            }
        }
    }
    let resource_root = resolve_resource_root(&dir, res_root_opt);
    let cfg = BridgeConfig::load(&dir);
    if let Err(err) = ui::run_ui_loop(dir.clone(), resource_root, diag_recorder, cfg) {
        let _ = std::fs::write(dir.join(".crash.log"), format!("DeskPilot Rust error: {}\n", err));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_resource_root_falls_back_to_parent_for_acceptance_dir() {
        let base = std::env::temp_dir().join(format!("dp_resroot_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let acc = base.join("release-voice-acceptance");
        std::fs::create_dir_all(&acc).unwrap();
        std::fs::create_dir_all(base.join(".venv-voice")).unwrap();
        std::fs::create_dir_all(base.join("models")).unwrap();

        assert_eq!(resolve_resource_root(&acc, None), base);
        let explicit = base.join("custom");
        assert_eq!(resolve_resource_root(&acc, Some(explicit.clone())), explicit);
        assert_eq!(resolve_resource_root(&base, None), base);

        let _ = std::fs::remove_dir_all(&base);
    }
}
