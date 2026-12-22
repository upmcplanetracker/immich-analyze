use crate::{
    args::ThumbnailSize,
    asset_processing::{
        contain_panic, is_skip, outcome_message, skip_if_checkpointed, write_description,
    },
    config::{MonitorConfig, ProcessingContext},
    error::AnalysisError,
    health::mark_activity,
    host_manager::{HostManager, ImageAnalysisResult},
    immich_api::{ApiProvider, PendingAsset},
    progress::{MonitorBurst, next_check_after},
    prompt_enricher::enrich_prompt_if_needed,
    slots::{Lane, Slots},
    state::{Checkpoint, StateDir},
    utils::{OverwriteDecision, blocked_marker_text, check_overwrite_policy},
};
use chrono::{DateTime, TimeDelta, Utc};
use log::{debug, error, info, warn};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};
use uuid::Uuid;

/// Checks the overwrite policy, then downloads the thumbnail and writes the AI description back
/// to the asset.
///
/// The thumbnail is only downloaded once the policy says the asset will be analyzed, so skipped
/// assets cost a single metadata request (same order as batch mode). Once it is downloaded, the
/// `Processing: …` line is logged through `progress`; the caller logs how the asset ended.
///
/// # Errors
/// Like batch mode, a skipped asset ends in an error that is not a failure:
/// [`AnalysisError::AlreadyProcessed`] when the overwrite policy keeps its description, and
/// [`AnalysisError::PermanentlyRejected`] when it was blocked before or the provider permanently
/// refused the image now. Any failure of the overwrite-policy check, the thumbnail download,
/// the analysis, or the description update is propagated.
pub async fn process_new_asset(
    ctx: &ProcessingContext<'_>,
    asset_id: Uuid,
    thumbnail_size: ThumbnailSize,
    progress: &Mutex<MonitorBurst>,
) -> Result<(), AnalysisError> {
    let label = ctx.immich_api_provider.asset_label(&asset_id);

    skip_if_checkpointed(ctx, asset_id)?;
    let existing_description =
        match check_overwrite_policy(ctx.immich_api_provider, &asset_id, ctx.overwrite_policy)
            .await?
        {
            OverwriteDecision::Skip => return Err(AnalysisError::AlreadyProcessed { asset_id }),
            OverwriteDecision::SkipBlocked { reason } => {
                return Err(AnalysisError::PermanentlyRejected { asset_id, reason });
            }
            OverwriteDecision::AnalyzeFresh => None,
            OverwriteDecision::PreserveExisting(desc) => Some(desc),
        };

    let image_data = ctx
        .immich_api_provider
        .get_thumbnail_bytes(&asset_id, thumbnail_size)
        .await?;
    lock(progress).set_message(&rust_i18n::t!("progress.processing", asset_id = label));

    let final_prompt = enrich_prompt_if_needed(ctx, &asset_id)
        .await
        .unwrap_or_else(|| ctx.prompt.to_owned());

    let (analysis, rejected) = match ctx
        .host_manager
        .analyze_image(image_data, &final_prompt, asset_id)
        .await
    {
        Ok(analysis) => (analysis, false),
        Err(AnalysisError::ProviderRejected {
            status, message, ..
        }) => (
            ImageAnalysisResult {
                asset_id,
                description: blocked_marker_text(status, &message),
            },
            true,
        ),
        // Logged once by the caller, together with the retry decision.
        Err(err) => return Err(err),
    };

    write_description(ctx, &analysis, existing_description).await?;

    if rejected {
        warn!(
            "{}",
            rust_i18n::t!(
                "error.permanently_rejected",
                asset_id = label,
                reason = analysis.description
            )
        );
        Err(AnalysisError::PermanentlyRejected {
            asset_id,
            reason: analysis.description,
        })
    } else {
        Ok(())
    }
}

/// Upper bound for the retry backoff.
const MAX_RETRY_DELAY: Duration = Duration::from_hours(1);

/// How long monitor mode waits for Immich to generate the thumbnail of a new upload.
///
/// Long enough for a large backup to work through Immich's thumbnail queue;
/// an asset whose thumbnail job failed is not waited for forever.
pub const MAX_PENDING_THUMBNAIL_WAIT: TimeDelta = TimeDelta::hours(6);

/// Shortest time between two saves of the resume point (see [`StartState::state_dir`]).
/// Saving an older point is always safe, it only means re-listing a little more after a
/// restart, so there is no need to write the file on every poll.
const WATERMARK_SAVE_INTERVAL: Duration = Duration::from_mins(1);

/// Extra slack on top of two poll intervals when listing: the server-clock estimate has
/// one-second resolution (see [`ApiProvider::server_now`]).
const CLOCK_SLACK: TimeDelta = TimeDelta::seconds(2);

/// Where monitoring starts. [`StartState::default`] starts fresh: watch uploads from the
/// first poll on, with a concurrency limit of its own.
#[derive(Debug, Default)]
pub struct StartState {
    /// Assets handled elsewhere (combined mode's batch pass); the monitor never queues them.
    pub known_assets: HashSet<Uuid>,
    /// Upload time to watch from. `None` sets it on the first poll.
    pub watermark: Option<DateTime<Utc>>,
    /// Assets that had no thumbnail yet when the batch listing ran; the monitor picks them up
    /// once Immich generates it (if uploaded within [`MAX_PENDING_THUMBNAIL_WAIT`]).
    pub pending: Vec<PendingAsset>,
    /// Concurrency limit shared with the batch pass. `None` creates one with
    /// [`MonitorConfig::max_concurrent`] slots.
    pub slots: Option<Arc<Slots>>,
    /// Where the resume point is saved, so a restart picks up uploads made while the app was
    /// down and assets that were queued or waiting for a retry. The point saved is the
    /// earliest of the last complete poll, the uploads waiting for a thumbnail, and the
    /// listing cutoff of every asset not finished yet.
    pub state_dir: Option<Arc<StateDir>>,
    /// Overwrite-all checkpoint shared with the batch pass.
    pub checkpoint: Option<Arc<Checkpoint>>,
}

