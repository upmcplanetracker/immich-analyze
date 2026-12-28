//! HTTP API for describing chosen assets on demand (`POST /analyze`).
//!
//! Every request needs the token from `--api-token`. Assets asked for this way go through the same
//! steps as any other, share `--max-concurrent` with the library pass and the monitor (see
//! [`Lane::Request`]), and are finished even when the client goes away.

use crate::{
    args::{Args, OverwritePolicy, ThumbnailSize},
    asset_processing::{analyze_asset, contain_panic, is_skip, outcome_message, prepare_asset},
    config::ProcessingContext,
    error::AnalysisError,
    health::mark_activity,
    host_manager::HostManager,
    immich_api::ApiProvider,
    slots::{Lane, Slots},
    utils::without_secrets,
};
use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::HashSet,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq as _;
use tokio::{
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinHandle,
};
use url::Url;
use uuid::Uuid;

/// Shortest token accepted; a guessable one would let anyone on the network change descriptions.
pub const MIN_TOKEN_LENGTH: usize = 16;

/// Largest request body read. The number of assets is limited on its own.
const MAX_BODY: usize = 1024 * 1024;

/// How long a client may take to send its request body.
const BODY_TIMEOUT: Duration = Duration::from_secs(30);

/// How often an API without work says that it is alive, see [`run_alone`].
const IDLE_CHECK: Duration = Duration::from_secs(30);

/// Body of `POST /analyze`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnalyzeRequest {
    #[serde(default)]
    asset_ids: Vec<Uuid>,
    /// Links to photos copied from Immich. Only the asset ID in them is used.
    #[serde(default)]
    urls: Vec<String>,
    /// Replaces `--overwrite-policy` for this request.
    overwrite_policy: Option<OverwritePolicy>,
    /// `false` answers at once instead of when all assets are done.
    #[serde(default = "yes")]
    wait: bool,
}

const fn yes() -> bool {
    true
}

/// How one asset ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    /// Described; the description is in Immich.
    Analyzed,
    /// Left alone: the overwrite policy keeps the description it has.
    Skipped,
    /// The AI provider permanently refuses this image.
    Blocked,
    /// Already being described for an earlier request.
    InProgress,
    /// Failed; it may be asked for again.
    Error,
}

#[derive(Debug, Serialize)]
struct AssetAnswer {
    asset_id: Uuid,
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl AssetAnswer {
    const fn new(asset_id: Uuid, status: Status) -> Self {
        Self {
            asset_id,
            status,
            description: None,
            error: None,
        }
    }

    const fn with_error(asset_id: Uuid, status: Status, error: String) -> Self {
        Self {
            asset_id,
            status,
            description: None,
            error: Some(error),
        }
    }
}

/// Everything a request needs, shared between requests.
#[derive(Debug)]
pub struct Api {
    immich: Arc<ApiProvider>,
    host_manager: Arc<HostManager>,
    slots: Arc<Slots>,
    token: String,
    max_assets: u32,
    /// One permit for each asset not finished yet.
    queue: Arc<Semaphore>,
    in_progress: Mutex<HashSet<Uuid>>,
    prompt: String,
    overwrite_policy: OverwritePolicy,
    thumbnail_size: ThumbnailSize,
    enrich_prompt: bool,
    tag_limit: usize,
    preserve_human: bool,
    disable_ai_wrapper: bool,
}

impl Api {
    /// Sets the API up from `args`; `None` without `--api-token`.
    #[must_use]
    pub fn from_args(
        args: &Args,
        immich: Arc<ApiProvider>,
        host_manager: Arc<HostManager>,
        slots: Arc<Slots>,
    ) -> Option<Arc<Self>> {
        let token = args.api_token.clone()?;
        Some(Arc::new(Self {
            immich,
            host_manager,
            slots,
            token,
            max_assets: args.api_max_assets,
            queue: Arc::new(Semaphore::new(queue_size(args.api_max_assets))),
            in_progress: Mutex::new(HashSet::new()),
            prompt: args.prompt.clone(),
            overwrite_policy: args.effective_overwrite_policy(),
            thumbnail_size: args.thumbnail_size,
            enrich_prompt: args.enrich_prompt,
            tag_limit: args.limit_tags,
            preserve_human: args.preserve_human,
            disable_ai_wrapper: args.disable_ai_wrapper,
        }))
    }

    fn is_authorized(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split_once(' '))
            .is_some_and(|(scheme, token)| {
                scheme.eq_ignore_ascii_case("bearer")
                    && bool::from(token.trim().as_bytes().ct_eq(self.token.as_bytes()))
            })
    }

