//! Batch mode against a mock Immich server and AI host: a thumbnail is downloaded only for
//! assets that the overwrite policy says will be analyzed.

use clap::Parser as _;
use immich_analyze::{
    args::{Args, Interface},
    asset_processing::{process_assets_concurrently, process_assets_concurrently_with_slots},
    error::AnalysisError,
    host_manager::{HostManager, ImageAnalysisResult},
    immich_api::{ApiProvider, AssetRef},
    progress::Indicator,
    state::{Checkpoint, StateDir},
};
use serde_json::json;
use std::{io::Cursor, num::NonZeroU32, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, method, path},
};

const ASSET: Uuid = Uuid::from_u128(0x5001);

/// Serves one asset with `description`, expecting exactly `downloads` thumbnail requests.
async fn immich_with_asset(description: Option<&str>, downloads: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/api/assets/{ASSET}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": ASSET,
            "exifInfo": { "description": description }
        })))
        .mount(&server)
        .await;
    mount_thumbnail(&server, thumbnail(), downloads).await;
    server
}

async fn mount_thumbnail(server: &MockServer, response: ResponseTemplate, downloads: u64) {
    Mock::given(method("GET"))
        .and(path(format!("/api/assets/{ASSET}/thumbnail")))
        .respond_with(response)
        .expect(downloads)
        .mount(server)
        .await;
}

fn thumbnail() -> ResponseTemplate {
    let mut png = Vec::new();
    image::RgbImage::new(4, 4)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("in-memory PNG encoding works");
    ResponseTemplate::new(200).set_body_bytes(png)
}

/// Runs batch processing for [`ASSET`], using the same mock server as the AI host, and returns
/// the asset's result together with the number of assets counted as done.
async fn run_batch(
    server: &MockServer,
    extra_args: &[&str],
) -> (Result<ImageAnalysisResult, AnalysisError>, u64) {
    run_batch_with_checkpoint(server, extra_args, None).await
}

/// [`run_batch`] with an overwrite-all checkpoint.
async fn run_batch_with_checkpoint(
    server: &MockServer,
    extra_args: &[&str],
    checkpoint: Option<Arc<Checkpoint>>,
) -> (Result<ImageAnalysisResult, AnalysisError>, u64) {
    let args = Args::try_parse_from(std::iter::once(&"immich-analyze").chain(extra_args))
        .expect("arguments parse successfully");
    let api = ApiProvider::new(&server.uri(), &["test-key".to_owned()]).expect("valid provider");
    let hosts = Arc::new(HostManager::new(
        vec![server.uri()],
        Interface::Ollama,
        reqwest::Client::new(),
        "test-model".to_owned(),
        5,
        NonZeroU32::new(1),
        Duration::from_millis(1),
        Duration::from_mins(1),
        None,
        0,
    ));
    let progress = Arc::new(Mutex::new(Indicator::new(1, "done")));

    let mut results = if checkpoint.is_some() {
        process_assets_concurrently_with_slots(
            vec![AssetRef { id: ASSET }],
            &api,
            &args,
            Arc::clone(&progress),
            hosts,
            None,
            checkpoint,
        )
        .await
    } else {
        process_assets_concurrently(
            vec![AssetRef { id: ASSET }],
            &api,
            &args,
            Arc::clone(&progress),
            hosts,
        )
        .await
    };

    let (_, result) = results.pop().expect("one result per asset");
    let done = progress.lock().await.current;
    (result, done)
}

#[tokio::test]
async fn described_assets_are_skipped_without_a_download() {
    let server = immich_with_asset(Some("already described"), 0).await;

    let (result, done) = run_batch(&server, &[]).await;

    assert!(matches!(
        result,
        Err(AnalysisError::AlreadyProcessed { .. })
    ));
    assert_eq!(done, 1);
}

#[tokio::test]
async fn assets_with_an_ai_block_are_skipped_without_a_download() {
    let server = immich_with_asset(Some("[AI]\nold\n[/AI]"), 0).await;

    let (result, _) = run_batch(&server, &["-O", "missing-ai"]).await;

    assert!(matches!(
        result,
        Err(AnalysisError::AlreadyProcessed { .. })
    ));
}

#[tokio::test]
async fn blocked_assets_are_skipped_without_a_download() {
    let server = immich_with_asset(Some("[AI]IMMICH-ANALYZE:BLOCKED: nope[/AI]"), 0).await;

    let (result, done) = run_batch(&server, &[]).await;

    assert!(matches!(
        result,
        Err(AnalysisError::PermanentlyRejected { .. })
    ));
    assert_eq!(done, 1);
}

#[tokio::test]
async fn missing_assets_are_skipped_without_a_download() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/api/assets/{ASSET}")))
        .respond_with(
            ResponseTemplate::new(400)
                .set_body_json(json!({ "message": "Not found or no asset.read access" })),
        )
        .mount(&server)
        .await;
    mount_thumbnail(&server, thumbnail(), 0).await;

    let (result, done) = run_batch(&server, &[]).await;

    assert!(matches!(result, Err(AnalysisError::AssetNotFound { .. })));
    assert_eq!(done, 1);
}

