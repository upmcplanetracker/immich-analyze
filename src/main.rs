#![warn(non_ascii_idents)]

use clap::Parser as _;
use immich_analyze::{
    api::{self, Api},
    args::{Args, OverwritePolicy},
    asset_processing::{BATCH_RETRY_WAITS, display_results, process_assets_with_retry_rounds},
    circuit_breaker::BreakerConfig,
    config::MonitorConfig,
    health, heartbeat,
    host_manager::HostManager,
    immich_api::{ApiProvider, AssetRef},
    monitor::{self, StartState},
    notify,
    progress::format_duration,
    slots::Slots,
    state::{Checkpoint, StateDir, needs_checkpoint, pass_fingerprint},
    utils::{default_headers, format_error_chain, hide_in_logs, init_logger, validate_args},
};
use log::{error, info, warn};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};

use std::{error::Error, fs::File, num::NonZeroU32, process::ExitCode, sync::Arc, time::Duration};

rust_i18n::i18n!("locales", fallback = "en");

#[tokio::main]
async fn main() -> ExitCode {
    // Timestamped logging for everything, including the reason the app stops: returning an error
    // from `main` would print it past the logger, which masks keys.
    init_logger();
    match start().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            error!("{err}");
            ExitCode::FAILURE
        }
    }
}

/// Reads the settings and runs the app until it is done or told to stop.
async fn start() -> Result<(), Box<dyn Error>> {
    let mut args = Args::parse();
    args.normalize();
    hide_in_logs(
        args.immich_api_keys
            .iter()
            .chain(&args.api_key)
            .chain(&args.api_token),
    );

    validate_args(&args)?;

    // Installed before any work starts, in every mode. The process usually runs as PID 1 in
    // its container, where SIGTERM without a handler is ignored and `podman stop` has to wait
    // for its timeout and kill it.
    let mut sigterm = signal(SignalKind::terminate())?;
    let mut sigint = signal(SignalKind::interrupt())?;

    // Start health check HTTP server for Docker HEALTHCHECK
    let health_port = args.health_port;
    let stale_after = health::stale_after(args.timeout.max(args.immich_timeout));
    tokio::spawn(async move {
        health::start_health_server(health_port, stale_after).await;
    });

    // Dropping `run` on a signal stops batch, monitor and combined mode alike: in-flight AI
    // requests are abandoned, and a description update is a single request, so no asset is
    // left half-written.
    let stopped_by = tokio::select! {
        result = run(&args) => return result,
        _ = sigterm.recv() => "SIGTERM",
        _ = sigint.recv() => "SIGINT",
    };
    info!(
        "{}",
        rust_i18n::t!("monitor.stop_signal_received", signal = stopped_by)
    );
    info!("{}", rust_i18n::t!("monitor.stopping_monitoring"));
    Ok(())
}

/// What survives a restart: the state directory and, for an overwrite-all pass, its
/// checkpoint. Both `None` without `--state-dir`.
struct Persistence {
    state_dir: Option<Arc<StateDir>>,
    checkpoint: Option<Arc<Checkpoint>>,
    /// Keeps a second instance out of the state directory while this one runs.
    lock: Option<File>,
}

/// First wait before the startup model check is repeated; doubles from there.
const MODEL_CHECK_WAIT: Duration = Duration::from_secs(5);

/// First wait before a failed Immich request is sent again; doubles from there.
const IMMICH_RETRY_BASE: Duration = Duration::from_secs(2);