    fn lock_in_progress(&self) -> MutexGuard<'_, HashSet<Uuid>> {
        self.in_progress
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Describes one asset and logs how it ended.
    async fn describe(&self, asset_id: Uuid, policy: OverwritePolicy) -> AssetAnswer {
        let _slot = self.slots.acquire(Lane::Request).await;
        mark_activity();
        let started = Instant::now();
        let ctx = ProcessingContext::new(
            &self.immich,
            &self.prompt,
            &self.host_manager,
            policy,
            self.enrich_prompt,
            self.preserve_human,
            self.disable_ai_wrapper,
        )
        .with_tag_limit(self.tag_limit);
        let result = contain_panic(asset_id, async {
            let asset = prepare_asset(&ctx, asset_id, self.thumbnail_size).await?;
            info!(
                "{}",
                rust_i18n::t!(
                    "progress.processing",
                    asset_id = self.immich.asset_label(&asset_id)
                )
            );
            analyze_asset(&ctx, asset).await
        })
        .await;
        let line = outcome_message(
            &self.immich.asset_label(&asset_id),
            result.as_ref().err(),
            started.elapsed(),
        );
        match result {
            Ok(analysis) => {
                info!("{line}");
                AssetAnswer {
                    description: Some(analysis.description),
                    ..AssetAnswer::new(asset_id, Status::Analyzed)
                }
            }
            Err(AnalysisError::AlreadyProcessed { .. }) => {
                info!("{line}");
                AssetAnswer::new(asset_id, Status::Skipped)
            }
            Err(AnalysisError::PermanentlyRejected { reason, .. }) => {
                info!("{line}");
                AssetAnswer::with_error(asset_id, Status::Blocked, reason)
            }
            Err(err) => {
                if is_skip(&err) {
                    warn!("{line}: not in Immich, or no key here can read it");
                } else {
                    error!("{line}");
                }
                // An error from another server can quote a key, as in the log.
                let reason = without_secrets(&err.to_string());
                AssetAnswer::with_error(asset_id, Status::Error, reason)
            }
        }
    }
}

/// Permits of the queue semaphore for `max_assets`, which may be more than one can hold.
fn queue_size(max_assets: u32) -> usize {
    usize::try_from(max_assets)
        .unwrap_or(usize::MAX)
        .min(Semaphore::MAX_PERMITS)
}

/// An asset counted as in progress until this is dropped, also when its task panics.
struct InProgress {
    api: Arc<Api>,
    asset_id: Uuid,
    /// Its place in the queue.
    _place: OwnedSemaphorePermit,
}

impl Drop for InProgress {
    fn drop(&mut self) {
        self.api.lock_in_progress().remove(&self.asset_id);
    }
}

/// An answer other than the results: `{"error": "..."}`.
#[derive(Debug)]
struct Refusal(StatusCode, String);

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let Self(status, message) = self;
        let mut response = (status, Json(json!({ "error": message }))).into_response();
        if status == StatusCode::UNAUTHORIZED {
            response
                .headers_mut()
                .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
        }
        response
    }
}

/// The asset ID in a link to a photo in Immich: the part after `photos` or `assets`, as in
/// `https://immich.example.com/albums/<id>/photos/<id>`.
fn asset_in_link(link: &str) -> Option<Uuid> {
    let url = Url::parse(link.trim()).ok()?;
    let parts: Vec<&str> = url.path_segments()?.collect();
    parts.windows(2).rev().find_map(|pair| match pair {
        ["photos" | "assets", id] => Uuid::parse_str(id).ok(),
        _ => None,
    })
}

/// The assets `request` names, each once, in its order.
fn requested_assets(request: &AnalyzeRequest) -> Result<Vec<Uuid>, String> {
    let mut assets = request.asset_ids.clone();
    for link in &request.urls {
        assets.push(
            asset_in_link(link).ok_or_else(|| {
                format!("No photo in the link {link:?}; expected .../photos/<id>")
            })?,
        );
    }
    let mut seen = HashSet::new();
    assets.retain(|asset| seen.insert(*asset));
    if assets.is_empty() {
        return Err("Name at least one asset in \"asset_ids\" or \"urls\"".to_owned());
    }
    Ok(assets)
}

/// Reads the request's JSON body.
async fn read_request(request: Request) -> Result<AnalyzeRequest, Refusal> {
    let body = tokio::time::timeout(BODY_TIMEOUT, to_bytes(request.into_body(), MAX_BODY))
        .await
        .map_err(|_| {
            Refusal(
                StatusCode::REQUEST_TIMEOUT,
                "The request body took too long".to_owned(),
            )
        })?
        .map_err(|_| {
            Refusal(
                StatusCode::PAYLOAD_TOO_LARGE,
                "The request body is incomplete or larger than 1 MiB".to_owned(),
            )
        })?;
    serde_json::from_slice(&body)
        .map_err(|err| Refusal(StatusCode::BAD_REQUEST, format!("Invalid request: {err}")))
}

