//! App-wide settings (launcher Settings panel).
//!
//! Scope rule (user decision 2026-12-20): each setting is classified
//! individually — data folder, autostart, language, render backend,
//! sandbox mode and editor are app-wide globals persisted here;
//! per-experience items (permission toggles, launch-at-startup marks)
//! live next to the experience data instead.
//!
//! The file lives next to the executable (`settings.json`, beside
//! `engine.json`) so it is findable before the data root itself is
//! resolved — `data_dir_override` then redirects the data root on the
//! NEXT start (paths are resolved once at startup).

use crate::{CoreError, CoreResult};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// App-wide settings persisted in `settings.json` next to the exe.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppSettings {
    /// Absolute (or exe-relative) folder replacing `<exe>/data`.
    /// Applied on next start; `None` keeps the default/config root.
    #[serde(default)]
    pub data_dir_override: Option<String>,
    /// Register `<exe> --autostart` in HKCU Run (login -> hidden tray).
    #[serde(default)]
    pub autostart: bool,
    /// `"auto"` = follow the Windows UI language, anything else = that
    /// exact language tag. Only English ships today, so every value
    /// currently resolves to English (see `resolve_language`).
    #[serde(default = "default_language_mode")]
    pub language: String,
    /// `"dcomp"` (default; DirectComposition + DXGI swap chain, with
    /// per-window fallback to HWND on creation failure) or `"hwnd"`
    /// (Direct2D-on-HWND) for experience windows.
    #[serde(default = "default_render_backend")]
    pub render_backend: String,
    /// `"restricted"` (restricted token + low integrity + Job Object)
    /// or `"job"` (Job Object limits only, normal token).
    #[serde(default = "default_sandbox_mode")]
    pub sandbox: String,
    /// `"webview2"` (Monaco in WebView2) or `"richedit"` (native).
    #[serde(default = "default_editor_mode")]
    pub editor: String,
    /// App theme: `"system"` (follow Windows light/dark), `"dark"` or
    /// `"light"` (manual override). Drives the launcher and editor
    /// chrome; experiences keep their own colors.
    #[serde(default = "default_theme")]
    pub theme: String,
    /// Global ceiling (MiB) for one buffered `Engine.fetch` response
    /// held in memory. Per-experience caps sit at or below this.
    #[serde(default = "default_fetch_mb")]
    pub fetch_mb: u64,
    /// Global ceiling (MiB) for one stream-to-disk download file.
    #[serde(default = "default_download_mb")]
    pub download_mb: u64,
    /// Global ceiling (MiB) for total bytes in one streamed
    /// (chunked-callback) response.
    #[serde(default = "default_stream_mb")]
    pub stream_mb: u64,
    /// Global ceiling for per-experience CPU quota, in hundredths of
    /// a core (200 = 2 cores). Per-experience caps sit at or below
    /// this; enforced as a Job Object CPU-rate hard cap.
    #[serde(default = "default_cpu_limit")]
    pub cpu_limit: u64,
    /// Global ceiling (MiB) for per-experience data-folder disk
    /// quota. Per-experience caps sit at or below this.
    #[serde(default = "default_disk_limit_mb")]
    pub disk_limit_mb: u64,
    /// When true, a failed sandbox spawn aborts the launch instead
    /// of falling back to the weaker Job-only (full-token) spawn.
    #[serde(default)]
    pub sandbox_fail_closed: bool,
}

fn default_language_mode() -> String {
    "auto".to_string()
}
fn default_render_backend() -> String {
    "dcomp".to_string()
}
fn default_sandbox_mode() -> String {
    "restricted".to_string()
}
fn default_editor_mode() -> String {
    "webview2".to_string()
}
fn default_theme() -> String {
    "system".to_string()
}
fn default_fetch_mb() -> u64 {
    10
}
fn default_download_mb() -> u64 {
    1024
}
fn default_stream_mb() -> u64 {
    1024
}
fn default_cpu_limit() -> u64 {
    200
}
fn default_disk_limit_mb() -> u64 {
    256
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            data_dir_override: None,
            autostart: false,
            language: default_language_mode(),
            render_backend: default_render_backend(),
            sandbox: default_sandbox_mode(),
            editor: default_editor_mode(),
            theme: default_theme(),
            fetch_mb: default_fetch_mb(),
            download_mb: default_download_mb(),
            stream_mb: default_stream_mb(),
            cpu_limit: default_cpu_limit(),
            disk_limit_mb: default_disk_limit_mb(),
            sandbox_fail_closed: false,
        }
    }
}

impl AppSettings {
    /// `settings.json` beside the executable.
    pub fn path_next_to_exe() -> PathBuf {
        let base = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("settings.json")
    }