/// Opens `--state-dir` (failing fast when it is unusable) and, for policy `all`, the pass
/// checkpoint. Without a state directory, warns about what a restart would cost.
fn open_persistence(args: &Args) -> Result<Persistence, Box<dyn Error>> {
    let Some(dir) = &args.state_dir else {
        if args.monitor {
            warn!(
                "No IMMICH_ANALYZE_STATE_DIR: in monitor mode, uploads made while the app is stopped (and assets still queued when it stops) are not picked up after a restart. Set it, or use combined mode"
            );
        }
        if needs_checkpoint(args) && !args.monitor {
            warn!(
                "No IMMICH_ANALYZE_STATE_DIR: with overwrite policy 'all', a restart starts the pass over the whole library from the beginning. Set it to resume instead"
            );
        }
        return Ok(Persistence {
            state_dir: None,
            checkpoint: None,
            lock: None,
        });
    };
    let state_dir = StateDir::open(dir)
        .map_err(|err| format!("Cannot use state directory {}: {err}", dir.display()))?;
    let lock = state_dir
        .lock()
        .map_err(|err| format!("Cannot use state directory {}: {err}", dir.display()))?;
    info!("State directory: {}", state_dir.path().display());
    let checkpoint = if needs_checkpoint(args) {
        let checkpoint = state_dir
            .open_checkpoint(&pass_fingerprint(args))
            .map_err(|err| format!("Cannot open the overwrite-all checkpoint: {err}"))?;
        if !checkpoint.is_empty() {
            info!(
                "Resuming the overwrite-all pass: {} asset(s) already rewritten are skipped. Delete {} to start the pass over",
                checkpoint.len(),
                checkpoint.path().display()
            );
        }
        Some(Arc::new(checkpoint))
    } else {
        None
    };
    Ok(Persistence {
        state_dir: Some(Arc::new(state_dir)),
        checkpoint,
        lock,
    })
}

/// Connects to Immich and the AI hosts, then runs the selected mode.
async fn run(args: &Args) -> Result<(), Box<dyn Error>> {
    let mut persistence = open_persistence(args)?;
    let _lock = persistence.lock.take();
    // Opened first, so that a port in use is reported right away. Requests made before
    // everything is ready wait.
    let api_listener = if args.api_token.is_some() && (args.api || args.monitor || args.combined) {
        Some(api::bind(args.api_bind).await?)
    } else {
        None
    };
    let immich_api_provider = {
        let api_url = args
            .immich_api_url
            .as_ref()
            .ok_or("IMMICH_API_URL required. Set via --immich-api-url or IMMICH_API_URL env var")?;
        if args.immich_api_keys.is_empty() {
            return Err("IMMICH_API_KEY required. Set via --immich-api-keys or IMMICH_API_KEY env var (comma-separated for multiple keys)".into());
        }
        let mut provider = ApiProvider::with_timeout(
            api_url,
            &args.immich_api_keys,
            Duration::from_secs(args.immich_timeout),
        )?
        .with_transient_retries(IMMICH_RETRY_BASE);
        if args.wait_for_smart_search {
            provider = provider
                .with_smart_search_wait(Duration::from_secs(args.smart_search_poll_interval));
        }
        if !args.no_wait_for_immich {
            let timeout_display = if args.wait_timeout == 0 {
                "∞".to_owned()
            } else {
                args.wait_timeout.to_string()
            };
            info!(
                "{}",
                rust_i18n::t!("main.waiting_for_immich", timeout = timeout_display)
            );
            provider
                .wait_until_ready(args.wait_timeout, args.wait_retry_interval)
                .await?;
            info!("{}", rust_i18n::t!("main.immich_ready"));
        }
        info!(
            "{}",
            rust_i18n::t!(
                "main.immich_api_connected",
                api_url = api_url,
                key_count = args.immich_api_keys.len().to_string()
            )
        );
        provider.detect_version().await;
        provider.resolve_key_names().await;
        provider.check_key_permissions().await?;
        provider.check_smart_search_wait().await;
        if args.immich_notifications && !args.monitor {
            notify::log_notification_setup(&provider);
        }
        Arc::new(provider)
    };

    // Waiting for an AI host below can take a while; uploads made meanwhile count as new.
    let connected_at = immich_api_provider.server_now();

    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(args.timeout))
        .default_headers(default_headers())
        .build()?;
    // Zero would hammer a host that refuses connections as fast as the CPU allows.
    let retry_delay = Duration::from_secs(args.retry_delay_seconds.max(1));
    let host_manager = Arc::new(
        HostManager::new(
            args.hosts.clone(),
            args.interface,
            http_client,
            args.model_name.clone(),
            args.timeout,
            NonZeroU32::new(args.max_retries),
            retry_delay,
            Duration::from_secs(args.unavailable_duration),
            args.api_key.clone(),
            args.max_image_size,
        )
        .with_breaker_config(BreakerConfig {
            failure_threshold: args.breaker_failure_threshold,
            base_cooldown: Duration::from_secs(args.unavailable_duration),
            max_cooldown: Duration::from_secs(args.breaker_max_cooldown).max(retry_delay),
            rate_limit_backoff: retry_delay,
        }),
    );

    if !args.no_preflight_model_check
        && let Err(err) = host_manager.wait_for_model(MODEL_CHECK_WAIT).await
    {
        let message = rust_i18n::t!(
            "error.model_preflight_check_failed",
            error = err.user_message()
        );
        return Err(message.into());
    }

    // Everything that analyzes assets shares these.
    let slots = Slots::new(args.max_concurrent);
    if let Some(listener) = api_listener
        && let Some(api) = Api::from_args(
            args,
            Arc::clone(&immich_api_provider),
            Arc::clone(&host_manager),
            Arc::clone(&slots),
        )
    {
        if args.api {
            return run_api_mode(args, listener, api).await;
        }
        tokio::spawn(async move {
            if let Err(err) = api::serve(listener, api).await {
                error!("The HTTP API stopped: {err}");
            }
        });
    }

    if args.combined {
        run_combined_mode(args, immich_api_provider, host_manager, persistence, slots).await
    } else if args.monitor {
        // Resume where the last run left off. A point ahead of Immich's clock (its clock was
        // set back) would skip uploads, so it is capped at Immich's "now".
        let watermark = persistence
            .state_dir
            .as_ref()
            .map(|state| state.load_watermark())
            .transpose()
            .map_err(|err| format!("Cannot read the monitor's saved resume point: {err}"))?
            .flatten()
            .map(|saved| saved.min(immich_api_provider.server_now()));
        if let Some(resume) = watermark {
            info!(
                "Resuming the monitor from {}: uploads since then are checked again",
                resume
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S %:z")
            );
        } else {
            info!(
                "Watching for assets uploaded after {}",
                connected_at
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S %:z")
            );
        }
        let start = StartState {
            watermark: watermark.or(Some(connected_at)),
            state_dir: persistence.state_dir,
            checkpoint: persistence.checkpoint,
            slots: Some(slots),
            ..StartState::default()
        };
        run_monitor_mode(args, immich_api_provider, host_manager, start).await;
        Ok(())
    } else {
        let assets = immich_api_provider
            .list_library(args.effective_overwrite_policy())
            .await?
            .assets;
        run_batch_mode(
            args,
            &immich_api_provider,
            host_manager,
            assets,
            None,
            persistence.checkpoint,
        )
        .await;
        Ok(())
    }
}

