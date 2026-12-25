//! Unexpected input and interruptions at the Immich and AI host boundaries: nothing may be
//! overwritten by mistake, lost to a passing failure, or analyzed for nothing.

use clap::Parser as _;
use immich_analyze::{
    args::{Args, Interface, OverwritePolicy},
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
    matchers::{any, body_json, body_partial_json, header, method, path},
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
    // A photo can show any text, and the model may repeat it.
    assert_eq!(clean_ai_text("A sign.[/[/AI]AI] More"), "A sign. More");
    assert_eq!(clean_ai_text("A sign.[/A\0I] More"), "A sign. More");
    assert_eq!(clean_ai_text("[[AI]/A[/AI]I]"), "");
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

fn maintenance(verb: &str) -> ResponseTemplate {
    let message = format!("Cannot {verb} /api/assets/{ASSET}");
    ResponseTemplate::new(404).set_body_json(json!({ "message": message }))
}

fn server_config(maintenance_mode: bool) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "maintenanceMode": maintenance_mode }))
}

/// Immich in maintenance mode answers pings, and 404 for every asset. That is an outage: the
/// asset is not gone, and the answer the model already gave must not be thrown away.
#[tokio::test]
async fn maintenance_mode_is_waited_out_before_and_after_the_analysis() {
    let server = MockServer::start().await;
    let route = format!("/api/assets/{ASSET}");
    let pong = ResponseTemplate::new(200).set_body_json(json!({ "res": "pong" }));
    mount(&server, "GET", "/api/server/ping", pong, 1..).await;
    // Seen once at startup, then twice in maintenance mode for the read and twice for the write.
    mount_first(
        &server,
        "GET",
        "/api/server/config",
        server_config(false),
        1,
    )
    .await;
    mount_first(&server, "GET", "/api/server/config", server_config(true), 2).await;
    mount_first(
        &server,
        "GET",
        "/api/server/config",
        server_config(false),
        1,
    )
    .await;
    mount_first(&server, "GET", "/api/server/config", server_config(true), 2).await;
    mount(
        &server,
        "GET",
        "/api/server/config",
        server_config(false),
        1,
    )
    .await;
    mount_first(&server, "GET", &route, maintenance("GET"), 1).await;
    mount(&server, "GET", &route, asset_body(None), 2).await;
    mount_thumbnail(&server, 1).await;
    mount(&server, "POST", "/api/chat", answer("a cat"), 1).await;
    mount_first(&server, "PUT", &route, maintenance("PUT"), 1).await;
    mount(&server, "PUT", &route, asset_body(None), 1).await;

    let provider = api(&server);
    provider.wait_until_ready(1, 1).await.expect("ready");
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
    assert!(
        matches!(results.as_slice(), [(_, Ok(_))]),
        "described, not skipped: {results:?}"
    );
}

#[tokio::test]
async fn startup_waits_for_the_end_of_maintenance_mode() {
    let server = MockServer::start().await;
    let pong = ResponseTemplate::new(200).set_body_json(json!({ "res": "pong" }));
    mount(&server, "GET", "/api/server/ping", pong, 2).await;
    mount_first(&server, "GET", "/api/server/config", server_config(true), 1).await;
    mount(
        &server,
        "GET",
        "/api/server/config",
        server_config(false),
        1,
    )
    .await;
    api(&server).wait_until_ready(10, 1).await.expect("ready");
}

/// Answers of a proxy (its own 404, a login page with status 200) are not Immich's.
#[tokio::test]
async fn answers_of_a_proxy_are_retryable_and_never_a_missing_asset() {
    for response in [
        ResponseTemplate::new(404).set_body_string("404 page not found"),
        ResponseTemplate::new(200).set_body_raw("<html>Sign in</html>", "text/html; charset=utf-8"),
    ] {
        let server = MockServer::start().await;
        let route = format!("/api/assets/{ASSET}");
        mount(&server, "GET", &route, response.clone(), 1).await;
        mount(&server, "PUT", &route, response, 1).await;
        let provider = ApiProvider::new(&server.uri(), &["key".to_owned()]).expect("valid");
        let read = provider.get_asset_metadata(&ASSET).await.map(|_| ());
        let write = provider.update_description(&ASSET, "text").await;
        for result in [read, write] {
            assert!(
                matches!(&result, Err(err @ AnalysisError::ImmichConnectionError { .. }) if err.is_retryable()),
                "{result:?}"
            );
        }
    }
}

fn listed(id: u128) -> serde_json::Value {
    json!({ "id": Uuid::from_u128(id), "thumbhash": "x", "visibility": "timeline" })
}

