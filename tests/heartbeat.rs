use immich_analyze::heartbeat::{HEARTBEAT_AFTER, record_write, run};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// One test only: the last-write time is shared by the whole process.
#[tokio::test(start_paused = true)]
async fn the_heartbeat_fires_only_after_an_hour_of_silence() {
    let beats = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&beats);
    let task = tokio::spawn(run(HEARTBEAT_AFTER, move || {
        counter.fetch_add(1, Ordering::Relaxed);
        String::new()
    }));
    let minute = Duration::from_mins(1);

    let almost = HEARTBEAT_AFTER.saturating_sub(minute);

    tokio::time::sleep(almost).await;
    record_write();
    tokio::time::sleep(almost).await;
    assert_eq!(
        beats.load(Ordering::Relaxed),
        0,
        "another line restarts the hour"
    );

    tokio::time::sleep(minute * 2).await;
    assert_eq!(beats.load(Ordering::Relaxed), 1);

    tokio::time::sleep(HEARTBEAT_AFTER).await;
    assert_eq!(beats.load(Ordering::Relaxed), 2, "repeats while silent");
    task.abort();
}