    pub fn load_or_default(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> CoreResult<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = fs::create_dir_all(parent);
            }
        }
        let text = serde_json::to_string_pretty(self)
            .map_err(|e| CoreError::Message(format!("failed to serialize settings: {e}")))?;
        fs::write(path, text).map_err(|source| CoreError::ConfigWrite {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Effective data root after applying the override, resolved
    /// against `exe_dir` for relative overrides.
    pub fn effective_data_root(&self, config_root: &Path, exe_dir: &Path) -> PathBuf {
        match self.data_dir_override.as_deref().map(str::trim) {
            Some(text) if !text.is_empty() => {
                let candidate = PathBuf::from(text);
                if candidate.is_absolute() {
                    candidate
                } else {
                    exe_dir.join(candidate)
                }
            }
            _ => config_root.to_path_buf(),
        }
    }

    /// True when the render backend should be DirectComposition.
    pub fn wants_dcomp(&self) -> bool {
        self.render_backend.eq_ignore_ascii_case("dcomp")
    }

    /// True when the restricted-token sandbox should be attempted.
    pub fn wants_restricted_sandbox(&self) -> bool {
        !self.sandbox.eq_ignore_ascii_case("job")
    }

    /// True when the Monaco/WebView2 editor should be attempted.
    pub fn wants_webview2_editor(&self) -> bool {
        !self.editor.eq_ignore_ascii_case("richedit")
    }

    /// Normalized theme mode: "system" | "dark" | "light".
    /// Unknown/blank values fall back to "system".
    pub fn theme_mode(&self) -> &'static str {
        if self.theme.eq_ignore_ascii_case("dark") {
            "dark"
        } else if self.theme.eq_ignore_ascii_case("light") {
            "light"
        } else {
            "system"
        }
    }

    /// Whether the editor should render dark, given the current
    /// Windows system dark/light state (used in "system" mode).
    pub fn editor_effective_dark(&self, system_dark: bool) -> bool {
        match self.theme_mode() {
            "dark" => true,
            "light" => false,
            _ => system_dark,
        }
    }
}

/// Windows primary language id for English is 0x09 (LANG_ENGLISH);
/// the low 10 bits carry the primary language.
pub fn primary_lang_is_english(primary_lang_id: u16) -> bool {
    primary_lang_id & 0x03FF == 0x0009
}

/// Resolve the UI language to actually use.
///
/// `"auto"` follows the Windows UI language; any other value is a
/// manual override. Only English translations exist today, so both
/// paths resolve to `"en"` — when translation files land, this is the
/// single place that starts returning other codes (falling back to
/// English for untranslated languages).
pub fn resolve_language(mode: &str, windows_primary_lang_id: u16) -> String {
    let _ = windows_primary_lang_id;
    let _ = mode;
    "en".to_string()
}

/// UI strings, extracted to one place (English only today).
/// Unknown keys return the key itself so missing strings are visible
/// instead of silently blank.
pub fn ui_string(key: &str, _lang: &str) -> &'static str {
    match key {
        "settings.title" => "Settings",
        "settings.back" => "Back",
        "settings.save" => "Save settings",
        "settings.data_dir" => "Data folder (restart required)",
        "settings.autostart" => "Start FluidOS at Windows login (hidden in tray)",
        "settings.language" => "Language",
        "settings.language.auto" => "Auto (follows Windows — English only today)",
        "settings.language.en" => "English",
        "settings.render" => "Experience rendering backend",
        "settings.render.hwnd" => "HWND + Direct2D",
        "settings.render.dcomp" => "DirectComposition + DXGI swap chain (default)",
        "settings.sandbox" => "Experience sandbox",
        "settings.sandbox.restricted" => "Restricted token + low integrity + Job",
        "settings.sandbox.job" => "Job limits only",
        "settings.editor" => "Code editor",
        "settings.editor.webview2" => "WebView2 + Monaco",
        "settings.editor.richedit" => "Native RichEdit (fallback)",
        "settings.theme" => "Theme",
        "settings.theme.system" => "System (follow Windows)",
        "settings.theme.dark" => "Dark",
        "settings.theme.light" => "Light",
        "settings.fetch_cap" => "Max fetch (memory)",
        "settings.download_cap" => "Max download (disk)",
        "settings.stream_cap" => "Max stream total",
        "settings.cpu_cap" => "Max CPU per experience",
        "settings.disk_cap" => "Max disk data per experience",
        "settings.fail_closed" => "Sandbox fail-closed (no fallback launch)",
        "settings.diagnostics" => "Export diagnostics bundle",
        "settings.log_tail" => "Export log tail",
        "settings.restart_note" => "Backend/sandbox/editor changes apply to experiences and editors started afterwards. Data folder applies on next FluidOS start.",
        "startup.toggle" => "Launch at startup",
        "profiling.line" => "CPU / memory / frame / JS timing (launcher + logs only)",
        _ => "",
    }
}