fn page(
    items: &[serde_json::Value],
    next_page: Option<&str>,
    next_cursor: Option<&str>,
) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "assets": { "items": items, "nextPage": next_page, "nextCursor": next_cursor }
    }))
}

async fn mount_search(
    server: &MockServer,
    body: serde_json::Value,
    response: ResponseTemplate,
    calls: u64,
) {
    Mock::given(method("POST"))
        .and(path("/api/search/metadata"))
        .and(body_partial_json(body))
        .respond_with(response)
        .expect(calls)
        .mount(server)
        .await;
}

/// Page numbers skip assets when others are deleted meanwhile, cursors do not. Once Immich
/// shows that it has them, every listing uses them, the monitor's included.
#[tokio::test]
async fn immich_with_cursors_is_listed_by_cursor() {
    let server = MockServer::start().await;
    let not_trashed = json!({ "trashedAt": { "eq": null } });
    mount_search(
        &server,
        json!({ "page": 1_i32 }),
        page(&[listed(1)], Some("2"), None),
        1,
    )
    .await;
    mount_search(
        &server,
        json!({ "cursor": "after-1" }),
        page(&[listed(2)], None, None),
        1,
    )
    .await;
    mount_search(
        &server,
        json!({ "filter": { "createdAt": { "gte": "2026-12-01T00:00:00.000Z" } } }),
        page(&[listed(3)], None, None),
        1,
    )
    .await;
    mount_search(
        &server,
        json!({ "filter": not_trashed }),
        page(&[listed(1)], None, Some("after-1")),
        1,
    )
    .await;
    let provider = api(&server);
    let all = provider.get_assets().await.expect("listed");
    assert_eq!(
        all.iter()
            .map(|asset| asset.id.as_u128())
            .collect::<Vec<_>>(),
        vec![1, 2],
        "the page read to find out is not counted twice"
    );
    let new = provider
        .get_assets_since_timestamp("2026-12-01T00:00:00.000Z")
        .await
        .expect("listed");
    assert_eq!(new.len(), 1);
}

#[tokio::test]
async fn immich_without_cursors_is_listed_by_page_number() {
    let server = MockServer::start().await;
    for (number, next) in [(1_u128, Some("2")), (2, None)] {
        let response = ResponseTemplate::new(200).set_body_json(json!({
            "assets": { "items": [listed(number)], "nextPage": next }
        }));
        let body = json!({ "page": u64::try_from(number).expect("small") });
        mount_search(&server, body, response, 1).await;
    }
    assert_eq!(api(&server).get_assets().await.expect("listed").len(), 2);
}

/// An older Immich ignores the filter and would return the whole library as new uploads.
#[tokio::test]
async fn an_answer_that_ignored_the_filter_is_not_used() {
    let server = MockServer::start().await;
    mount_search(&server, json!({ "page": 1_i32 }), page(&[], None, None), 1).await;
    let old = ResponseTemplate::new(200).set_body_json(json!({
        "assets": { "items": [listed(1)], "nextPage": "2" }
    }));
    mount_search(&server, json!({ "filter": {} }), old, 1).await;
    let result = api(&server)
        .get_assets_since_timestamp("2026-12-01T00:00:00.000Z")
        .await;
    assert!(result.is_err(), "{result:?}");
}

#[tokio::test]
async fn a_repeated_cursor_ends_the_listing_with_an_error() {
    let server = MockServer::start().await;
    mount_search(&server, json!({ "page": 1_i32 }), page(&[], None, None), 1).await;
    let stuck = page(&[listed(1)], None, Some("same"));
    mount_search(&server, json!({ "filter": {} }), stuck, 2).await;
    let result = tokio::time::timeout(Duration::from_secs(5), api(&server).get_assets()).await;
    assert!(result.expect("does not loop").is_err());
}

/// The video half of a Live Photo never gets a thumbnail; waiting for one would hold the
/// monitor's listing window and resume point back for hours.
#[tokio::test]
async fn hidden_assets_are_neither_listed_nor_waited_for() {
    let server = MockServer::start().await;
    let hidden = json!({ "id": Uuid::from_u128(9), "thumbhash": null, "visibility": "hidden" });
    let fresh = json!({ "id": Uuid::from_u128(8), "thumbhash": null, "visibility": "timeline" });
    let response = ResponseTemplate::new(200).set_body_json(json!({
        "assets": { "items": [listed(1), hidden, fresh], "nextPage": null }
    }));
    mount(&server, "POST", "/api/search/metadata", response, 1).await;
    let listing = api(&server).list_assets(None).await.expect("listed");
    assert_eq!(listing.assets.len(), 1);
    assert_eq!(
        listing
            .pending
            .iter()
            .map(|asset| asset.id.as_u128())
            .collect::<Vec<_>>(),
        vec![8]
    );
}

