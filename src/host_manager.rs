use crate::{
    args::{Args, Interface},
    circuit_breaker::{
        Blocked, BreakerConfig, BreakerState, CircuitBreakers, Failure, Lease, exponential, jitter,
        parse_retry_after,
    },
    error::{AnalysisError, Subject},
    health::{mark_activity, sleep_with_heartbeat},
    utils::{
        ProviderMessageClass, classify_provider_message, clean_ai_text, closest_name,
        default_headers, excerpt, format_error_chain, image_bytes_to_png_base64, is_model_served,
    },
};
use bytes::Bytes;
use log::{debug, error, info, warn};
use reqwest::{
    Client, StatusCode,
    header::{HeaderValue, RETRY_AFTER},
};
use serde_json::Value;
use std::{
    collections::HashSet,
    num::NonZeroU32,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime},
};
use uuid::Uuid;

/// First wait before the startup model check is repeated; doubles from there.
pub const MODEL_CHECK_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct ImageAnalysisResult {
    pub description: String,
    pub asset_id: Uuid,
}

impl Interface {
    /// Returns the API endpoint path for the given interface.
    #[inline]
    #[must_use]
    pub const fn endpoint(self) -> &'static str {
        match self {
            Self::Ollama => "/api/chat",
            Self::Llamacpp | Self::OpenRouter => "/v1/chat/completions",
        }
    }

    /// Returns the models list endpoint path for the given interface.
    #[inline]
    #[must_use]
    pub const fn models_list_endpoint(self) -> &'static str {
        match self {
            Self::Ollama => "/api/tags",
            Self::Llamacpp | Self::OpenRouter => "/v1/models",
        }
    }

    /// Returns `true` if the interface supports Bearer token authentication.
    #[inline]
    #[must_use]
    pub const fn supports_bearer_auth(self) -> bool {
        match self {
            Self::Ollama => false,
            Self::Llamacpp | Self::OpenRouter => true,
        }
    }

    /// Returns `true` if a host without a models list can be verified via a test completion.
    #[inline]
    #[must_use]
    pub const fn supports_completion_fallback(self) -> bool {
        match self {
            Self::Ollama | Self::OpenRouter => false,
            Self::Llamacpp => true,
        }
    }

    /// Returns `true` if the interface uses Ollama-style name:tag aliasing
    /// (a bare name like `llava` is equivalent to `llava:latest`).
    #[inline]
    #[must_use]
    pub const fn ollama_tag_semantics(self) -> bool {
        match self {
            Self::Ollama => true,
            Self::Llamacpp | Self::OpenRouter => false,
        }
    }

    /// Returns the provider-reported message when this response body is a permanent
    /// content-policy rejection for this interface. Only messages that positively signal
    /// a content-policy block qualify; transient and unknown messages do not.
    pub fn permanent_rejection_message(self, json_value: &Value) -> Option<String> {
        match self {
            Self::Ollama | Self::Llamacpp => None,
            Self::OpenRouter => {
                let error = json_value.get("error")?;
                let message = match error {
                    Value::String(msg) => Some(msg.as_str()),
                    Value::Object(_) => error.get("message").and_then(Value::as_str),
                    _ => None,
                }?;
                let trimmed = message.trim();
                (classify_provider_message(trimmed) == ProviderMessageClass::ContentPolicyBlock)
                    .then(|| trimmed.to_owned())
            }
        }
    }

    /// The error a host reported inside a 200 answer, with its HTTP status when it names one.
    ///
    /// `OpenRouter` and proxies such as `LiteLLM` commit to a 200 before the model behind them
    /// has answered, so its rate limits and outages arrive in the body. A message that reads as
    /// transient but has no code counts as 503.
    #[must_use]
    pub fn error_in_body(self, json_value: &Value) -> Option<(Option<StatusCode>, String)> {
        let error = json_value
            .get("error")
            .or_else(|| json_value.pointer("/choices/0/error"))
            .filter(|error| !error.is_null())?;
        let message = error
            .as_str()
            .or_else(|| error.get("message").and_then(Value::as_str))
            .map_or_else(|| error.to_string(), str::to_owned);
        let status = error
            .get("code")
            .and_then(|code| {
                code.as_u64()
                    .or_else(|| code.as_str().and_then(|text| text.parse().ok()))
            })
            .and_then(|code| u16::try_from(code).ok())
            .and_then(|code| StatusCode::from_u16(code).ok())
            .filter(|status| status.is_client_error() || status.is_server_error())
            .or_else(|| {
                (classify_provider_message(&message) == ProviderMessageClass::Transient)
                    .then_some(StatusCode::SERVICE_UNAVAILABLE)
            });
        Some((status, message))
    }

    /// Whether the model stopped at its output or context limit, so the text ends mid-way.
    #[must_use]
    pub fn is_cut_short(self, json_value: &Value) -> bool {
        let reason = match self {
            Self::Ollama => json_value.get("done_reason"),
            Self::Llamacpp | Self::OpenRouter => json_value.pointer("/choices/0/finish_reason"),
        };
        reason.and_then(Value::as_str) == Some("length")
    }

    /// Builds the minimal test completion request body for the given interface.
    #[must_use]
    pub fn build_test_completion_body(self, model_name: &str) -> Value {
        match self {
            Self::Ollama => serde_json::json!({
                "model": model_name,
                "messages": [
                    {
                        "role": "user",
                        "content": "Reply with OK"
                    }
                ],
                "stream": false,
            }),
            Self::Llamacpp | Self::OpenRouter => serde_json::json!({
                "model": model_name,
                "messages": [
                    {
                        "role": "user",
                        "content": "Reply with OK"
                    }
                ],
                "max_tokens": 8_i32,
                "stream": false,
            }),
        }
    }

    /// Extracts model identifiers from a models list response body.
    pub fn model_names(self, json_value: &Value) -> Vec<String> {
        match self {
            Self::Ollama => json_value
                .get("models")
                .and_then(Value::as_array)
                .map_or_else(Vec::new, |models| {
                    models
                        .iter()
                        .filter_map(|model| model.get("name").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect()
                }),
            Self::Llamacpp | Self::OpenRouter => json_value
                .get("data")
                .and_then(Value::as_array)
                .map_or_else(Vec::new, |models| {
                    models
                        .iter()
                        .filter_map(|model| model.get("id").and_then(Value::as_str))
                        .map(str::to_owned)
                        .collect()
                }),
        }
    }

    /// Parses the response JSON and extracts the content string for the given interface.
    #[must_use]
    pub fn parse_response(self, json_value: &Value) -> Option<&str> {
        match self {
            Self::Ollama => json_value
                .get("message")
                .and_then(|msg| msg.get("content"))
                .and_then(|content| content.as_str()),
            Self::Llamacpp | Self::OpenRouter => json_value
                .get("choices")
                .and_then(|choices| choices.as_array())
                .and_then(|choices| choices.first())
                .and_then(|choice| choice.get("message"))
                .and_then(|msg| msg.get("content"))
                .and_then(|content| content.as_str()),
        }
    }

    /// Builds the JSON request body specific to the AI service interface.
    #[must_use]
    pub fn build_request_body(self, model_name: &str, prompt: &str, base64_image: &str) -> Value {
        match self {
            Self::Ollama => serde_json::json!({
                "model": model_name,
                "messages": [
                    {
                        "role": "user",
                        "content": prompt,
                        "images": [base64_image]
                    }
                ],
                "stream": false,
            }),
            Self::Llamacpp | Self::OpenRouter => serde_json::json!({
                "model": model_name,
                "messages": [
                    {
                        "role": "user",
                        "content": [
                            {
                                "type": "text",
                                "text": prompt
                            },
                            {
                                "type": "image_url",
                                "image_url": {
                                    "url": format!("data:image/png;base64,{}", base64_image)
                                }
                            }
                        ]
                    }
                ],
                "stream": false,
            }),
        }
    }

    /// Returns interface-specific HTTP headers to attach to requests, if any.
    #[must_use]
    pub fn additional_headers(self) -> Option<Vec<(&'static str, HeaderValue)>> {
        match self {
            Self::Ollama | Self::Llamacpp => None,
            Self::OpenRouter => Some(vec![
                (
                    "HTTP-Referer",
                    HeaderValue::from_static(env!("CARGO_PKG_REPOSITORY")),
                ),
                (
                    "X-OpenRouter-Title",
                    HeaderValue::from_static("immich-analyze"),
                ),
            ]),
        }
    }
}