/// `POST /analyze`.
async fn analyze(State(api): State<Arc<Api>>, request: Request) -> Result<Response, Refusal> {
    if !api.is_authorized(request.headers()) {
        warn!("HTTP API: refused a request without the right token");
        return Err(Refusal(
            StatusCode::UNAUTHORIZED,
            "Missing or wrong token".to_owned(),
        ));
    }
    let asked = read_request(request).await?;
    let assets =
        requested_assets(&asked).map_err(|message| Refusal(StatusCode::BAD_REQUEST, message))?;
    let policy = asked.overwrite_policy.unwrap_or(api.overwrite_policy);
    if api.disable_ai_wrapper && policy == OverwritePolicy::MissingAi {
        return Err(Refusal(
            StatusCode::BAD_REQUEST,
            "overwrite_policy missing-ai does not work without the [AI] markers".to_owned(),
        ));
    }
    let started = start_all(&api, assets, policy)?;
    info!("HTTP API: {} asset(s) asked for", started.len());
    if !asked.wait {
        let accepted: Vec<Uuid> = started.iter().map(|(asset_id, _)| *asset_id).collect();
        return Ok((StatusCode::ACCEPTED, Json(json!({ "accepted": accepted }))).into_response());
    }

    let mut results = Vec::with_capacity(started.len());
    for (asset_id, work) in started {
        results.push(match work {
            None => AssetAnswer::new(asset_id, Status::InProgress),
            Some(task) => task.await.unwrap_or_else(|_| {
                AssetAnswer::with_error(asset_id, Status::Error, "The work was stopped".to_owned())
            }),
        });
    }
    Ok(Json(json!({ "results": results })).into_response())
}

/// An asset and the task describing it; `None` when an earlier request is still at it.
type Started = (Uuid, Option<JoinHandle<AssetAnswer>>);

/// Starts describing `assets`, or none of them when there is no room for all.
fn start_all(
    api: &Arc<Api>,
    assets: Vec<Uuid>,
    policy: OverwritePolicy,
) -> Result<Vec<Started>, Refusal> {
    let count = u32::try_from(assets.len()).unwrap_or(u32::MAX);
    if count > api.max_assets {
        return Err(Refusal(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("{count} assets asked for; at most {}", api.max_assets),
        ));
    }
    let mut places = Arc::clone(&api.queue)
        .try_acquire_many_owned(count)
        .map_err(|_| {
            Refusal(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many assets are waiting; try again later".to_owned(),
            )
        })?;
    let started = assets
        .into_iter()
        .map(|asset_id| {
            // There is a place for each asset, so `split` always finds one.
            let work = places
                .split(1)
                .and_then(|place| start(api, asset_id, policy, place));
            (asset_id, work)
        })
        .collect();
    drop(places);
    Ok(started)
}

/// Starts describing `asset_id` in a task of its own, so that it is finished even if the client
/// hangs up. `None` when an earlier request is still at it.
fn start(
    api: &Arc<Api>,
    asset_id: Uuid,
    policy: OverwritePolicy,
    place: OwnedSemaphorePermit,
) -> Option<JoinHandle<AssetAnswer>> {
    if !api.lock_in_progress().insert(asset_id) {
        return None;
    }
    let guard = InProgress {
        api: Arc::clone(api),
        asset_id,
        _place: place,
    };
    Some(tokio::spawn(async move {
        let answer = guard.api.describe(asset_id, policy).await;
        drop(guard);
        answer
    }))
}

/// Opens the address the API listens on.
///
/// # Errors
/// The address and the reason when it cannot be used.
pub async fn bind(address: SocketAddr) -> Result<TcpListener, String> {
    TcpListener::bind(address)
        .await
        .map_err(|err| format!("Cannot open the HTTP API on {address}: {err}"))
}

/// Answers requests on `listener` until dropped.
///
/// # Errors
/// When the server stops, which it does not do on its own.
pub async fn serve(listener: TcpListener, api: Arc<Api>) -> io::Result<()> {
    if let Ok(address) = listener.local_addr() {
        info!("HTTP API: listening on {address} (POST /analyze)");
    }
    let router = Router::new()
        .route("/analyze", post(analyze))
        .fallback(|| async {
            Refusal(
                StatusCode::NOT_FOUND,
                "Unknown address; use POST /analyze".to_owned(),
            )
        })
        .with_state(api);
    axum::serve(listener, router).await
}

/// Like [`serve`], for `--api`, where nothing else shows that the app is alive: while no asset is
/// being worked on, that is marked here. With work under way, the work has to show it.
///
/// # Errors
/// See [`serve`].
pub async fn run_alone(listener: TcpListener, api: Arc<Api>) -> io::Result<()> {
    let waiting = Arc::clone(&api);
    tokio::select! {
        stopped = serve(listener, api) => stopped,
        () = async move {
            loop {
                if waiting.lock_in_progress().is_empty() {
                    mark_activity();
                }
                tokio::time::sleep(IDLE_CHECK).await;
            }
        } => Ok(()),
    }
}
