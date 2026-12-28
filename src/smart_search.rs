//! Pauses analysis while Immich's own machine learning has work (`--wait-for-smart-search`).
//!
//! When the vision model and Immich's machine learning share a GPU, both running at once slows
//! them down or runs out of memory. Immich reports how much each of its queues has left; see
//! [`crate::immich_api::ApiProvider::machine_learning_work`].

use crate::{health::sleep_with_heartbeat, progress::format_duration};
use log::{debug, info, warn};
use serde_json::Value;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::{sync::Mutex, time::Instant};

/// Immich's queues whose jobs run in its machine learning service.
const QUEUES: [&str; 3] = ["smartSearch", "faceDetection", "ocr"];

/// How long "nothing to do" is taken as given, so that several assets starting together ask once.
const IDLE_VALID: Duration = Duration::from_secs(5);

/// How often a long wait is mentioned in the log.
const REPORT_INTERVAL: Duration = Duration::from_mins(5);

/// Unreadable answers in a row, in the middle of a wait, after which analysis goes on.
const MAX_UNCLEAR: u32 = 10;

/// What Immich says about its machine learning queues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// Jobs running or waiting; `0` when there is nothing to wait for.
    Left(u64),
    /// No key may read the queues.
    Refused(String),
    /// No usable answer; it may be better next time.
    Unclear(String),
}

/// Jobs left in the queues of `answer`, or `None` when it is not a list of queues.
///
/// Understands `GET /api/queues` (Immich 2.4 and later) and the older `GET /api/jobs`. Jobs waiting
/// in a paused queue don't count: they wait until someone resumes it.
#[must_use]
pub fn jobs_left(answer: &Value) -> Option<u64> {
    let queue = |name: &str| match answer {
        Value::Array(queues) => queues
            .iter()
            .find(|entry| entry.get("name").and_then(Value::as_str) == Some(name)),
        _ => answer.get(name),
    };
    // Smart Search is in every version; the other queues came later.
    queue("smartSearch")?;
    QUEUES
        .into_iter()
        .filter_map(queue)
        .map(|entry| {
            let counts = entry.get("statistics").or_else(|| entry.get("jobCounts"))?;
            let count = |state: &str| counts.get(state).and_then(Value::as_u64);
            let paused = entry
                .get("isPaused")
                .or_else(|| entry.get("queueStatus")?.get("isPaused"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let waiting = if paused { 0 } else { count("waiting")? };
            Some(count("active")?.saturating_add(waiting))
        })
        .try_fold(0_u64, |sum, jobs| Some(sum.saturating_add(jobs?)))
}

/// The wait itself, shared by everything that analyzes assets.
#[derive(Debug)]
pub struct Pause {
    poll_interval: Duration,
    /// When the queues were last found empty. Held while waiting, so one asset asks for all.
    idle_since: Mutex<Option<Instant>>,
    /// Set once no key may read the queues.
    off: AtomicBool,
}

impl Pause {
    #[must_use]
    pub fn new(poll_interval: Duration) -> Self {
        Self {
            poll_interval,
            idle_since: Mutex::new(None),
            off: AtomicBool::new(false),
        }
    }

    /// Returns once `work` reports nothing left to do.
    ///
    /// Without an answer analysis goes on: Immich being down is dealt with where its photos are
    /// downloaded. Only in the middle of a wait are a few such answers waited out, as Immich may
    /// just be restarting.
    pub async fn until_idle<Fut>(&self, work: impl Fn() -> Fut + Send)
    where
        Fut: Future<Output = Work> + Send,
    {
        let mut idle_since = self.idle_since.lock().await;
        if self.off.load(Ordering::Relaxed)
            || idle_since.is_some_and(|since| since.elapsed() < IDLE_VALID)
        {
            return;
        }
        let started = Instant::now();
        let mut reported: Option<Instant> = None;
        let mut unclear = 0_u32;
        loop {
            match work().await {
                Work::Left(0) => break,
                Work::Left(jobs) => {
                    unclear = 0;
                    if reported.is_none_or(|at| at.elapsed() >= REPORT_INTERVAL) {
                        if reported.is_none() {
                            info!(
                                "Immich's machine learning is busy ({jobs} job(s) left); analysis waits for it"
                            );
                        } else {
                            info!(
                                "Still waiting for Immich's machine learning after {} ({jobs} job(s) left)",
                                format_duration(started.elapsed())
                            );
                        }
                        reported = Some(Instant::now());
                    }
                }
                Work::Refused(reason) => {
                    self.off.store(true, Ordering::Relaxed);
                    warn!("{}", refused(&reason));
                    return;
                }
                Work::Unclear(reason) => {
                    unclear = unclear.saturating_add(1);
                    debug!("Could not read Immich's queues ({reason})");
                    if reported.is_none() || unclear >= MAX_UNCLEAR {
                        break;
                    }
                }
            }
            sleep_with_heartbeat(self.poll_interval).await;
        }
        if reported.is_some() {
            info!(
                "Immich's machine learning is done after {}; analysis goes on",
                format_duration(started.elapsed())
            );
        }
        *idle_since = Some(Instant::now());
    }

    /// Says at startup whether the wait works, and turns it off when no key may read the queues.
    pub fn report(&self, work: &Work) {
        match work {
            Work::Refused(reason) => {
                self.off.store(true, Ordering::Relaxed);
                warn!("{}", refused(reason));
            }
            Work::Left(_) | Work::Unclear(_) => {
                info!(
                    "Analysis pauses while Immich's Smart Search, face detection or OCR has work"
                );
            }
        }
    }
}

fn refused(reason: &str) -> String {
    format!(
        "Not waiting for Immich's machine learning: no key may read its queues ({reason}). It takes the key of an Immich admin with the permission queue.read"
    )
}