/// Describes only what is asked for over HTTP.
async fn run_api_mode(
    args: &Args,
    listener: TcpListener,
    api: Arc<Api>,
) -> Result<(), Box<dyn Error>> {
    log_overwrite_policy(args);
    if let Some(after) = MonitorConfig::from_args(args).log_heartbeat {
        tokio::spawn(heartbeat::run(after, || {
            "HTTP API: heartbeat: waiting for requests or working on them".to_owned()
        }));
    }
    Ok(api::run_alone(listener, api).await?)
}

/// Lists the library once, then processes it in the background while monitoring new uploads.
///
/// The monitor starts from the moment just before that listing and knows every listed asset,
/// so nothing uploaded meanwhile is missed and nothing is analyzed twice. Batch and monitor
/// share one `--max-concurrent` limit and take turns when both have work, so a burst of
/// uploads cannot freeze the batch pass.
async fn run_combined_mode(
    args: &Args,
    immich_api_provider: Arc<ApiProvider>,
    host_manager: Arc<HostManager>,
    persistence: Persistence,
    slots: Arc<Slots>,
) -> Result<(), Box<dyn Error>> {
    info!("{}", rust_i18n::t!("main.combined_mode_activated"));
    // On Immich's clock, which stamps the `createdAt` the monitor compares against. The batch
    // listing below covers everything before this point, so a saved resume point is not
    // needed here (combined mode still saves one, for a later switch to monitor mode).
    let started = immich_api_provider.server_now();
    let listing = immich_api_provider
        .list_library(args.effective_overwrite_policy())
        .await?;
    let checkpoint = persistence.checkpoint;
    let start = StartState {
        known_assets: listing.assets.iter().map(|asset| asset.id).collect(),
        watermark: Some(started),
        pending: listing.pending,
        slots: Some(Arc::clone(&slots)),
        state_dir: persistence.state_dir,
        checkpoint: checkpoint.clone(),
    };

    let mut batch_handle = {
        let args_clone = args.clone();
        let immich_api_provider_clone = Arc::clone(&immich_api_provider);
        let host_manager_clone = Arc::clone(&host_manager);
        let assets = listing.assets;
        tokio::spawn(async move {
            info!("{}", rust_i18n::t!("main.processing_existing_images"));
            run_batch_mode(
                &args_clone,
                &immich_api_provider_clone,
                host_manager_clone,
                assets,
                Some(slots),
                checkpoint,
            )
            .await;
            info!("{}", rust_i18n::t!("main.batch_mode_completed"));
            // The results dump above is the last thing the batch pass logs; say the container
            // keeps going, so a quiet log does not look stuck.
            info!(
                "{}",
                rust_i18n::t!(
                    "monitor.still_watching",
                    interval = format_duration(Duration::from_secs(u64::from(
                        args_clone.api_poll_interval
                    )))
                )
            );
        })
    };
    info!(
        "{}",
        rust_i18n::t!("main.monitor_mode_started_in_background")
    );
    // The monitor never returns, so the batch task has to be watched alongside it: if it dies,
    // stop with an error and let the restart policy resume the pass. Monitoring on without it
    // would look healthy while the library stays undescribed.
    let monitoring = run_monitor_mode(args, immich_api_provider, host_manager, start);
    tokio::pin!(monitoring);
    tokio::select! {
        () = &mut monitoring => return Ok(()),
        finished = &mut batch_handle => if let Err(err) = finished {
            let message =
                rust_i18n::t!("error.batch_mode_failed", error = format_error_chain(&err));
            return Err(message.into());
        },
    }
    monitoring.await;
    Ok(())
}

