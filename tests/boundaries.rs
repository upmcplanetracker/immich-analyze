//! Unexpected input and interruptions at the Immich and AI host boundaries: nothing may be
//! overwritten by mistake, lost to a passing failure, or analyzed for nothing.

use clap::Parser as _;
use immich_analyze::{
    args::{Args, Interface},
    asset_processing::{contain_panic, process_assets_with_retry_rounds},
    circuit_breaker::BreakerState,
    error::AnalysisError,
    host_manager::{HostManager, ImageAnalysisResult},
    immich_api::{ApiProvider, AssetMetadata, AssetRef},
    utils::{clean_ai_text, validate_args},
};
use serde_json::json;
use std::{
    io::{Cursor, Read as _, Write as _},
    net::TcpListener,
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate, Times,
    matchers::{method, path},
};

const ASSET: Uuid = Uuid::from_u128(0x7001);
const RETRY_BASE: Duration = Duration::from_millis(5);

fn api(server: &MockServer) -> ApiProvider {
    ApiProvider::new(&server.uri(), &["key".to_owned()])
        .expect("valid provider")
        .with_transient_retries(RETRY_BASE)
}

fn asset_body(description: Option<&str>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id": ASSET,
        "exifInfo": { "description": description }
    }))
}

async fn mount(
    server: &MockServer,
    verb: &str,
    route: &str,
    response: ResponseTemplate,
    calls: impl Into<Times>,
) {
    Mock::given(method(verb))
        .and(path(route))
        .respond_with(response)
        .expect(calls)
        .mount(server)
        .await;
}

/// Answers the first `times` requests with `response`; later ones fall through to the next mock.
async fn mount_first(
    server: &MockServer,
    verb: &str,
    route: &str,
    response: ResponseTemplate,
    times: u64,
) {
    Mock::given(method(verb))
        .and(path(route))
        .respond_with(response)
        .up_to_n_times(times)
        .expect(times)
        .mount(server)
        .await;
}

async fn mount_thumbnail(server: &MockServer, downloads: impl Into<Times>) {
    let mut png = Vec::new();
    image::RgbImage::new(4, 4)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("in-memory PNG encoding works");
    let response = ResponseTemplate::new(200).set_body_bytes(png);
    let route = format!("/api/assets/{ASSET}/thumbnail");
    mount(server, "GET", &route, response, downloads).await;
}

fn answer(content: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "message": { "content": content } }))
}

fn hosts(urls: Vec<String>, interface: Interface, max_retries: u32) -> Arc<HostManager> {
    Arc::new(HostManager::new(
        urls,
        interface,
        reqwest::Client::new(),
        "test-model".to_owned(),
        5,
        NonZeroU32::new(max_retries),
        Duration::from_millis(1),
        Duration::from_millis(1),
        None,
        0,
    ))
}

/// A batch pass over [`ASSET`] with the same mock server as Immich and as the AI host.
async fn run_pass(
    server: &MockServer,
    waits: &[Duration],
) -> Result<ImageAnalysisResult, AnalysisError> {
    let args = Args::try_parse_from(["immich-analyze"]).expect("arguments parse");
    let mut results = process_assets_with_retry_rounds(
        vec![AssetRef { id: ASSET }],
        &api(server),
        &args,
        hosts(vec![server.uri()], Interface::Ollama, 1),
        None,
        None,
        waits,
    )
    .await;
    assert_eq!(results.len(), 1, "one final result per asset");
    results.pop().expect("one result").1
}

async fn analyze(manager: &HostManager) -> Result<ImageAnalysisResult, AnalysisError> {
    let mut png = Vec::new();
    image::RgbImage::new(2, 2)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("in-memory PNG encoding works");
    manager.analyze_image(png.into(), "describe", ASSET).await
}

/// A 200 that is not the asset (a proxy's status page as JSON) must not read as "this asset has
/// no description", or the human-written one would be replaced.
#[tokio::test]
async fn an_answer_that_is_not_the_asset_never_leads_to_a_write() {
    let server = MockServer::start().await;
    let route = format!("/api/assets/{ASSET}");
    let body = ResponseTemplate::new(200).set_body_json(json!({ "status": "starting" }));
    mount(&server, "GET", &route, body, 1..).await;
    mount(&server, "PUT", &route, ResponseTemplate::new(200), 0).await;
    mount(&server, "POST", "/api/chat", answer("a cat"), 0).await;

    let result = run_pass(&server, &[]).await;
    assert!(matches!(result, Err(AnalysisError::JsonParsing { .. })));
}

