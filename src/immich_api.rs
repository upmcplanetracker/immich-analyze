use crate::{
    args::{OverwritePolicy, ThumbnailSize},
    circuit_breaker::exponential,
    error::{AnalysisError, Subject},
    health::{mark_activity, sleep_with_heartbeat},
    smart_search::{Pause, Work, jobs_left},
    utils::{closest_name, default_headers, excerpt, format_error_chain, without_login},
};
use bytes::Bytes;
use chrono::{DateTime, TimeDelta, Utc};
use log::{debug, error, info, warn};
use reqwest::{
    Client, Method, RequestBuilder, Response, StatusCode,
    header::{CONTENT_TYPE, DATE, HeaderValue},
    redirect,
};
use serde::{Deserialize, Deserializer, de::DeserializeOwned};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};
use url::Url;
use uuid::Uuid;

/// Reads an optional field, treating a value of an unexpected type or range as absent.
///
/// Immich copies EXIF data from the files, so odd values (a rating of 255, a text ISO) reach the
/// API. They only feed the prompt and must not make the whole asset, or a listing page of 1000
/// assets, unreadable.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

/// Like [`lenient`] for a list: unreadable entries are left out.
fn lenient_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    let Value::Array(entries) = value else {
        return Ok(Vec::new());
    };
    Ok(entries
        .into_iter()
        .filter_map(|entry| serde_json::from_value(entry).ok())
        .collect())
}

/// Reads a text field that Immich may send as `null` (names, from Immich 4) as an empty string.
fn null_as_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

/// Tells a field that is there but `null` (`Some(Value::Null)`) from one that is missing.
fn present<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Reference to an asset with minimal metadata needed for processing.
#[derive(Debug, Clone)]
pub struct AssetRef {
    /// Unique identifier of the asset (UUID)
    pub id: Uuid,
}

/// Internal response structure for asset metadata.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetResponse {
    pub id: String,
    /// Immich user ID of the asset's owner (present in search results and asset lookups).
    #[serde(default, deserialize_with = "lenient")]
    pub owner_id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub exif_info: Option<ExifInfo>,
    #[serde(default)]
    pub thumbhash: Option<String>,
    /// `timeline`, `archive`, `hidden` or `locked` (absent on older servers).
    #[serde(default, deserialize_with = "lenient")]
    pub visibility: Option<String>,
    /// When the asset was uploaded to Immich (Immich ≥ 1.142; absent on older servers).
    #[serde(default, deserialize_with = "lenient")]
    pub created_at: Option<String>,
}

/// An asset listed before Immich generated its thumbnail, see [`AssetListing::pending`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingAsset {
    pub id: Uuid,
    /// Upload time, when the server reports it.
    pub created_at: Option<DateTime<Utc>>,
}

/// One album from `GET /api/albums` (only the fields used).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AlbumInfo {
    id: Uuid,
    #[serde(default, deserialize_with = "null_as_empty")]
    album_name: String,
}

/// Person info from Immich API (subset of `PersonWithFacesResponseDto`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersonInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default, deserialize_with = "lenient")]
    pub birth_date: Option<String>,
}

/// Tag info from Immich API (subset of `TagResponseDto`).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagInfo {
    pub value: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExifInfo {
    /// Strict on purpose: a description that cannot be read must fail the lookup, because
    /// treating it as "no description" would overwrite it.
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub city: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub state: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub country: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub make: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub model: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub date_time_original: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub lens_model: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub exposure_time: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub f_number: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    pub focal_length: Option<f64>,
    #[serde(default, deserialize_with = "lenient")]
    pub iso: Option<u32>,
    #[serde(default, deserialize_with = "lenient")]
    pub rating: Option<i8>,
    #[serde(default, deserialize_with = "lenient")]
    pub time_zone: Option<String>,
}

/// Response wrapper for full asset metadata including file creation date and EXIF info.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssetMetadata {
    /// Checked against the requested asset by [`ApiProvider::get_asset_metadata`].
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub original_file_name: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub r#type: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub file_created_at: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub local_date_time: Option<String>,
    #[serde(default, deserialize_with = "lenient")]
    pub height: Option<i32>,
    #[serde(default, deserialize_with = "lenient")]
    pub width: Option<i32>,
    #[serde(default, deserialize_with = "lenient")]
    pub original_mime_type: Option<String>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub people: Vec<PersonInfo>,
    #[serde(default, deserialize_with = "lenient_list")]
    pub tags: Vec<TagInfo>,
    #[serde(default)]
    pub exif_info: Option<ExifInfo>,
}

impl AssetMetadata {
    /// The asset's description, if it is set and non-empty.
    #[must_use]
    pub fn description(&self) -> Option<&str> {
        self.exif_info
            .as_ref()
            .and_then(|exif| exif.description.as_deref())
            .filter(|desc| !desc.is_empty())
    }
}

/// Result of listing assets across every configured API key.
#[derive(Debug, Clone, Default)]
pub struct AssetListing {
    /// De-duplicated assets, in the order the keys listed them.
    pub assets: Vec<AssetRef>,
    /// Indices of the keys whose listing failed. Their assets are missing from `assets`.
    pub failed_keys: Vec<usize>,
    /// Assets listed without a generated thumbnail yet (no `thumbhash`), de-duplicated and
    /// excluding any asset another key listed with a thumbnail. Immich generates thumbnails in
    /// a job queue after the upload, so these usually become analyzable a little later.
    pub pending: Vec<PendingAsset>,
}

/// Response wrapper for paginated search results.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssetSearchResponse {
    assets: AssetSearchResult,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AssetSearchResult {
    /// Parsed one by one, so an unreadable entry costs that asset and not the whole listing.
    items: Vec<Value>,
    #[serde(default)]
    next_page: Option<Value>,
    /// Missing before Immich 3.2, which introduced cursors; `null` on the last page.
    #[serde(default, deserialize_with = "present")]
    next_cursor: Option<Value>,
}

/// Which assets a listing returns.
#[derive(Debug, Clone, Copy)]
struct Selection<'a> {
    /// Only assets uploaded since this ISO 8601 time.
    since: Option<&'a str>,
    /// Only assets this overwrite policy would analyze, going by their description. Needs an
    /// Immich that lists by cursor; older ones return every asset.
    needed_by: OverwritePolicy,
    /// Only assets in this album.
    album: Option<Uuid>,
    /// Only assets taken from this ISO 8601 time on, and up to this one.
    taken: (Option<&'a str>, Option<&'a str>),
}

impl<'a> Selection<'a> {
    /// Every asset uploaded since `since` that `needed_by` would analyze.
    const fn uploaded(since: Option<&'a str>, needed_by: OverwritePolicy) -> Self {
        Self {
            since,
            needed_by,
            album: None,
            taken: (None, None),
        }
    }

    /// Whether this is only a part of the library, chosen by album or by date taken.
    const fn is_part(&self) -> bool {
        self.album.is_some() || self.taken.0.is_some() || self.taken.1.is_some()
    }
}

/// The search conditions, one of which holds for every description `policy` would analyze;
/// `None` when it analyzes every asset.
///
/// This only saves looking at each asset. Whether one is analyzed is still decided by
/// [`crate::utils::check_overwrite_policy`], so conditions may match too much, never too little.
fn description_conditions(policy: OverwritePolicy) -> Option<Value> {
    // Immich up to 4 stores "no description" as an empty string and plans `null` for 5.
    let none = serde_json::json!({ "description": { "eq": null } });
    let empty = serde_json::json!({ "description": { "eq": "" } });
    match policy {
        OverwritePolicy::All => None,
        OverwritePolicy::None => Some(serde_json::json!([none, empty])),
        OverwritePolicy::MissingAi => {
            // A block needs both ends; text cut off at either one is analyzed again.
            let no_start = serde_json::json!({ "description": { "notLike": "[AI]" } });
            let no_end = serde_json::json!({ "description": { "notLike": "[/AI]" } });
            Some(serde_json::json!([none, empty, no_start, no_end]))
        }
    }
}

/// Where the next page of a listing starts.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PagePosition {
    /// Page number, the only way before Immich 3.2. The server skips `(page - 1) * size` assets,
    /// so assets deleted while the listing runs move others onto a page already read.
    Number(usize),
    /// Where the cursor points (`None`: from the start). From Immich 4 on that is an asset, so
    /// deletions change nothing; in 3.2 to 3.4 it is an offset, as with page numbers.
    Cursor(Option<String>),
}

impl PagePosition {
    /// The body of the `POST /api/search/metadata` request for this page.
    ///
    /// The two ways cannot be mixed: with a cursor, Immich takes conditions only in `filter`.
    /// That form lists trashed assets too unless told otherwise.
    fn search_body(&self, selection: Selection<'_>) -> Value {
        let mut body = serde_json::json!({ "size": ApiProvider::PAGE_SIZE, "withExif": true });
        let Some(fields) = body.as_object_mut() else {
            return body;
        };
        match self {
            Self::Number(page) => {
                fields.insert("page".to_owned(), (*page).into());
                if let Some(cutoff) = selection.since {
                    fields.insert("createdAfter".to_owned(), cutoff.into());
                }
                if let Some(album) = selection.album {
                    fields.insert("albumIds".to_owned(), serde_json::json!([album]));
                }
                if let Some(from) = selection.taken.0 {
                    fields.insert("takenAfter".to_owned(), from.into());
                }
                if let Some(to) = selection.taken.1 {
                    fields.insert("takenBefore".to_owned(), to.into());
                }
            }
            Self::Cursor(cursor) => {
                let mut filter = serde_json::json!({ "trashedAt": { "eq": null } });
                if let Some(conditions) = filter.as_object_mut() {
                    if let Some(cutoff) = selection.since {
                        conditions
                            .insert("createdAt".to_owned(), serde_json::json!({ "gte": cutoff }));
                    }
                    if let Some(album) = selection.album {
                        conditions
                            .insert("albumIds".to_owned(), serde_json::json!({ "any": [album] }));
                    }
                    let bounds: serde_json::Map<String, Value> =
                        [("gte", selection.taken.0), ("lte", selection.taken.1)]
                            .into_iter()
                            .filter_map(|(bound, time)| Some((bound.to_owned(), time?.into())))
                            .collect();
                    if !bounds.is_empty() {
                        conditions.insert("takenAt".to_owned(), bounds.into());
                    }
                    if let Some(any_of) = description_conditions(selection.needed_by) {
                        conditions.insert("or".to_owned(), any_of);
                    }
                }
                fields.insert("filter".to_owned(), filter);
                if let Some(token) = cursor {
                    fields.insert("cursor".to_owned(), token.as_str().into());
                }
            }
        }
        body
    }
}