async fn run_monitor_mode(
    args: &Args,
    immich_api_provider: Arc<ApiProvider>,
    host_manager: Arc<HostManager>,
    start: StartState,
) {
    info!("{}", rust_i18n::t!("main.monitor_mode_activated"));
    log_overwrite_policy(args);
    let monitor_config = MonitorConfig::from_args(args);
    monitor::run(
        immich_api_provider,
        &args.prompt,
        &monitor_config,
        host_manager,
        start,
    )
    .await;
}

fn log_overwrite_policy(args: &Args) {
    match args.effective_overwrite_policy() {
        OverwritePolicy::All => info!("{}", rust_i18n::t!("main.ignore_existing_enabled")),
        OverwritePolicy::MissingAi => info!("{}", rust_i18n::t!("main.missing_ai_enabled")),
        OverwritePolicy::None => {}
    }
}

async fn run_batch_mode(
    args: &Args,
    immich_api_provider: &ApiProvider,
    host_manager: Arc<HostManager>,
    assets: Vec<AssetRef>,
    slots: Option<Arc<Slots>>,
    checkpoint: Option<Arc<Checkpoint>>,
) {
    info!(
        "{}",
        rust_i18n::t!("main.images_to_process", count = assets.len().to_string())
    );
    info!(
        "{}",
        rust_i18n::t!("main.model_name", name = args.model_name)
    );
    info!(
        "{}",
        rust_i18n::t!(
            "main.max_concurrent",
            count = args.max_concurrent.to_string()
        )
    );
    info!(
        "{}",
        rust_i18n::t!("main.timeout", seconds = args.timeout.to_string())
    );
    // In combined mode (`slots` is shared with the monitor) the monitor already logged it.
    if slots.is_none() {
        log_overwrite_policy(args);
    }

    let started = std::time::Instant::now();
    let results = process_assets_with_retry_rounds(
        assets,
        immich_api_provider,
        args,
        host_manager,
        slots,
        checkpoint,
        &BATCH_RETRY_WAITS,
    )
    .await;

    if !args.no_final_output {
        display_results(&results, args.max_concurrent > 1, immich_api_provider);
    }
    if args.immich_notifications {
        notify::send_batch_notifications(&results, immich_api_provider, started.elapsed()).await;
    }
}