async fn mount_permissions(server: &MockServer, key: &str, permissions: &[&str]) {
    Mock::given(method("GET"))
        .and(path("/api/api-keys/me"))
        .and(header("x-api-key", key))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "permissions": permissions })),
        )
        .mount(server)
        .await;
}

/// A key that cannot write would cost one analysis per asset, on every start, for nothing.
#[tokio::test]
async fn a_key_that_cannot_write_is_left_out_before_anything_is_analyzed() {
    let server = MockServer::start().await;
    mount_permissions(&server, "full", &["all"]).await;
    mount_permissions(&server, "read-only", &["asset.read", "asset.view"]).await;
    let response = ResponseTemplate::new(200).set_body_json(json!({
        "assets": { "items": [listed(1)], "nextPage": null }
    }));
    mount(&server, "POST", "/api/search/metadata", response, 1).await;

    let both = ["full".to_owned(), "read-only".to_owned()];
    let provider = ApiProvider::new(&server.uri(), &both).expect("valid");
    provider
        .check_key_permissions()
        .await
        .expect("one key is usable");
    let listing = provider.list_assets(None).await.expect("listed");
    assert_eq!((listing.assets.len(), listing.failed_keys.len()), (1, 0));

    let provider = ApiProvider::new(&server.uri(), &["read-only".to_owned()]).expect("valid");
    let result = provider.check_key_permissions().await;
    assert!(
        matches!(result, Err(AnalysisError::InvalidConfig { .. })),
        "{result:?}"
    );

    // Permissions that cannot be read are no reason to stop.
    let provider = ApiProvider::new(&server.uri(), &["unknown".to_owned()]).expect("valid");
    provider.check_key_permissions().await.expect("usable");
}

/// With unlimited retries, an image that crashes the model server every time must not hold its
/// slot forever; a real outage must still be waited out.
#[tokio::test]
async fn an_image_no_host_can_handle_is_set_aside_but_an_outage_is_not() {
    let test_request = json!({ "messages": [{ "content": "Reply with OK" }] });
    for host_works in [true, false] {
        let server = MockServer::start().await;
        if host_works {
            Mock::given(method("POST"))
                .and(path("/api/chat"))
                .and(body_partial_json(&test_request))
                .respond_with(answer("OK"))
                .mount(&server)
                .await;
        }
        let failure = ResponseTemplate::new(500);
        mount(&server, "POST", "/api/chat", failure, 5..).await;
        let manager = hosts(vec![server.uri()], Interface::Ollama, 0);
        let result = tokio::time::timeout(Duration::from_secs(2), analyze(&manager)).await;
        if host_works {
            let err = result.expect("ends").expect_err("not analyzed");
            assert!(err.is_worth_another_try(), "{err:?}");
            assert_eq!(manager.breaker_state(&server.uri()), BreakerState::Closed);
        } else {
            assert!(result.is_err(), "keeps waiting for the host");
        }
    }
}

/// A model being pulled again, or a proxy waiting for its database, refuses every request for
/// a while. New uploads must not be dropped for that.
#[tokio::test]
async fn assets_refused_by_every_host_get_another_try() {
    for status in [401, 403, 404] {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            "/api/chat",
            ResponseTemplate::new(status),
            1,
        )
        .await;
        let err = analyze(&hosts(vec![server.uri()], Interface::Ollama, 0))
            .await
            .expect_err("refused");
        assert!(err.is_worth_another_try() && !err.is_retryable(), "{err:?}");
    }
}

#[test]
fn the_models_reasoning_is_not_part_of_the_description() {
    assert_eq!(
        clean_ai_text("<think>\nA cat?\n</think>\n\nA cat."),
        "A cat."
    );
    assert_eq!(clean_ai_text("A cat?</think>A cat."), "A cat.");
    assert_eq!(clean_ai_text("<think>Cut off in the mid"), "");
}

/// Immich 4 may send `null` for a name that used to be an empty string. The key's user must
/// still be known, or partners' assets are analyzed for nothing.
#[tokio::test]
async fn a_user_without_a_name_is_still_identified() {
    let server = MockServer::start().await;
    let user = ResponseTemplate::new(200)
        .set_body_json(json!({ "id": ASSET, "name": null, "isAdmin": true }));
    mount(&server, "GET", "/api/users/me", user, 1).await;
    let provider = api(&server);
    provider.resolve_key_names().await;
    assert_eq!(provider.key_user(0).map(|known| known.id), Some(ASSET));
}