/// Where to send per-asset requests first.
///
/// Immich answers a key that cannot see an asset with `400 Not found or no asset.<perm> access`,
/// so trying keys in a fixed order wastes requests on every asset owned by user #2 and onward,
/// and treating the first such answer as final skips those assets entirely.
#[derive(Debug, Default)]
struct KeyRouting {
    /// Asset → what the listings told us about it.
    assets: HashMap<Uuid, AssetRoute>,
    /// Immich user ID → index of the key that belongs to that user.
    ///
    /// Learned from `GET /api/users/me`, from complete listings that contain a single owner, and
    /// from successful writes (only the owner's key can update an asset, partner/shared access
    /// is read-only).
    user_keys: HashMap<Uuid, usize>,
}

#[derive(Debug, Clone, Copy)]
struct AssetRoute {
    /// Owner user ID, when Immich reported one.
    owner: Option<Uuid>,
    /// Index of the first key whose listing contained the asset.
    first_key: usize,
}

impl KeyRouting {
    fn preferred_key(&self, asset_id: &Uuid) -> Option<usize> {
        let route = self.assets.get(asset_id)?;
        route
            .owner
            .and_then(|owner| self.user_keys.get(&owner).copied())
            .or(Some(route.first_key))
    }
}

/// Failures collected while a per-asset request was tried with each key.
#[derive(Debug, Default)]
struct KeyFailures {
    /// The most significant failure so far, with its rank.
    worst: Option<(u8, AnalysisError)>,
    attempts: usize,
    not_found: usize,
    /// The HTTP method itself was refused, see [`refuses_method`].
    method_refused: bool,
}

impl KeyFailures {
    /// Records one key's failure.
    ///
    /// Ranking keeps a transient failure (5xx, 429, connection error) from being hidden by
    /// another key's "not found": the former is retryable, the latter is not.
    fn record(&mut self, error: AnalysisError, not_found: bool) {
        self.attempts = self.attempts.saturating_add(1);
        if not_found {
            self.not_found = self.not_found.saturating_add(1);
        }
        let rank = if error.is_retryable() {
            3
        } else if matches!(
            &error,
            AnalysisError::HttpError { status, .. }
                if *status == StatusCode::UNAUTHORIZED || *status == StatusCode::FORBIDDEN
        ) {
            2
        } else {
            u8::from(!not_found)
        };
        if self.worst.as_ref().is_none_or(|(worst, _)| rank > *worst) {
            self.worst = Some((rank, error));
        }
    }

    /// `true` when every key answered "not found".
    const fn all_not_found(&self) -> bool {
        self.attempts > 0 && self.not_found == self.attempts
    }

    /// The failure worth reporting (the owner key's, unless another key's was more significant).
    fn into_error(self, asset_id: Uuid) -> AnalysisError {
        self.worst.map_or_else(
            || AnalysisError::ImmichConnectionError {
                asset_id: Some(asset_id),
                error: "No API keys available".to_owned(),
            },
            |(_, error)| error,
        )
    }

    /// Like [`Self::into_error`], but reports [`AnalysisError::AssetNotFound`] when every key
    /// answered "not found" — use for lookups where that is a definitive answer.
    fn into_lookup_error(self, asset_id: Uuid) -> AnalysisError {
        if self.all_not_found() {
            AnalysisError::AssetNotFound { asset_id }
        } else {
            self.into_error(asset_id)
        }
    }
}

/// Assets one key listed, with their owners.
struct KeyListing {
    assets: Vec<(Uuid, Option<Uuid>)>,
    /// Assets without a generated thumbnail yet.
    pending: Vec<PendingAsset>,
}

/// Immich's "not found" answers: the 400 its access checks return for an asset the key cannot
/// see (`Not found or no asset.read access`), or a 404 about the asset.
fn is_not_found(status: StatusCode, body: &str) -> bool {
    (status == StatusCode::NOT_FOUND && !is_unserved(status, body))
        || (status == StatusCode::BAD_REQUEST && body.contains("Not found"))
}

/// Whether a 404 says that nothing serves Immich's API right now, rather than that an asset is
/// gone.
///
/// In maintenance mode Immich answers `Cannot GET /api/assets/…` for every asset while its ping
/// still works, and a reverse proxy answers with a page of its own while the container is down.
/// Taken for "not found", either would skip the rest of the library without a word.
fn is_unserved(status: StatusCode, body: &str) -> bool {
    status == StatusCode::NOT_FOUND
        && api_message(body).is_none_or(|message| message.starts_with("Cannot "))
}

/// The `message` of an error answer from Immich's API; `None` when it is from something else.
fn api_message(body: &str) -> Option<String> {
    let json = serde_json::from_str::<Value>(body).ok()?;
    Some(json.get("message")?.as_str()?.to_owned())
}

/// Whether the answer may be about the HTTP method: Immich has no such route (`Cannot PATCH …`),
/// or a proxy in front of it does not let the method through.
fn refuses_method(status: StatusCode, body: &str) -> bool {
    is_unserved(status, body)
        || matches!(
            status,
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        )
        || (status == StatusCode::FORBIDDEN && api_message(body).is_none())
}

/// Whether the answer is a web page. Immich's API never sends one; a login page or an error
/// page of a proxy in front of it can come with status 200.
fn is_web_page(response: &Response) -> bool {
    response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|content_type| content_type.starts_with("text/html"))
}

/// Longest chain of redirects followed; reqwest's own limit.
const MAX_REDIRECTS: usize = 10;

/// Follows a redirect only to the same host, never from https back to http, and never a 303.
///
/// On the way to another host reqwest drops `Authorization` and `Cookie`, but not the
/// `x-api-key` header: the key would go to whatever host Immich's address redirects to. After a
/// 303 it repeats an update as a `GET` without its body, whose success would count as saved.
fn same_host_redirects() -> redirect::Policy {
    redirect::Policy::custom(|attempt| {
        let safe = attempt.previous().last().is_some_and(|from| {
            from.host_str() == attempt.url().host_str()
                && (from.scheme() != "https" || attempt.url().scheme() == "https")
        });
        if safe
            && attempt.status() != StatusCode::SEE_OTHER
            && attempt.previous().len() <= MAX_REDIRECTS
        {
            attempt.follow()
        } else {
            // Only the origin: a path or query could hold something private.
            let target = attempt.url().origin().ascii_serialization();
            attempt.error(format!(
                "Immich's address redirects to {target}; set IMMICH_API_URL to the final address"
            ))
        }
    })
}

/// The failure for an answer that did not come from Immich's API: like a failed connection, it
/// says nothing about the asset and may pass.
fn not_immich(asset_id: Option<Uuid>, status: StatusCode, body: &str) -> AnalysisError {
    AnalysisError::ImmichConnectionError {
        asset_id,
        error: format!(
            "Immich's API is not being served (HTTP {status}: {})",
            excerpt(body)
        ),
    }
}

/// Response of `GET /api/users/me` (only the field used for log labels).
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MyUser {
    #[serde(default)]
    id: Option<Uuid>,
    #[serde(default, deserialize_with = "null_as_empty")]
    name: String,
    #[serde(default)]
    is_admin: bool,
}

/// The version of an Immich server, from `GET /api/server/version`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
pub struct ImmichVersion {
    pub major: u32,
    pub minor: u32,
    #[serde(default)]
    pub patch: u32,
}

impl ImmichVersion {
    /// First version with the new API: search conditions in `filter` with cursors, and updates
    /// with `PATCH` instead of `PUT`. Immich 5 is to drop the old one.
    const NEW_API: Self = Self::new(3, 2);
    /// Older versions work, but get a note in the log.
    const CURRENT: Self = Self::new(4, 0);

    const fn new(major: u32, minor: u32) -> Self {
        Self {
            major,
            minor,
            patch: 0,
        }
    }

    /// Whether this version is used with the new API.
    #[must_use]
    pub fn has_new_api(self) -> bool {
        self >= Self::NEW_API
    }
}

impl std::fmt::Display for ImmichVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Response of `GET /api/api-keys/me` (only the field used).
#[derive(Debug, Deserialize)]
struct MyApiKey {
    permissions: Vec<String>,
}

/// Permissions without which a key's assets cannot be described.
const REQUIRED_PERMISSIONS: [&str; 3] = ["asset.read", "asset.view", "asset.update"];

/// The Immich user behind one API key, from `GET /api/users/me`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyUser {
    /// Immich user ID.
    pub id: Uuid,
    /// Display name, `None` when empty.
    pub name: Option<String>,
    /// Whether the user is an Immich admin (needed to create notifications).
    pub is_admin: bool,
}

/// One notification for the bell in Immich's web UI, sent with
/// [`ApiProvider::create_notification`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImmichNotification {
    /// Immich user who sees it.
    pub user_id: Uuid,
    pub title: String,
    pub description: String,
    /// `success`, `warning`, `error` or `info`.
    pub level: &'static str,
    /// Always `Custom`.
    #[serde(rename = "type")]
    pub kind: &'static str,
}

async fn read_error_body(response: Response) -> String {
    response.text().await.unwrap_or_else(|err| {
        warn!("Failed to read Immich error response body: {err}");
        String::new()
    })
}