/// Monitor for new assets by polling the Immich API. Runs until the task is dropped (the
/// binary stops it on SIGTERM/SIGINT).
///
/// Assets that fail for a passing reason ([`AnalysisError::is_worth_another_try`]) are retried with
/// exponential backoff (poll interval × 2ⁿ, capped at one hour), up to
/// [`MonitorConfig::monitor_retry_attempts`] times.
///
/// New uploads that Immich has not generated a thumbnail for yet are remembered and picked up
/// once it exists, see [`MAX_PENDING_THUMBNAIL_WAIT`].
pub async fn run(
    immich_api_provider: Arc<ApiProvider>,
    prompt: &str,
    config: &MonitorConfig,
    host_manager: Arc<HostManager>,
    start: StartState,
) {
    let bg_ctx = BackgroundCtx {
        immich_api_provider,
        prompt: prompt.to_owned(),
        host_manager,
        processing_assets: Arc::default(),
        retries: Arc::default(),
        slots: start
            .slots
            .unwrap_or_else(|| Slots::new(config.max_concurrent)),
        progress: Arc::new(Mutex::new(
            MonitorBurst::new(config.api_poll_interval).with_heartbeat_after(config.log_heartbeat),
        )),
        unfinished: Arc::default(),
        checkpoint: start.checkpoint,
    };
    let mut saver = start.state_dir.map(WatermarkSaver::new);
    let progress = Arc::clone(&bg_ctx.progress);
    // Dropped with this future, which stops the heartbeat together with the monitor.
    let mut heartbeat = JoinSet::new();
    if let Some(after) = config.log_heartbeat {
        heartbeat.spawn(crate::heartbeat::run(after, move || {
            lock(&progress).heartbeat_line(std::time::Instant::now(), chrono::Local::now())
        }));
    }

    info!("{}", rust_i18n::t!("monitor.api_monitoring_started"));
    info!("{}", rust_i18n::t!("monitor.stop_instructions"));

    let mut state = PollState::new(start.known_assets, start.watermark);
    state.seed_pending(&start.pending, bg_ctx.immich_api_provider.server_now());
    // `interval` panics on a zero period; the argument parser rejects 0 already.
    let mut poll_interval = tokio::time::interval(Duration::from_secs(u64::from(
        config.api_poll_interval.max(1),
    )));
    poll_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        poll_interval.tick().await;
        let tick_wall = chrono::Local::now();
        mark_activity();
        lock(&bg_ctx.progress)
            .set_next_check(next_check_after(tick_wall, config.api_poll_interval));
        handle_api_poll(&mut state, config, &bg_ctx).await;
        if let Some(watermark_saver) = saver.as_mut() {
            watermark_saver.maybe_save(resume_point(&state, &lock(&bg_ctx.unfinished)));
        }
        spawn_due_retries(config, &bg_ctx);
    }
}

/// Saves the monitor's resume point to the state directory, at most once per
/// [`WATERMARK_SAVE_INTERVAL`] unless it moved back.
struct WatermarkSaver {
    state_dir: Arc<StateDir>,
    saved: Option<(DateTime<Utc>, Instant)>,
}

impl WatermarkSaver {
    const fn new(state_dir: Arc<StateDir>) -> Self {
        Self {
            state_dir,
            saved: None,
        }
    }

    fn maybe_save(&mut self, resume: Option<DateTime<Utc>>) {
        let Some(point) = resume else {
            return;
        };
        let now = Instant::now();
        let due = self.saved.is_none_or(|(saved, at)| {
            point < saved || (point > saved && now.duration_since(at) >= WATERMARK_SAVE_INTERVAL)
        });
        if !due {
            return;
        }
        match self.state_dir.save_watermark(point) {
            Ok(()) => self.saved = Some((point, now)),
            Err(err) => warn!(
                "Could not save the monitor's resume point in {}: {err}",
                self.state_dir.path().display()
            ),
        }
    }
}

/// Where a restarted monitor must resume so nothing unfinished is lost: the earliest of the
/// last poll, every upload still waiting for its thumbnail, the listing cutoff of every asset
/// queued or waiting for a retry, and the cutoff of every key whose listing is failing. `None` before the first poll.
fn resume_point(
    state: &PollState,
    unfinished: &HashMap<Uuid, DateTime<Utc>>,
) -> Option<DateTime<Utc>> {
    let last_poll = state.last_poll_time?;
    Some(
        state
            .pending
            .values()
            .map(|pending| pending.since)
            .chain(unfinished.values().copied())
            .chain(state.lagging.values().copied())
            .fold(last_poll, DateTime::min),
    )
}

/// An upload still waiting for its thumbnail.
#[derive(Debug, Clone, Copy)]
struct PendingThumbnail {
    /// Listing cutoff that still includes the asset: its upload time when known, otherwise
    /// the start of the window it was first listed in.
    since: DateTime<Utc>,
    /// When the monitor first saw it, for [`MAX_PENDING_THUMBNAIL_WAIT`].
    first_seen: DateTime<Utc>,
}

