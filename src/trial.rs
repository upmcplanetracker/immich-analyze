//! `--try`: a few assets are described with one or more models, and the answers are logged next to
//! each other, with the time each took. Nothing is written to Immich.
//!
//! It takes one model after the other rather than one asset after the other: a model server that
//! has room for a single model would otherwise load one for every answer.

use crate::{
    args::{Args, OverwritePolicy},
    asset_processing::contain_panic,
    config::ProcessingContext,
    host_manager::{HostManager, MODEL_CHECK_WAIT},
    immich_api::{ApiProvider, AssetRef},
    progress::format_duration,
    prompt_enricher::enrich_prompt_if_needed,
};
use bytes::Bytes;
use chrono::{DateTime, Days, Local, NaiveDate, NaiveTime, SecondsFormat, TimeDelta, Utc};
use log::{error, info, warn};
use std::{
    error::Error,
    fmt::Write as _,
    num::NonZeroU32,
    time::{Duration, Instant},
};
use url::Url;
use uuid::Uuid;

/// Rounds through the hosts for one answer when `--max-retries` sets no limit: a trial is watched,
/// so an error after a while says more than waiting for as long as it takes.
const ROUNDS: NonZeroU32 = NonZeroU32::new(3).unwrap();

/// What one model said about an asset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub model: String,
    pub took: Duration,
    /// The description, or why there is none.
    pub result: Result<String, String>,
}

/// An asset that is tried.
#[derive(Debug, Clone)]
pub struct Photo {
    pub id: Uuid,
    /// File name and date taken, as far as Immich knows them.
    pub title: String,
    /// Its description in Immich.
    pub current: Option<String>,
    pub answers: Vec<Answer>,
    /// What the models get.
    pub image: Bytes,
    pub prompt: String,
}

/// Runs a trial with the settings of `args` and logs the result.
///
/// # Errors
/// Returns an error when no asset can be found or read, and when no model described any.
pub async fn run(args: &Args, provider: &ApiProvider) -> Result<(), Box<dyn Error>> {
    let photos = collect(args, provider).await?;
    let base_url = args.immich_api_url.as_deref().unwrap_or_default();
    for (index, photo) in photos.iter().enumerate() {
        info!("{}", photo_report(photo, index, photos.len(), base_url));
    }
    let summary = summary(&photos);
    if photos
        .iter()
        .flat_map(|photo| &photo.answers)
        .all(|answer| answer.result.is_err())
    {
        return Err(format!("Nothing was described.\n{summary}").into());
    }
    info!("{summary}\nNothing was written to Immich.");
    Ok(())
}

/// Picks the assets and asks every model about each.
///
/// # Errors
/// Same as [`run`], except that models without an answer are not an error.
pub async fn collect(args: &Args, provider: &ApiProvider) -> Result<Vec<Photo>, Box<dyn Error>> {
    let mut photos = pick(args, provider).await?;
    let own_model = [args.model_name.clone()];
    let models = if args.try_models.is_empty() {
        &own_model[..]
    } else {
        &args.try_models
    };
    let rounds = NonZeroU32::new(args.max_retries).unwrap_or(ROUNDS);
    let total = photos.len();
    for (model_index, model) in models.iter().enumerate() {
        let host_manager = HostManager::from_args(args, model, Some(rounds))?;
        if !args.no_preflight_model_check
            && let Err(err) = host_manager.wait_for_model(MODEL_CHECK_WAIT).await
        {
            error!("{model} is left out: {}", err.user_message().trim());
            for photo in &mut photos {
                photo.answers.push(Answer {
                    model: model.clone(),
                    took: Duration::ZERO,
                    result: Err(err.user_message().trim().to_owned()),
                });
            }
            continue;
        }
        for (index, photo) in photos.iter_mut().enumerate() {
            provider.wait_for_smart_search().await;
            info!(
                "Trying {model} (model {} of {}): asset {} of {total}",
                model_index.saturating_add(1),
                models.len(),
                index.saturating_add(1)
            );
            let started = Instant::now();
            let analysis = host_manager.analyze_image(photo.image.clone(), &photo.prompt, photo.id);
            let result = contain_panic(photo.id, analysis).await;
            photo.answers.push(Answer {
                model: model.clone(),
                took: started.elapsed(),
                result: result
                    .map(|answer| answer.description)
                    .map_err(|err| err.user_message().trim().to_owned()),
            });
        }
    }
    Ok(photos)
}