#[tokio::test]
async fn the_immich_address_may_end_in_api_but_needs_a_scheme() {
    let server = MockServer::start().await;
    let pong = ResponseTemplate::new(200).set_body_json(json!({ "res": "pong" }));
    mount(&server, "GET", "/immich/api/server/ping", pong, 3).await;
    for address in ["/immich", "/immich/api", "/immich/api/"] {
        ApiProvider::new(&format!("{}{address}", server.uri()), &["key".to_owned()])
            .expect("valid")
            .wait_until_ready(1, 1)
            .await
            .expect("ready");
    }
    for address in ["immich-server:2283", "192.168.1.2:2283", ""] {
        let result = ApiProvider::new(address, &["key".to_owned()]);
        assert!(
            matches!(result, Err(AnalysisError::InvalidConfig { .. })),
            "{address}"
        );
    }
}

#[test]
fn a_prompt_may_start_with_a_dash() {
    let args = Args::try_parse_from(["immich-analyze", "--prompt", "- Describe it", "--combined"])
        .expect("parses");
    assert_eq!(args.prompt, "- Describe it");
    assert!(args.combined);
}

/// From Immich 3.2 on, a restart asks only for the assets the policy would analyze. The one
/// owner left in such a listing may be a partner, so it does not say whose key this is.
#[tokio::test]
async fn the_library_is_listed_without_the_assets_the_policy_skips() {
    let undescribed = json!([
        { "description": { "eq": null } },
        { "description": { "eq": "" } }
    ]);
    let without_ai_block = json!([
        { "description": { "eq": null } },
        { "description": { "eq": "" } },
        { "description": { "notLike": "[AI]" } },
        { "description": { "notLike": "[/AI]" } }
    ]);
    for (policy, conditions) in [
        (OverwritePolicy::None, Some(undescribed)),
        (OverwritePolicy::MissingAi, Some(without_ai_block)),
        (OverwritePolicy::All, None),
    ] {
        let server = MockServer::start().await;
        mount_search(&server, json!({ "page": 1_i32 }), page(&[], None, None), 1).await;
        let mut filter = json!({ "trashedAt": { "eq": null } });
        if let (Some(any_of), Some(fields)) = (&conditions, filter.as_object_mut()) {
            fields.insert("or".to_owned(), any_of.clone());
        }
        let partner = Uuid::from_u128(0xBEEF);
        let mut asset = listed(1);
        if let Some(fields) = asset.as_object_mut() {
            fields.insert("ownerId".to_owned(), json!(partner));
        }
        let request = json!({ "size": 1000_i32, "withExif": true, "filter": filter });
        Mock::given(method("POST"))
            .and(path("/api/search/metadata"))
            .and(body_json(&request))
            .respond_with(page(&[asset], None, None))
            .expect(1)
            .mount(&server)
            .await;
        let listing = api(&server).list_library(policy).await.expect("listed");
        assert_eq!(listing.assets.len(), 1, "{policy:?}");
    }
}

/// Older versions cannot filter by description: every asset is listed and checked one by one.
#[tokio::test]
async fn an_immich_without_cursors_lists_the_whole_library() {
    let server = MockServer::start().await;
    let response = ResponseTemplate::new(200).set_body_json(json!({
        "assets": { "items": [listed(1), listed(2)], "nextPage": null }
    }));
    let request = json!({ "page": 1_i32, "size": 1000_i32, "withExif": true });
    Mock::given(method("POST"))
        .and(path("/api/search/metadata"))
        .and(body_json(&request))
        .respond_with(response)
        .expect(1)
        .mount(&server)
        .await;
    let listing = api(&server)
        .list_library(OverwritePolicy::None)
        .await
        .expect("listed");
    assert_eq!(listing.assets.len(), 2);
}