/// What the poll loop remembers between polls.
#[derive(Debug, Default)]
struct PollState {
    /// Assets already queued (or handled by the batch pass); never queued again.
    known_assets: HashSet<Uuid>,
    /// `true` until the first poll has set [`Self::last_poll_time`].
    is_first_poll: bool,
    /// Start of the last poll that at least one key answered; see [`Self::lagging`].
    last_poll_time: Option<DateTime<Utc>>,
    /// Uploads listed without a thumbnail. While any is waiting, every listing reaches back to
    /// the oldest one's [`PendingThumbnail::since`], so it is seen once the thumbnail exists.
    pending: HashMap<Uuid, PendingThumbnail>,
    /// Keys (by index) whose listing is failing, with the cutoff each has to catch up from.
    /// The other keys move on; a key stays here, however long it takes, until it works again.
    lagging: HashMap<usize, DateTime<Utc>>,
}

impl PollState {
    fn new(known_assets: HashSet<Uuid>, watermark: Option<DateTime<Utc>>) -> Self {
        Self {
            known_assets,
            is_first_poll: watermark.is_none(),
            last_poll_time: watermark,
            pending: HashMap::new(),
            lagging: HashMap::new(),
        }
    }

    /// Adds assets the batch listing found without a thumbnail. Only those with a known
    /// upload time inside [`MAX_PENDING_THUMBNAIL_WAIT`] are kept: anything older is an asset
    /// whose thumbnail job failed, which batch mode skips as well.
    fn seed_pending(&mut self, pending: &[PendingAsset], now: DateTime<Utc>) {
        for asset in pending {
            let Some(created_at) = asset.created_at else {
                continue;
            };
            if now.signed_duration_since(created_at) < MAX_PENDING_THUMBNAIL_WAIT
                && !self.known_assets.contains(&asset.id)
            {
                self.pending.insert(
                    asset.id,
                    PendingThumbnail {
                        since: created_at,
                        first_seen: now,
                    },
                );
            }
        }
    }

    /// The `createdAfter` cutoff for a poll starting at `poll_started`: the last complete poll
    /// minus two intervals and [`CLOCK_SLACK`] (uploads finishing just before a poll are not
    /// missed), reaching
    /// further back for any upload still waiting for its thumbnail.
    fn listing_cutoff(
        &self,
        poll_started: DateTime<Utc>,
        poll_interval_secs: u32,
    ) -> DateTime<Utc> {
        let buffer = TimeDelta::seconds(i64::from(poll_interval_secs).saturating_mul(2))
            .checked_add(&CLOCK_SLACK)
            .unwrap_or(CLOCK_SLACK);
        let regular = self
            .last_poll_time
            .map_or(poll_started, |last| last.min(poll_started))
            .checked_sub_signed(buffer)
            .unwrap_or(poll_started);
        // One second of slack: `createdAfter` is exclusive and timestamps are rounded to ms.
        self.pending
            .values()
            .filter_map(|pending| pending.since.checked_sub_signed(TimeDelta::seconds(1)))
            .fold(regular, DateTime::min)
    }

    /// Records which keys have to catch up after a listing that started from `cutoff`.
    fn update_lagging(
        &mut self,
        failed_keys: &[usize],
        cutoff: DateTime<Utc>,
        immich_api_provider: &ApiProvider,
    ) {
        self.lagging.retain(|key, _| {
            let still_failing = failed_keys.contains(key);
            if !still_failing {
                info!(
                    "Immich key #{} lists assets again; caught up on its uploads",
                    immich_api_provider.key_label(*key)
                );
            }
            still_failing
        });
        for &key in failed_keys {
            self.lagging.entry(key).or_insert_with(|| {
                warn!(
                    "Immich key #{} cannot list its assets; its uploads from {} on are picked up once it works again",
                    immich_api_provider.key_label(key),
                    cutoff
                        .with_timezone(&chrono::Local)
                        .format("%Y-%m-%d %H:%M:%S %:z")
                );
                cutoff
            });
        }
    }

    /// Updates the waiting list from one listing: assets now listed with a thumbnail leave it,
    /// newly seen ones join it, and those that vanished from a complete listing (deleted or
    /// trashed) or waited longer than [`MAX_PENDING_THUMBNAIL_WAIT`] are dropped.
    fn update_pending(
        &mut self,
        listed_pending: &[PendingAsset],
        listing_complete: bool,
        cutoff: DateTime<Utc>,
        now: DateTime<Utc>,
    ) {
        if listing_complete {
            let still_pending: HashSet<Uuid> =
                listed_pending.iter().map(|asset| asset.id).collect();
            self.pending.retain(|asset_id, _| {
                let keep = still_pending.contains(asset_id);
                if !keep {
                    debug!(
                        "Asset {asset_id} is no longer listed; stopped waiting for its thumbnail"
                    );
                }
                keep
            });
        }
        for asset in listed_pending {
            if self.known_assets.contains(&asset.id) {
                continue;
            }
            self.pending
                .entry(asset.id)
                .or_insert_with(|| PendingThumbnail {
                    since: asset.created_at.unwrap_or(cutoff),
                    first_seen: now,
                });
        }
        self.pending.retain(|asset_id, pending| {
            let keep = now.signed_duration_since(pending.first_seen) < MAX_PENDING_THUMBNAIL_WAIT;
            if !keep {
                warn!(
                    "Gave up on asset {asset_id}: Immich has not generated its thumbnail after {} hours. Check Immich's thumbnail job; the next batch or combined run picks it up once the thumbnail exists",
                    MAX_PENDING_THUMBNAIL_WAIT.num_hours()
                );
            }
            keep
        });
        if !self.pending.is_empty() {
            debug!(
                "{} new asset(s) waiting for Immich to generate a thumbnail",
                self.pending.len()
            );
        }
    }
}

