pub mod config;
pub mod error;
pub mod settings;

pub use config::EngineConfig;
pub use error::CoreError;
pub use settings::AppSettings;

pub type CoreResult<T> = Result<T, CoreError>;

pub fn init_logging(level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_new(level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    // No ANSI escapes: in this architecture stdout is a pipe the
    // supervisor drains into a log file (never a terminal), so color
    // codes only garble the file and the editor console pane.
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .init();
}

/// Like `init_logging`, but appends to a file instead of stdout. Used by the
/// supervisor (GUI subsystem, no console): its own diary lines go to
/// `data/supervisor.log`. Runtime children keep the stdout variant because
/// the supervisor captures their stdout through a pipe. The file is opened
/// per event (append) — supervisor log volume is low, and this avoids any
/// shared-handle plumbing.
pub fn init_logging_to_file(level: &str, path: &std::path::Path) {
    let filter = tracing_subscriber::EnvFilter::try_new(level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let path = path.to_path_buf();
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(move || -> Box<dyn std::io::Write> {
            // Rotate at 1 MiB: supervisor.log -> supervisor.log.1 (previous
            // .1 is replaced). Checked per event; volume here is low.
            if let Ok(meta) = std::fs::metadata(&path) {
                if meta.len() > 1_000_000 {
                    let rotated = path.with_extension("log.1");
                    let _ = std::fs::rename(&path, rotated);
                }
            }
            match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => Box::new(file),
                Err(_) => Box::new(std::io::sink()),
            }
        })
        .init();
}