/// Which error of a sweep over the hosts to go by, given the one kept so far.
///
/// A host that is only down for now outweighs one that can never answer (wrong key, model not
/// loaded): giving up on the asset because of the latter would lose it to a passing outage.
fn sweep_error(kept: Option<AnalysisError>, new: AnalysisError) -> AnalysisError {
    match kept {
        Some(earlier) if earlier.is_retryable() && new.is_host_specific() => earlier,
        _ => new,
    }
}

/// What a failed request with `status` tells the host's circuit breaker.
fn failure_for(status: StatusCode, retry_after: Option<Duration>) -> Failure {
    if status == StatusCode::TOO_MANY_REQUESTS {
        Failure::RateLimited { retry_after }
    } else {
        Failure::Fault
    }
}

/// The final error of an analysis: one that is about the hosts becomes
/// [`AnalysisError::HostRefused`], so that the asset gets another try later.
fn refused_by_hosts(error: AnalysisError) -> AnalysisError {
    match error {
        AnalysisError::HttpError {
            status,
            subject: Subject::Asset(asset_id),
            response,
        } if matches!(
            status,
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN | StatusCode::NOT_FOUND
        ) =>
        {
            AnalysisError::HostRefused {
                status,
                asset_id,
                message: response,
            }
        }
        other => other,
    }
}