/// The assets to try, with everything the models get.
async fn pick(args: &Args, provider: &ApiProvider) -> Result<Vec<Photo>, Box<dyn Error>> {
    let album = match args.try_album.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(text) => Some(match album_id(text) {
            Some(id) => id,
            None => provider
                .find_album(text)
                .await
                .map_err(|err| err.user_message().trim().to_owned())?,
        }),
    };
    let from = args.try_from.map(start_of_day).map(immich_time);
    let to = args.try_to.map(end_of_day).map(immich_time);
    let found = provider
        .list_part(album, from.as_deref(), to.as_deref())
        .await
        .map_err(|err| err.user_message().trim().to_owned())?;
    if found.is_empty() {
        return Err("No photo or video matches the album and dates to try".into());
    }
    let matching = found.len();
    let chosen = spread(found, args.try_count);
    info!("Trying {} of {matching} matching asset(s)", chosen.len());

    // Only its prompt settings are used here, so any model will do.
    let host_manager = HostManager::from_args(args, &args.model_name, Some(ROUNDS))?;
    let ctx = ProcessingContext::new(
        provider,
        &args.prompt,
        &host_manager,
        OverwritePolicy::All,
        args.enrich_prompt,
        args.preserve_human,
        args.disable_ai_wrapper,
    )
    .with_tag_limit(args.limit_tags);
    let mut photos = Vec::with_capacity(chosen.len());
    for AssetRef { id } in chosen {
        let read = async {
            let metadata = provider.get_asset_metadata(&id).await?;
            let image = provider
                .get_thumbnail_bytes(&id, args.thumbnail_size)
                .await?;
            Ok::<_, crate::error::AnalysisError>((metadata, image))
        };
        match read.await {
            Ok((metadata, image)) => photos.push(Photo {
                id,
                title: [
                    metadata.original_file_name.clone(),
                    // The day where the photo was taken: `2024-07-03T18:20:11.000Z`.
                    metadata
                        .local_date_time
                        .as_deref()
                        .and_then(|time| time.split('T').next())
                        .map(|day| format!("taken {day}")),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(", "),
                current: metadata.description().map(str::to_owned),
                answers: Vec::new(),
                image,
                prompt: enrich_prompt_if_needed(&ctx, &id)
                    .await
                    .unwrap_or_else(|| args.prompt.clone()),
            }),
            Err(err) => warn!("{id} is left out: {}", err.user_message().trim()),
        }
    }
    if photos.is_empty() {
        return Err("None of the chosen assets could be read".into());
    }
    Ok(photos)
}

/// The album ID in `text`: the ID itself, or a link such as
/// `https://immich.example.com/albums/<id>`. `None` for anything else, which is then a name.
#[must_use]
pub fn album_id(text: &str) -> Option<Uuid> {
    if let Ok(id) = Uuid::parse_str(text) {
        return Some(id);
    }
    let url = Url::parse(text).ok()?;
    let parts: Vec<&str> = url.path_segments()?.collect();
    parts.windows(2).find_map(|pair| match pair {
        ["albums", id] => Uuid::parse_str(id).ok(),
        _ => None,
    })
}

/// `wanted` of `assets`, evenly spread. The first ones in a row often show the same moment.
#[must_use]
pub fn spread(assets: Vec<AssetRef>, wanted: u32) -> Vec<AssetRef> {
    let count = usize::try_from(wanted).unwrap_or(usize::MAX);
    let total = assets.len();
    if total <= count {
        return assets;
    }
    (0..count)
        .filter_map(|index| {
            let position = index.checked_mul(total)?.checked_div(count)?;
            assets.get(position).cloned()
        })
        .collect()
}

/// Midnight in the local time zone (`TZ`), or the first moment after it where clocks change then.
fn start_of_day(day: NaiveDate) -> DateTime<Utc> {
    let midnight = day.and_time(NaiveTime::MIN);
    (0..=3)
        .filter_map(|hour| midnight.checked_add_signed(TimeDelta::hours(hour)))
        .find_map(|time| time.and_local_timezone(Local).earliest())
        .map_or_else(|| midnight.and_utc(), |time| time.with_timezone(&Utc))
}

/// The last millisecond of a day in the local time zone.
fn end_of_day(day: NaiveDate) -> DateTime<Utc> {
    day.checked_add_days(Days::new(1))
        .map(start_of_day)
        .and_then(|next| next.checked_sub_signed(TimeDelta::milliseconds(1)))
        .unwrap_or(DateTime::<Utc>::MAX_UTC)
}

/// The form Immich takes times in: `2024-07-01T04:00:00.000Z`.
fn immich_time(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// Everything about one asset: what it is, its description now, and every model's answer.
fn photo_report(photo: &Photo, index: usize, total: usize, base_url: &str) -> String {
    let mut text = format!(
        "Asset {} of {total}: {}\n{}/photos/{}\n\nIn Immich now: {}",
        index.saturating_add(1),
        photo.title,
        base_url.trim_end_matches('/').trim_end_matches("/api"),
        photo.id,
        photo.current.as_deref().unwrap_or("(no description)")
    );
    for answer in &photo.answers {
        // Writing to a String cannot fail.
        let _: std::fmt::Result = match &answer.result {
            Ok(description) => write!(
                text,
                "\n\n{} ({}): {description}",
                answer.model,
                format_duration(answer.took)
            ),
            Err(reason) => write!(text, "\n\n{} failed: {reason}", answer.model),
        };
    }
    text
}

/// One line per model: how many assets it described and how long that took.
#[must_use]
pub fn summary(photos: &[Photo]) -> String {
    let models = photos.first().map_or(&[][..], |photo| &photo.answers);
    let mut lines = vec!["Result of the trial:".to_owned()];
    for (index, Answer { model, .. }) in models.iter().enumerate() {
        let times: Vec<Duration> = photos
            .iter()
            .filter_map(|photo| photo.answers.get(index))
            .filter(|answer| answer.result.is_ok())
            .map(|answer| answer.took)
            .collect();
        let average = u32::try_from(times.len())
            .ok()
            .and_then(|count| times.iter().sum::<Duration>().checked_div(count));
        let mut line = format!("{model}: {} of {} described", times.len(), photos.len());
        if let Some(time) = average {
            // Writing to a String cannot fail.
            let _: std::fmt::Result = write!(line, ", {} each on average", format_duration(time));
        }
        lines.push(line);
    }
    lines.join("\n")
}
