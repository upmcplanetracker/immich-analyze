//! Log heartbeat: writes a line when nothing else has been logged for a while, so a quiet
//! container does not look stuck.

use log::info;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;
use tokio::time::Instant;

/// Default for how long the log stays silent before a heartbeat line is written.
pub const HEARTBEAT_AFTER: Duration = Duration::from_hours(1);

/// When the logger last wrote a line.
static LAST_WRITE: Mutex<Option<Instant>> = Mutex::new(None);

/// Records that a line was just logged. Called by the logger for every line it writes.
pub fn record_write() {
    *LAST_WRITE.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
}

/// Logs `line()` each time `after` (not zero) passes without a log write. Never returns.
pub async fn run(after: Duration, line: impl Fn() -> String + Send) {
    let started = Instant::now();
    loop {
        let last = LAST_WRITE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .map_or(started, |last| last.max(started));
        let due = last.checked_add(after).unwrap_or(last);
        if Instant::now() < due {
            tokio::time::sleep_until(due).await;
            continue;
        }
        let text = line();
        info!("{text}");
        // Also when `RUST_LOG` filters the line out, so the loop sleeps again.
        record_write();
    }
}