#[tokio::test]
async fn undescribed_assets_are_downloaded_once_analyzed_and_updated() {
    let server = immich_with_asset(None, 1).await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"message": {"content": "a cat"}})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/api/assets/{ASSET}")))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let (result, done) = run_batch(&server, &[]).await;

    assert_eq!(result.expect("analysis succeeds").description, "a cat");
    assert_eq!(done, 1);
}

#[tokio::test]
async fn a_failed_download_is_reported_and_counted() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/api/assets/{ASSET}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": ASSET})))
        .mount(&server)
        .await;
    mount_thumbnail(&server, ResponseTemplate::new(500), 1).await;

    let (result, done) = run_batch(&server, &[]).await;

    assert!(matches!(result, Err(AnalysisError::HttpError { .. })));
    assert_eq!(done, 1);
}

/// `missing-ai` picks assets with human-only descriptions; their text must survive the update
/// even without `--preserve-human`.
#[tokio::test]
async fn missing_ai_keeps_human_text_without_preserve_human() {
    let server = immich_with_asset(Some("Grandma's 80th birthday"), 1).await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"message": {"content": "a cake"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/api/assets/{ASSET}")))
        .and(body_json(json!({
            "description": "Grandma's 80th birthday\n\n[AI]\na cake\n[/AI]"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let (result, _) = run_batch(&server, &["-O", "missing-ai"]).await;

    assert_eq!(result.expect("analysis succeeds").description, "a cake");
}

/// Serves [`ASSET`] with `before` on the first read and `after` on every later one: a caption
/// typed in Immich while the model was busy.
async fn immich_with_description_changing(before: Option<&str>, after: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(format!("/api/assets/{ASSET}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": ASSET,
            "exifInfo": { "description": before }
        })))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path(format!("/api/assets/{ASSET}")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": ASSET,
            "exifInfo": { "description": after }
        })))
        .with_priority(2)
        .mount(&server)
        .await;
    mount_thumbnail(&server, thumbnail(), 1).await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"message": {"content": "a cake"}})),
        )
        .mount(&server)
        .await;
    server
}

/// With policy `none`, a caption typed during the analysis wins: nothing is written.
#[tokio::test]
async fn a_caption_typed_during_analysis_is_not_overwritten() {
    let server = immich_with_description_changing(None, "typed meanwhile").await;
    Mock::given(method("PUT"))
        .and(path(format!("/api/assets/{ASSET}")))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let (result, done) = run_batch(&server, &[]).await;

    assert!(matches!(
        result,
        Err(AnalysisError::AlreadyProcessed { .. })
    ));
    assert_eq!(done, 1);
}

/// With `missing-ai`, the caption as it is at write time is the one kept.
#[tokio::test]
async fn missing_ai_keeps_the_caption_as_edited_during_analysis() {
    let server = immich_with_description_changing(Some("Grandma"), "Grandma's 80th").await;
    Mock::given(method("PUT"))
        .and(path(format!("/api/assets/{ASSET}")))
        .and(body_json(json!({
            "description": "Grandma's 80th\n\n[AI]\na cake\n[/AI]"
        })))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let (result, _) = run_batch(&server, &["-O", "missing-ai"]).await;

    assert_eq!(result.expect("analysis succeeds").description, "a cake");
}

fn state_dir(name: &str) -> StateDir {
    let dir = std::env::temp_dir().join(format!(
        "immich-analyze-batch-{}-{name}",
        std::process::id()
    ));
    let _: std::io::Result<()> = std::fs::remove_dir_all(&dir);
    StateDir::open(&dir).expect("temporary state directory is usable")
}

/// After a restart, an overwrite-all pass skips what it already rewrote, without even
/// reading the asset.
#[tokio::test]
async fn an_overwrite_all_pass_skips_checkpointed_assets() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let checkpoint = state_dir("skip")
        .open_checkpoint("fingerprint")
        .expect("checkpoint opens");
    checkpoint.record(ASSET).expect("checkpoint is writable");

    let (result, done) =
        run_batch_with_checkpoint(&server, &["-O", "all"], Some(Arc::new(checkpoint))).await;

    assert!(matches!(
        result,
        Err(AnalysisError::AlreadyProcessed { .. })
    ));
    assert_eq!(done, 1);
}

#[tokio::test]
async fn an_overwrite_all_pass_records_each_write() {
    let server = immich_with_asset(Some("[AI]\nold\n[/AI]"), 1).await;
    Mock::given(method("POST"))
        .and(path("/api/chat"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"message": {"content": "a cat"}})),
        )
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(format!("/api/assets/{ASSET}")))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;
    let state = state_dir("record");
    let checkpoint = Arc::new(
        state
            .open_checkpoint("fingerprint")
            .expect("checkpoint opens"),
    );

    let (result, _) =
        run_batch_with_checkpoint(&server, &["-O", "all"], Some(Arc::clone(&checkpoint))).await;

    result.expect("analysis succeeds");
    assert!(checkpoint.contains(&ASSET));
    let reopened = state
        .open_checkpoint("fingerprint")
        .expect("checkpoint reopens");
    assert!(reopened.contains(&ASSET), "the record survives a restart");
}
