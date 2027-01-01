#![windows_subsystem = "windows"]
//! FluidOS binary — Build 3 modes:
//! - **Supervisor (default):** owns the launcher window, scans the
//!   Experiences folder, spawns one runtime process per running experience,
//!   supervises them over named pipes (heartbeat + logs), and hosts the
//!   built-in editor (separate thread/window).
//! - **Runtime (`--runtime <path> --pipe <name>`):** one experience per
//!   process. Connects to the supervisor pipe, runs the experience via
//!   engine-script, and pumps its windows. If the supervisor dies, the
//!   pipe breaks and the runtime exits (no orphan experiences).
//! - **Legacy direct (`<path>` / `--experience <path>`):** Build 2 style
//!   in-process run with the host invite window (dev convenience).
//!
//! Experiences draw their own windows and decide their own behaviour
//! (including what Esc means — the engine never force-closes on Esc).

mod diagnostics;
mod editor;
mod ix;
mod launcher_ui;
mod process;
mod runtime;
mod sandbox;
mod supervisor;
mod util;
mod webedit;

use editor::*;
use launcher_ui::*;
use process::*;
use runtime::*;
use supervisor::*;
use util::*;

use engine_core::settings::{
    load_startup_names, resolve_language, save_startup_names, toggle_startup_name, ui_string,
};
use engine_core::{AppSettings, CoreError, CoreResult, EngineConfig};
use engine_win::{
    Color, DrawCommand, WindowOptions, APP_MESSAGE,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::{Duration, Instant};

slint::include_modules!();

// show/hide/window/as_weak/global are ComponentHandle trait methods
// (docs.rs slint trait.ComponentHandle) — the trait must be in scope at
// every call site (tray helpers, sync fn, run_slint_launcher).
use slint::ComponentHandle;

/// `APP_MESSAGE` (WM_USER+2137) is owned by engine-win and imported above,
/// so the editor's PostMessageW and engine-win's dispatch arm can't drift.
fn main() {
    match run() {
        Err(error) => {
            eprintln!("fluidos failed: {error}");
            std::process::exit(1);
        }
        // Normal returns hard-exit: returning through lang_start
        // cleanup was observed to stall for seconds (process stuck
        // in exit limbo after window close) on the runtime path.
        Ok(()) => exit_process_zero(),
    }
}


fn run() -> CoreResult<()> {
    // Per-monitor-v2 DPI awareness before any window exists, so the
    // launcher/editor render sharply instead of being bitmap-stretched.
    #[cfg(windows)]
    unsafe {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path = PathBuf::from("engine.json");
    let mut experience_path: Option<PathBuf> = None;
    let mut runtime_path: Option<PathBuf> = None;
    let mut pipe_name: Option<String> = None;
    let mut ipc_token: Option<String> = None;
    let mut autostart_hidden = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--autostart" => {
                autostart_hidden = true;
                i += 1;
            }
            "--config" if i + 1 < args.len() => {
                config_path = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--experience" if i + 1 < args.len() => {
                experience_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--runtime" if i + 1 < args.len() => {
                runtime_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--pipe" if i + 1 < args.len() => {
                pipe_name = Some(args[i + 1].clone());
                i += 2;
            }
            "--token" if i + 1 < args.len() => {
                ipc_token = Some(args[i + 1].clone());
                i += 2;
            }
            other => {
                let candidate = PathBuf::from(other);
                let is_js = candidate
                    .extension()
                    .map(|ext| ext == "js" || ext == "mjs")
                    .unwrap_or(false);
                if candidate.is_dir() || is_js {
                    experience_path = Some(candidate);
                } else {
                    config_path = candidate;
                }
                i += 1;
            }
        }
    }

    let config = EngineConfig::load_or_default(&config_path)?;
    // App settings (next to the exe) may redirect the data root;
    // applies from this start on (the Settings field says restart).
    let settings = AppSettings::load_or_default(&AppSettings::path_next_to_exe());
    let config_root = resolve_data_root(&config);
    let data_root = settings.effective_data_root(&config_root, &exe_dir());
    if runtime_path.is_none() {
        // Direct mode shares the supervisor's storage root in-process.
        // Runtime children receive it via their spawn environment instead.
        std::env::set_var("FLUIDOS_DATA_DIR", &data_root);
    }
    if runtime_path.is_some() {
        // Runtime children log to stdout: the supervisor pipes it into
        // data/<experience>/supervisor.log. The GUI subsystem does not
        // affect piped handles, so capture keeps working with no console.
        engine_core::init_logging(&config.log_level);
    } else {
        // Supervisor / direct modes: no console window (GUI subsystem), so
        // the process's own log lines go to a file instead of stdout.
        engine_core::init_logging_to_file(
            &config.log_level,
            &data_root.join("supervisor.log"),
        );
        register_toast_aumid();
    }
    std::panic::set_hook(Box::new(|info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_default();
        tracing::error!(location = %loc, message = %info, "fluidos panic");
    }));

    if let Some(path) = runtime_path {
        let pipe = pipe_name.unwrap_or_default();
        return run_runtime(path, pipe, ipc_token.unwrap_or_default());
    }

    tracing::info!(config = %config_path.display(), "fluidos starting");
    tracing::info!(experiences_dir = %config.experiences_dir.display(), "config loaded");

    if let Some(exp) = &experience_path {
        // Legacy direct mode (Build 2 style, in-process).
        engine_win::set_drop_script_handler(Some(Box::new(|path: PathBuf| {
            match engine_script::run_dropped(&path) {
                Ok(()) => tracing::info!(file = %path.display(), "dropped script started"),
                Err(e) => tracing::error!(file = %path.display(), error = %e, "dropped script failed"),
            }
        })));
        match engine_script::run_dropped(exp) {
            Ok(()) => tracing::info!(experience = %exp.display(), "startup experience running"),
            Err(e) => tracing::error!(experience = %exp.display(), error = %e, "startup experience failed"),
        }
        let options = WindowOptions::default();
        let commands = vec![
            DrawCommand::Clear(Color::new(24, 28, 38, 255)),
            DrawCommand::FillRoundedRectangle {
                x: 32.0,
                y: 32.0,
                width: 640.0,
                height: 120.0,
                radius: 18.0,
                color: Color::new(255, 122, 26, 255),
            },
            DrawCommand::Text {
                content: "Drag a JS file or experience folder onto this window".to_string(),
                x: 56.0,
                y: 72.0,
                width: 600.0,
                height: 36.0,
                size: 24.0,
                color: Color::WHITE,
                opts: Default::default(),
            },
            DrawCommand::Text {
                content: "Direct mode: scripts run inside this process. Close this window to exit.".to_string(),
                x: 56.0,
                y: 178.0,
                width: 700.0,
                height: 56.0,
                size: 15.0,
                color: Color::new(203, 213, 225, 255),
                opts: Default::default(),
            },
        ];
        engine_win::run_app(&options, commands)?;
        return Ok(());
    }

    run_supervisor(&config, &data_root, autostart_hidden)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fluidos-host-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn copy_dir_all_skips_top_level_data() {
        let root = temp_dir("copy");
        let src = root.join("exp");
        std::fs::create_dir_all(src.join("data")).unwrap();
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("main.js"), "// main").unwrap();
        std::fs::write(src.join("data").join("storage.json"), "{}").unwrap();
        std::fs::write(src.join("sub").join("asset.txt"), "asset").unwrap();
        let dst = root.join("installed");
        copy_dir_all(&src, &dst).unwrap();
        assert!(dst.join("main.js").exists());
        assert!(dst.join("sub").join("asset.txt").exists());
        assert!(!dst.join("data").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn experience_name_defaults_and_manifest_override() {
        let root = temp_dir("names");
        let folder = root.join("plain-folder");
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(experience_name(&folder), "plain-folder");
        std::fs::write(
            folder.join("experience.json"),
            r#"{"name":"Fancy Name"}"#,
        )
        .unwrap();
        assert_eq!(experience_name(&folder), "Fancy Name");
        let file = root.join("loose-script.js");
        std::fs::write(&file, "// hi").unwrap();
        assert_eq!(experience_name(&file), "loose-script");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sanitize_name_maps_unsafe_chars() {
        assert_eq!(sanitize_name("my exp!"), "my-exp-");
        assert_eq!(sanitize_name(""), "experience");
    }

    #[test]
    fn effective_sandboxed_toggle_precedence() {
        let owned = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // Absent both entries: Settings default applies.
        assert!(effective_sandboxed(&owned(&[]), true));
        assert!(!effective_sandboxed(&owned(&[]), false));
        // Explicit entries win over the default, either way.
        assert!(!effective_sandboxed(&owned(&["sandbox-off"]), true));
        assert!(effective_sandboxed(&owned(&["sandbox"]), false));
        // Unrelated entries do not affect the decision.
        assert!(effective_sandboxed(&owned(&["files", "write"]), true));
    }
}