/// Reads a JSON response body.
///
/// A body cut off in transfer (Immich restarting, a timeout while it streams) is a connection
/// failure and worth retrying; only a complete body that is not the expected JSON is a parsing
/// error.
async fn read_json<T: DeserializeOwned>(
    response: Response,
    subject: Subject,
) -> Result<T, AnalysisError> {
    if is_web_page(&response) {
        let status = response.status();
        return Err(not_immich(None, status, &read_error_body(response).await));
    }
    let body = response
        .bytes()
        .await
        .map_err(|err| AnalysisError::ImmichConnectionError {
            asset_id: match subject {
                Subject::Asset(asset_id) => Some(asset_id),
                _ => None,
            },
            error: format_error_chain(&err),
        })?;
    serde_json::from_slice(&body).map_err(|err| AnalysisError::JsonParsing {
        subject,
        error: format_error_chain(&err),
    })
}

/// How often one Immich request is sent while Immich answers but the request keeps failing.
const MAX_ATTEMPTS: u32 = 3;

/// How many Immich outages one request waits out. Bounded, in case the request itself is what
/// brings Immich down.
const MAX_OUTAGES_PER_REQUEST: u32 = 3;

/// Longest wait between two attempts, or between two pings during an outage.
const MAX_RETRY_WAIT: Duration = Duration::from_mins(1);

/// Provider for accessing Immich data via the REST API.
/// Supports multiple API keys for multi-user setups.
///
/// Per-asset requests go to the key most likely to own the asset first (see [`KeyRouting`]),
/// then to the remaining keys. Clones share the routing state.
#[derive(Clone)]
pub struct ApiProvider {
    /// HTTP clients with authentication headers (one per API key)
    clients: Vec<Client>,
    /// Base URL of the Immich server (e.g., "<https://immich.example.com>")
    base_url: Url,
    /// Learned asset → key routing, shared between clones.
    routing: Arc<Mutex<KeyRouting>>,
    /// Immich user name behind each key (same order as `clients`), filled by
    /// [`Self::resolve_key_names`]; `None` until resolved or when the lookup failed.
    key_names: Arc<Mutex<Vec<Option<String>>>>,
    /// Immich user behind each key (same order as `clients`), filled by
    /// [`Self::resolve_key_names`]; `None` until resolved or when the lookup failed.
    key_users: Arc<Mutex<Vec<Option<KeyUser>>>>,
    /// Immich's clock minus ours in milliseconds, from the last response's `Date` header;
    /// [`NO_CLOCK_READING`] until a response carried one. See [`Self::server_now`].
    clock_offset_ms: Arc<AtomicI64>,
    /// Whether a large clock difference has been reported (logged once).
    clock_skew_reported: Arc<AtomicBool>,
    /// First wait of [`Self::retry_transient`]; `None` sends every request once.
    retry_base: Option<Duration>,
    /// Whether a ping was ever answered. Until then a failing ping proves no outage (a proxy
    /// may block that path).
    ping_seen: Arc<AtomicBool>,
    /// Whether the current outage has been logged, so waiting requests do not all log it.
    outage_reported: Arc<AtomicBool>,
    /// Immich's version as last logged, see [`Self::detect_version`].
    version: Arc<Mutex<Option<ImmichVersion>>>,
    /// Whether the version has to be read again before the next listing: Immich was away or a
    /// listing failed, so it may have been updated.
    version_stale: Arc<AtomicBool>,
    /// Whether an unreadable version has been reported (logged once).
    version_failure_reported: Arc<AtomicBool>,
    /// Whether Immich lists by cursor (3.2 or newer), from its version or its first listing.
    lists_by_cursor: Arc<AtomicBool>,
    /// Whether descriptions are written with `PUT` instead of `PATCH`, from Immich's version or
    /// the last update, see [`Self::update_description`].
    updates_with_put: Arc<AtomicBool>,
    /// Keys (by index) that lack a permission in [`REQUIRED_PERMISSIONS`], filled by
    /// [`Self::check_key_permissions`]. Their assets are left out of every listing.
    unusable_keys: Arc<Mutex<HashSet<usize>>>,
    /// Pause for Immich's machine learning, see [`Self::with_smart_search_wait`].
    smart_search_wait: Option<Arc<Pause>>,
}

/// [`ApiProvider::clock_offset_ms`] before any `Date` header was seen.
const NO_CLOCK_READING: i64 = i64::MIN;

/// Clock differences above this are logged once, as they would otherwise hide new uploads.
const CLOCK_SKEW_WARNING: TimeDelta = TimeDelta::seconds(5);

impl std::fmt::Debug for ApiProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiProvider")
            .field("base_url", &self.base_url)
            .field("clients", &format!("{} clients", self.clients.len()))
            .finish_non_exhaustive()
    }
}

impl ApiProvider {
    const PAGE_SIZE: usize = 1000;

    /// Default timeout for every Immich request (`--immich-timeout`).
    pub const DEFAULT_TIMEOUT: Duration = Duration::from_mins(1);

    /// Creates a new Immich API provider with [`Self::DEFAULT_TIMEOUT`].
    ///
    /// # Errors
    /// Same as [`Self::with_timeout`].
    pub fn new(base_url_str: &str, api_keys: &[String]) -> Result<Self, AnalysisError> {
        Self::with_timeout(base_url_str, api_keys, Self::DEFAULT_TIMEOUT)
    }

    /// Creates a new Immich API provider.
    ///
    /// # Arguments
    /// * `base_url` - Base URL of the Immich server. A path prefix (`https://host/immich`) is
    ///   kept: endpoints are resolved below it. A trailing `/api` is ignored.
    /// * `api_keys` - List of API keys for authentication (created in Immich web UI)
    /// * `timeout` - Timeout for each Immich request, including the thumbnail download
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when `base_url_str` is not a valid URL or `api_keys` is empty,
    /// [`AnalysisError::InvalidApiKey`] when a key contains characters that are invalid in an HTTP header,
    /// and [`AnalysisError::HttpClientError`] when the HTTP client cannot be built.
    pub fn with_timeout(
        base_url_str: &str,
        api_keys: &[String],
        timeout: Duration,
    ) -> Result<Self, AnalysisError> {
        // `immich-server:2283` parses too, as a URL with the scheme `immich-server`.
        let mut base_url = Url::parse(base_url_str.trim())
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .ok_or_else(|| AnalysisError::InvalidConfig {
                error: format!(
                    "The Immich address {:?} is not a URL starting with http:// or https://",
                    without_login(base_url_str)
                ),
            })?;
        // Immich's own tools take the address with `/api`; here every endpoint adds it.
        if let Some(root) = base_url.path().trim_end_matches('/').strip_suffix("/api") {
            let without_api = format!("{root}/");
            base_url.set_path(&without_api);
        }
        // `Url::join` replaces the last path segment unless the base ends with `/`, which
        // would turn `https://host/immich` + `api/...` into `https://host/api/...`.
        if !base_url.path().ends_with('/') {
            let with_slash = format!("{}/", base_url.path());
            base_url.set_path(&with_slash);
        }

        // `IMMICH_API_KEY=a, b,` must not turn into a key with a leading space and an empty
        // key that fails every request.
        let clients: Vec<Client> = crate::args::clean_list(api_keys)
            .iter()
            .map(|api_key| {
                let mut headers = default_headers();
                let mut header_value =
                    HeaderValue::from_str(api_key).map_err(|_| AnalysisError::InvalidApiKey)?;
                // Debug output of the headers then shows "Sensitive".
                header_value.set_sensitive(true);
                headers.insert("x-api-key", header_value);

                Client::builder()
                    .default_headers(headers)
                    .redirect(same_host_redirects())
                    .timeout(timeout)
                    .build()
                    .map_err(|err| AnalysisError::HttpClientError {
                        asset_id: None,
                        error: format_error_chain(&err),
                    })
            })
            .collect::<Result<Vec<_>, _>>()?;

        if clients.is_empty() {
            return Err(AnalysisError::InvalidConfig {
                error: "At least one API key is required".to_owned(),
            });
        }

        let key_names = Arc::new(Mutex::new(vec![None; clients.len()]));
        let key_users = Arc::new(Mutex::new(vec![None; clients.len()]));
        Ok(Self {
            clients,
            base_url,
            routing: Arc::default(),
            key_names,
            key_users,
            clock_offset_ms: Arc::new(AtomicI64::new(NO_CLOCK_READING)),
            clock_skew_reported: Arc::default(),
            retry_base: None,
            ping_seen: Arc::default(),
            outage_reported: Arc::default(),
            version: Arc::default(),
            version_stale: Arc::default(),
            version_failure_reported: Arc::default(),
            lists_by_cursor: Arc::default(),
            updates_with_put: Arc::default(),
            unusable_keys: Arc::default(),
            smart_search_wait: None,
        })
    }

    /// Makes [`Self::wait_for_smart_search`] wait, asking Immich every `poll_interval`.
    #[must_use]
    pub fn with_smart_search_wait(mut self, poll_interval: Duration) -> Self {
        self.smart_search_wait = Some(Arc::new(Pause::new(poll_interval)));
        self
    }

    /// Waits until Immich's machine learning has nothing left to do. Returns at once without
    /// [`Self::with_smart_search_wait`].
    pub async fn wait_for_smart_search(&self) {
        if let Some(wait) = &self.smart_search_wait {
            wait.until_idle(|| self.machine_learning_work()).await;
        }
    }

    /// Logs whether that wait works with the keys given.
    pub async fn check_smart_search_wait(&self) {
        if let Some(wait) = &self.smart_search_wait {
            wait.report(&self.machine_learning_work().await);
        }
    }