#[test]
fn odd_exif_values_are_ignored_but_an_unreadable_description_is_not() {
    let odd: AssetMetadata = serde_json::from_value(json!({
        "id": ASSET,
        "width": "wide",
        "people": [{ "name": null }, { "name": "Ada" }],
        "tags": null,
        "exifInfo": { "description": "mine", "rating": 255_i32, "iso": -1_i32, "fNumber": "f/2" }
    }))
    .expect("still readable");
    assert_eq!(odd.description(), Some("mine"));
    assert_eq!(odd.people.len(), 1);
    let exif = odd.exif_info.expect("present");
    assert_eq!((exif.rating, exif.iso, exif.f_number), (None, None, None));

    let bad = json!({ "id": ASSET, "exifInfo": { "description": ["mine"] } });
    assert!(serde_json::from_value::<AssetMetadata>(bad).is_err());
}

#[tokio::test]
async fn one_unreadable_entry_does_not_hide_the_library() {
    let server = MockServer::start().await;
    let page = json!({ "assets": { "nextPage": null, "items": [
        { "thumbhash": "x" },
        { "id": ASSET, "thumbhash": "x", "exifInfo": { "rating": 999_i32 } }
    ]}});
    let response = ResponseTemplate::new(200).set_body_json(page);
    mount(&server, "POST", "/api/search/metadata", response, 1).await;

    let assets = api(&server).get_assets().await.expect("listing works");
    let ids: Vec<Uuid> = assets.iter().map(|asset| asset.id).collect();
    assert_eq!(ids, [ASSET]);
}

#[tokio::test]
async fn a_failed_page_is_requested_again_in_a_full_listing() {
    let server = MockServer::start().await;
    let route = "/api/search/metadata";
    mount_first(&server, "POST", route, ResponseTemplate::new(502), 2).await;
    let page = json!({ "assets": { "items": [{ "id": ASSET, "thumbhash": "x" }] } });
    let response = ResponseTemplate::new(200).set_body_json(page);
    mount(&server, "POST", route, response, 1).await;

    let listing = api(&server).list_assets(None).await.expect("listing works");
    assert_eq!((listing.assets.len(), listing.failed_keys.len()), (1, 0));
}

/// Immich lists partners' assets, but refuses the write: do not spend a model run on them.
#[tokio::test]
async fn assets_no_key_can_write_are_not_listed() {
    let server = MockServer::start().await;
    let (me, partner) = (Uuid::from_u128(1), Uuid::from_u128(2));
    let user = ResponseTemplate::new(200).set_body_json(json!({ "id": me, "name": "Me" }));
    mount(&server, "GET", "/api/users/me", user, 1).await;
    let page = json!({ "assets": { "items": [
        { "id": ASSET, "ownerId": me, "thumbhash": "x" },
        { "id": Uuid::from_u128(0x7002), "ownerId": partner, "thumbhash": "x" },
    ]}});
    let response = ResponseTemplate::new(200).set_body_json(page);
    mount(&server, "POST", "/api/search/metadata", response, 2).await;
    let provider = api(&server);

    let unknown_user = provider.get_assets().await.expect("listing works");
    assert_eq!(
        unknown_user.len(),
        2,
        "without user.read nothing is dropped"
    );
    provider.resolve_key_names().await;
    let assets = provider.get_assets().await.expect("listing works");
    assert_eq!(assets.len(), 1);
}

/// The connection drops in the middle of the body (Immich restarting).
#[tokio::test]
async fn a_cut_off_body_is_a_retryable_connection_error() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("free port");
    let address = listener.local_addr().expect("bound");
    std::thread::spawn(move || {
        for connection in listener.incoming() {
            let mut stream = connection.expect("accepted");
            let mut request = [0_u8; 4096];
            let _read = stream.read(&mut request).expect("request");
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{\"id\": \"0")
                .expect("sent");
        }
    });
    let provider = ApiProvider::new(&format!("http://{address}"), &["key".to_owned()])
        .expect("valid provider");

    let err = provider
        .get_asset_metadata(&ASSET)
        .await
        .expect_err("body is incomplete");
    assert!(err.is_retryable(), "{err:?}");
}