/// With unlimited retries, how many failed sweeps over the hosts pass between two checks of
/// whether they answer anything at all, see [`HostManager::works_without_this_image`].
const SWEEPS_PER_HOST_CHECK: u32 = 5;

/// Longest wait between two startup model checks.
const MAX_MODEL_CHECK_WAIT: Duration = Duration::from_mins(1);

enum HostCheck {
    Present,
    Missing { closest: Option<String> },
    Failed(AnalysisError),
}

#[derive(Debug, Clone)]
pub struct HostManager {
    hosts: Vec<String>,
    interface: Interface,
    client: Client,
    model_name: String,
    timeout: u64,
    max_retries: Option<NonZeroU32>,
    retry_delay: Duration,
    breakers: CircuitBreakers,
    permanently_unavailable_hosts: Arc<Mutex<HashSet<String>>>,
    api_key: Option<String>,
    max_image_size: u32,
}

impl HostManager {
    #[expect(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        hosts: Vec<String>,
        interface: Interface,
        client: Client,
        model_name: String,
        timeout: u64,
        max_retries: Option<NonZeroU32>,
        retry_delay: Duration,
        unavailable_duration: Duration,
        api_key: Option<String>,
        max_image_size: u32,
    ) -> Self {
        Self {
            hosts,
            interface,
            client,
            model_name,
            timeout,
            max_retries,
            retry_delay,
            breakers: CircuitBreakers::new(BreakerConfig {
                base_cooldown: unavailable_duration,
                max_cooldown: BreakerConfig::default()
                    .max_cooldown
                    .max(unavailable_duration),
                rate_limit_backoff: retry_delay,
                ..BreakerConfig::default()
            }),
            permanently_unavailable_hosts: Arc::new(Mutex::new(HashSet::new())),
            api_key,
            max_image_size,
        }
    }

    /// The hosts, limits and retry settings of `args`, for `model_name`.
    ///
    /// # Errors
    /// Returns reqwest's error when the HTTP client cannot be built.
    pub fn from_args(
        args: &Args,
        model_name: &str,
        max_retries: Option<NonZeroU32>,
    ) -> Result<Self, reqwest::Error> {
        let client = Client::builder()
            .timeout(Duration::from_secs(args.timeout))
            .default_headers(default_headers())
            .build()?;
        // Zero would hammer a host that refuses connections as fast as the CPU allows.
        let retry_delay = Duration::from_secs(args.retry_delay_seconds.max(1));
        let base_cooldown = Duration::from_secs(args.unavailable_duration);
        Ok(Self::new(
            args.hosts.clone(),
            args.interface,
            client,
            model_name.to_owned(),
            args.timeout,
            max_retries,
            retry_delay,
            base_cooldown,
            args.api_key.clone(),
            args.max_image_size,
        )
        .with_breaker_config(BreakerConfig {
            failure_threshold: args.breaker_failure_threshold,
            base_cooldown,
            max_cooldown: Duration::from_secs(args.breaker_max_cooldown).max(retry_delay),
            rate_limit_backoff: retry_delay,
        }))
    }

    /// Replaces the circuit-breaker tuning. `unavailable_duration` and `retry_delay` passed to
    /// [`Self::new`] already seed `base_cooldown` and `rate_limit_backoff`; use this to change
    /// the threshold or the cooldown ceiling. Resets all breaker state.
    #[must_use]
    pub fn with_breaker_config(mut self, config: BreakerConfig) -> Self {
        self.breakers = CircuitBreakers::new(BreakerConfig {
            max_cooldown: config.max_cooldown.max(config.base_cooldown),
            ..config
        });
        self
    }

    /// Current circuit-breaker state of `host`.
    #[must_use]
    pub fn breaker_state(&self, host: &str) -> BreakerState {
        self.breakers.state(host)
    }

    fn is_permanently_unavailable(&self, host: &str) -> bool {
        self.permanently_unavailable_hosts
            .lock()
            .expect("permanently_unavailable_hosts mutex poisoned")
            .contains(host)
    }

    /// Admits one request to the first host (in configured order) that is not in `tried`,
    /// not permanently unavailable, and whose breaker lets a request through.
    ///
    /// Returns `Ok(None)` once every usable host has been tried in this sweep, or when the
    /// untried hosts are all blocked but an earlier host in the sweep was reachable (the
    /// caller then backs off and starts a new sweep). When *nothing* has been tried yet and
    /// every usable host is blocked, waits for the earliest cooldown to end or a probe to
    /// finish instead of sending a request to a host known to be failing.
    ///
    /// # Errors
    /// Returns [`AnalysisError::AllHostsUnavailable`] when no host is configured or every host
    /// is permanently unavailable.
    ///
    /// # Panics
    /// Panics if the permanent availability mutex has been poisoned.
    pub async fn acquire_host(
        &self,
        tried: &HashSet<String>,
    ) -> Result<Option<Lease>, AnalysisError> {
        loop {
            let notified = self.breakers.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let mut candidates = 0_usize;
            let mut earliest: Option<Instant> = None;
            for host in &self.hosts {
                if tried.contains(host) || self.is_permanently_unavailable(host) {
                    continue;
                }
                candidates = candidates.saturating_add(1);
                match self.breakers.try_acquire(host) {
                    Ok(lease) => {
                        info!("Selected available {:?} host: {}", self.interface, host);
                        return Ok(Some(lease));
                    }
                    Err(Blocked::Until(until)) => {
                        earliest = Some(earliest.map_or(until, |current| current.min(until)));
                    }
                    Err(Blocked::ProbeInFlight) => {}
                }
            }

            if candidates == 0 {
                if tried.is_empty() {
                    error!("No {:?} hosts available at all", self.interface);
                    return Err(AnalysisError::AllHostsUnavailable);
                }
                return Ok(None);
            }
            if !tried.is_empty() {
                return Ok(None);
            }

            // Wake at least every 30 s so the health endpoint sees a live process while we
            // deliberately hold back requests.
            let heartbeat = Instant::now()
                .checked_add(Duration::from_secs(30))
                .unwrap_or_else(Instant::now);
            let wake_at = earliest.map_or(heartbeat, |until| until.min(heartbeat));
            debug!(
                "All {:?} hosts are paused by their circuit breakers, waiting up to {}s",
                self.interface,
                wake_at.saturating_duration_since(Instant::now()).as_secs()
            );
            tokio::select! {
                () = &mut notified => {}
                () = tokio::time::sleep_until(wake_at.into()) => {}
            }
            mark_activity();
        }
    }

    /// Records a fault against `host` outside a leased request, opening its breaker (used by
    /// the startup model check).
    pub fn mark_host_unavailable(&self, host: &str) {
        self.breakers.trip(host);
        warn!(
            "{}",
            rust_i18n::t!("host_manager.host_marked_unavailable", host = host)
        );
    }

    /// Marks `host` as permanently unavailable.
    ///
    /// # Panics
    /// Panics if the permanent availability mutex has been poisoned.
    pub fn mark_host_unavailable_forever(&self, host: &str) {
        self.permanently_unavailable_hosts
            .lock()
            .expect("permanently_unavailable_hosts mutex poisoned")
            .insert(host.to_owned());
        warn!(
            "{}",
            rust_i18n::t!(
                "host_manager.host_marked_permanently_unavailable",
                host = host
            )
        );
    }

    /// Sends `image_data` to a host for analysis and returns the trimmed description.
    ///
    /// Hosts are tried in turn, marking each one unavailable on failure, and the whole sweep
    /// is retried according to the configured retry limit and delay.
    ///
    /// # Errors
    /// Returns [`AnalysisError::ProviderRejected`] when
    /// the provider permanently refuses the image,
    /// [`AnalysisError::ProcessingError`] when the image
    /// cannot be encoded,
    /// [`AnalysisError::AllHostsUnavailable`] when no host
    /// can be selected, and the last non-retryable error otherwise.
    pub async fn analyze_image(
        &self,
        image_data: Bytes,
        prompt: &str,
        asset_id: Uuid,
    ) -> Result<ImageAnalysisResult, AnalysisError> {
        info!(
            "Starting {:?} analysis for asset: {asset_id}",
            self.interface
        );
        debug!("Model: {}, Timeout: {}s", self.model_name, self.timeout);

        let max_image_size = self.max_image_size;
        let base64_image = tokio::task::spawn_blocking(move || {
            image_bytes_to_png_base64(image_data, asset_id, max_image_size)
        })
        .await
        .map_err(|err| AnalysisError::ProcessingError {
            asset_id,
            error: format_error_chain(&err),
        })??;

        let request_body =
            self.interface
                .build_request_body(&self.model_name, prompt, &base64_image);
        drop(base64_image);

        let endpoint = self.interface.endpoint();

        let mut attempt: u32 = 0;
        loop {
            attempt = attempt.saturating_add(1);
            // Per sweep, so that an old outage does not hide what the hosts answer now.
            let mut last_error = None;

            if attempt > 1 {
                info!(
                    "Attempt {}/{} for image {}",
                    attempt,
                    self.max_retries
                        .map_or_else(|| "∞".to_owned(), |max| max.to_string()),
                    asset_id
                );
            }

            // Try each host once per sweep, as far as the circuit breakers allow
            let mut tried = HashSet::new();
            loop {
                let lease = match self.acquire_host(&tried).await {
                    Ok(Some(lease)) => lease,
                    Ok(None) => break,
                    Err(err) => {
                        error!(
                            "Failed to get available {:?} host: {:?}",
                            self.interface, err
                        );
                        return Err(err);
                    }
                };
                let host = lease.host().to_owned();
                tried.insert(host.clone());
                // What the breaker should learn from this request; `None` leaves it unchanged
                // (the host answered, but the answer itself was unusable).
                let mut failure: Option<Failure> = None;

                let url = format!("{}{}", host.trim_end_matches('/'), endpoint);
                info!("Making {:?} request to: {}", self.interface, url);

                // A single analysis can legitimately take up to `--timeout`; the health
                // endpoint's stale limit is derived from it, see `health::stale_after`.
                mark_activity();
                let mut request = self.client.post(&url).json(&request_body);

                if self.interface.supports_bearer_auth() {
                    if let Some(api_key) = &self.api_key {
                        debug!("Adding Authorization header with API key");
                        request = request.header("Authorization", format!("Bearer {api_key}"));
                    } else {
                        debug!("No API key provided for {:?} request", self.interface);
                    }
                }

                if let Some(additional_headers) = self.interface.additional_headers() {
                    for (header, value) in additional_headers {
                        debug!("Adding custom header: {header}={value:?}");
                        request = request.header(header, value);
                    }
                }

                match tokio::time::timeout(
                    Duration::from_secs(self.timeout.saturating_add(1)),
                    async {
                        debug!("Sending {:?} request...", self.interface);
                        request.send().await
                    },
                )
                .await
                {
                    Ok(Ok(response)) => {
                        let status = response.status();
                        debug!(
                            "Received {:?} response: {} {}",
                            self.interface,
                            status,
                            status.canonical_reason().unwrap_or("")
                        );

                        if response.status().is_success() {
                            // A body cut off mid-transfer (connection reset, the request
                            // timeout firing while the answer streams in) is a transport
                            // failure like any other: retryable, and it counts against the
                            // host. Reporting it as a processing error would drop the asset.
                            let response_text = match response.text().await {
                                Ok(text) => text,
                                Err(err) => {
                                    error!(
                                        "Failed to read {:?} response body for {asset_id}: {err}",
                                        self.interface
                                    );
                                    lease.fail(Failure::Fault);
                                    mark_activity();
                                    last_error = Some(AnalysisError::HttpClientError {
                                        asset_id: Some(asset_id),
                                        error: format_error_chain(&err),
                                    });
                                    continue;
                                }
                            };

                            debug!("Response body length: {} chars", response_text.len());

                            match serde_json::from_str::<Value>(&response_text) {
                                Ok(json_value) => {
                                    if let Some(provider_message) =
                                        self.interface.permanent_rejection_message(&json_value)
                                    {
                                        error!(
                                            "{:?} provider rejected request for {}: {}",
                                            self.interface, asset_id, provider_message
                                        );
                                        return Err(AnalysisError::ProviderRejected {
                                            status,
                                            asset_id,
                                            message: provider_message,
                                        });
                                    }
                                    let content = self
                                        .interface
                                        .parse_response(&json_value)
                                        .map(clean_ai_text);

                                    if let Some(description) =
                                        content.as_ref().filter(|text| !text.is_empty())
                                    {
                                        if self.interface.is_cut_short(&json_value) {
                                            warn!(
                                                "The answer for {asset_id} hit the model's length limit; its description may end mid-sentence"
                                            );
                                        }
                                        info!(
                                            "{:?} analysis successful for {}, description length: {}",
                                            self.interface,
                                            asset_id,
                                            description.len()
                                        );
                                        lease.succeed();
                                        return Ok(ImageAnalysisResult {
                                            description: description.clone(),
                                            asset_id,
                                        });
                                    }
                                    let error = match self.interface.error_in_body(&json_value) {
                                        Some((Some(code), response)) => AnalysisError::HttpError {
                                            status: code,
                                            subject: Subject::Asset(asset_id),
                                            response,
                                        },
                                        Some((None, message)) => AnalysisError::JsonParsing {
                                            subject: Subject::Asset(asset_id),
                                            error: message,
                                        },
                                        None if content.is_some() => {
                                            AnalysisError::EmptyResponse { asset_id }
                                        }
                                        None => AnalysisError::JsonParsing {
                                            subject: Subject::Asset(asset_id),
                                            error: "No content field found in response".to_owned(),
                                        },
                                    };
                                    warn!("No usable answer for {asset_id} from {host}: {error}");
                                    if let AnalysisError::HttpError { status: code, .. } = &error
                                        && error.is_retryable()
                                    {
                                        failure = Some(failure_for(*code, None));
                                    }
                                    last_error = Some(sweep_error(last_error, error));
                                }
                                Err(parse_error) => {
                                    error!(
                                        "Failed to parse response as JSON for {asset_id}: {parse_error}"
                                    );
                                    let error = AnalysisError::JsonParsing {
                                        subject: Subject::Asset(asset_id),
                                        error: format_error_chain(&parse_error),
                                    };
                                    last_error = Some(sweep_error(last_error, error));
                                }
                            }
                        } else {
                            let retry_after = response
                                .headers()
                                .get(RETRY_AFTER)
                                .and_then(|value| value.to_str().ok())
                                .and_then(|value| parse_retry_after(value, SystemTime::now()));
                            let response_text = response.text().await.unwrap_or_default();
                            error!(
                                "{:?} HTTP error {} for {}: {}",
                                self.interface,
                                status,
                                asset_id,
                                excerpt(&response_text)
                            );
                            let error = if matches!(
                                status,
                                StatusCode::BAD_REQUEST
                                    | StatusCode::FORBIDDEN
                                    | StatusCode::UNPROCESSABLE_ENTITY
                            ) && let Ok(json_value) =
                                serde_json::from_str::<Value>(&response_text)
                                && let Some(provider_message) =
                                    self.interface.permanent_rejection_message(&json_value)
                            {
                                AnalysisError::ProviderRejected {
                                    status,
                                    asset_id,
                                    message: provider_message,
                                }
                            } else {
                                AnalysisError::HttpError {
                                    status,
                                    subject: Subject::Asset(asset_id),
                                    response: excerpt(&response_text),
                                }
                            };
                            if error.is_retryable() {
                                failure = Some(failure_for(status, retry_after));
                            } else if !error.is_host_specific() {
                                return Err(error);
                            }
                            last_error = Some(sweep_error(last_error, error));
                        }
                    }
                    Ok(Err(err)) => {
                        error!(
                            "{:?} request failed for {}: {}",
                            self.interface, asset_id, err
                        );
                        failure = Some(Failure::Fault);
                        last_error = Some(AnalysisError::HttpClientError {
                            asset_id: Some(asset_id),
                            error: format_error_chain(&err),
                        });
                    }
                    Err(_) => {
                        warn!(
                            "{:?} request to {} timed out after {}s for {}",
                            self.interface, host, self.timeout, asset_id
                        );
                        failure = Some(Failure::Fault);
                        last_error = Some(AnalysisError::AiRequestTimeout);
                    }
                }
                mark_activity();
                match failure {
                    Some(kind) => lease.fail(kind),
                    None => drop(lease),
                }
            }

            if let Some(last_err) = &last_error
                && !last_err.is_retryable()
            {
                return Err(refused_by_hosts(last_err.clone()));
            }

            if self.max_retries.is_none()
                && attempt.checked_rem(SWEEPS_PER_HOST_CHECK) == Some(0)
                && let Some(last_err) = &last_error
                && self.works_without_this_image(last_err).await
            {
                warn!(
                    "Setting {asset_id} aside after {attempt} attempts: the AI host answers other requests, but not this image ({last_err})"
                );
                return Err(last_err.clone());
            }

            if self.max_retries.is_none_or(|max| attempt < max.get()) {
                let backoff = exponential(
                    self.retry_delay,
                    attempt,
                    self.breakers.config().max_cooldown,
                );
                let delay = backoff.saturating_add(jitter(backoff));
                info!(
                    "All hosts failed for {}, waiting {}s before retry",
                    asset_id,
                    delay.as_secs()
                );
                sleep_with_heartbeat(delay).await;
            } else {
                return Err(last_error.unwrap_or(AnalysisError::AllHostsUnavailable));
            }
        }
    }

    /// Whether a host answers a short text request although the analysis keeps failing with
    /// `error`, which then is about the image: some make a model server crash or time out every
    /// time. Unlimited retries are meant for outages; spent on such an image, they would hold a
    /// slot forever, and with `--max-concurrent 1` the whole library with it.
    ///
    /// A host that answers starts over with a closed circuit breaker. A rate limit is no reason
    /// to check: it says nothing about the image.
    async fn works_without_this_image(&self, error: &AnalysisError) -> bool {
        if matches!(
            error,
            AnalysisError::HttpError { status, .. } if *status == StatusCode::TOO_MANY_REQUESTS
        ) {
            return false;
        }
        for host in &self.hosts {
            if self.is_permanently_unavailable(host) {
                continue;
            }
            let check = self.test_completion(host).await;
            mark_activity();
            if matches!(check, HostCheck::Present) {
                self.breakers.close(host);
                return true;
            }
        }
        false
    }

    /// Verifies that at least one host serves the configured model.
    ///
    /// Hosts without the model are left out for the rest of the run, and once another host is
    /// usable, hosts that did not answer start with their circuit breaker open. While no host is
    /// usable but one may still come up (unreachable, 5xx, 429: a model server that starts more
    /// slowly after a reboot), the check is repeated after `first_wait`, doubling up to a minute,
    /// for as long as it takes.
    ///
    /// # Errors
    /// Returns [`AnalysisError::NoHostsConfigured`] when no host is configured, and
    /// [`AnalysisError::ModelNotFound`] or the underlying failure when waiting cannot help (the
    /// model is missing, the API key is refused).
    pub async fn wait_for_model(&self, first_wait: Duration) -> Result<(), AnalysisError> {
        let mut checks = 0_u32;
        loop {
            let failed = self.check_model().await?;
            let Some(err) = failed else {
                return Ok(());
            };
            checks = checks.saturating_add(1);
            let wait = exponential(first_wait, checks, MAX_MODEL_CHECK_WAIT);
            warn!(
                "No AI host is ready yet ({}); checking again in {}s",
                err.user_message(),
                wait.as_secs()
            );
            sleep_with_heartbeat(wait).await;
        }
    }

    /// Checks every host once. `Ok(None)` when one serves the model, `Ok(Some(_))` with a failure
    /// that may pass when none does yet, `Err` when none ever will.
    async fn check_model(&self) -> Result<Option<AnalysisError>, AnalysisError> {
        let mut unanswered = Vec::new();
        let mut may_pass: Option<AnalysisError> = None;
        let mut final_error = AnalysisError::NoHostsConfigured;
        let mut at_least_one = false;
        for host in &self.hosts {
            if self.is_permanently_unavailable(host) {
                continue;
            }
            let check = self.check_host(host).await;
            // Each check may take a full AI timeout (loading the model).
            mark_activity();
            match check {
                HostCheck::Present => {
                    info!(
                        "Configured model '{}' found on host {host}",
                        self.model_name
                    );
                    at_least_one = true;
                }
                HostCheck::Missing { closest } => {
                    warn!(
                        "Configured model '{}' not found on host {host}",
                        self.model_name
                    );
                    self.mark_host_unavailable_forever(host);
                    final_error = AnalysisError::ModelNotFound {
                        model: self.model_name.clone(),
                        host: host.clone(),
                        closest,
                    };
                }
                HostCheck::Failed(err) => {
                    error!("Model preflight check failed for host {host}: {err}");
                    unanswered.push(host);
                    if err.is_retryable() {
                        may_pass = Some(err);
                    } else {
                        final_error = err;
                    }
                }
            }
        }

        if at_least_one {
            // Not while still waiting: every repeated check would lengthen the pause, and the
            // first analysis would sit it out although the host is up.
            for host in unanswered {
                self.mark_host_unavailable(host);
            }
            Ok(None)
        } else if may_pass.is_some() {
            Ok(may_pass)
        } else {
            Err(final_error)
        }
    }

    async fn check_host(&self, host: &str) -> HostCheck {
        let url = format!(
            "{}{}",
            host.trim_end_matches('/'),
            self.interface.models_list_endpoint()
        );
        let mut request = self.client.get(&url);
        if self.interface.supports_bearer_auth()
            && let Some(key) = self.api_key.as_deref()
        {
            request = request.header("Authorization", format!("Bearer {key}"));
        }

        let available: Vec<String> = match request.send().await {
            Ok(response) if response.status().is_success() => {
                match response.json::<Value>().await {
                    Ok(value) => self.interface.model_names(&value),
                    Err(err) => {
                        return HostCheck::Failed(AnalysisError::JsonParsing {
                            subject: Subject::ModelsList,
                            error: format_error_chain(&err),
                        });
                    }
                }
            }
            Ok(_) if self.interface.supports_completion_fallback() => {
                return self.test_completion(host).await;
            }
            Ok(response) => {
                let status = response.status();
                return HostCheck::Failed(AnalysisError::HttpError {
                    status,
                    subject: Subject::ModelsList,
                    response: excerpt(&response.text().await.unwrap_or_default()),
                });
            }
            Err(err) => {
                return HostCheck::Failed(AnalysisError::HttpClientError {
                    asset_id: None,
                    error: format_error_chain(&err),
                });
            }
        };

        let closest = closest_name(&self.model_name, &available);
        if is_model_served(self.interface, &self.model_name, &available) {
            HostCheck::Present
        } else if self.interface.supports_completion_fallback() {
            match self.test_completion(host).await {
                HostCheck::Missing { .. } => HostCheck::Missing { closest },
                host_check => host_check,
            }
        } else {
            HostCheck::Missing { closest }
        }
    }

    /// Verifies the model via a minimal chat completion, used when a host does not expose a models list
    async fn test_completion(&self, host: &str) -> HostCheck {
        let url = format!(
            "{}{}",
            host.trim_end_matches('/'),
            self.interface.endpoint()
        );
        let mut request = self
            .client
            .post(&url)
            .json(&self.interface.build_test_completion_body(&self.model_name));
        if self.interface.supports_bearer_auth()
            && let Some(key) = self.api_key.as_deref()
        {
            request = request.header("Authorization", format!("Bearer {key}"));
        }

        match request.send().await {
            Ok(response) if response.status().is_success() => {
                // A proxy may report the failure of the model behind it inside a 200.
                let body = response.json::<Value>().await.unwrap_or_default();
                match self.interface.error_in_body(&body) {
                    None => HostCheck::Present,
                    Some((status, message)) => HostCheck::Failed(AnalysisError::HttpError {
                        status: status.unwrap_or(StatusCode::SERVICE_UNAVAILABLE),
                        subject: Subject::TestCompletion,
                        response: message,
                    }),
                }
            }
            Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
                HostCheck::Missing { closest: None }
            }
            Ok(response) => HostCheck::Failed(AnalysisError::HttpError {
                status: response.status(),
                subject: Subject::TestCompletion,
                response: excerpt(&response.text().await.unwrap_or_default()),
            }),
            Err(err) => HostCheck::Failed(AnalysisError::HttpClientError {
                asset_id: None,
                error: format_error_chain(&err),
            }),
        }
    }
}