/// Retry bookkeeping for one asset.
#[derive(Debug, Clone, Copy)]
struct RetryState {
    /// Failures so far (the first attempt included).
    failures: u32,
    /// Earliest time the next attempt may start.
    due: Instant,
}

#[derive(Clone)]
struct BackgroundCtx {
    immich_api_provider: Arc<ApiProvider>,
    prompt: String,
    host_manager: Arc<HostManager>,
    /// Assets with a processing task in flight.
    processing_assets: Arc<Mutex<HashSet<Uuid>>>,
    /// Assets waiting for another attempt after a transient failure.
    retries: Arc<Mutex<HashMap<Uuid, RetryState>>>,
    /// Caps how many assets are downloaded and analyzed at once (`--max-concurrent`), shared
    /// with the batch pass in combined mode.
    slots: Arc<Slots>,
    /// Batch-style progress for the current burst of uploads, and the idle status lines.
    progress: Arc<Mutex<MonitorBurst>>,
    /// Assets queued or waiting for a retry, with the listing cutoff that found them; kept
    /// until they finish or are given up, see [`resume_point`].
    unfinished: Arc<Mutex<HashMap<Uuid, DateTime<Utc>>>>,
    /// Overwrite-all checkpoint, see [`StartState::checkpoint`].
    checkpoint: Option<Arc<Checkpoint>>,
}

/// Locks a bookkeeping set; a poisoned lock is recovered because the data stays consistent
/// (every critical section is a single insert/remove).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Backoff before retry number `failures`: poll interval × 2^(failures - 1), capped.
fn retry_delay(poll_interval_secs: u32, failures: u32) -> Duration {
    let factor = 2_u64.saturating_pow(failures.saturating_sub(1));
    Duration::from_secs(u64::from(poll_interval_secs).max(1).saturating_mul(factor))
        .min(MAX_RETRY_DELAY)
}

async fn handle_api_poll(state: &mut PollState, config: &MonitorConfig, bg_ctx: &BackgroundCtx) {
    // Immich stamps `createdAt` with its own clock, so the window is measured on that clock.
    let provisional_start = bg_ctx.immich_api_provider.server_now();
    let listing_timer = Instant::now();
    // The first poll only sets the watermark. Listing the whole library here would duplicate
    // the batch pass in combined mode, and every later poll filters by `createdAfter` anyway,
    // so pre-existing assets can never show up as "new". Later polls look back two intervals,
    // so uploads from just before startup are still picked up.
    if state.is_first_poll {
        state.is_first_poll = false;
        state.last_poll_time = Some(provisional_start);
        info!(
            "Watching for assets uploaded after {}",
            provisional_start
                .with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %:z")
        );
        return;
    }

    let cutoff = state.listing_cutoff(provisional_start, config.api_poll_interval);
    let iso = |time: &DateTime<Utc>| time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let key_cutoffs = state
        .lagging
        .iter()
        .map(|(key, since)| (*key, iso(since)))
        .collect();
    // Includes every asset this listing can return, whichever key's window it came from.
    let earliest = state.lagging.values().copied().fold(cutoff, DateTime::min);
    let listing = match bg_ctx
        .immich_api_provider
        .list_assets_since(&iso(&cutoff), &key_cutoffs)
        .await
    {
        Ok(listing) => listing,
        Err(err) => {
            error!("API polling failed: {}", err.user_message());
            return;
        }
    };

    // The start of this poll, now that the listing's own answers have refreshed Immich's clock.
    // If this container's clock jumped ahead since the last answer (NTP, resume from suspend),
    // the provisional value lies in the future; kept as the last poll, or saved as the resume
    // point, it would hide the uploads until then.
    let refreshed = TimeDelta::from_std(listing_timer.elapsed())
        .ok()
        .and_then(|took| {
            bg_ctx
                .immich_api_provider
                .server_now()
                .checked_sub_signed(took)
        });
    let poll_started = refreshed.map_or(provisional_start, |start| start.min(provisional_start));

    let mut queued = 0_usize;
    for asset in &listing.assets {
        state.pending.remove(&asset.id);
        if state.known_assets.contains(&asset.id) {
            continue;
        }
        if spawn_processing(config, bg_ctx, asset.id, Some(earliest)) {
            state.known_assets.insert(asset.id);
            queued = queued.saturating_add(1);
            debug!(
                "{}",
                rust_i18n::t!(
                    "monitor.api_asset_queued",
                    asset_id = bg_ctx.immich_api_provider.asset_label(&asset.id)
                )
            );
        }
    }
    if queued > 0 {
        let in_run = lock(&bg_ctx.progress)
            .burst()
            .map_or(0, |burst| burst.total);
        info!(
            "{}",
            rust_i18n::t!(
                "monitor.new_assets_detected",
                count = queued,
                total = in_run
            )
        );
    }
    state.update_pending(
        &listing.pending,
        listing.failed_keys.is_empty(),
        earliest,
        poll_started,
    );

    state.update_lagging(&listing.failed_keys, cutoff, &bg_ctx.immich_api_provider);
    state.last_poll_time = Some(poll_started);
}

/// Starts processing tasks for every retry that is due.
fn spawn_due_retries(config: &MonitorConfig, bg_ctx: &BackgroundCtx) {
    let now = Instant::now();
    let due: Vec<(Uuid, u32)> = lock(&bg_ctx.retries)
        .iter()
        .filter(|(_, state)| state.due <= now)
        .map(|(asset_id, state)| (*asset_id, state.failures))
        .collect();
    for (asset_id, failures) in due {
        if spawn_processing(config, bg_ctx, asset_id, None) {
            info!(
                "{}",
                rust_i18n::t!(
                    "monitor.retry_started",
                    asset_id = bg_ctx.immich_api_provider.asset_label(&asset_id),
                    attempt = failures,
                    max = config.monitor_retry_attempts
                )
            );
        }
    }
}

