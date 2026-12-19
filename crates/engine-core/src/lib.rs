pub mod config;
pub mod error;

pub use config::EngineConfig;
pub use error::CoreError;

pub type CoreResult<T> = Result<T, CoreError>;

pub fn init_logging(level: &str) {
    let filter = tracing_subscriber::EnvFilter::try_new(level)
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}