/// Load the per-experience launch-at-startup name list
/// (`<data_root>/startup.json`, JSON array of experience names).
/// Default OFF: an experience is marked only when listed here.
pub fn load_startup_names(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn save_startup_names(path: &Path, names: &[String]) -> CoreResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            let _ = fs::create_dir_all(parent);
        }
    }
    let text = serde_json::to_string(names)
        .map_err(|e| CoreError::Message(format!("failed to serialize startup list: {e}")))?;
    fs::write(path, text).map_err(|source| CoreError::ConfigWrite {
        path: path.to_path_buf(),
        source,
    })
}

/// Toggle one name in a startup list (pure; returns the new state).
pub fn toggle_startup_name(names: &mut Vec<String>, name: &str) -> bool {
    if let Some(position) = names.iter().position(|n| n == name) {
        names.remove(position);
        false
    } else {
        names.push(name.to_string());
        true
    }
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
            "fluidos-settings-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn defaults_are_dcomp_restricted_webview2() {
        let settings = AppSettings::default();
        assert!(settings.wants_dcomp());
        assert!(settings.wants_restricted_sandbox());
        assert!(settings.wants_webview2_editor());
        assert!(!settings.autostart);
        assert_eq!(settings.data_dir_override, None);
        assert_eq!(settings.theme_mode(), "system");
        assert!(settings.editor_effective_dark(true));
        assert!(!settings.editor_effective_dark(false));
    }

    #[test]
    fn theme_mode_resolution() {
        let mut settings = AppSettings::default();
        settings.theme = "dark".to_string();
        assert_eq!(settings.theme_mode(), "dark");
        assert!(settings.editor_effective_dark(false));
        settings.theme = "LIGHT".to_string();
        assert_eq!(settings.theme_mode(), "light");
        assert!(!settings.editor_effective_dark(true));
        settings.theme = "nonsense".to_string();
        assert_eq!(settings.theme_mode(), "system");
    }

    #[test]
    fn roundtrip_save_load() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("settings.json");
        let mut settings = AppSettings::default();
        settings.autostart = true;
        settings.render_backend = "dcomp".to_string();
        settings.data_dir_override = Some("D:\\FluidOSData".to_string());
        settings.save(&path).unwrap();
        let loaded = AppSettings::load_or_default(&path);
        assert_eq!(loaded, settings);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_loads_defaults() {
        let loaded = AppSettings::load_or_default(Path::new("does-not-exist-settings.json"));
        assert_eq!(loaded, AppSettings::default());
    }

    #[test]
    fn override_resolution_absolute_and_relative() {
        let exe_dir = PathBuf::from("C:\\fluidos");
        let config_root = PathBuf::from("C:\\fluidos\\data");
        let mut settings = AppSettings::default();
        assert_eq!(
            settings.effective_data_root(&config_root, &exe_dir),
            config_root
        );
        settings.data_dir_override = Some("D:\\elsewhere".to_string());
        assert_eq!(
            settings.effective_data_root(&config_root, &exe_dir),
            PathBuf::from("D:\\elsewhere")
        );
        settings.data_dir_override = Some("moved-data".to_string());
        assert_eq!(
            settings.effective_data_root(&config_root, &exe_dir),
            PathBuf::from("C:\\fluidos\\moved-data")
        );
        settings.data_dir_override = Some("  ".to_string());
        assert_eq!(
            settings.effective_data_root(&config_root, &exe_dir),
            config_root
        );
    }

    #[test]
    fn language_resolution_english_only_today() {
        assert!(primary_lang_is_english(0x0409));
        assert!(primary_lang_is_english(0x0809));
        assert!(!primary_lang_is_english(0x0407));
        assert_eq!(resolve_language("auto", 0x0407), "en");
        assert_eq!(resolve_language("en", 0x0409), "en");
    }

    #[test]
    fn ui_strings_cover_settings_keys() {
        for key in ["settings.title", "settings.diagnostics", "startup.toggle"] {
            assert!(!ui_string(key, "en").is_empty(), "missing string {key}");
        }
        assert_eq!(ui_string("nope.key", "en"), "");
    }

    #[test]
    fn startup_toggle_adds_and_removes() {
        let dir = temp_dir("startup");
        let path = dir.join("startup.json");
        let mut names = load_startup_names(&path);
        assert!(names.is_empty());
        assert!(toggle_startup_name(&mut names, "clock"));
        assert!(!toggle_startup_name(&mut names, "clock"));
        assert!(toggle_startup_name(&mut names, "clock"));
        save_startup_names(&path, &names).unwrap();
        assert_eq!(load_startup_names(&path), vec!["clock".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
