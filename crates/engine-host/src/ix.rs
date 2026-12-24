//! Inter-experience messaging (supervisor-brokered): pending-request
//! state, payload/mailbox rules and envelope builders. Routing itself
//! (who is running, permission toggles) stays in main.rs handle_ix,
//! which owns the process registry.
//!
//! Wire format: runtime to supervisor is one JSON object per pipe
//! line (IX prefix on the up-pipe); supervisor to runtime goes out
//! the down-pipe with the same prefix. Sender identity is stamped by
//! the supervisor (instance + folder from the registry), never
//! trusted from the payload. Direct sends to stopped experiences are
//! mailboxed (data/<folder>/inbox.json, cap IX_MAILBOX_CAP) and
//! drained on HELLO; broadcasts are ephemeral (live only).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Max JSON payload (the data field) for one envelope: 64 KiB.
pub const IX_MAX_PAYLOAD_BYTES: usize = 65_536;
/// Max queued messages per stopped experience mailbox.
pub const IX_MAILBOX_CAP: usize = 100;
/// Supervisor backstop for request deadlines (sender JS timer is 10s).
pub const IX_REQUEST_TIMEOUT_SECS: u64 = 15;

/// One in-flight inter-experience request, keyed by supervisor id.
pub struct IxPending {
    /// Requesting instance name (Running.name).
    pub sender: String,
    /// Sender-side correlation id (JS pending map key).
    pub sender_corr: u64,
    /// Instances the request was delivered to; first response wins,
    /// entry dies when empty (all responders gone) or on deadline.
    pub responders: HashSet<String>,
    pub deadline: Instant,
}

pub fn ix_deadline() -> Instant {
    Instant::now() + Duration::from_secs(IX_REQUEST_TIMEOUT_SECS)
}

pub fn ix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// True when the JSON-encoded data exceeds the payload cap.
pub fn payload_too_large(data: &serde_json::Value) -> bool {
    serde_json::to_string(data).map(|s| s.len()).unwrap_or(0) > IX_MAX_PAYLOAD_BYTES
}

pub fn deliver_envelope(from: serde_json::Value, at: serde_json::Value, data: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"t": "deliver", "from": from, "at": at, "data": data})
}

pub fn mailbox_path(data_root: &Path, folder: &str) -> PathBuf {
    data_root.join(crate::sanitize_name(folder)).join("inbox.json")
}

pub fn mailbox_load(path: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn mailbox_clear(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Append one envelope to a stopped experience mailbox.
/// Drops (with a warning) when full or unwritable.
pub fn mailbox_append(path: &Path, folder: &str, envelope: serde_json::Value) -> bool {
    let mut items = mailbox_load(path);
    if items.len() >= IX_MAILBOX_CAP {
        tracing::warn!(experience = %folder, "inter-experience mailbox full (100); message dropped");
        return false;
    }
    items.push(envelope);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match std::fs::write(path, serde_json::to_string(&items).unwrap_or_default()) {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(experience = %folder, error = %e, "inter-experience mailbox write failed; message dropped");
            false
        }
    }
}