/// Spawns a background task that processes `asset_id`.
///
/// The task waits for a free slot in [`BackgroundCtx::slots`] before touching Immich, so at
/// most `max_concurrent` assets are in flight; the rest queue cheaply (no image held). The
/// asset is added to the progress total here, before the task can finish, so the count never
/// runs ahead of the total.
///
/// `cutoff` is the listing cutoff that found a new asset, `None` for a retry.
///
/// Returns `false` (and does nothing) if the asset is already being processed or queued.
fn spawn_processing(
    config: &MonitorConfig,
    bg_ctx: &BackgroundCtx,
    asset_id: Uuid,
    cutoff: Option<DateTime<Utc>>,
) -> bool {
    if !lock(&bg_ctx.processing_assets).insert(asset_id) {
        return false;
    }
    // Before the task starts: one that finished first would leave the entry behind for good, and
    // the saved resume point would never move past it.
    if let Some(since) = cutoff {
        lock(&bg_ctx.unfinished).insert(asset_id, since);
    }

    let owner = bg_ctx.immich_api_provider.asset_owner_label(&asset_id);
    lock(&bg_ctx.progress).add_for(owner.as_deref(), 1);

    let task_ctx = bg_ctx.clone();
    let task_config = config.clone();
    tokio::spawn(async move {
        let _permit = task_ctx.slots.acquire(Lane::Monitor).await;
        // Started after the slot is acquired, so queueing time is not counted.
        let started = std::time::Instant::now();
        let result = contain_panic(
            asset_id,
            process_monitored_asset(&task_config, &task_ctx, asset_id),
        )
        .await;
        let message = outcome_message(
            &task_ctx.immich_api_provider.asset_label(&asset_id),
            result.as_ref().err(),
            started.elapsed(),
        );
        let category = match &result {
            Ok(()) => "success",
            Err(AnalysisError::PermanentlyRejected { .. }) => "blocked",
            Err(err) if is_skip(err) => "skipped",
            Err(_) => "failed",
        };
        let caught_up = lock(&task_ctx.progress).finish_one_for(
            owner.as_deref(),
            category,
            &message,
            std::time::Instant::now(),
            chrono::Local::now(),
        );
        record_outcome(&task_config, &task_ctx, asset_id, result);
        // Only now: until its outcome is recorded, a retried asset still looks due, and the poll
        // loop would start it a second time.
        lock(&task_ctx.processing_assets).remove(&asset_id);
        for line in caught_up.into_iter().flatten() {
            info!("{line}");
        }
    });
    true
}

/// Runs [`process_new_asset`] with the monitor's settings.
async fn process_monitored_asset(
    config: &MonitorConfig,
    bg_ctx: &BackgroundCtx,
    asset_id: Uuid,
) -> Result<(), AnalysisError> {
    let ctx = ProcessingContext::new(
        &bg_ctx.immich_api_provider,
        &bg_ctx.prompt,
        &bg_ctx.host_manager,
        config.overwrite_policy,
        config.enrich_prompt,
        config.preserve_human,
        config.disable_ai_wrapper,
    )
    .with_tag_limit(config.tag_limit)
    .with_checkpoint(bg_ctx.checkpoint.as_deref());

    process_new_asset(&ctx, asset_id, config.thumbnail_size, &bg_ctx.progress).await
}

