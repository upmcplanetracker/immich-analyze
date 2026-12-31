use crate::{
    args::{Interface, OverwritePolicy},
    error::AnalysisError,
    host_manager::ImageAnalysisResult,
    immich_api::ApiProvider,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use image::{DynamicImage, ImageDecoder as _, ImageReader, metadata::Orientation};
use log::{debug, error, warn};
use regex::Regex;
use reqwest::{
    StatusCode,
    header::{HeaderMap, HeaderValue, USER_AGENT},
};
use std::{
    borrow::Cow,
    error::Error,
    io::Cursor,
    sync::{Once, OnceLock},
};
use strsim::levenshtein;
use uuid::Uuid;

/// What to do with one asset, decided by [`check_overwrite_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OverwriteDecision {
    /// Leave the asset alone (it already has the description the policy asks for).
    Skip,
    /// Leave the asset alone: the AI provider permanently rejected it earlier.
    SkipBlocked { reason: String },
    /// Analyze it; the asset has no description worth keeping (or the policy is `all`).
    AnalyzeFresh,
    /// Analyze it; the asset has this description, which contains no `[AI]` block
    /// (`missing-ai` policy). The human text is kept and the AI block appended.
    PreserveExisting(String),
}

/// Distinctive marker embedded in a stored description for assets the AI provider
/// permanently rejected.
pub const BLOCKED_MARKER_PREFIX: &str = "IMMICH-ANALYZE:BLOCKED";

/// Builds the marker text persisted for a permanently rejected asset.
#[must_use]
pub fn blocked_marker_text(status: StatusCode, message: &str) -> String {
    if status.is_success() {
        format!("{BLOCKED_MARKER_PREFIX}: {message}")
    } else {
        format!("{BLOCKED_MARKER_PREFIX}: {message} (HTTP {status})")
    }
}

/// Extracts the reason recorded in a permanent-rejection marker, if the given
/// description is one. Returns `None` for any other description.
#[must_use]
pub fn extract_blocked_reason(description: &str) -> Option<String> {
    let (_, after) = description.split_once(BLOCKED_MARKER_PREFIX)?;
    let unwrapped = match after.split_once("[/AI]") {
        Some((before, _)) => before,
        None => after,
    };
    let reason = unwrapped.strip_prefix(": ").unwrap_or(unwrapped).trim();
    if reason.is_empty() {
        None
    } else {
        Some(reason.to_owned())
    }
}

/// Build the default HTTP header(s) for outgoing API requests.
#[must_use]
pub fn default_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    // A version string is plain ASCII in practice; fall back to the bare product
    // name rather than fail if a build was stamped with something unusable.
    let user_agent = HeaderValue::from_str(&format!("immich-analyze/{}", crate::VERSION))
        .unwrap_or_else(|_| HeaderValue::from_static("immich-analyze"));
    headers.insert(USER_AGENT, user_agent);
    headers
}

/// The answer without the model's reasoning, which some servers leave in the text as
/// `<think>…</think>` (the opening tag is sometimes missing). Empty when the answer never got
/// past the reasoning.
fn without_reasoning(text: &str) -> &str {
    match text.rsplit_once("</think>") {
        Some((_, answer)) => answer,
        None if text.trim_start().starts_with("<think>") => "",
        None => text,
    }
}

/// Prepares text from a model for storage: removes its reasoning, control characters and
/// `[AI]`/`[/AI]` markers.
///
/// Immich's database refuses NUL, so the write would fail every time. A marker inside the text
/// would end the stored block early, and the rest would count as human text.
#[must_use]
pub fn clean_ai_text(text: &str) -> String {
    // Control characters first: one inside a marker hides it until it is taken out.
    let mut cleaned: String = without_reasoning(text)
        .chars()
        .filter(|chr| !chr.is_control() || matches!(chr, '\n' | '\t'))
        .collect();
    // Taking out one marker can leave another behind (`[/[/AI]AI]`), so repeat until none is
    // left. Every pass shortens the text.
    while cleaned.contains("[AI]") || cleaned.contains("[/AI]") {
        cleaned = cleaned.replace("[AI]", "").replace("[/AI]", "");
    }
    cleaned.trim().to_owned()
}

