use crate::{CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EngineConfig {
    pub log_level: String,
    pub experiences_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            log_level: "info".to_string(),
            experiences_dir: PathBuf::from("Experiences"),
            data_dir: PathBuf::from("data"),
        }
    }
}

impl EngineConfig {
    pub fn load(path: &Path) -> CoreResult<Self> {
        let text = fs::read_to_string(path).map_err(|source| {
            if source.kind() == std::io::ErrorKind::NotFound {
                CoreError::ConfigNotFound(path.to_path_buf())
            } else {
                CoreError::ConfigRead {
                    path: path.to_path_buf(),
                    source,
                }
            }
        })?;
        let config: Self = serde_json::from_str(&text).map_err(|source| CoreError::ConfigParse {
            path: path.to_path_buf(),
            source,
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn load_or_default(path: &Path) -> CoreResult<Self> {
        if path.exists() {
            Self::load(path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn save(&self, path: &Path) -> CoreResult<()> {
        self.validate()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|source| CoreError::ConfigWrite {
                    path: path.to_path_buf(),
                    source,
                })?;
            }
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| CoreError::Message(format!("failed to serialize config: {e}")))?;
        fs::write(path, text).map_err(|source| CoreError::ConfigWrite {
            path: path.to_path_buf(),
            source,
        })
    }

    pub fn validate(&self) -> CoreResult<()> {
        if self.log_level.trim().is_empty() {
            return Err(CoreError::Invalid(
                "log_level must not be empty".to_string(),
            ));
        }
        if self.experiences_dir.as_os_str().is_empty() {
            return Err(CoreError::Invalid(
                "experiences_dir must not be empty".to_string(),
            ));
        }
        if self.data_dir.as_os_str().is_empty() {
            return Err(CoreError::Invalid(
                "data_dir must not be empty".to_string(),
            ));
        }
        Ok(())
    }
}
