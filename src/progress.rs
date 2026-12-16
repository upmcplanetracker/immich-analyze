use crate::{asset_processing::RunCounts, heartbeat::HEARTBEAT_AFTER};
use chrono::{DateTime, Local, TimeDelta};
use log::{debug, info};
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

/// How many recent completions the ETA is based on.
const RATE_WINDOW: usize = 50;

/// How often the batch pass logs its progress line at most while it only skips assets.
///
/// A restart re-checks the whole library, and logging two lines per skipped asset (about
/// 1,800 lines a second) overflows the systemd journal's rate limit, which then drops the end
/// of the pass, results and statistics included.
pub const SKIP_PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

/// Monitor bursts up to this many assets log every asset, skips included.
///
/// In larger bursts (a phone re-uploading thousands of photos that are already described),
/// skips are throttled like in the batch pass ([`Indicator::inc_quiet`]).
pub const MONITOR_LIST_EVERY_ASSET_UP_TO: u64 = 50;

/// Recent completion times, for an ETA that follows the current pace.
///
/// The ETA used to be `elapsed × remaining / done` since startup, which counts instant skips
/// (already described assets) and stalls alike, so it was far off for hours after either. The
/// window only looks at the last [`RATE_WINDOW`] completions.
#[derive(Debug, Clone, Default)]
pub struct RateWindow {
    finished: VecDeque<Instant>,
}

impl RateWindow {
    /// Records one completion at `now`.
    pub fn record(&mut self, now: Instant) {
        if self.finished.len() == RATE_WINDOW {
            self.finished.pop_front();
        }
        self.finished.push_back(now);
    }

    /// Average time per completion over the window, measured up to `now` so that a stall since
    /// the last completion makes the estimate longer instead of hiding it.
    ///
    /// `None` until two completions have been seen.
    #[must_use]
    pub fn per_item(&self, now: Instant) -> Option<Duration> {
        let first = *self.finished.front()?;
        let intervals = u32::try_from(self.finished.len().checked_sub(1)?).ok()?;
        if intervals == 0 {
            return None;
        }
        let last = *self.finished.back()?;
        let span = now.max(last).saturating_duration_since(first);
        span.checked_div(intervals)
    }

    /// Estimated time for `remaining` more completions at the current pace.
    #[must_use]
    pub fn eta(&self, remaining: u64, now: Instant) -> Option<Duration> {
        let per_item = self.per_item(now)?;
        Some(per_item.saturating_mul(u32::try_from(remaining).unwrap_or(u32::MAX)))
    }
}