static AI_BLOCK_PATTERN: OnceLock<Regex> = OnceLock::new();

/// Returns the regex matching `[AI]...[/AI]` blocks in stored descriptions.
///
/// # Panics
/// Panics if the constant AI block pattern fails to compile.
pub fn get_ai_block_pattern() -> &'static Regex {
    AI_BLOCK_PATTERN
        .get_or_init(|| Regex::new(r"(?s)\[AI\].*?\[/AI\]").expect("Invalid AI block regex"))
}

/// Teaches the `image` crate to recognize and read JPEG XL, which Immich can use for its
/// thumbnails. Only the first call does anything.
fn enable_jpeg_xl() {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| {
        jxl_image_rs_integration::register_image_decoding_hook();
    });
}

/// Decodes an image and turns it the way it is meant to be seen.
///
/// Phones store portrait photos sideways and note the rotation in the EXIF data, which the PNG for
/// the model doesn't have. Immich has already turned its thumbnails and previews; with
/// `fullsize` it can send the original.
fn decode_upright(image_data: &[u8]) -> image::ImageResult<DynamicImage> {
    let mut decoder = ImageReader::new(Cursor::new(image_data))
        .with_guessed_format()?
        .into_decoder()?;
    // `ImageReader::decode` checks this; `into_decoder` doesn't. A small file can claim to be huge.
    image::Limits::default().reserve(decoder.total_bytes())?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

/// Whether `image_data` is an AVIF file, which cannot be decoded here.
fn is_avif(image_data: &[u8]) -> bool {
    matches!(image_data.get(4..12), Some(b"ftypavif" | b"ftypavis"))
}

/// Re-encodes `image_data` as a base64-encoded PNG, downscaling to `max_image_size` on the
/// longest edge when that limit is non-zero.
///
/// # Errors
/// Returns [`AnalysisError::EmptyFile`] when `image_data` is empty, and
/// [`AnalysisError::ProcessingError`] when the bytes cannot be decoded
/// or the re-encoded PNG cannot be produced.
pub fn image_bytes_to_png_base64(
    image_data: Bytes,
    asset_id: Uuid,
    max_image_size: u32,
) -> Result<String, AnalysisError> {
    if image_data.is_empty() {
        return Err(AnalysisError::EmptyFile { asset_id });
    }
    enable_jpeg_xl();
    let decoded = decode_upright(&image_data).map_err(|err| AnalysisError::ProcessingError {
        asset_id,
        error: if is_avif(&image_data) {
            "Immich sent an AVIF original, which cannot be read here; use the thumbnail or preview size".to_owned()
        } else {
            format_error_chain(&err)
        },
    })?;
    drop(image_data);
    // A high dynamic range JPEG XL decodes to floating point, which PNG has no room for.
    let image = match decoded {
        DynamicImage::ImageRgb32F(_) => DynamicImage::from(decoded.into_rgb8()),
        DynamicImage::ImageRgba32F(_) => DynamicImage::from(decoded.into_rgba8()),
        other => other,
    };
    let mut png_data = Cursor::new(Vec::new());
    let output_image = if max_image_size > 0 && image.width().max(image.height()) > max_image_size {
        let resized = image.resize(
            max_image_size,
            max_image_size,
            image::imageops::FilterType::Lanczos3,
        );
        debug!(
            "Downscaling {asset_id} from {}x{} to {}x{}",
            image.width(),
            image.height(),
            resized.width(),
            resized.height()
        );
        drop(image);
        resized
    } else {
        image
    };
    output_image
        .write_to(&mut png_data, image::ImageFormat::Png)
        .map_err(|err| AnalysisError::ProcessingError {
            asset_id,
            error: format_error_chain(&err),
        })?;
    Ok(STANDARD.encode(png_data.into_inner()))
}

/// Check overwrite policy and return decision on how to handle the asset.
///
/// Reads the asset once (`GET /api/assets/{id}`) and decides from its description.
///
/// # Errors
/// Returns [`AnalysisError::AssetNotFound`] when no configured key can see the asset,
/// and propagates any other lookup failure — except with [`OverwritePolicy::All`], which does
/// not need the description and treats an inconclusive lookup as "the asset is there".
pub async fn check_overwrite_policy(
    immich_api_provider: &ApiProvider,
    asset_id: &Uuid,
    overwrite_policy: OverwritePolicy,
) -> Result<OverwriteDecision, AnalysisError> {
    let metadata = match immich_api_provider.get_asset_metadata(asset_id).await {
        Ok(metadata) => metadata,
        Err(err @ (AnalysisError::AssetNotFound { .. } | AnalysisError::InvalidConfig { .. })) => {
            return Err(err);
        }
        Err(err) if overwrite_policy == OverwritePolicy::All => {
            warn!(
                "Could not read asset {asset_id}, assuming it exists: {}",
                err.user_message()
            );
            return Ok(OverwriteDecision::AnalyzeFresh);
        }
        Err(err) => return Err(err),
    };

    let description = metadata.description();
    if let Some(reason) = description.and_then(extract_blocked_reason)
        && overwrite_policy != OverwritePolicy::All
    {
        return Ok(OverwriteDecision::SkipBlocked { reason });
    }

    Ok(match (overwrite_policy, description) {
        (OverwritePolicy::All, _) | (_, None) => OverwriteDecision::AnalyzeFresh,
        (OverwritePolicy::None, Some(_)) => OverwriteDecision::Skip,
        (OverwritePolicy::MissingAi, Some(desc)) if get_ai_block_pattern().is_match(desc) => {
            OverwriteDecision::Skip
        }
        (OverwritePolicy::MissingAi, Some(desc)) => {
            OverwriteDecision::PreserveExisting(desc.to_owned())
        }
    })
}

/// Builds the description to store for an asset.
///
/// The AI text is wrapped in `[AI]...[/AI]` markers unless `disable_ai_wrapper` is set, in
/// which case the plain AI text replaces the whole description. When `keep_human_text` is set
/// (see [`crate::config::ProcessingContext::keeps_human_text`]), an existing `[AI]...[/AI]`
/// block is replaced in place, keeping any surrounding human-written text; if the existing text
/// contains no AI block, the new block is appended instead. Without it the stored description
/// is just the AI block.
///
/// `existing_description` is the description the caller already knows about. `None` means
/// "unknown", not "empty": with `keep_human_text` set this function then looks the description
/// up itself via [`ApiProvider::get_description`].
///
/// # Errors
/// Returns every error [`ApiProvider::get_description`] can return:
/// [`AnalysisError::InvalidConfig`], [`AnalysisError::HttpClientError`],
/// [`AnalysisError::HttpError`], and [`AnalysisError::JsonParsing`].
pub async fn build_final_description(
    analysis: &ImageAnalysisResult,
    immich_api_provider: &ApiProvider,
    keep_human_text: bool,
    existing_description: Option<String>,
    disable_ai_wrapper: bool,
) -> Result<String, AnalysisError> {
    let ai_text = clean_ai_text(&analysis.description);
    if disable_ai_wrapper {
        return Ok(ai_text);
    }

    let ai_wrapped = format!("[AI]\n{ai_text}\n[/AI]");

    if !keep_human_text {
        return Ok(ai_wrapped);
    }

    let existing = match existing_description {
        Some(desc) => desc,
        None => match immich_api_provider
            .get_description(&analysis.asset_id)
            .await
        {
            Ok(Some(desc)) => desc,
            Ok(None) => return Ok(ai_wrapped),
            Err(err) => {
                warn!(
                    "Failed to get existing description for asset {}, cannot preserve human text: {}",
                    analysis.asset_id, err
                );
                return Err(err);
            }
        },
    };

    Ok(merge_ai_block(&existing, &ai_wrapped))
}

/// Puts `ai_block` in place of the first `[AI]...[/AI]` block of `existing`, or after it.
///
/// The block goes after the existing text when that has no AI block. The text around the block is kept verbatim apart from
/// surrounding whitespace, and the parts are separated by one blank line.
///
/// The block is spliced in by position rather than through a regex replacement, so `$` in the
/// AI text (`"costs $20"`) is never read as a capture-group reference.
#[must_use]
pub fn merge_ai_block(existing: &str, ai_block: &str) -> String {
    let (before, after) = get_ai_block_pattern()
        .find(existing)
        .map_or((existing, ""), |found| {
            (
                existing.get(..found.start()).unwrap_or_default(),
                existing.get(found.end()..).unwrap_or_default(),
            )
        });
    [before.trim(), ai_block, after.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The human-written part of a stored description: every `[AI]...[/AI]` block and every line
/// carrying a [`BLOCKED_MARKER_PREFIX`] marker removed. `None` when nothing is left.
///
/// Descriptions written with `--disable-ai-wrapper` cannot be told apart from human text and
/// are returned unchanged (apart from blocked-marker lines).
#[must_use]
pub fn human_text(description: &str) -> Option<String> {
    let kept = get_ai_block_pattern()
        .split(description)
        .flat_map(str::lines)
        .filter(|line| !line.contains(BLOCKED_MARKER_PREFIX))
        .collect::<Vec<_>>()
        .join("\n");
    // Collapse the blank lines left behind by removed blocks.
    let collapsed = kept
        .split("\n\n")
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    if collapsed.is_empty() {
        None
    } else {
        Some(collapsed)
    }
}

/// Validates argument combinations, reporting conflicts to the user.
///
/// # Errors
/// Returns an error when `--combined` and `--monitor` are requested at the same time, and when
/// `--disable-ai-wrapper` is combined with `--overwrite-policy missing-ai`: without `[AI]`
/// markers every asset looks unprocessed, so each run would replace every description,
/// human-written captions included.
pub fn validate_args(args: &crate::args::Args) -> Result<(), Box<dyn Error>> {
    if args.combined && args.monitor {
        error!("{}", rust_i18n::t!("error.incompatible_flags"));
        error!("{}", rust_i18n::t!("error.combined_monitor_conflict"));
        error!("{}", rust_i18n::t!("error.use_combined_or_monitor"));
        Err("incompatible flags".into())
    } else {
        let policy = args.effective_overwrite_policy();
        if args.disable_ai_wrapper && policy == OverwritePolicy::MissingAi {
            error!("{}", rust_i18n::t!("error.disable_ai_wrapper_missing_ai"));
            return Err("incompatible flags".into());
        }
        if args.preserve_human && policy == OverwritePolicy::None {
            warn!(
                "{}",
                rust_i18n::t!("warning.preserve_human_with_policy_none")
            );
        }
        validate_api_settings(args)?;
        validate_try_settings(args)?;
        for host in &args.hosts {
            // `ollama:11434` parses as a URL with the scheme `ollama`; every request to it
            // would fail and be retried forever.
            let is_http = url::Url::parse(host)
                .is_ok_and(|parsed| matches!(parsed.scheme(), "http" | "https"));
            if !is_http {
                return Err(format!(
                    "AI host {:?} is not a URL starting with http:// or https://",
                    without_login(host)
                )
                .into());
            }
        }
        Ok(())
    }
}

/// Checks the settings of `--try`.
fn validate_try_settings(args: &crate::args::Args) -> Result<(), String> {
    let selects = args.try_album.is_some() || args.try_from.is_some() || args.try_to.is_some();
    if !args.try_out {
        if selects || !args.try_models.is_empty() {
            warn!("The IMMICH_ANALYZE_TRY_... settings only work with IMMICH_ANALYZE_MODE=try");
        }
        return Ok(());
    }
    if !selects {
        return Err(
            "Mode try needs to know which photos: set IMMICH_ANALYZE_TRY_ALBUM (link, ID or name of an album), or IMMICH_ANALYZE_TRY_FROM and _TRY_TO (dates like 2024-07-01)"
                .to_owned(),
        );
    }
    match (args.try_from, args.try_to) {
        (Some(from), Some(to)) if from > to => Err(format!(
            "IMMICH_ANALYZE_TRY_FROM ({from}) is after IMMICH_ANALYZE_TRY_TO ({to})"
        )),
        _ => Ok(()),
    }
}

/// Checks the settings of the HTTP API.
fn validate_api_settings(args: &crate::args::Args) -> Result<(), String> {
    match &args.api_token {
        None if args.api => Err(
            "Mode api needs a token: set IMMICH_ANALYZE_API_TOKEN, for example to the output of `openssl rand -hex 32`"
                .to_owned(),
        ),
        Some(token) if token.len() < crate::api::MIN_TOKEN_LENGTH => Err(format!(
            "IMMICH_ANALYZE_API_TOKEN is too short: use at least {} characters, for example the output of `openssl rand -hex 32`",
            crate::api::MIN_TOKEN_LENGTH
        )),
        Some(_) if !args.api && !args.monitor && !args.combined && !args.try_out => {
            warn!(
                "IMMICH_ANALYZE_API_TOKEN has no effect in batch mode, which stops when the library is done; the HTTP API stays off"
            );
            Ok(())
        }
        _ => Ok(()),
    }
}

/// `text` with the user name and password of any URL in it replaced by `[redacted]`.
///
/// An AI host behind a proxy with a login is given as `http://user:password@host`, and host
/// addresses are part of many log lines.
///
/// # Panics
/// Panics if the constant pattern fails to compile.
#[must_use]
pub fn redact_url_credentials(text: &str) -> Cow<'_, str> {
    static CREDENTIALS: OnceLock<Regex> = OnceLock::new();
    CREDENTIALS
        .get_or_init(|| {
            Regex::new(r#"(?i)\b([a-z][a-z0-9+.\-]*://)[^/\s"'<>]+@"#)
                .expect("Invalid URL credentials regex")
        })
        .replace_all(text, "${1}[redacted]@")
}

/// API keys that must not show up in the log, see [`hide_in_logs`].
static LOG_SECRETS: OnceLock<Vec<String>> = OnceLock::new();

/// Shorter values would mask ordinary words; real keys are far longer.
const MIN_SECRET_LENGTH: usize = 8;

/// Masks `secrets` in every log line from now on. Some AI servers and proxies quote a refused
/// key in their answer, which is logged. Only the first call counts.
pub fn hide_in_logs<'a>(secrets: impl IntoIterator<Item = &'a String>) {
    let mut known: Vec<String> = secrets
        .into_iter()
        .filter(|secret| secret.len() >= MIN_SECRET_LENGTH)
        .cloned()
        .collect();
    // Longest first, so a key that contains another is masked as a whole.
    known.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
    // A second call can only come from a test in the same process.
    let _: Result<(), Vec<String>> = LOG_SECRETS.set(known);
}

/// `raw` as it goes into the log: without `secrets` and logins in URLs, and harmless to show.
///
/// User names and error answers come from other servers. Every line after the first is indented,
/// so a line break in one can't fake a log line, and control characters and direction marks, which
/// can clear or rewrite a terminal, are taken out.
#[must_use]
pub fn log_text(raw: &str, secrets: &[String]) -> String {
    let mut masked = redact_url_credentials(raw).into_owned();
    for secret in secrets {
        masked = masked.replace(secret.as_str(), "[redacted]");
    }
    let mut text = String::with_capacity(masked.len());
    for chr in masked.trim_end().chars() {
        match chr {
            '\n' => text.push_str("\n    "),
            // Tab, line and paragraph separator.
            '\t' | '\u{2028}' | '\u{2029}' => text.push(' '),
            // Soft hyphen, zero-width space, direction marks, word joiner, BOM.
            '\u{ad}'
            | '\u{61c}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{2069}'
            | '\u{feff}' => {}
            _ if chr.is_control() => {}
            _ => text.push(chr),
        }
    }
    text
}

/// [`log_text`] without the secrets named to [`hide_in_logs`].
#[must_use]
pub fn without_secrets(raw: &str) -> String {
    log_text(raw, LOG_SECRETS.get().map_or(&[], Vec::as_slice))
}

/// The start of an answer, for log lines and error messages; error pages can be long.
#[must_use]
pub fn excerpt(body: &str) -> String {
    const LIMIT: usize = 500;
    let text = body.trim();
    if text.is_empty() {
        return "empty answer".to_owned();
    }
    text.char_indices().nth(LIMIT).map_or_else(
        || text.to_owned(),
        |(end, _)| format!("{}…", text.get(..end).unwrap_or_default()),
    )
}

/// A mistyped address for an error message, without anything that could be a login.
#[must_use]
pub fn without_login(address: &str) -> &str {
    address.rsplit_once('@').map_or(address, |(_, host)| host)
}

/// Initializes the global logger.
///
/// Every line is prefixed with a local timestamp with UTC offset (millisecond precision),
/// e.g. `2026-11-28 16:40:12.345 -05:00 INFO  message`. The time zone comes from `TZ` (or
/// `/etc/localtime`), falling back to UTC. `debug`/`trace` lines also name the emitting module.
/// Passwords and keys are masked and text from outside is made harmless, see [`log_text`].
///
/// Output goes to stdout. The level filter is read from `RUST_LOG` and defaults to `info`, so
/// the user-facing progress messages are shown without any configuration.
pub fn init_logger() {
    use std::io::Write as _;

    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stdout)
        .format(|buf, record| {
            crate::heartbeat::record_write();
            let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %:z");
            let style = buf.default_level_style(record.level());
            let level = record.level();
            let message = without_secrets(&record.args().to_string());
            if level <= log::Level::Info {
                writeln!(buf, "{timestamp} {style}{level:<5}{style:#} {message}")
            } else {
                writeln!(
                    buf,
                    "{timestamp} {style}{level:<5}{style:#} [{}] {message}",
                    record.target()
                )
            }
        })
        .init();
}

/// Format the full error chain (including `source()`) so that serde field names
/// and byte offsets are not discarded by a bare `.to_string()`.
pub fn format_error_chain(err: &dyn Error) -> String {
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(inner) = source {
        msg.push_str(". Caused by: ");
        msg.push_str(&inner.to_string());
        source = inner.source();
    }
    msg
}

const MAX_SUGGESTION_DISTANCE: usize = 5;

#[must_use]
pub fn closest_name(name: &str, available: &[String]) -> Option<String> {
    let mut closest: Option<(usize, &str)> = None;
    for candidate in available {
        let distance = levenshtein(name, candidate);
        if distance <= MAX_SUGGESTION_DISTANCE
            && closest.is_none_or(|(best_distance, _)| distance < best_distance)
        {
            closest = Some((distance, candidate));
        }
    }
    closest.map(|(_, candidate)| candidate.to_owned())
}

/// Normalizes a model name to a canonical form for comparison.
///
/// Ollama treats a bare name (`name`) as an alias for `name:latest`, so bare names
/// are canonicalized to the full `name:latest`.
///
/// Other interfaces are left as-is.
fn normalize_model_name(interface: Interface, name: &str) -> Cow<'_, str> {
    if !interface.ollama_tag_semantics() || name.contains(':') {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("{name}:latest"))
    }
}