/// Logs the result of a processing task and schedules a retry for transient failures.
fn record_outcome(
    config: &MonitorConfig,
    bg_ctx: &BackgroundCtx,
    asset_id: Uuid,
    result: Result<(), AnalysisError>,
) {
    let label = bg_ctx.immich_api_provider.asset_label(&asset_id);
    let mut retries = lock(&bg_ctx.retries);
    let err = match result {
        Ok(()) => {
            retries.remove(&asset_id);
            drop(retries);
            lock(&bg_ctx.unfinished).remove(&asset_id);
            return;
        }
        Err(err) => err,
    };

    if !err.is_worth_another_try() || config.monitor_retry_attempts == 0 {
        retries.remove(&asset_id);
        drop(retries);
        lock(&bg_ctx.unfinished).remove(&asset_id);
        // The progress line already said `Error processing …`; this keeps failures findable
        // at the error level.
        if !err.is_silent_background_error() {
            error!(
                "Background processing error for: {label}: {}",
                err.user_message()
            );
        }
        return;
    }

    let max = config.monitor_retry_attempts;
    let failures = retries
        .get(&asset_id)
        .map_or(0, |state| state.failures)
        .saturating_add(1);

    if failures > max {
        retries.remove(&asset_id);
        drop(retries);
        lock(&bg_ctx.unfinished).remove(&asset_id);
        error!(
            "{}",
            rust_i18n::t!(
                "monitor.retry_giving_up",
                asset_id = label,
                attempts = failures,
                error = err.user_message()
            )
        );
        return;
    }

    let delay = retry_delay(config.api_poll_interval, failures);
    retries.insert(
        asset_id,
        RetryState {
            failures,
            due: Instant::now()
                .checked_add(delay)
                .unwrap_or_else(Instant::now),
        },
    );
    drop(retries);
    warn!(
        "{}",
        rust_i18n::t!(
            "monitor.retry_scheduled",
            asset_id = label,
            attempt = failures,
            max = max,
            delay = delay.as_secs(),
            error = err.user_message()
        )
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{OverwritePolicy, ThumbnailSize};
    use std::num::NonZeroU32;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, path_regex},
    };

    fn monitor_config(max_concurrent: usize) -> MonitorConfig {
        MonitorConfig {
            overwrite_policy: OverwritePolicy::All,
            api_poll_interval: 10,
            log_heartbeat: None,
            monitor_retry_attempts: 0,
            enrich_prompt: false,
            tag_limit: 0,
            preserve_human: false,
            disable_ai_wrapper: false,
            thumbnail_size: ThumbnailSize::Thumbnail,
            max_concurrent,
        }
    }

    fn host_manager() -> Arc<HostManager> {
        Arc::new(HostManager::new(
            vec!["http://127.0.0.1:9".to_owned()],
            crate::args::Interface::Ollama,
            reqwest::Client::new(),
            "test-model".to_owned(),
            1,
            NonZeroU32::new(1),
            Duration::from_millis(1),
            Duration::from_mins(1),
            None,
            0,
        ))
    }

    fn background(immich: &MockServer, max_concurrent: usize) -> BackgroundCtx {
        BackgroundCtx {
            immich_api_provider: Arc::new(
                ApiProvider::new(&immich.uri(), &["key".to_owned()]).expect("valid provider"),
            ),
            prompt: "describe".to_owned(),
            host_manager: host_manager(),
            processing_assets: Arc::default(),
            retries: Arc::default(),
            slots: Slots::new(max_concurrent),
            progress: Arc::new(Mutex::new(MonitorBurst::new(10))),
            unfinished: Arc::default(),
            checkpoint: None,
        }
    }

    fn search_page(id: Uuid, thumbhash: Option<&str>, created_at: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "assets": {
                "items": [{ "id": id, "thumbhash": thumbhash, "createdAt": created_at }],
                "nextPage": null
            }
        }))
    }

    fn created_after(request: &wiremock::Request) -> DateTime<Utc> {
        let body: serde_json::Value =
            serde_json::from_slice(&request.body).expect("search body is JSON");
        let since = body
            .get("createdAfter")
            .and_then(serde_json::Value::as_str)
            .expect("incremental listing sets createdAfter");
        DateTime::parse_from_rfc3339(since)
            .expect("valid timestamp")
            .with_timezone(&Utc)
    }

    /// The first poll only records the start time: no full-library listing (combined mode's
    /// batch pass already does that), and nothing is processed.
    #[tokio::test]
    async fn first_poll_sets_the_watermark_without_listing_the_library() {
        let immich = MockServer::start().await;
        let config = monitor_config(1);
        let bg_ctx = background(&immich, 1);

        let mut state = PollState::new(HashSet::new(), None);
        handle_api_poll(&mut state, &config, &bg_ctx).await;

        assert!(!state.is_first_poll);
        assert!(state.last_poll_time.is_some(), "watermark recorded");
        assert!(state.known_assets.is_empty());
        let requests = immich
            .received_requests()
            .await
            .expect("request recording enabled");
        assert!(requests.is_empty(), "no Immich listing on the first poll");
    }

    /// The container's clock jumps an hour ahead between two polls, so the offset learned from the
    /// last answer is stale. The poll must not be remembered as having run in the future, which
    /// would hide the uploads of the next hour if the following listings fail or it restarts.
    #[tokio::test]
    async fn a_clock_step_does_not_move_the_watermark_into_the_future() {
        let immich = MockServer::start().await;
        let http_date = |time: DateTime<Utc>| time.to_rfc2822().replace("+0000", "GMT");
        let start = Utc::now();
        Mock::given(path("/api/server/ping"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string("pong")
                    .insert_header("Date", http_date(start + TimeDelta::hours(1))),
            )
            .mount(&immich)
            .await;
        Mock::given(path("/api/search/metadata"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "assets": { "items": [] } }))
                    .insert_header("Date", http_date(start)),
            )
            .mount(&immich)
            .await;
        let bg_ctx = background(&immich, 1);
        let api = &bg_ctx.immich_api_provider;
        api.wait_until_ready(5, 1).await.expect("ping answers");
        assert!(api.server_now() > start + TimeDelta::minutes(50));

        let mut state = PollState::new(HashSet::new(), Some(start));
        handle_api_poll(&mut state, &monitor_config(1), &bg_ctx).await;

        let polled = state.last_poll_time.expect("the poll succeeded");
        assert!(polled < start + TimeDelta::minutes(1), "got {polled}");
    }

    /// One user's key fails for hours while the other works: the working key's window moves on,
    /// and the failing key's uploads from the whole time are found once it recovers.
    #[tokio::test]
    async fn a_failing_key_catches_up_without_holding_the_others_back() {
        let immich = MockServer::start().await;
        let route = || Mock::given(path("/api/search/metadata"));
        let empty = serde_json::json!({ "assets": { "items": [] } });
        route()
            .and(wiremock::matchers::header("x-api-key", "good"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&empty))
            .mount(&immich)
            .await;
        route()
            .and(wiremock::matchers::header("x-api-key", "bad"))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(2)
            .mount(&immich)
            .await;
        let upload = Uuid::from_u128(5);
        route()
            .and(wiremock::matchers::header("x-api-key", "bad"))
            .respond_with(search_page(upload, Some("hash"), &Utc::now().to_rfc3339()))
            .mount(&immich)
            .await;
        let mut bg_ctx = background(&immich, 1);
        bg_ctx.immich_api_provider = Arc::new(
            ApiProvider::new(&immich.uri(), &["good".to_owned(), "bad".to_owned()])
                .expect("valid provider"),
        );
        let config = monitor_config(1);
        let failing_since = Utc::now() - TimeDelta::hours(5);
        let mut state = PollState::new(HashSet::new(), Some(failing_since));

        for _ in 0..2_u32 {
            handle_api_poll(&mut state, &config, &bg_ctx).await;
            let resume = resume_point(&state, &HashMap::new()).expect("polled");
            assert!(resume <= failing_since, "a restart must not skip the gap");
        }
        assert!(state.lagging.contains_key(&1));
        handle_api_poll(&mut state, &config, &bg_ctx).await;
        assert!(state.known_assets.contains(&upload));
        assert!(!state.lagging.contains_key(&1));

        let requests = immich.received_requests().await.expect("recorded");
        let cutoffs = |key: &str| -> Vec<DateTime<Utc>> {
            requests
                .iter()
                .filter(|request| {
                    request.url.path() == "/api/search/metadata"
                        && request
                            .headers
                            .get("x-api-key")
                            .is_some_and(|sent| sent == key)
                })
                .map(created_after)
                .collect()
        };
        assert!(cutoffs("bad").iter().all(|since| *since < failing_since));
        let last_good = *cutoffs("good").last().expect("listed");
        assert!(last_good > failing_since + TimeDelta::hours(4));
    }

    /// An empty answer from the model is retried later instead of losing the upload.
    #[tokio::test]
    async fn unusable_answers_are_scheduled_for_a_retry() {
        let immich = MockServer::start().await;
        let bg_ctx = background(&immich, 1);
        let config = MonitorConfig {
            monitor_retry_attempts: 1,
            ..monitor_config(1)
        };
        let asset_id = Uuid::from_u128(3);
        lock(&bg_ctx.unfinished).insert(asset_id, Utc::now());
        let empty = || Err(AnalysisError::EmptyResponse { asset_id });

        record_outcome(&config, &bg_ctx, asset_id, empty());
        assert!(lock(&bg_ctx.retries).contains_key(&asset_id));
        assert!(lock(&bg_ctx.unfinished).contains_key(&asset_id));

        record_outcome(&config, &bg_ctx, asset_id, empty());
        assert!(lock(&bg_ctx.retries).is_empty(), "gave up after one retry");
    }

    /// An upload listed before its thumbnail exists is remembered, the next listing reaches back
    /// to its upload time even though the regular window has moved on, and it is queued once
    /// the thumbnail shows up.
    #[tokio::test]
    async fn uploads_without_a_thumbnail_are_queued_once_it_exists() {
        let immich = MockServer::start().await;
        let asset = Uuid::from_u128(7);
        let uploaded = Utc::now() - TimeDelta::minutes(30);
        let uploaded_iso = uploaded.to_rfc3339();
        Mock::given(method("POST"))
            .and(path("/api/search/metadata"))
            .respond_with(search_page(asset, None, &uploaded_iso))
            .up_to_n_times(1)
            .mount(&immich)
            .await;
        Mock::given(method("POST"))
            .and(path("/api/search/metadata"))
            .respond_with(search_page(asset, Some("hash"), &uploaded_iso))
            .mount(&immich)
            .await;

        let config = monitor_config(1);
        let bg_ctx = background(&immich, 1);
        let mut state = PollState::new(HashSet::new(), Some(Utc::now()));

        handle_api_poll(&mut state, &config, &bg_ctx).await;
        assert!(
            state.pending.contains_key(&asset),
            "waiting for its thumbnail"
        );
        assert!(
            !state.known_assets.contains(&asset),
            "not queued without a thumbnail"
        );

        handle_api_poll(&mut state, &config, &bg_ctx).await;
        assert!(
            state.known_assets.contains(&asset),
            "queued once the thumbnail exists"
        );
        assert!(state.pending.is_empty());

        let searches: Vec<_> = immich
            .received_requests()
            .await
            .expect("request recording enabled")
            .into_iter()
            .filter(|request| request.url.path() == "/api/search/metadata")
            .collect();
        let second = searches.get(1).expect("two listings");
        assert!(
            created_after(second) < uploaded,
            "the second listing must still include the 30-minute-old upload"
        );
    }

    #[test]
    fn pending_assets_leave_when_deleted_or_after_the_wait_limit() {
        let now = Utc::now();
        let deleted = Uuid::from_u128(1);
        let expired = Uuid::from_u128(2);
        let mut state = PollState::new(HashSet::new(), Some(now));
        state.pending.insert(
            deleted,
            PendingThumbnail {
                since: now,
                first_seen: now,
            },
        );
        state.pending.insert(
            expired,
            PendingThumbnail {
                since: now,
                first_seen: now - MAX_PENDING_THUMBNAIL_WAIT - TimeDelta::minutes(1),
            },
        );
        let still_listed = [PendingAsset {
            id: expired,
            created_at: None,
        }];

        // An incomplete listing (a key failed) proves nothing about deletions.
        state.update_pending(&still_listed, false, now, now);
        assert!(state.pending.contains_key(&deleted));
        assert!(
            !state.pending.contains_key(&expired),
            "gave up after the wait limit"
        );

        state.update_pending(&[], true, now, now);
        assert!(state.pending.is_empty(), "no longer listed means deleted");
    }

    /// A restart must resume before anything not finished: the oldest upload waiting for a
    /// thumbnail and the cutoff of every queued or retrying asset.
    #[test]
    fn the_resume_point_is_the_earliest_unfinished_work() {
        let now = Utc::now();
        let mut state = PollState::new(HashSet::new(), None);
        assert_eq!(
            resume_point(&state, &HashMap::new()),
            None,
            "before the first poll"
        );

        state.last_poll_time = Some(now);
        assert_eq!(resume_point(&state, &HashMap::new()), Some(now));

        let queued = now - TimeDelta::minutes(5);
        let unfinished = HashMap::from([(Uuid::from_u128(1), queued)]);
        assert_eq!(resume_point(&state, &unfinished), Some(queued));

        let waiting = now - TimeDelta::hours(1);
        state.pending.insert(
            Uuid::from_u128(2),
            PendingThumbnail {
                since: waiting,
                first_seen: now,
            },
        );
        assert_eq!(resume_point(&state, &unfinished), Some(waiting));
    }

    #[test]
    fn the_resume_point_is_saved_throttled_but_never_late_when_it_moves_back() {
        let dir = std::env::temp_dir().join(format!(
            "immich-analyze-monitor-{}-saver",
            std::process::id()
        ));
        let _: std::io::Result<()> = std::fs::remove_dir_all(&dir);
        let state_dir = Arc::new(StateDir::open(&dir).expect("usable"));
        let mut saver = WatermarkSaver::new(Arc::clone(&state_dir));
        let now = Utc::now();

        let load = || state_dir.load_watermark().expect("readable");
        saver.maybe_save(Some(now));
        assert_eq!(load(), Some(now), "the first point is saved");

        saver.maybe_save(Some(now + TimeDelta::seconds(10)));
        assert_eq!(
            load(),
            Some(now),
            "moving forward waits for the save interval"
        );

        let earlier = now - TimeDelta::minutes(1);
        saver.maybe_save(Some(earlier));
        assert_eq!(load(), Some(earlier), "moving back is saved at once");
    }

    #[test]
    fn listing_cutoff_reaches_back_to_the_oldest_pending_upload() {
        let now = Utc::now();
        let mut state = PollState::new(HashSet::new(), Some(now));
        assert_eq!(
            state.listing_cutoff(now, 10),
            now - TimeDelta::seconds(20) - CLOCK_SLACK
        );

        let uploaded = now - TimeDelta::hours(2);
        state.pending.insert(
            Uuid::from_u128(1),
            PendingThumbnail {
                since: uploaded,
                first_seen: now,
            },
        );
        assert_eq!(
            state.listing_cutoff(now, 10),
            uploaded - TimeDelta::seconds(1)
        );
    }

    #[test]
    fn startup_pending_assets_are_seeded_only_when_recent() {
        let now = Utc::now();
        let recent = Uuid::from_u128(1);
        let old = Uuid::from_u128(2);
        let unknown_age = Uuid::from_u128(3);
        let known = Uuid::from_u128(4);
        let mut state = PollState::new(HashSet::from([known]), Some(now));
        state.seed_pending(
            &[
                PendingAsset {
                    id: recent,
                    created_at: Some(now - TimeDelta::minutes(5)),
                },
                PendingAsset {
                    id: old,
                    created_at: Some(now - TimeDelta::days(30)),
                },
                PendingAsset {
                    id: unknown_age,
                    created_at: None,
                },
                PendingAsset {
                    id: known,
                    created_at: Some(now),
                },
            ],
            now,
        );
        assert_eq!(
            state.pending.keys().copied().collect::<Vec<_>>(),
            vec![recent]
        );
    }

    /// A described asset is skipped after the metadata check, without downloading its thumbnail.
    #[tokio::test]
    async fn skipped_assets_are_not_downloaded() {
        let immich = MockServer::start().await;
        let asset = Uuid::from_u128(9);
        Mock::given(method("GET"))
            .and(path(format!("/api/assets/{asset}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": asset,
                "exifInfo": { "description": "Written by a person" }
            })))
            .mount(&immich)
            .await;
        let bg_ctx = background(&immich, 1);
        let ctx = ProcessingContext::new(
            &bg_ctx.immich_api_provider,
            "describe",
            &bg_ctx.host_manager,
            OverwritePolicy::None,
            false,
            false,
            false,
        );

        let result =
            process_new_asset(&ctx, asset, ThumbnailSize::Thumbnail, &bg_ctx.progress).await;
        assert!(
            matches!(result, Err(AnalysisError::AlreadyProcessed { .. })),
            "a skip is reported like in batch mode: {result:?}"
        );
        assert!(
            !result.as_ref().expect_err("skipped").is_retryable(),
            "and never retried"
        );

        let requests = immich
            .received_requests()
            .await
            .expect("request recording enabled");
        assert!(
            requests
                .iter()
                .all(|request| !request.url.path().ends_with("/thumbnail")),
            "no thumbnail download for a skipped asset"
        );
    }

    /// Monitor mode must start at most `max_concurrent` assets at once, however many are queued.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn monitor_mode_caps_in_flight_assets_at_max_concurrent() {
        let immich = MockServer::start().await;
        // Slow metadata lookups keep every started task "in flight" while we count.
        Mock::given(method("GET"))
            .and(path_regex("^/api/assets/[^/]+$"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(800)))
            .mount(&immich)
            .await;

        let config = monitor_config(2);
        let bg_ctx = background(&immich, config.max_concurrent);

        for id in 1..=6_u128 {
            assert!(spawn_processing(
                &config,
                &bg_ctx,
                Uuid::from_u128(id),
                None
            ));
        }
        tokio::time::sleep(Duration::from_millis(300)).await;

        let started = immich
            .received_requests()
            .await
            .expect("request recording enabled")
            .len();
        assert_eq!(started, 2, "only max_concurrent assets may start at once");
        assert_eq!(
            lock(&bg_ctx.processing_assets).len(),
            6,
            "the rest stay queued"
        );
    }
}