    /// Asks Immich how much its machine learning queues have left, with each key until one may.
    pub async fn machine_learning_work(&self) -> Work {
        let mut refused = None;
        let mut unclear = None;
        // The second is the older one, deprecated since Immich 2.4; it also takes `job.read`.
        for path in ["/api/queues", "/api/jobs"] {
            let Ok(url) = self.endpoint(path) else {
                continue;
            };
            for client in &self.clients {
                let reply = client.get(url.clone()).send().await;
                mark_activity();
                match reply {
                    Ok(response) if response.status().is_success() => {
                        match response.json::<Value>().await {
                            Ok(answer) => match jobs_left(&answer) {
                                Some(jobs) => return Work::Left(jobs),
                                None => unclear = Some(format!("unexpected answer to {path}")),
                            },
                            Err(err) => unclear = Some(format_error_chain(&err)),
                        }
                    }
                    Ok(response)
                        if matches!(
                            response.status(),
                            StatusCode::UNAUTHORIZED
                                | StatusCode::FORBIDDEN
                                | StatusCode::NOT_FOUND
                        ) =>
                    {
                        // The refusal of the first address names the permission to add.
                        let status = response.status();
                        refused.get_or_insert_with(|| format!("HTTP {status} for {path}"));
                    }
                    Ok(response) => unclear = Some(format!("HTTP {}", response.status())),
                    Err(err) => unclear = Some(format_error_chain(&err)),
                }
            }
        }
        match (unclear, refused) {
            (None, Some(reason)) => Work::Refused(reason),
            (reason, _) => Work::Unclear(reason.unwrap_or_default()),
        }
    }

    /// Retries transient Immich failures of idempotent requests (reads and description
    /// updates), first after `base`, and waits while Immich is down.
    #[must_use]
    pub const fn with_transient_retries(mut self, base: Duration) -> Self {
        self.retry_base = Some(base);
        self
    }

    /// Runs `request` again after a transient failure, see [`Self::with_transient_retries`].
    ///
    /// Without this, an Immich restart in the middle of a library pass fails every remaining
    /// asset within seconds, and throws away the answers the model has already produced.
    /// While Immich does not answer pings, this waits for it without using up attempts.
    async fn retry_transient<T, Fut>(
        &self,
        request: impl Fn() -> Fut + Send + Sync,
    ) -> Result<T, AnalysisError>
    where
        Fut: Future<Output = Result<T, AnalysisError>> + Send,
    {
        let mut failures = 0_u32;
        let mut outages = 0_u32;
        loop {
            let err = match request().await {
                Ok(value) => return Ok(value),
                Err(err) => err,
            };
            let Some(base) = self.retry_base.filter(|_| err.is_retryable()) else {
                return Err(err);
            };
            if outages < MAX_OUTAGES_PER_REQUEST
                && self.ping_seen.load(Ordering::Relaxed)
                && let Err(ping_error) = self.ping().await
            {
                outages = outages.saturating_add(1);
                self.wait_out_outage(base, &ping_error).await;
                continue;
            }
            failures = failures.saturating_add(1);
            if failures >= MAX_ATTEMPTS {
                return Err(err);
            }
            debug!("Retrying an Immich request: {}", err.user_message());
            sleep_with_heartbeat(exponential(base, failures, MAX_RETRY_WAIT)).await;
        }
    }

    /// Waits until Immich answers pings again.
    async fn wait_out_outage(&self, base: Duration, ping_error: &str) {
        if !self.outage_reported.swap(true, Ordering::Relaxed) {
            warn!("Immich is not answering ({ping_error}); waiting for it to come back");
        }
        let mut checks = 0_u32;
        loop {
            checks = checks.saturating_add(1);
            sleep_with_heartbeat(exponential(base, checks, MAX_RETRY_WAIT)).await;
            if self.ping().await.is_ok() {
                self.version_stale.store(true, Ordering::Relaxed);
                if self.outage_reported.swap(false, Ordering::Relaxed) {
                    info!("Immich is answering again");
                }
                return;
            }
        }
    }

    /// Asks `/api/server/ping` with each key until one gets `pong`; the last failure otherwise.
    /// Immich in maintenance mode counts as not answering: it only serves the ping.
    async fn ping(&self) -> Result<(), String> {
        let url = self
            .endpoint("/api/server/ping")
            .map_err(|err| err.user_message())?;
        let mut last_err = String::new();
        for client in &self.clients {
            let response = client.get(url.clone()).send().await;
            mark_activity();
            if let Ok(resp) = &response {
                self.observe_server_clock(resp);
            }
            match response {
                Ok(resp) if resp.status().is_success() => {
                    let body = resp.text().await.unwrap_or_default();
                    if body.contains("pong") {
                        self.ping_seen.store(true, Ordering::Relaxed);
                        if self.in_maintenance_mode(client).await {
                            return Err("Immich is in maintenance mode".to_owned());
                        }
                        return Ok(());
                    }
                    last_err = format!("unexpected response: {}", excerpt(&body));
                }
                Ok(resp) => last_err = format!("HTTP {}", resp.status()),
                Err(err) => last_err = format_error_chain(&err),
            }
        }
        Err(last_err)
    }

    /// Whether Immich reports maintenance mode; `false` when that cannot be read.
    ///
    /// `/api/server/config` is deprecated since 3.2, and its replacement is not served in
    /// maintenance mode, so the status route (since 2.5) is asked first.
    async fn in_maintenance_mode(&self, client: &Client) -> bool {
        for (path, field) in [
            ("/api/admin/maintenance/status", "active"),
            ("/api/server/config", "maintenanceMode"),
        ] {
            let Ok(url) = self.endpoint(path) else {
                return false;
            };
            let reply = client.get(url).send().await;
            mark_activity();
            let Ok(response) = reply else {
                continue;
            };
            if let Ok(answer) = response.json::<Value>().await
                && let Some(active) = answer.get(field).and_then(Value::as_bool)
            {
                return active;
            }
        }
        false
    }

    /// Reads Immich's version, selects the API that fits it, and logs both when they are new.
    ///
    /// The version only decides what is tried first. How Immich answers has the last word (see
    /// [`Self::list_assets_for_key`] and [`Self::send_update`]), so a version that cannot be
    /// read, or an update while this runs, does no harm.
    pub async fn detect_version(&self) {
        self.version_stale.store(false, Ordering::Relaxed);
        let version = match self.read_version().await {
            Ok(version) => version,
            Err(error) => {
                if self.lock_version().is_some()
                    || self.version_failure_reported.swap(true, Ordering::Relaxed)
                {
                    debug!("Could not read Immich's version again ({error})");
                } else {
                    warn!(
                        "Could not read Immich's version ({error}); finding out the API from its answers"
                    );
                }
                return;
            }
        };
        if self.lock_version().replace(version) == Some(version) {
            return;
        }
        let new_api = version.has_new_api();
        self.lists_by_cursor.store(new_api, Ordering::Relaxed);
        self.updates_with_put.store(!new_api, Ordering::Relaxed);
        info!(
            "Immich {version}: using the {}",
            if new_api {
                "new API (3.2 and later: filter search, PATCH)"
            } else {
                "old API (before 3.2: page search, PUT)"
            }
        );
        if version < ImmichVersion::CURRENT {
            info!(
                "Note: Immich {version} is older than version {}; consider updating it",
                ImmichVersion::CURRENT.major
            );
        }
    }

    /// Asks `GET /api/server/version`, which needs no permission, with each key until one works.
    async fn read_version(&self) -> Result<ImmichVersion, String> {
        let url = self
            .endpoint("/api/server/version")
            .map_err(|err| err.user_message())?;
        let mut last_err = String::new();
        for client in &self.clients {
            let reply = client.get(url.clone()).send().await;
            mark_activity();
            match reply {
                Ok(response) if response.status().is_success() => {
                    match response.json::<ImmichVersion>().await {
                        Ok(version) => return Ok(version),
                        Err(err) => last_err = format_error_chain(&err),
                    }
                }
                Ok(response) => last_err = format!("HTTP {}", response.status()),
                Err(err) => last_err = format_error_chain(&err),
            }
        }
        Err(last_err)
    }

