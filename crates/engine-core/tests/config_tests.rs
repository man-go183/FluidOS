use engine_core::EngineConfig;
use std::path::PathBuf;

#[test]
fn default_config_is_valid() {
    assert!(EngineConfig::default().validate().is_ok());
}

#[test]
fn config_json_round_trip() {
    let config = EngineConfig::default();
    let json = serde_json::to_string(&config).unwrap();
    let parsed: EngineConfig = serde_json::from_str(&json).unwrap();
    assert_eq!(config, parsed);
}

#[test]
fn missing_config_loads_default() {
    let path = PathBuf::from(format!(
        "definitely-missing-fluidos-config-{}.json",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let loaded = EngineConfig::load_or_default(&path).unwrap();
    assert_eq!(loaded, EngineConfig::default());
}

#[test]
fn empty_log_level_is_invalid() {
    let mut config = EngineConfig::default();
    config.log_level = String::new();
    assert!(config.validate().is_err());
}
