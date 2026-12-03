//! What the desktop host learned about this computer (its OS build and graphics adapters), for
//! the node status dialog's "Copy diagnostics" report, so a tester with a drawing problem can
//! send it with one click (freenet/river#1105). The host sets it once, from a background
//! thread, a moment after start; until then, in tests and on platforms with no host, it is
//! empty and the report says so.

use std::sync::OnceLock;

static LINES: OnceLock<Vec<String>> = OnceLock::new();

/// Record what the host found. Only the first call counts.
pub fn set(lines: Vec<String>) {
    let _ = LINES.set(lines);
}

/// The lines recorded, or none yet.
pub fn lines() -> &'static [String] {
    LINES.get().map_or(&[], Vec::as_slice)
}