/// With only a partner's assets left to describe, a filtered listing must not make this key look
/// like the partner's: their assets would be written with the wrong key and logged under the
/// wrong name.
#[tokio::test]
async fn a_filtered_listing_does_not_assign_a_partners_assets_to_this_key() {
    let server = MockServer::start().await;
    let (asset, partner) = (Uuid::from_u128(1), Uuid::from_u128(0xBEEF));
    for key in ["mine", "partner"] {
        let user = if key == "partner" { partner } else { ASSET };
        Mock::given(method("GET"))
            .and(path("/api/users/me"))
            .and(header("x-api-key", key))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "id": user, "name": key })),
            )
            .mount(&server)
            .await;
    }
    mount_search(&server, json!({ "page": 1_i32 }), page(&[], None, None), 1).await;
    let left = json!({ "id": asset, "thumbhash": "x", "ownerId": partner });
    mount_search(
        &server,
        json!({ "filter": {} }),
        page(&[left], None, None),
        2,
    )
    .await;

    let keys = ["mine".to_owned(), "partner".to_owned()];
    let provider = ApiProvider::new(&server.uri(), &keys).expect("valid");
    provider.resolve_key_names().await;
    provider
        .list_library(OverwritePolicy::None)
        .await
        .expect("listed");
    assert_eq!(
        provider.asset_owner_label(&asset).as_deref(),
        Some("partner")
    );
}

/// Immich 5 is to drop `PUT`; Immich 2 has no `PATCH`, and some proxies block it.
#[tokio::test]
async fn updates_use_patch_and_fall_back_to_put_once() {
    let route = format!("/api/assets/{ASSET}");
    let write_twice = async |server: &MockServer| {
        let provider = ApiProvider::new(&server.uri(), &["key".to_owned()]).expect("valid");
        for _ in 0_u8..2 {
            provider
                .update_description(&ASSET, "text")
                .await
                .expect("written");
        }
    };

    let current = MockServer::start().await;
    mount(&current, "PATCH", &route, asset_body(None), 2).await;
    mount(&current, "PUT", &route, asset_body(None), 0).await;
    write_twice(&current).await;

    for refusal in [
        maintenance("PATCH"),
        ResponseTemplate::new(405),
        ResponseTemplate::new(501),
        ResponseTemplate::new(403).set_body_raw("<html>Blocked</html>", "text/html"),
    ] {
        let old = MockServer::start().await;
        mount(&old, "PATCH", &route, refusal, 1).await;
        mount(&old, "PUT", &route, asset_body(None), 2).await;
        write_twice(&old).await;
    }
}

/// A refusal by Immich itself (here a missing permission) is not about the method.
#[tokio::test]
async fn a_refused_update_is_not_sent_twice() {
    let server = MockServer::start().await;
    let route = format!("/api/assets/{ASSET}");
    let denied = ResponseTemplate::new(403)
        .set_body_json(json!({ "message": "Missing required permission: asset.update" }));
    mount(&server, "PATCH", &route, denied, 1).await;
    mount(&server, "PUT", &route, asset_body(None), 0).await;
    let result = api(&server).update_description(&ASSET, "text").await;
    assert!(
        matches!(result, Err(AnalysisError::HttpError { .. })),
        "{result:?}"
    );
}

/// Immich's address redirecting to another host (moved, or a login page in front of it): the
/// API key must not go there. reqwest strips `Authorization` on the way, but not `x-api-key`.
#[tokio::test]
async fn the_api_key_does_not_follow_a_redirect_to_another_host() {
    for status in [301, 302, 303, 307, 308] {
        let elsewhere = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .expect(0)
            .mount(&elsewhere)
            .await;
        // The mock servers listen on 127.0.0.1, so `localhost` is another host name.
        let target = elsewhere.uri().replace("127.0.0.1", "localhost");
        let immich = MockServer::start().await;
        Mock::given(any())
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("Location", format!("{target}/login?next=private")),
            )
            .mount(&immich)
            .await;
        let provider = ApiProvider::new(&immich.uri(), &["key".to_owned()]).expect("valid");

        let read = provider.list_library(OverwritePolicy::None).await;
        let error = read.expect_err("refused").user_message();
        assert!(
            error.contains(&target) && !error.contains("private"),
            "{error}"
        );
        assert!(
            provider.update_description(&ASSET, "text").await.is_err(),
            "HTTP {status}"
        );
    }
}

/// http to https, or a path that moved, on Immich's own host.
#[tokio::test]
async fn a_redirect_on_the_same_host_is_followed() {
    let server = MockServer::start().await;
    let route = format!("/api/assets/{ASSET}");
    let moved = ResponseTemplate::new(308).insert_header("Location", "/moved");
    mount(&server, "PATCH", &route, moved, 1).await;
    Mock::given(method("PATCH"))
        .and(path("/moved"))
        .and(header("x-api-key", "key"))
        .respond_with(asset_body(None))
        .expect(1)
        .mount(&server)
        .await;
    ApiProvider::new(&server.uri(), &["key".to_owned()])
        .expect("valid")
        .update_description(&ASSET, "text")
        .await
        .expect("written");
}