/// Immich goes down after the model has answered and stays down for longer than the attempts
/// alone would cover: the answer is written once it is back, without a second model run.
#[tokio::test]
async fn an_outage_is_waited_out_without_analyzing_again() {
    let server = MockServer::start().await;
    let route = format!("/api/assets/{ASSET}");
    let pong = || ResponseTemplate::new(200).set_body_string("pong");
    let down = || ResponseTemplate::new(503);
    mount(&server, "GET", &route, asset_body(None), 2).await;
    mount_thumbnail(&server, 1).await;
    mount(&server, "POST", "/api/chat", answer("a cat"), 1).await;
    mount_first(&server, "PUT", &route, down(), 1).await;
    mount(&server, "PUT", &route, ResponseTemplate::new(200), 1).await;
    // Up at startup, then down for the ping after the failed write and five more.
    mount_first(&server, "GET", "/api/server/ping", pong(), 1).await;
    mount_first(&server, "GET", "/api/server/ping", down(), 6).await;
    mount(&server, "GET", "/api/server/ping", pong(), 1).await;

    let provider = api(&server);
    provider
        .wait_until_ready(5, 1)
        .await
        .expect("up at startup");
    let args = Args::try_parse_from(["immich-analyze"]).expect("arguments parse");
    let results = process_assets_with_retry_rounds(
        vec![AssetRef { id: ASSET }],
        &provider,
        &args,
        hosts(vec![server.uri()], Interface::Ollama, 1),
        None,
        None,
        &[],
    )
    .await;
    assert!(matches!(results.as_slice(), [(_, Ok(_))]), "{results:?}");
}

/// A failure that stays while Immich is up ends after a few attempts.
#[tokio::test]
async fn persistent_errors_end_after_three_attempts() {
    let server = MockServer::start().await;
    let pong = ResponseTemplate::new(200).set_body_string("pong");
    mount(&server, "GET", "/api/server/ping", pong, 1..).await;
    let route = format!("/api/assets/{ASSET}");
    mount(&server, "GET", &route, ResponseTemplate::new(500), 3).await;
    let provider = api(&server);
    provider.wait_until_ready(5, 1).await.expect("up");
    assert!(provider.get_asset_metadata(&ASSET).await.is_err());
}

#[tokio::test]
async fn a_batch_pass_tries_failed_assets_again() {
    let server = MockServer::start().await;
    let route = format!("/api/assets/{ASSET}");
    mount(&server, "GET", &route, asset_body(None), 1..).await;
    mount_thumbnail(&server, 2).await;
    mount_first(&server, "POST", "/api/chat", answer("  "), 1).await;
    mount(&server, "POST", "/api/chat", answer("a cat"), 1).await;
    mount(&server, "PUT", &route, ResponseTemplate::new(200), 1).await;

    let result = run_pass(&server, &[RETRY_BASE, RETRY_BASE]).await;
    assert_eq!(result.expect("second round works").description, "a cat");
}

/// One host without the model (or with a wrong key) must not fail assets another can handle.
#[tokio::test]
async fn a_misconfigured_host_does_not_stop_the_failover() {
    for status in [401, 404] {
        let broken = MockServer::start().await;
        let working = MockServer::start().await;
        let refusal = ResponseTemplate::new(status);
        mount(&broken, "POST", "/api/chat", refusal, 1).await;
        mount(&working, "POST", "/api/chat", answer("a cat"), 1).await;
        let manager = hosts(vec![broken.uri(), working.uri()], Interface::Ollama, 1);
        assert!(analyze(&manager).await.is_ok(), "HTTP {status}");
    }
}

/// The working host is briefly down while the other can never answer: keep trying.
#[tokio::test]
async fn a_misconfigured_host_does_not_hide_a_passing_outage() {
    let recovering = MockServer::start().await;
    let broken = MockServer::start().await;
    let down = ResponseTemplate::new(503);
    mount_first(&recovering, "POST", "/api/chat", down, 1).await;
    mount(&recovering, "POST", "/api/chat", answer("a cat"), 1).await;
    mount(&broken, "POST", "/api/chat", ResponseTemplate::new(404), 1).await;
    let manager = hosts(vec![recovering.uri(), broken.uri()], Interface::Ollama, 3);
    assert!(analyze(&manager).await.is_ok());
}