/// Formats a duration for log lines: `42s`, `29m 02s`, `4h 05m`, `2d 03h`.
#[must_use]
pub fn format_duration(duration: Duration) -> String {
    let secs = duration.as_secs();
    let (days, hours, minutes, seconds) = (
        secs / 86_400,
        secs % 86_400 / 3_600,
        secs % 3_600 / 60,
        secs % 60,
    );
    if days > 0 {
        format!("{days}d {hours:02}h")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m")
    } else if minutes > 0 {
        format!("{minutes}m {seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Simple textual progress display without external dependencies
#[derive(Debug)]
pub struct Indicator {
    pub total: u64,
    pub current: u64,
    pub start_time: Instant,
    pub current_message: String,
    pub finish_message: String,
    /// Recent completions, for the ETA.
    pub rate: RateWindow,
    /// Prefix for the status line (`Monitor`), empty for the batch pass.
    pub label: String,
    /// When the status line was last logged, for [`Self::inc_quiet`].
    pub last_display: Option<Instant>,
    /// Text appended to the status line after a dash (monitor mode: the count per user, e.g.
    /// `Eric 1/3, Melissa 0/2`), empty for none.
    pub detail: String,
}

impl Indicator {
    #[must_use]
    pub fn new(total: u64, finish_message: &str) -> Self {
        Self {
            total,
            current: 0,
            start_time: Instant::now(),
            current_message: String::new(),
            finish_message: finish_message.to_owned(),
            rate: RateWindow::default(),
            label: String::new(),
            last_display: None,
            detail: String::new(),
        }
    }

    /// Prefixes the status line with `label`, e.g. `Monitor [ 40%] 2/5 (…)`.
    #[must_use]
    pub fn with_label(mut self, label: &str) -> Self {
        label.clone_into(&mut self.label);
        self
    }

    /// Raises the total by `count`, for work that arrives while counting (new monitor uploads).
    pub const fn add_total(&mut self, count: u64) {
        self.total = self.total.saturating_add(count);
    }
    pub fn set_message(&mut self, message: &str) {
        message.clone_into(&mut self.current_message);
        self.display();
    }
    pub fn inc(&mut self) {
        self.current = self.current.saturating_add(1);
        self.rate.record(Instant::now());
        self.display();
    }
    pub fn set_message_and_inc(&mut self, message: &str) {
        message.clone_into(&mut self.current_message);
        self.inc();
    }

    /// Counts one skipped asset without a line of its own: `message` is logged at debug level,
    /// and the status line only when [`SKIP_PROGRESS_INTERVAL`] has passed since the last one,
    /// or when this was the last asset (which also logs the finish message).
    ///
    /// Returns whether the status line was logged.
    pub fn inc_quiet(&mut self, message: &str, now: Instant) -> bool {
        self.current = self.current.saturating_add(1);
        self.rate.record(now);
        debug!("   {message}");
        let due = self.current >= self.total
            || self
                .last_display
                .is_none_or(|last| now.saturating_duration_since(last) >= SKIP_PROGRESS_INTERVAL);
        if due {
            self.current_message.clear();
            self.display_at(now);
        }
        due
    }

    /// The `[ 42%] 123/456 (elapsed, ETA: …)` part of the progress line.
    #[must_use]
    pub fn status_line(&self, now: Instant) -> String {
        let progress: u8 = self
            .current
            .saturating_mul(100)
            .checked_div(self.total)
            .unwrap_or(0)
            .min(100)
            .try_into()
            .unwrap_or(100);
        let elapsed = format_duration(now.saturating_duration_since(self.start_time));
        let prefix = if self.label.is_empty() {
            String::new()
        } else {
            format!("{} ", self.label)
        };
        let detail = if self.detail.is_empty() {
            String::new()
        } else {
            format!(" - {}", self.detail)
        };
        if progress >= 100 {
            return format!(
                "{prefix}[{progress:3}%] {}/{} ({elapsed}){detail}",
                self.total, self.total
            );
        }
        let eta = self
            .rate
            .eta(self.total.saturating_sub(self.current), now)
            .map_or_else(|| "…".to_owned(), format_duration);
        format!(
            "{prefix}[{progress:3}%] {}/{} ({elapsed}, ETA: {eta}){detail}",
            self.current, self.total
        )
    }

    pub fn display(&mut self) {
        self.display_at(Instant::now());
    }

    /// Logs the status line as of `now`, then the finish message or the current message.
    fn display_at(&mut self, now: Instant) {
        self.last_display = Some(now);
        let done = self.current >= self.total;
        info!("{}", self.status_line(now));
        if done {
            info!("   {}", self.finish_message);
        } else if !self.current_message.is_empty() {
            info!("   {}", self.current_message);
        }
    }
}

/// Batch-style progress for monitor mode, counted per burst of uploads.
///
/// A burst starts when the monitor queues assets while idle and ends when the last of them
/// finishes. Uploads (and retries) that arrive during a burst raise its total, so the line reads
/// `Monitor [ 40%] 2/5 (1m 20s, ETA: 2m 00s)` like the batch pass. Once the burst ends, the
/// monitor says it is waiting and when it checks next. After the heartbeat interval without a log
/// line, [`Self::heartbeat_line`] says what it is doing.
#[derive(Debug)]
pub struct MonitorBurst {
    /// The burst being counted, `None` while idle.
    burst: Option<Indicator>,
    /// Per Immich user in the current burst, in the order they first had an upload: the
    /// number queued, how many finished, and how each ended. Empty with a single API key,
    /// where the burst line already says everything.
    owners: Vec<(String, OwnerProgress)>,
    /// Seconds between Immich polls, for the waiting line.
    poll_interval_secs: u32,
    /// Quiet time before a heartbeat line; `None` when turned off.
    heartbeat_after: Option<Duration>,
    /// When the monitor polls Immich next, if known.
    next_check: Option<DateTime<Local>>,
    /// When the last burst ended (or the monitor started), for the heartbeat.
    idle_since: Instant,
}

impl MonitorBurst {
    /// Label in front of the monitor's status line.
    pub const LABEL: &str = "Monitor";

    #[must_use]
    pub fn new(poll_interval_secs: u32) -> Self {
        Self {
            burst: None,
            owners: Vec::new(),
            poll_interval_secs,
            heartbeat_after: Some(HEARTBEAT_AFTER),
            next_check: None,
            idle_since: Instant::now(),
        }
    }

    /// Sets the heartbeat interval (default [`HEARTBEAT_AFTER`]); `None` when it is off.
    #[must_use]
    pub const fn with_heartbeat_after(mut self, after: Option<Duration>) -> Self {
        self.heartbeat_after = after;
        self
    }

    /// Adds `count` queued assets to the current burst, starting one if idle.
    pub fn add(&mut self, count: u64) {
        self.add_for(None, count);
    }

    /// Like [`Self::add`], for assets owned by Immich user `owner` (`None` with a single API
    /// key). The status line then also shows each user's own count.
    pub fn add_for(&mut self, owner: Option<&str>, count: u64) {
        if count == 0 {
            return;
        }
        if self.burst.is_none() {
            self.owners.clear();
        }
        if let Some(name) = owner {
            let entry = self.owner_mut(name);
            entry.queued = entry.queued.saturating_add(count);
        }
        let detail = self.owner_detail();
        if let Some(burst) = &mut self.burst {
            burst.add_total(count);
            burst.detail = detail;
        } else {
            let mut burst = Indicator::new(count, &rust_i18n::t!("monitor.burst_complete"))
                .with_label(Self::LABEL);
            burst.detail = detail;
            self.burst = Some(burst);
        }
    }

    /// The entry for `owner`, added on first use.
    fn owner_mut(&mut self, owner: &str) -> &mut OwnerProgress {
        let index = self
            .owners
            .iter()
            .position(|(name, _)| name == owner)
            .unwrap_or_else(|| {
                self.owners
                    .push((owner.to_owned(), OwnerProgress::default()));
                self.owners.len().saturating_sub(1)
            });
        &mut self
            .owners
            .get_mut(index)
            .expect("index of an entry that exists")
            .1
    }

    /// `Eric 1/3, Melissa 0/2`: finished and queued per user, empty with one API key.
    fn owner_detail(&self) -> String {
        self.owners
            .iter()
            .map(|(name, owner)| format!("{name} {}/{}", owner.counts.total(), owner.queued))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// The current burst, `None` while idle.
    #[must_use]
    pub const fn burst(&self) -> Option<&Indicator> {
        self.burst.as_ref()
    }

    /// Records when the monitor polls Immich next.
    pub const fn set_next_check(&mut self, next_check: DateTime<Local>) {
        self.next_check = Some(next_check);
    }

    /// Logs the status line with `message` for an asset that is being analyzed.
    pub fn set_message(&mut self, message: &str) {
        if let Some(burst) = &mut self.burst {
            burst.set_message(message);
        }
    }

    /// Counts one finished asset (described, skipped, blocked or failed) and logs the status
    /// line with `message`. `now` and `wall` are the same moment on the monotonic and the
    /// local clock. A `skipped` asset in a burst larger than
    /// [`MONITOR_LIST_EVERY_ASSET_UP_TO`] only updates the throttled progress line.
    ///
    /// Returns the waiting line to log when this was the last asset of the burst.
    pub fn finish_one(
        &mut self,
        message: &str,
        skipped: bool,
        now: Instant,
        wall: DateTime<Local>,
    ) -> Option<String> {
        let category = if skipped { "skipped" } else { "success" };
        self.finish_one_for(None, category, message, now, wall)
            .and_then(|mut lines| lines.pop())
    }

    /// Like [`Self::finish_one`], for an asset of Immich user `owner` that ended in
    /// `category` (`success`, `failed`, `skipped` or `blocked`, as in the batch statistics;
    /// `skipped` and `blocked` assets count as skips for the throttling).
    ///
    /// Returns the lines to log when this was the last asset of the burst: one summary line
    /// per user (nothing with a single API key), then the waiting line.
    pub fn finish_one_for(
        &mut self,
        owner: Option<&str>,
        category: &str,
        message: &str,
        now: Instant,
        wall: DateTime<Local>,
    ) -> Option<Vec<String>> {
        self.burst.as_ref()?;
        if let Some(name) = owner {
            self.owner_mut(name).counts.record(category);
        }
        let detail = self.owner_detail();
        let skipped = matches!(category, "skipped" | "blocked");
        let burst = self.burst.as_mut()?;
        burst.detail = detail;
        if skipped && burst.total > MONITOR_LIST_EVERY_ASSET_UP_TO {
            burst.inc_quiet(message, now);
        } else {
            burst.set_message_and_inc(message);
        }
        if burst.current < burst.total {
            return None;
        }
        self.burst = None;
        self.idle_since = now;
        let mut lines = self.owner_summary();
        lines.push(self.waiting_line(wall));
        Some(lines)
    }

    /// One line per user for the burst that just ended, e.g.
    /// `Monitor: Eric Rickin: 2 successful, 0 failed, 1 skipped, 0 blocked (3 total)`.
    fn owner_summary(&self) -> Vec<String> {
        self.owners
            .iter()
            .map(|(name, owner)| {
                let counts = &owner.counts;
                format!(
                    "{}: {name}: {} successful, {} failed, {} skipped, {} blocked ({} total)",
                    Self::LABEL,
                    counts.successful,
                    counts.failed,
                    counts.skipped,
                    counts.blocked,
                    counts.total()
                )
            })
            .collect()
    }

    /// `Monitor: all caught up, waiting for new uploads (checking every 10s, next check in 7s
    /// at 2026-12-06 19:55:10; next log update by 2026-12-06 20:55:03)`.
    #[must_use]
    pub fn waiting_line(&self, wall: DateTime<Local>) -> String {
        format!(
            "{}: all caught up, waiting for new uploads ({})",
            Self::LABEL,
            self.schedule(wall)
        )
    }

    /// The line logged after the heartbeat interval without any other, at `now` (`wall` on the
    /// local clock): how long the monitor has been idle, or how far the current burst is.
    #[must_use]
    pub fn heartbeat_line(&self, now: Instant, wall: DateTime<Local>) -> String {
        let state = self.burst.as_ref().map_or_else(
            || {
                format!(
                    "idle, no new uploads for {}; still watching",
                    format_duration(now.saturating_duration_since(self.idle_since))
                )
            },
            |burst| format!("still working, {}/{} done", burst.current, burst.total),
        );
        format!(
            "{}: heartbeat: {state} ({})",
            Self::LABEL,
            self.schedule(wall)
        )
    }

    /// Poll interval, date, time and countdown of the next poll, and when the log gets its next
    /// line at the latest.
    fn schedule(&self, wall: DateTime<Local>) -> String {
        const STAMP: &str = "%Y-%m-%d %H:%M:%S";
        let every = format_duration(Duration::from_secs(u64::from(self.poll_interval_secs)));
        let next_check = self
            .next_check
            .map(|next| {
                // Rounded up, and zero while an overrunning poll is still in flight.
                let millis = next.signed_duration_since(wall).num_milliseconds();
                let secs = u64::try_from(millis).unwrap_or(0).div_ceil(1000);
                format!(
                    ", next check in {} at {}",
                    format_duration(Duration::from_secs(secs)),
                    next.format(STAMP)
                )
            })
            .unwrap_or_default();
        let next_log_update = self
            .heartbeat_after
            .and_then(|after| TimeDelta::from_std(after).ok())
            .and_then(|quiet| wall.checked_add_signed(quiet))
            .map(|update| format!("; next log update by {}", update.format(STAMP)))
            .unwrap_or_default();
        format!("checking every {every}{next_check}{next_log_update}")
    }
}

/// One Immich user's share of a monitor burst.
#[derive(Debug, Default)]
struct OwnerProgress {
    /// Assets of this user queued in the burst (retries count again, as in the burst total).
    queued: u64,
    /// How the finished ones ended.
    counts: RunCounts,
}

/// When a poll starting now is followed by the next one, `poll_interval_secs` later.
#[must_use]
pub fn next_check_after(now: DateTime<Local>, poll_interval_secs: u32) -> DateTime<Local> {
    now.checked_add_signed(TimeDelta::seconds(i64::from(poll_interval_secs)))
        .unwrap_or(now)
}
