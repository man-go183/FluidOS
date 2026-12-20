//! Diagnostics capture/export.
//!
//! Two deliberately separate artifacts (user decision 2026-12-20):
//! - **Diagnostics bundle** (`data/diagnostics/diag-<ts>.json`):
//!   versions, settings snapshot, permissions, process/heartbeat
//!   state, system/display info. NO log tails, NO user file contents.
//!   Auto-captured on hang/crash/failure so it survives even when the
//!   launcher dies; manual export writes the same shape on demand.
//! - **Log tail** (`data/diagnostics/log-tail-<ts>.txt`): the last
//!   lines of supervisor + per-experience logs, exported separately.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// `YYYYMMDD-HHMMSS` in UTC from the current system time.
pub fn timestamp_string() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_timestamp(secs)
}

/// Format epoch seconds (UTC) as `YYYYMMDD-HHMMSS`.
pub fn format_timestamp(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let secs_of_day = epoch_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// Days since 1970-01-01 -> (year, month, day). Howard Hinnant's
/// civil-from-days algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32; // [1, 12]
    (if month <= 2 { y + 1 } else { y }, month, day)
}

pub fn diagnostics_dir(data_root: &Path) -> PathBuf {
    data_root.join("diagnostics")
}

/// Write a diagnostics bundle JSON. Returns the file path.
pub fn write_diagnostics_bundle(
    data_root: &Path,
    payload: &serde_json::Value,
) -> Result<PathBuf, String> {
    let dir = diagnostics_dir(data_root);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("diag-{}.json", timestamp_string()));
    let text = serde_json::to_string_pretty(payload).map_err(|e| e.to_string())?;
    std::fs::write(&path, text).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Write a separate log-tail export. `sections` are (title, content).
pub fn write_log_tail(
    data_root: &Path,
    sections: &[(String, String)],
) -> Result<PathBuf, String> {
    let dir = diagnostics_dir(data_root);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("log-tail-{}.txt", timestamp_string()));
    let mut out = String::from("FluidOS log tail export\n");
    for (title, content) in sections {
        out.push_str(&format!("\n===== {title} =====\n{content}\n"));
    }
    std::fs::write(&path, out).map_err(|e| e.to_string())?;
    Ok(path)
}

/// Last `max_lines` lines of `text`.
pub fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_format_known_epochs() {
        assert_eq!(format_timestamp(0), "19700101-000000");
        assert_eq!(format_timestamp(86_400), "19700102-000000");
        // 1700000000 = 2023-11-14T22:13:20Z
        assert_eq!(format_timestamp(1_700_000_000), "20231114-221320");
    }

    #[test]
    fn tail_keeps_last_lines() {
        assert_eq!(tail_lines("a\nb\nc\nd", 2), "c\nd");
        assert_eq!(tail_lines("a\nb", 10), "a\nb");
        assert_eq!(tail_lines("", 5), "");
    }

    #[test]
    fn writes_bundle_and_log_tail_to_diagnostics_dir() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "fluidos-diag-test-{}-{nanos}",
            std::process::id()
        ));
        let payload = serde_json::json!({"reason": "test"});
        let path = write_diagnostics_bundle(&dir, &payload).unwrap();
        assert!(path.exists());
        assert!(path.to_string_lossy().contains("diagnostics"));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"test\""));
        let tail = write_log_tail(&dir, &[("supervisor".to_string(), "line1\nline2".to_string())])
            .unwrap();
        assert!(std::fs::read_to_string(&tail).unwrap().contains("line1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
