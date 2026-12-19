use engine_core::{CoreError, CoreResult, EngineConfig};
use engine_win::{Color, DrawCommand, WindowOptions};
use std::path::PathBuf;

fn main() {
    if let Err(error) = run() {
        eprintln!("fluidos failed: {error}");
        std::process::exit(1);
    }
}

fn run() -> CoreResult<()> {
    // Args: [--config <path>] [--experience <path>] — plus legacy positional
    // config path, or a positional .js/folder path to run on startup.
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut config_path = PathBuf::from("engine.json");
    let mut experience_path: Option<PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" if i + 1 < args.len() => {
                config_path = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            "--experience" if i + 1 < args.len() => {
                experience_path = Some(PathBuf::from(&args[i + 1]));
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

    // Missing config file = defaults. A present-but-broken file is an error.
    let config = EngineConfig::load_or_default(&config_path)?;
    engine_core::init_logging(&config.log_level);

    tracing::info!(config = %config_path.display(), "fluidos starting");
    tracing::info!(experiences_dir = %config.experiences_dir.display(), "config loaded");

    std::fs::create_dir_all(&config.experiences_dir).map_err(|source| {
        CoreError::Message(format!(
            "failed to create experiences dir {}: {source}",
            config.experiences_dir.display()
        ))
    })?;

    // Build 2 JS input port: dropped .js files / experience folders run
    // through engine-script. (.txt drops still use the legacy test runner.)
    engine_win::set_drop_script_handler(Some(Box::new(|path: PathBuf| {
        match engine_script::run_dropped(&path) {
            Ok(()) => tracing::info!(file = %path.display(), "dropped script started"),
            Err(e) => tracing::error!(file = %path.display(), error = %e, "dropped script failed"),
        }
    })));

    if let Some(exp) = &experience_path {
        match engine_script::run_dropped(exp) {
            Ok(()) => tracing::info!(experience = %exp.display(), "startup experience running"),
            Err(e) => tracing::error!(experience = %exp.display(), error = %e, "startup experience failed"),
        }
    }

    tracing::info!("ready: drag a .js file or experience folder onto this window to run it (or press F2 for the legacy .txt test runner)");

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
        },
        DrawCommand::Text {
            content: "Build 2: dropped .js / experience folders run in QuickJS via the Engine.* API. Script errors appear in this console.".to_string(),
            x: 56.0,
            y: 178.0,
            width: 700.0,
            height: 56.0,
            size: 15.0,
            color: Color::new(203, 213, 225, 255),
        },
        DrawCommand::Text {
            content: "Edit the script any time and drop it again - no rebuild needed. Close this window to exit.".to_string(),
            x: 56.0,
            y: 244.0,
            width: 700.0,
            height: 56.0,
            size: 15.0,
            color: Color::new(148, 163, 184, 255),
        },
        DrawCommand::Text {
            content: "Backup if drag-and-drop fails: press F2 while this window is focused and pick the test file.".to_string(),
            x: 56.0,
            y: 308.0,
            width: 700.0,
            height: 56.0,
            size: 15.0,
            color: Color::new(148, 163, 184, 255),
        },
    ];
    engine_win::run_app(&options, commands)?;

    tracing::info!("fluidos shutting down cleanly");
    Ok(())
}
