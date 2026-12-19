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
    let config_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("engine.json"));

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

    tracing::info!("waiting for a test file: drag a test .txt onto this window to run it (results go to copyable test-log.txt next to the exe)");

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
            content: "Drag a test file onto this window".to_string(),
            x: 56.0,
            y: 72.0,
            width: 600.0,
            height: 36.0,
            size: 24.0,
            color: Color::WHITE,
        },
        DrawCommand::Text {
            content: "It runs line by line; results are written to test-log.txt next to the exe (selectable/copyable), and echoed to the console.".to_string(),
            x: 56.0,
            y: 178.0,
            width: 700.0,
            height: 56.0,
            size: 15.0,
            color: Color::new(203, 213, 225, 255),
        },
        DrawCommand::Text {
            content: "Edit the test file any time and drop it again - no rebuild needed. Close this window to exit.".to_string(),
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