    fn lock_version(&self) -> MutexGuard<'_, Option<ImmichVersion>> {
        self.version.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Records Immich's clock from a response's `Date` header (one-second resolution).
    ///
    /// New uploads are found by comparing against Immich's `createdAt`, which Immich stamps
    /// with its own clock. A watermark taken from this container's clock misses uploads when
    /// the two clocks disagree (another host, a clock stepped by NTP after boot), so the
    /// monitor works in Immich's time instead, see [`Self::server_now`].
    fn observe_server_clock(&self, response: &Response) {
        let Some(server_time) = response
            .headers()
            .get(DATE)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| DateTime::parse_from_rfc2822(value.trim()).ok())
        else {
            return;
        };
        let offset = server_time
            .with_timezone(&Utc)
            .signed_duration_since(Utc::now());
        self.clock_offset_ms
            .store(offset.num_milliseconds(), Ordering::Relaxed);
        if offset.abs() > CLOCK_SKEW_WARNING
            && !self.clock_skew_reported.swap(true, Ordering::Relaxed)
        {
            warn!(
                "Immich's clock is {}s {} this container's; new uploads are detected with Immich's clock",
                offset.num_seconds().abs(),
                if offset > TimeDelta::zero() {
                    "ahead of"
                } else {
                    "behind"
                }
            );
        }
    }

    /// Immich's clock minus this container's, once a response has reported it.
    #[must_use]
    pub fn server_clock_offset(&self) -> Option<TimeDelta> {
        let offset = self.clock_offset_ms.load(Ordering::Relaxed);
        (offset != NO_CLOCK_READING).then(|| TimeDelta::milliseconds(offset))
    }

    /// The current time on Immich's clock: this container's clock corrected by the last
    /// `Date` header Immich sent. Before any response, this container's clock.
    ///
    /// The header has one-second resolution and is stamped before the response travels, so
    /// the estimate errs early by up to about a second, which for a listing cutoff only means
    /// a little more overlap.
    #[must_use]
    pub fn server_now(&self) -> DateTime<Utc> {
        let now = Utc::now();
        self.server_clock_offset()
            .and_then(|offset| now.checked_add_signed(offset))
            .unwrap_or(now)
    }

    /// Log label for `key`: its 1-based number plus the owner's name once known,
    /// e.g. `1 (Jane)` or just `2`. Never contains the key itself.
    #[must_use]
    pub fn key_label(&self, key: usize) -> String {
        let number = key.saturating_add(1);
        let names = self
            .key_names
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        names
            .get(key)
            .and_then(Option::as_deref)
            .map_or_else(|| number.to_string(), |name| format!("{number} ({name})"))
    }

    /// Who an asset belongs to, for log lines: the user name behind the key that owns it (or,
    /// when the owner has no configured key, the first key that listed it), or `key #N` when
    /// that key's name is unknown. `None` with a single key (nothing to tell apart) or for an
    /// asset no listing has reported.
    #[must_use]
    pub fn asset_owner_label(&self, asset_id: &Uuid) -> Option<String> {
        if self.clients.len() < 2 {
            return None;
        }
        let key = self.routing().preferred_key(asset_id)?;
        let names = self
            .key_names
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Some(
            names
                .get(key)
                .and_then(Option::as_deref)
                .map_or_else(|| format!("key #{}", key.saturating_add(1)), str::to_owned),
        )
    }

    /// `asset_id` prefixed with its owner for log lines, e.g.
    /// `[Jane Miller] 944b4553-bba4-427d-9429-9ca94a76858f`; the bare ID when
    /// [`Self::asset_owner_label`] has nothing to add.
    #[must_use]
    pub fn asset_label(&self, asset_id: &Uuid) -> String {
        self.asset_owner_label(asset_id).map_or_else(
            || asset_id.to_string(),
            |owner| format!("[{owner}] {asset_id}"),
        )
    }

    /// Asks Immich for the permissions of every key (`GET /api/api-keys/me`, which itself needs
    /// none) and leaves keys that cannot describe their assets out of the run.
    ///
    /// Without `asset.update`, every asset would be analyzed only for the result to be refused,
    /// again on every start. A key whose permissions cannot be read counts as usable.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when no usable key is left.
    pub async fn check_key_permissions(&self) -> Result<(), AnalysisError> {
        let url = self.endpoint("/api/api-keys/me")?;
        for (key, client) in self.clients.iter().enumerate() {
            let granted = match client.get(url.clone()).send().await {
                Ok(response) if response.status().is_success() => {
                    response.json::<MyApiKey>().await.ok()
                }
                _ => None,
            };
            let Some(MyApiKey { permissions }) = granted else {
                debug!(
                    "Could not read the permissions of Immich key #{}",
                    self.key_label(key)
                );
                continue;
            };
            let missing: Vec<&str> = REQUIRED_PERMISSIONS
                .into_iter()
                .filter(|required| {
                    !permissions
                        .iter()
                        .any(|held| held == "all" || held == required)
                })
                .collect();
            if !missing.is_empty() {
                error!(
                    "Immich key #{} lacks the permission {}; its assets are left out. Edit the key in Immich and restart",
                    self.key_label(key),
                    missing.join(", ")
                );
                self.lock_unusable_keys().insert(key);
            }
        }
        if self.lock_unusable_keys().len() == self.clients.len() {
            return Err(AnalysisError::InvalidConfig {
                error: format!(
                    "No Immich API key has all required permissions ({})",
                    REQUIRED_PERMISSIONS.join(", ")
                ),
            });
        }
        Ok(())
    }

    fn lock_unusable_keys(&self) -> MutexGuard<'_, HashSet<usize>> {
        self.unusable_keys
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Looks up the Immich user behind every key via `GET /api/users/me`, so log lines can
    /// name the person (`key #1 (Jane)`). Best-effort: a key whose lookup fails — typically
    /// because it lacks the `user.read` permission — keeps its plain number.
    pub async fn resolve_key_names(&self) {
        let Ok(url) = self.endpoint("/api/users/me") else {
            return;
        };
        for (key, client) in self.clients.iter().enumerate() {
            let number = key.saturating_add(1);
            let reply = client.get(url.clone()).send().await;
            if let Ok(response) = &reply {
                self.observe_server_clock(response);
            }
            let name = match reply {
                Ok(response) if response.status().is_success() => {
                    match response.json::<MyUser>().await {
                        Ok(user) => {
                            let name =
                                Some(user.name.trim().to_owned()).filter(|name| !name.is_empty());
                            if let Some(id) = user.id
                                && let Some(slot) = self.lock_key_users().get_mut(key)
                            {
                                *slot = Some(KeyUser {
                                    id,
                                    name: name.clone(),
                                    is_admin: user.is_admin,
                                });
                            }
                            if let Some(id) = user.id {
                                self.routing().user_keys.entry(id).or_insert(key);
                            }
                            name
                        }
                        Err(err) => {
                            warn!(
                                "Immich key #{number}: could not parse its user: {}",
                                format_error_chain(&err)
                            );
                            None
                        }
                    }
                }
                Ok(response) => {
                    warn!(
                        "Immich key #{number}: could not read its user name (HTTP {}); grant the key the `user.read` permission to show names in logs",
                        response.status()
                    );
                    None
                }
                Err(err) => {
                    warn!(
                        "Immich key #{number}: user lookup failed: {}",
                        format_error_chain(&err)
                    );
                    None
                }
            };
            if let Some(user_name) = name {
                info!("Immich key #{number} belongs to {user_name}");
                if let Some(slot) = self
                    .key_names
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_mut(key)
                {
                    *slot = Some(user_name);
                }
            }
        }
    }

    fn lock_key_users(&self) -> MutexGuard<'_, Vec<Option<KeyUser>>> {
        self.key_users
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The Immich user behind `key`, once [`Self::resolve_key_names`] has looked it up.
    #[must_use]
    pub fn key_user(&self, key: usize) -> Option<KeyUser> {
        self.lock_key_users().get(key).cloned().flatten()
    }

    /// Every resolved key user, in key order (a user with two keys appears twice).
    #[must_use]
    pub fn key_users(&self) -> Vec<KeyUser> {
        self.lock_key_users().iter().flatten().cloned().collect()
    }

    /// The first key that belongs to an Immich admin: the only kind that may create
    /// notifications.
    #[must_use]
    pub fn admin_key(&self) -> Option<usize> {
        self.lock_key_users()
            .iter()
            .position(|slot| slot.as_ref().is_some_and(|user| user.is_admin))
    }

    /// The Immich user who owns `asset_id`: the owner the listing reported, or else the user
    /// behind the first key that listed it. `None` for an asset no listing has reported, or
    /// when neither is known.
    #[must_use]
    pub fn asset_owner_user(&self, asset_id: &Uuid) -> Option<Uuid> {
        let route = *self.routing().assets.get(asset_id)?;
        route
            .owner
            .or_else(|| self.key_user(route.first_key).map(|user| user.id))
    }

    /// Creates a notification in Immich's web UI (the bell) with the first admin key.
    ///
    /// Calls `POST /api/admin/notifications`, which needs an admin key with the
    /// `notification.create` permission.
    ///
    /// # Errors
    /// [`AnalysisError::InvalidConfig`] when no key belongs to an admin (or the users were not
    /// resolved), [`AnalysisError::ImmichConnectionError`] when Immich cannot be reached, and
    /// [`AnalysisError::HttpError`] for any non-success answer (403: the key lacks
    /// `notification.create`).
    pub async fn create_notification(
        &self,
        notification: &ImmichNotification,
    ) -> Result<(), AnalysisError> {
        let key = self
            .admin_key()
            .ok_or_else(|| AnalysisError::InvalidConfig {
                error: "no Immich API key belongs to an admin, so notifications cannot be created"
                    .to_owned(),
            })?;
        let client = self
            .clients
            .get(key)
            .ok_or_else(|| AnalysisError::InvalidConfig {
                error: format!("Immich key #{} is missing", key.saturating_add(1)),
            })?;
        let url = self.endpoint("/api/admin/notifications")?;
        let response = client
            .post(url)
            .json(notification)
            .send()
            .await
            .map_err(|err| AnalysisError::ImmichConnectionError {
                asset_id: None,
                error: format_error_chain(&err),
            })?;
        let status = response.status();
        if status.is_success() {
            return Ok(());
        }
        Err(AnalysisError::HttpError {
            status,
            subject: Subject::Notification,
            response: excerpt(&read_error_body(response).await),
        })
    }

    /// Locks the routing table; a poisoned lock is recovered (the table is only a hint).
    fn routing(&self) -> MutexGuard<'_, KeyRouting> {
        self.routing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Key indices to try for `asset_id`: the preferred key first, then the rest in order.
    fn key_order(&self, asset_id: &Uuid) -> Vec<usize> {
        let key_count = self.clients.len();
        let preferred = self
            .routing()
            .preferred_key(asset_id)
            .filter(|&key| key < key_count);
        preferred
            .into_iter()
            .chain((0..key_count).filter(|&key| Some(key) != preferred))
            .collect()
    }

    /// Remembers that `key` successfully wrote `asset_id`, which proves it belongs to the owner.
    fn learn_writer(&self, asset_id: &Uuid, key: usize) {
        let mut guard = self.routing();
        let routing = &mut *guard;
        let route = routing.assets.entry(*asset_id).or_insert(AssetRoute {
            owner: None,
            first_key: key,
        });
        route.first_key = key;
        let learned = route
            .owner
            .filter(|owner| routing.user_keys.insert(*owner, key) != Some(key));
        drop(guard);
        if let Some(owner) = learned {
            debug!(
                "Immich user {owner} is served by key #{}",
                self.key_label(key)
            );
        }
    }

    /// Sends a per-asset request, trying keys in [`Self::key_order`] until one answers 2xx.
    ///
    /// Returns the index of the key that succeeded together with its response.
    async fn send_for_asset<F>(
        &self,
        asset_id: &Uuid,
        build: F,
    ) -> Result<(usize, Response), KeyFailures>
    where
        F: Fn(&Client) -> RequestBuilder,
    {
        let mut failures = KeyFailures::default();
        for key in self.key_order(asset_id) {
            let Some(client) = self.clients.get(key) else {
                continue;
            };
            let reply = build(client).send().await;
            mark_activity();
            if let Ok(response) = &reply {
                self.observe_server_clock(response);
            }
            match reply {
                Ok(response) if response.status().is_success() && !is_web_page(&response) => {
                    return Ok((key, response));
                }
                Ok(response) => {
                    let status = response.status();
                    let body = read_error_body(response).await;
                    failures.method_refused |= refuses_method(status, &body);
                    debug!(
                        "Immich key #{}: HTTP {status} for asset {asset_id}: {body}",
                        self.key_label(key)
                    );
                    if status.is_success() || is_unserved(status, &body) {
                        failures.record(not_immich(Some(*asset_id), status, &body), false);
                        continue;
                    }
                    let not_found = is_not_found(status, &body);
                    failures.record(
                        AnalysisError::HttpError {
                            status,
                            subject: Subject::Asset(*asset_id),
                            response: excerpt(&body),
                        },
                        not_found,
                    );
                }
                Err(err) => {
                    let error = format_error_chain(&err);
                    debug!(
                        "Immich key #{}: request for asset {asset_id} failed: {error}",
                        self.key_label(key)
                    );
                    failures.record(
                        AnalysisError::ImmichConnectionError {
                            asset_id: Some(*asset_id),
                            error,
                        },
                        false,
                    );
                }
            }
        }
        Err(failures)
    }

    /// Builds `{base_url}{path}`, keeping any path prefix of the base URL.
    fn endpoint(&self, path: &str) -> Result<Url, AnalysisError> {
        self.base_url
            .join(path.trim_start_matches('/'))
            .map_err(|err| AnalysisError::InvalidConfig {
                error: format_error_chain(&err),
            })
    }

    /// Waits for the Immich server to become reachable by pinging `/api/server/ping`.
    ///
    /// Retries until the server responds with `"pong"` or the timeout is exceeded.
    ///
    /// # Arguments
    /// * `timeout_secs` — maximum time to wait in seconds (0 = no limit)
    /// * `retry_interval` — seconds between retries
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the ping URL cannot be built,
    /// and [`AnalysisError::ImmichConnectionError`] when the timeout is exceeded before the
    /// server answers with `"pong"`.
    pub async fn wait_until_ready(
        &self,
        timeout_secs: u64,
        retry_interval: u64,
    ) -> Result<(), AnalysisError> {
        self.endpoint("/api/server/ping")?;

        // A limit too large for the clock is as good as none.
        let deadline = Some(timeout_secs)
            .filter(|&secs| secs > 0)
            .and_then(|secs| Instant::now().checked_add(Duration::from_secs(secs)));
        let mut attempt: u64 = 0;

        loop {
            attempt = attempt.saturating_add(1);
            let Err(last_err) = self.ping().await else {
                return Ok(());
            };

            if let Some(dl) = deadline
                && Instant::now() >= dl
            {
                return Err(AnalysisError::ImmichConnectionError {
                    asset_id: None,
                    error: format!(
                        "Timed out waiting for Immich after {timeout_secs}s: {last_err}"
                    ),
                });
            }

            info!("Attempt {attempt}, retrying in {retry_interval}s (last error: {last_err})");
            // Marks activity: with WAIT_TIMEOUT=0 this can go on for hours, and a health check
            // that kills the container would only start the wait over.
            sleep_with_heartbeat(Duration::from_secs(retry_interval)).await;
        }
    }

    /// Fetches the analyzable assets from the Immich library.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission) once per API key.
    /// Assets whose `thumbhash` is missing are skipped, and assets visible to several keys are
    /// returned once. A key whose listing fails is logged and skipped.
    ///
    /// # Returns
    /// `Vec<AssetRef>` containing the IDs of the analyzable assets.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the search URL cannot be built, and the
    /// last key's error ([`AnalysisError::ImmichConnectionError`], [`AnalysisError::HttpError`]
    /// or [`AnalysisError::JsonParsing`]) when **every** key's listing failed.
    pub async fn get_assets(&self) -> Result<Vec<AssetRef>, AnalysisError> {
        self.list_assets(None).await.map(|listing| listing.assets)
    }

    /// Fetches the analyzable assets created after a specific timestamp from the Immich library.
    ///
    /// Calls `POST /api/search/metadata` (requires `asset.read` permission).
    /// Uses the `createdAfter` filter to retrieve only assets added to Immich
    /// after the specified date. This is useful for incremental polling in monitor mode.
    /// Same multi-key behavior as [`Self::get_assets`].
    ///
    /// # Arguments
    /// * `since` - ISO 8601 formatted datetime string (e.g., "2024-01-15T10:30:00.000Z")
    ///   representing the cutoff timestamp. Assets created after this time
    ///   will be included in the results.
    ///
    /// # Returns
    /// `Vec<AssetRef>` containing the analyzable assets created after the specified timestamp.
    ///
    /// # Errors
    /// Same as [`Self::get_assets`].
    ///
    /// # Example
    /// ```rust
    /// # use immich_analyze::{error::AnalysisError, immich_api::ApiProvider};
    /// # async fn fetch_new_assets(
    /// #     provider: &ApiProvider,
    /// # ) -> Result<Vec<immich_analyze::immich_api::AssetRef>, AnalysisError> {
    /// let since = "2024-01-01T00:00:00.000Z";
    /// let assets = provider.get_assets_since_timestamp(since).await?;
    /// # Ok(assets)
    /// # }
    /// ```
    pub async fn get_assets_since_timestamp(
        &self,
        since: impl Into<String>,
    ) -> Result<Vec<AssetRef>, AnalysisError> {
        self.list_assets(Some(&since.into()))
            .await
            .map(|listing| listing.assets)
    }

    /// Lists analyzable assets across every key, reporting how many keys failed.
    ///
    /// `since` limits the listing to assets created after that ISO 8601 timestamp. Callers that
    /// poll incrementally must keep the cutoff of every key in `failed_keys`, or its assets from
    /// that window are never seen; see [`Self::list_assets_since`].
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the search URL cannot be built, and the
    /// last key's error when every key's listing failed.
    pub async fn list_assets(&self, since: Option<&str>) -> Result<AssetListing, AnalysisError> {
        let selection = Selection::uploaded(since, OverwritePolicy::All);
        self.list_with_cutoffs(selection, &HashMap::new()).await
    }

    /// Lists the library for a pass with `policy`: from Immich 3.2 on only the assets the policy
    /// would analyze, so that a restart does not have to look at every described asset again.
    /// Older versions return every asset; the caller checks each one either way.
    ///
    /// # Errors
    /// Same as [`Self::list_assets`].
    pub async fn list_library(
        &self,
        policy: OverwritePolicy,
    ) -> Result<AssetListing, AnalysisError> {
        let selection = Selection::uploaded(None, policy);
        self.list_with_cutoffs(selection, &HashMap::new()).await
    }

    /// Lists the assets in `album` that were taken between two ISO 8601 times (both included),
    /// described or not. Partners' assets are included: this is for reading only.
    ///
    /// # Errors
    /// Same as [`Self::list_assets`]. With an album, keys that cannot see it do not count.
    pub async fn list_part(
        &self,
        album: Option<Uuid>,
        taken_from: Option<&str>,
        taken_to: Option<&str>,
    ) -> Result<Vec<AssetRef>, AnalysisError> {
        let selection = Selection {
            album,
            taken: (taken_from, taken_to),
            ..Selection::uploaded(None, OverwritePolicy::All)
        };
        self.list_with_cutoffs(selection, &HashMap::new())
            .await
            .map(|listing| listing.assets)
    }

    /// The ID of the album called `name` (upper and lower case alike), over all keys.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when there is no such album, more than one, or no
    /// key may list albums (`album.read`), and the last error when Immich answers no key.
    pub async fn find_album(&self, name: &str) -> Result<Uuid, AnalysisError> {
        let url = self.endpoint("/api/albums")?;
        let mut albums: BTreeMap<Uuid, String> = BTreeMap::new();
        let mut failure = None;
        for client in &self.clients {
            match self
                .retry_transient(|| self.albums_of_key(client, &url))
                .await
            {
                Ok(found) => albums.extend(
                    found
                        .into_iter()
                        .map(|album| (album.id, album.album_name.trim().to_owned())),
                ),
                Err(err) => failure = Some(err),
            }
        }
        let matching: Vec<String> = albums
            .iter()
            .filter(|(_, title)| title.to_lowercase() == name.trim().to_lowercase())
            .map(|(id, _)| id.to_string())
            .collect();
        let problem = match (matching.as_slice(), failure) {
            ([id], _) => {
                return Uuid::parse_str(id).map_err(|err| AnalysisError::InvalidConfig {
                    error: err.to_string(),
                });
            }
            (
                [],
                Some(AnalysisError::HttpError {
                    status: StatusCode::FORBIDDEN,
                    ..
                }),
            ) => {
                "finding an album by its name needs the permission album.read on the API key; or use the link of the album in Immich".to_owned()
            }
            ([], Some(err)) => return Err(err),
            ([], None) => {
                let titles: Vec<String> = albums.into_values().collect();
                closest_name(name, &titles).map_or_else(
                    || format!("Immich has no album called {name:?}"),
                    |title| {
                        format!("Immich has no album called {name:?}; did you mean {title:?}?")
                    },
                )
            }
            (several, _) => format!(
                "Immich has {} albums called {name:?}; use the ID of one of them: {}",
                several.len(),
                several.join(", ")
            ),
        };
        Err(AnalysisError::InvalidConfig { error: problem })
    }

    async fn albums_of_key(
        &self,
        client: &Client,
        url: &Url,
    ) -> Result<Vec<AlbumInfo>, AnalysisError> {
        let response = client.get(url.clone()).send().await.map_err(|err| {
            AnalysisError::ImmichConnectionError {
                asset_id: None,
                error: format_error_chain(&err),
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            let answer = read_error_body(response).await;
            if is_unserved(status, &answer) {
                return Err(not_immich(None, status, &answer));
            }
            return Err(AnalysisError::HttpError {
                status,
                subject: Subject::AlbumsList,
                response: excerpt(&answer),
            });
        }
        read_json(response, Subject::AlbumsList).await
    }

    /// Lists assets created after `since`, or after a key's own cutoff in `key_cutoffs` (by key
    /// index) for keys that have to catch up.
    ///
    /// # Errors
    /// Same as [`Self::list_assets`].
    pub async fn list_assets_since(
        &self,
        since: &str,
        key_cutoffs: &HashMap<usize, String>,
    ) -> Result<AssetListing, AnalysisError> {
        let selection = Selection::uploaded(Some(since), OverwritePolicy::All);
        self.list_with_cutoffs(selection, key_cutoffs).await
    }

    async fn list_with_cutoffs(
        &self,
        wanted: Selection<'_>,
        key_cutoffs: &HashMap<usize, String>,
    ) -> Result<AssetListing, AnalysisError> {
        let Selection {
            since,
            needed_by: policy,
            ..
        } = wanted;
        let search_url = self.endpoint("/api/search/metadata")?;
        if self.version_stale.load(Ordering::Relaxed) {
            self.detect_version().await;
        }

        let mut listing = AssetListing::default();
        let mut seen: HashSet<Uuid> = HashSet::new();
        let mut pending: Vec<PendingAsset> = Vec::new();
        let mut pending_seen: HashSet<Uuid> = HashSet::new();
        let mut last_error = None;
        let unusable = self.lock_unusable_keys().clone();

        for (key, client) in self.clients.iter().enumerate() {
            if unusable.contains(&key) {
                continue;
            }
            let selection = Selection {
                since: key_cutoffs.get(&key).map(String::as_str).or(since),
                ..wanted
            };
            match self
                .list_assets_for_key(client, &search_url, selection)
                .await
            {
                Ok(key_listing) => {
                    let filtered = policy != OverwritePolicy::All
                        && self.lists_by_cursor.load(Ordering::Relaxed);
                    pending.extend(
                        key_listing
                            .pending
                            .iter()
                            .copied()
                            .filter(|asset| pending_seen.insert(asset.id)),
                    );
                    let total = key_listing.assets.len();
                    let new = self.record_listing(
                        key,
                        &key_listing.assets,
                        since.is_none() && !filtered && !wanted.is_part(),
                        &mut seen,
                        &mut listing.assets,
                    );
                    let summary = if filtered {
                        rust_i18n::t!(
                            "immich.key_listing_summary_filtered",
                            key = self.key_label(key),
                            total = total,
                            new = new,
                            shared = total.saturating_sub(new)
                        )
                    } else {
                        rust_i18n::t!(
                            "immich.key_listing_summary",
                            key = self.key_label(key),
                            total = total,
                            new = new,
                            shared = total.saturating_sub(new)
                        )
                    };
                    // Monitor mode polls every few seconds: keep incremental summaries at debug.
                    if since.is_none() {
                        info!("{summary}");
                    } else {
                        debug!("{summary}");
                    }
                }
                Err(err) if wanted.album.is_some() && err.is_no_access() => {
                    debug!(
                        "Immich key #{} cannot see the album: {}",
                        self.key_label(key),
                        err.user_message()
                    );
                    listing.failed_keys.push(key);
                    last_error = Some(err);
                }
                Err(err) => {
                    self.version_stale.store(true, Ordering::Relaxed);
                    warn!(
                        "{}",
                        rust_i18n::t!(
                            "immich.key_listing_failed",
                            key = self.key_label(key),
                            error = err.user_message()
                        )
                    );
                    if since.is_none() {
                        error!(
                            "The library of Immich key #{} is left out of this run; restart to try again",
                            self.key_label(key)
                        );
                    }
                    listing.failed_keys.push(key);
                    last_error = Some(err);
                }
            }
        }

        if listing.failed_keys.len().saturating_add(unusable.len()) == self.clients.len()
            && let Some(err) = last_error
        {
            return Err(err);
        }

        // An asset another key listed with a thumbnail is ready, not pending.
        pending.retain(|asset| !seen.contains(&asset.id));
        if !pending.is_empty() {
            let message = format!(
                "Skipped {} asset(s) without a generated thumbnail yet",
                pending.len()
            );
            // Monitor mode re-checks these on every poll: keep its repeats at debug.
            if since.is_none() {
                info!("{message}");
            } else {
                debug!("{message}");
            }
        }
        listing.pending = pending;

        if wanted.is_part() {
            return Ok(listing);
        }
        let unwritable = self.drop_unwritable(&mut listing.assets);
        if unwritable > 0 && since.is_none() {
            warn!(
                "Left out {unwritable} asset(s) of users without an API key here (shared by a partner): only their owner can change the description"
            );
        }

        Ok(listing)
    }

    /// Fully paginates `POST /api/search/metadata` for one key, by cursor where Immich has them.
    ///
    /// Its version tells (see [`Self::detect_version`]). Without one it shows in the first answer
    /// to a request by page number, which is then repeated by cursor. Hidden assets, the video
    /// halves of Live Photos, are left out: Immich never makes a thumbnail for them.
    async fn list_assets_for_key(
        &self,
        client: &Client,
        search_url: &Url,
        selection: Selection<'_>,
    ) -> Result<KeyListing, AnalysisError> {
        let mut listing = KeyListing {
            assets: Vec::new(),
            pending: Vec::new(),
        };
        let mut position = if self.lists_by_cursor.load(Ordering::Relaxed) {
            PagePosition::Cursor(None)
        } else {
            PagePosition::Number(1)
        };
        loop {
            let body = position.search_body(selection);
            // The monitor lists again on its next poll anyway; a full listing happens once per
            // run, so a single failed page must not cost a user's whole library.
            let search_result = if selection.since.is_none() {
                self.retry_transient(|| self.search_page(client, search_url, &body))
                    .await?
            } else {
                self.search_page(client, search_url, &body).await?
            };

            let has_cursors = search_result.assets.next_cursor.is_some();
            match position {
                PagePosition::Number(_) if has_cursors => {
                    self.lists_by_cursor.store(true, Ordering::Relaxed);
                    listing.assets.clear();
                    listing.pending.clear();
                    position = PagePosition::Cursor(None);
                    continue;
                }
                // Immich was replaced by an older version, which ignores the filter: this answer
                // is the whole library, whatever was asked for.
                PagePosition::Cursor(_) if !has_cursors => {
                    self.lists_by_cursor.store(false, Ordering::Relaxed);
                    return Err(AnalysisError::ImmichConnectionError {
                        asset_id: None,
                        error: "Immich stopped listing by cursor (older version?)".to_owned(),
                    });
                }
                _ => {}
            }

            if search_result.assets.items.is_empty() {
                break;
            }

            for entry in search_result.assets.items {
                let item = match serde_json::from_value::<AssetResponse>(entry) {
                    Ok(item) => item,
                    Err(err) => {
                        warn!("Skipping an asset Immich listed in an unexpected form: {err}");
                        continue;
                    }
                };
                let Ok(asset_id) = Uuid::parse_str(&item.id) else {
                    // One malformed ID must not hide the rest of the library.
                    warn!("Skipping asset with malformed ID {:?}", item.id);
                    continue;
                };
                if item.visibility.as_deref() == Some("hidden") {
                    debug!("Leaving out hidden asset {asset_id} (video half of a Live Photo)");
                    continue;
                }
                if item.thumbhash.is_none_or(|hash| hash.is_empty()) {
                    debug!("Skipping asset {asset_id} without a generated thumbnail yet");
                    listing.pending.push(PendingAsset {
                        id: asset_id,
                        created_at: item
                            .created_at
                            .as_deref()
                            .and_then(|created| DateTime::parse_from_rfc3339(created).ok())
                            .map(|created| created.with_timezone(&Utc)),
                    });
                    continue;
                }
                let owner = item
                    .owner_id
                    .as_deref()
                    .and_then(|owner| Uuid::parse_str(owner).ok());
                listing.assets.push((asset_id, owner));
            }

            let next = match &position {
                PagePosition::Number(page) => search_result
                    .assets
                    .next_page
                    .map(|_| PagePosition::Number(page.saturating_add(1))),
                PagePosition::Cursor(_) => search_result
                    .assets
                    .next_cursor
                    .and_then(|cursor| cursor.as_str().map(str::to_owned))
                    .map(|cursor| PagePosition::Cursor(Some(cursor))),
            };
            match next {
                None => break,
                // Following it would never end.
                Some(same) if same == position => {
                    return Err(AnalysisError::JsonParsing {
                        subject: Subject::AssetsList,
                        error: "Immich sent the same page cursor twice".to_owned(),
                    });
                }
                Some(following) => position = following,
            }
        }
        Ok(listing)
    }

    /// Requests one page of `POST /api/search/metadata`.
    async fn search_page(
        &self,
        client: &Client,
        search_url: &Url,
        body: &Value,
    ) -> Result<AssetSearchResponse, AnalysisError> {
        let response = client
            .post(search_url.clone())
            .json(body)
            .send()
            .await
            .map_err(|err| AnalysisError::ImmichConnectionError {
                asset_id: None,
                error: format_error_chain(&err),
            })?;
        // Listing a large library takes minutes in which nothing else marks activity.
        mark_activity();
        self.observe_server_clock(&response);
        let status = response.status();
        if !status.is_success() {
            let answer = read_error_body(response).await;
            if is_unserved(status, &answer) {
                return Err(not_immich(None, status, &answer));
            }
            return Err(AnalysisError::HttpError {
                status,
                subject: Subject::AssetsList,
                response: excerpt(&answer),
            });
        }
        read_json(response, Subject::AssetsList).await
    }

    /// The Immich users behind the usable keys, or `None` unless every one of them is known.
    fn known_key_owners(&self) -> Option<HashSet<Uuid>> {
        let unusable = self.lock_unusable_keys().clone();
        self.lock_key_users()
            .iter()
            .enumerate()
            .filter(|(key, _)| !unusable.contains(key))
            .map(|(_, slot)| slot.as_ref().map(|user| user.id))
            .collect()
    }

    /// Drops assets that no configured key can write: Immich lists partners' assets too, but
    /// only the owner may change a description. Analyzing them costs a model run each, on every
    /// start, for a write that is always refused. Returns how many were dropped; none unless
    /// every key's user is known.
    fn drop_unwritable(&self, assets: &mut Vec<AssetRef>) -> usize {
        let Some(owners) = self.known_key_owners() else {
            return 0;
        };
        let listed = assets.len();
        let routing = self.routing();
        assets.retain(|asset| {
            routing
                .assets
                .get(&asset.id)
                .and_then(|route| route.owner)
                .is_none_or(|owner| owners.contains(&owner))
        });
        drop(routing);
        listed.saturating_sub(assets.len())
    }

    /// Merges one key's listing into the routing table and the de-duplicated output.
    /// `full_listing` says that it covers everything the key can see.
    ///
    /// Returns how many of the key's assets were not already listed by an earlier key.
    fn record_listing(
        &self,
        key: usize,
        listed: &[(Uuid, Option<Uuid>)],
        full_listing: bool,
        seen: &mut HashSet<Uuid>,
        out: &mut Vec<AssetRef>,
    ) -> usize {
        let mut new = 0_usize;
        let mut owners: HashSet<Uuid> = HashSet::new();
        let mut guard = self.routing();
        let routing = &mut *guard;
        for &(id, owner) in listed {
            if let Some(owner_id) = owner {
                owners.insert(owner_id);
            }
            if seen.insert(id) {
                out.push(AssetRef { id });
                new = new.saturating_add(1);
            }
            routing
                .assets
                .entry(id)
                .and_modify(|route| {
                    if route.owner.is_none() {
                        route.owner = owner;
                    }
                })
                .or_insert(AssetRoute {
                    owner,
                    first_key: key,
                });
        }
        // A full listing with exactly one owner (no partner assets) identifies the key's user.
        // Incremental and filtered listings do not: what is left may all be a partner's.
        if full_listing
            && owners.len() == 1
            && let Some(&owner) = owners.iter().next()
        {
            routing.user_keys.entry(owner).or_insert(key);
        }
        drop(guard);
        new
    }

    /// Gets the raw thumbnail bytes for an asset.
    ///
    /// Calls `GET /api/assets/{id}/thumbnail?size={preview|thumbnail|fullsize}`
    /// (requires `asset.view` permission).
    /// Tries the asset's owner key first, then the other keys.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the asset
    /// * `thumbnail_size` - Thumbnail rendition to fetch
    ///
    /// # Returns
    /// Reference-counted buffer holding the thumbnail image bytes
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the thumbnail URL cannot be built,
    /// [`AnalysisError::ImmichConnectionError`] when the request or the body transfer fails,
    /// and [`AnalysisError::HttpError`] when every key answers with a non-success status.
    pub async fn get_thumbnail_bytes(
        &self,
        asset_id: &Uuid,
        thumbnail_size: ThumbnailSize,
    ) -> Result<Bytes, AnalysisError> {
        let url = self.endpoint(&format!(
            "/api/assets/{asset_id}/thumbnail?size={thumbnail_size}"
        ))?;

        self.retry_transient(|| async {
            let (_, response) = self
                .send_for_asset(asset_id, |client| client.get(url.clone()))
                .await
                .map_err(|failures| failures.into_error(*asset_id))?;
            response
                .bytes()
                .await
                .map_err(|err| AnalysisError::ImmichConnectionError {
                    asset_id: Some(*asset_id),
                    error: format_error_chain(&err),
                })
        })
        .await
    }

    /// Sends one asset update with `PATCH` or `PUT`, whichever worked last, and with the other one
    /// when that is refused.
    ///
    /// In maintenance mode Immich refuses both; that teaches nothing, and the first answer stands.
    async fn send_update(
        &self,
        asset_id: &Uuid,
        url: &Url,
        body: &Value,
    ) -> Result<(usize, Response), KeyFailures> {
        let put_first = self.updates_with_put.load(Ordering::Relaxed);
        let (usual, other) = if put_first {
            (Method::PUT, Method::PATCH)
        } else {
            (Method::PATCH, Method::PUT)
        };
        let request = |client: &Client, method: &Method| {
            client.request(method.clone(), url.clone()).json(body)
        };
        let refused = match self
            .send_for_asset(asset_id, |client| request(client, &usual))
            .await
        {
            Err(failures) if failures.method_refused => failures,
            outcome => return outcome,
        };
        match self
            .send_for_asset(asset_id, |client| request(client, &other))
            .await
        {
            Ok(written) => {
                debug!("Immich takes asset updates with {other}, not {usual}");
                self.updates_with_put.store(!put_first, Ordering::Relaxed);
                Ok(written)
            }
            Err(failures) if failures.method_refused => Err(refused),
            Err(failures) => Err(failures),
        }
    }

    /// Updates the description for an asset.
    ///
    /// Calls `PATCH /api/assets/{id}` (requires `asset.update` permission), or `PUT` when that is
    /// refused: Immich has `PATCH` since 3.0 (documented since 4.0) and plans to drop `PUT` in 5.
    /// Immich's version decides which goes first (see [`Self::detect_version`]), and then the one
    /// that worked.
    /// Tries the asset's owner key first, then the other keys; the key that succeeds is
    /// remembered as the owner's key.
    ///
    /// # Arguments
    /// * `asset_id` - UUID of the asset
    /// * `description` - New description text
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built,
    /// [`AnalysisError::ImmichConnectionError`] when the request fails,
    /// and [`AnalysisError::HttpError`] when every key answers with a non-success status.
    pub async fn update_description(
        &self,
        asset_id: &Uuid,
        description: &str,
    ) -> Result<(), AnalysisError> {
        let url = self.endpoint(&format!("/api/assets/{asset_id}"))?;
        let body = serde_json::json!({ "description": description });

        // Repeating the same update is harmless, so one whose answer got lost is sent again.
        self.retry_transient(|| async {
            match self.send_update(asset_id, &url, &body).await {
                Ok((key, _)) => {
                    self.learn_writer(asset_id, key);
                    Ok(())
                }
                Err(failures) => {
                    if failures.all_not_found() {
                        warn!(
                            "No configured Immich key can update asset {asset_id}: its owner has no \
                             key here (partner/shared access is read-only) or the key lacks asset.update"
                        );
                    }
                    Err(failures.into_error(*asset_id))
                }
            }
        })
        .await
    }

    /// Checks if an asset already has a description via API.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    ///
    /// # Returns
    /// `true` if description exists and is non-empty, `false` otherwise.
    ///
    /// # Errors
    /// Returns every error [`Self::get_asset_metadata`] can return.
    pub async fn has_description(&self, asset_id: &Uuid) -> Result<bool, AnalysisError> {
        self.get_description(asset_id)
            .await
            .map(|desc| desc.is_some())
    }

    /// Checks if an asset exists via API.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    ///
    /// # Returns
    /// `true` if any key can read the asset, `false` only if **every** key answered "not found".
    /// Defaults to `true` on other failures (conservative: let the write fail instead of skipping
    /// a valid asset); those failures are logged.
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built;
    /// failing requests are deliberately reported as a successful existence check.
    pub async fn asset_exists(&self, asset_id: &Uuid) -> Result<bool, AnalysisError> {
        match self.get_asset_metadata(asset_id).await {
            Ok(_) => Ok(true),
            Err(AnalysisError::AssetNotFound { .. }) => Ok(false),
            Err(err @ AnalysisError::InvalidConfig { .. }) => Err(err),
            Err(err) => {
                warn!(
                    "Could not check whether asset {asset_id} exists, assuming it does: {}",
                    err.user_message()
                );
                Ok(true)
            }
        }
    }

    /// Gets full metadata for an asset including EXIF information.
    ///
    /// Calls `GET /api/assets/{id}` (requires `asset.read` permission).
    /// Tries the asset's owner key first, then the other keys.
    ///
    /// # Returns
    /// `AssetMetadata` containing all available metadata
    ///
    /// # Errors
    /// Returns [`AnalysisError::InvalidConfig`] when the asset URL cannot be built,
    /// [`AnalysisError::AssetNotFound`] when every key answers "not found",
    /// [`AnalysisError::ImmichConnectionError`] when the request fails,
    /// [`AnalysisError::HttpError`] when a key answers with another non-success status,
    /// and [`AnalysisError::JsonParsing`] when the metadata body cannot be parsed.
    pub async fn get_asset_metadata(
        &self,
        asset_id: &Uuid,
    ) -> Result<AssetMetadata, AnalysisError> {
        let url = self.endpoint(&format!("/api/assets/{asset_id}"))?;

        self.retry_transient(|| async {
            let (_, response) = self
                .send_for_asset(asset_id, |client| client.get(url.clone()))
                .await
                .map_err(|failures| failures.into_lookup_error(*asset_id))?;
            let metadata: AssetMetadata = read_json(response, Subject::Asset(*asset_id)).await?;
            // Any JSON object would parse as an asset without a description, which the
            // overwrite policy reads as "nothing to lose here".
            let is_requested = metadata
                .id
                .as_deref()
                .and_then(|id| Uuid::parse_str(id).ok())
                == Some(*asset_id);
            if is_requested {
                Ok(metadata)
            } else {
                Err(AnalysisError::JsonParsing {
                    subject: Subject::Asset(*asset_id),
                    error: "the answer does not describe the requested asset".to_owned(),
                })
            }
        })
        .await
    }

    /// Gets the existing description for an asset, if any.
    ///
    /// # Returns
    /// `Some(description)` if a non-empty description exists, `None` otherwise.
    ///
    /// # Errors
    /// Returns every error [`Self::get_asset_metadata`] can return.
    pub async fn get_description(&self, asset_id: &Uuid) -> Result<Option<String>, AnalysisError> {
        self.get_asset_metadata(asset_id)
            .await
            .map(|metadata| metadata.description().map(ToOwned::to_owned))
    }
}