/// With unlimited retries, an asset every host refuses must still end.
#[tokio::test]
async fn unlimited_retries_end_when_no_host_can_ever_answer() {
    let server = MockServer::start().await;
    mount_first(&server, "POST", "/api/chat", ResponseTemplate::new(503), 1).await;
    mount(&server, "POST", "/api/chat", ResponseTemplate::new(404), 1).await;
    let manager = hosts(vec![server.uri()], Interface::Ollama, 0);
    let result = tokio::time::timeout(Duration::from_secs(5), analyze(&manager)).await;
    assert!(result.expect("does not loop").is_err());
}

#[tokio::test]
async fn errors_inside_a_200_answer_and_gateway_timeouts_are_retried() {
    let route = "/v1/chat/completions";
    let ok = || {
        ResponseTemplate::new(200)
            .set_body_json(json!({ "choices": [{ "message": { "content": "a cat" } }] }))
    };
    let body = |value| ResponseTemplate::new(200).set_body_json(value);
    for failure in [
        body(json!({ "error": { "code": 429_i32, "message": "slow down" } })),
        body(json!({ "error": { "code": "502", "message": "upstream" } })),
        body(json!({ "error": { "message": "Model is overloaded" } })),
        body(json!({ "choices": [{
            "error": { "code": 503_i32, "message": "x" }, "message": { "content": "" }
        }] })),
        ResponseTemplate::new(408),
    ] {
        let server = MockServer::start().await;
        mount_first(&server, "POST", route, failure, 1).await;
        mount(&server, "POST", route, ok(), 1).await;
        let manager = hosts(vec![server.uri()], Interface::OpenRouter, 2);
        let result = analyze(&manager).await;
        assert_eq!(result.expect("retried").description, "a cat");
    }
}

/// After a reboot the model server may start later than this app: wait instead of exiting.
#[tokio::test]
async fn startup_waits_for_a_host_that_is_not_up_yet() {
    let server = MockServer::start().await;
    let route = "/api/tags";
    mount_first(&server, "GET", route, ResponseTemplate::new(503), 4).await;
    let models = json!({ "models": [{ "name": "test-model" }] });
    let up = ResponseTemplate::new(200).set_body_json(models);
    mount(&server, "GET", route, up, 1).await;
    mount(&server, "POST", "/api/chat", answer("a cat"), 1).await;
    let manager = hosts(vec![server.uri()], Interface::Ollama, 1);
    manager.wait_for_model(RETRY_BASE).await.expect("came up");
    assert_eq!(
        manager.breaker_state(&server.uri()),
        BreakerState::Closed,
        "no pause left over from the checks"
    );
    assert!(analyze(&manager).await.is_ok());
}

/// Waiting cannot fix a missing model or a refused key: stop with the reason.
#[tokio::test]
async fn startup_stops_when_waiting_cannot_help() {
    let no_model = ResponseTemplate::new(200).set_body_json(json!({ "models": [] }));
    for response in [no_model, ResponseTemplate::new(401)] {
        let server = MockServer::start().await;
        mount(&server, "GET", "/api/tags", response, 1).await;
        let manager = hosts(vec![server.uri()], Interface::Ollama, 1);
        assert!(manager.wait_for_model(RETRY_BASE).await.is_err());
    }
}

#[test]
fn text_from_the_model_cannot_break_the_block_or_the_database() {
    assert_eq!(clean_ai_text(" a\0 [/AI]cat\r\n\tsits "), "a cat\n\tsits");
    assert_eq!(clean_ai_text("[AI]\n[/AI]"), "");
}

#[tokio::test]
async fn a_panic_fails_only_its_asset() {
    let result: Result<(), _> = contain_panic(ASSET, async {
        let empty: Vec<Result<(), AnalysisError>> = Vec::new();
        empty.into_iter().next().expect("decoder bug")
    })
    .await;
    assert!(matches!(result, Err(AnalysisError::ProcessingError { .. })));
}

#[test]
fn ai_settings_are_cleaned_and_checked_at_startup() {
    let mut args = Args::try_parse_from(["immich-analyze", "--api-key", " sk\r"]).expect("parses");
    args.normalize();
    assert_eq!(args.api_key.as_deref(), Some("sk"));
    assert!(validate_args(&args).is_ok());

    args.hosts = vec!["ollama:11434".to_owned()];
    assert!(validate_args(&args).is_err());
}
