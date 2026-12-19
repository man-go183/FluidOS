//! JavaScript scripting layer.
//!
//! Phase 4 drop: the JS runtime (QuickJS via rquickjs, behind this crate's
//! API) will live here. The crate is in the workspace from the start so the
//! host/win boundaries are fixed before any JS code is written.

pub const SCRIPT_API_VERSION: &str = "0.1.0-draft";