/// Returns `true` if the configured model is served as one of the available models.
/// Whether two names refer to the same model is decided by the interface's naming semantics.
#[must_use]
pub fn is_model_served(interface: Interface, model: &str, available: &[String]) -> bool {
    let target = normalize_model_name(interface, model);
    available
        .iter()
        .any(|served| normalize_model_name(interface, served) == target)
}

/// How a provider-reported error message should be classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderMessageClass {
    ContentPolicyBlock,
    Transient,
    Unknown,
}

/// Classifies a provider error message.
///
/// A message is only treated as a permanent content-policy block when it positively
/// matches known content-policy indicators; anything else is either transient or unknown.
#[must_use]
pub fn classify_provider_message(message: &str) -> ProviderMessageClass {
    const CONTENT_POLICY_INDICATORS: &[&str] = &[
        "prohibited",
        "content filter",
        "content policy",
        "policy violation",
        "blocked content",
        "disallowed",
    ];
    const TRANSIENT_INDICATORS: &[&str] = &[
        "rate limit",
        "too many requests",
        "temporarily",
        "unavailable",
        "not loaded",
        "not available",
        "capacity",
        "overloaded",
        "overload",
        "busy",
        "retry",
        "try again",
        "maintenance",
        "high demand",
        "exhausted",
    ];
    let lower = message.to_lowercase();
    if CONTENT_POLICY_INDICATORS
        .iter()
        .any(|indicator| lower.contains(indicator))
    {
        ProviderMessageClass::ContentPolicyBlock
    } else if TRANSIENT_INDICATORS
        .iter()
        .any(|indicator| lower.contains(indicator))
    {
        ProviderMessageClass::Transient
    } else {
        ProviderMessageClass::Unknown
    }
}
