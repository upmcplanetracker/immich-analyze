//! The HTTP API (`POST /analyze`), over a real connection.

use clap::Parser as _;
use immich_analyze::{
    api::{Api, bind, serve},
    args::{Args, Interface},
    host_manager::HostManager,
    immich_api::ApiProvider,
    slots::Slots,
    utils::validate_args,
};
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::{io::Cursor, num::NonZeroU32, sync::Arc, time::Duration};
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate, Times,
    matchers::{method, path},
};

const ASSET: Uuid = Uuid::from_u128(0x7101);
const OTHER: Uuid = Uuid::from_u128(0x7102);
const TOKEN: &str = "a-token-that-is-long-enough";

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

/// An asset in Immich with `description`, whose description is to be written `writes` times.
async fn mount_asset(server: &MockServer, id: Uuid, description: Option<&str>, writes: u64) {
    let route = format!("/api/assets/{id}");
    let body = json!({ "id": id, "exifInfo": { "description": description } });
    let response = ResponseTemplate::new(200).set_body_json(body);
    mount(server, "GET", &route, response, 0..).await;
    mount(server, "PUT", &route, ResponseTemplate::new(200), writes).await;
    let mut png = Vec::new();
    image::RgbImage::new(4, 4)
        .write_to(&mut Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("in-memory PNG encoding works");
    let thumbnail = ResponseTemplate::new(200).set_body_bytes(png);
    mount(
        server,
        "GET",
        &format!("{route}/thumbnail"),
        thumbnail,
        writes,
    )
    .await;
}

fn model(content: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({ "message": { "content": content } }))
}

/// Starts the API with `server` as Immich and as the AI host; returns the address of `/analyze`.
async fn start(server: &MockServer, extra: &[&str]) -> String {
    let base = ["immich-analyze", "--api", "--api-token", TOKEN];
    let args = Args::try_parse_from(base.iter().chain(extra)).expect("arguments parse");
    let immich = ApiProvider::new(&server.uri(), &["key".to_owned()]).expect("valid provider");
    let host_manager = HostManager::new(
        vec![server.uri()],
        Interface::Ollama,
        Client::new(),
        "test-model".to_owned(),
        5,
        NonZeroU32::new(1),
        Duration::from_millis(1),
        Duration::from_millis(1),
        None,
        0,
    );
    let api = Api::from_args(
        &args,
        Arc::new(immich),
        Arc::new(host_manager),
        Slots::new(args.max_concurrent),
    )
    .expect("a token is set");
    let listener = bind("127.0.0.1:0".parse().expect("an address"))
        .await
        .expect("free port");
    let address = listener.local_addr().expect("bound");
    tokio::spawn(serve(listener, api));
    format!("http://{address}/analyze")
}

async fn ask(url: &str, token: &str, body: &Value) -> (StatusCode, Value) {
    let response = Client::new()
        .post(url)
        .bearer_auth(token)
        .json(body)
        .send()
        .await
        .expect("answered");
    let status = response.status();
    (status, response.json().await.expect("a JSON answer"))
}

/// The value at `pointer` in `answer`.
fn at<'a>(answer: &'a Value, pointer: &str) -> &'a Value {
    answer.pointer(pointer).unwrap_or(&Value::Null)
}

#[tokio::test]
async fn chosen_assets_are_described() {
    let server = MockServer::start().await;
    mount_asset(&server, ASSET, None, 1).await;
    mount_asset(&server, OTHER, Some("mine"), 0).await;
    mount(&server, "POST", "/api/chat", model("a cat"), 1).await;
    let url = start(&server, &[]).await;

    let link = format!("https://photos.example.com/albums/{OTHER}/photos/{ASSET}?x=1");
    let body = json!({ "asset_ids": [ASSET, OTHER, ASSET], "urls": [link] });
    let (status, answer) = ask(&url, TOKEN, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        answer,
        json!({ "results": [
            { "asset_id": ASSET, "status": "analyzed", "description": "a cat" },
            { "asset_id": OTHER, "status": "skipped" },
        ]})
    );
}

/// "Describe this one again" without changing the setting for the whole library.
#[tokio::test]
async fn a_request_can_replace_a_description() {
    let server = MockServer::start().await;
    mount_asset(&server, ASSET, Some("old"), 1).await;
    mount(&server, "POST", "/api/chat", model("a cat"), 1).await;
    let url = start(&server, &[]).await;

    let body = json!({ "asset_ids": [ASSET], "overwrite_policy": "all" });
    let (_, answer) = ask(&url, TOKEN, &body).await;
    assert_eq!(at(&answer, "/results/0/status"), "analyzed");
}

#[tokio::test]
async fn a_failure_is_reported_for_its_asset_only() {
    let server = MockServer::start().await;
    mount_asset(&server, ASSET, None, 1).await;
    // Immich's answer for an asset that is gone or belongs to someone without a key here.
    let gone = ResponseTemplate::new(400)
        .set_body_json(json!({ "message": "Not found or no asset.read access" }));
    mount(&server, "GET", &format!("/api/assets/{OTHER}"), gone, 1).await;
    mount(&server, "POST", "/api/chat", model("a cat"), 1).await;
    let url = start(&server, &[]).await;

    let body = json!({ "asset_ids": [OTHER, ASSET] });
    let (status, answer) = ask(&url, TOKEN, &body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(at(&answer, "/results/0/status"), "error");
    assert_eq!(
        at(&answer, "/results/0/error"),
        &json!(format!("Asset not found: {OTHER}"))
    );
    assert_eq!(at(&answer, "/results/1/status"), "analyzed");
}

/// Nothing reaches Immich or the model without the token.
#[tokio::test]
async fn the_token_is_required() {
    let server = MockServer::start().await;
    mount(
        &server,
        "GET",
        &format!("/api/assets/{ASSET}"),
        model(""),
        0,
    )
    .await;
    let url = start(&server, &[]).await;
    let body = json!({ "asset_ids": [ASSET] });

    let prefix = TOKEN.split_at(20).0;
    for wrong in ["", "wrong", prefix, &format!("{TOKEN}x")] {
        let (status, _) = ask(&url, wrong, &body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{wrong:?}");
    }
    let without = Client::new().post(&url).json(&body).send().await;
    let refusal = without.expect("answered");
    assert_eq!(refusal.status(), StatusCode::UNAUTHORIZED);
    let scheme = refusal.headers().get("www-authenticate");
    assert_eq!(scheme.expect("names the scheme"), "Bearer");
}

#[tokio::test]
async fn unclear_requests_are_refused() {
    let server = MockServer::start().await;
    let url = start(&server, &["--api-max-assets", "2"]).await;
    for (body, expected) in [
        (json!({}), StatusCode::BAD_REQUEST),
        (json!({ "asset_ids": [] }), StatusCode::BAD_REQUEST),
        (
            json!({ "asset_ids": ["../users/me"] }),
            StatusCode::BAD_REQUEST,
        ),
        (json!({ "assetIds": [ASSET] }), StatusCode::BAD_REQUEST),
        (
            json!({ "urls": [format!("https://photos.example.com/albums/{ASSET}")] }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "asset_ids": [ASSET], "overwrite_policy": "everything" }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({ "asset_ids": [ASSET, OTHER, Uuid::from_u128(3)] }),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
        (
            json!({ "urls": ["x".repeat(2 * 1024 * 1024)] }),
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        let (status, answer) = ask(&url, TOKEN, &body).await;
        assert_eq!(status, expected, "{answer}");
        assert!(at(&answer, "/error").is_string());
    }
    let elsewhere = url.replace("/analyze", "/");
    let (status, _) = ask(&elsewhere, TOKEN, &json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// `wait: false` answers at once, and the work goes on. Until it is done, asking for the same
/// asset again does not start it twice, and it takes up room in the queue.
#[tokio::test]
async fn work_goes_on_without_the_client() {
    let server = MockServer::start().await;
    mount_asset(&server, ASSET, None, 1).await;
    let slow = model("a cat").set_delay(Duration::from_millis(500));
    mount(&server, "POST", "/api/chat", slow, 1).await;
    let url = start(&server, &["--api-max-assets", "2"]).await;

    let body = json!({ "asset_ids": [ASSET], "wait": false });
    let (accepted, answer) = ask(&url, TOKEN, &body).await;
    assert_eq!(accepted, StatusCode::ACCEPTED);
    assert_eq!(answer, json!({ "accepted": [ASSET] }));

    let (_, again) = ask(&url, TOKEN, &json!({ "asset_ids": [ASSET] })).await;
    assert_eq!(at(&again, "/results/0/status"), "in_progress");
    let two = json!({ "asset_ids": [OTHER, Uuid::from_u128(3)] });
    let (full, _) = ask(&url, TOKEN, &two).await;
    assert_eq!(full, StatusCode::TOO_MANY_REQUESTS);

    tokio::time::sleep(Duration::from_secs(1)).await;
    let (room, _) = ask(&url, TOKEN, &two).await;
    assert_eq!(room, StatusCode::OK);
    // The write is checked by `mount_asset` when the server is dropped.
}

/// A client that hangs up (a proxy's timeout, say) does not stop work already begun.
#[tokio::test]
async fn hanging_up_does_not_stop_the_work() {
    let server = MockServer::start().await;
    mount_asset(&server, ASSET, None, 1).await;
    let slow = model("a cat").set_delay(Duration::from_millis(300));
    mount(&server, "POST", "/api/chat", slow, 1).await;
    let url = start(&server, &[]).await;

    let gone = Client::new()
        .post(&url)
        .bearer_auth(TOKEN)
        .json(&json!({ "asset_ids": [ASSET] }))
        .timeout(Duration::from_millis(100))
        .send()
        .await;
    assert!(gone.is_err());
    tokio::time::sleep(Duration::from_secs(1)).await;
}

#[test]
fn the_api_needs_a_real_token() {
    let checked = |arguments: &[&str]| {
        let all = std::iter::once(&"immich-analyze").chain(arguments);
        let mut args = Args::try_parse_from(all).expect("arguments parse");
        args.normalize();
        validate_args(&args).is_ok()
    };
    assert!(!checked(&["--api"]));
    assert!(!checked(&["--api", "--api-token", "  "]));
    assert!(!checked(&["--api", "--api-token", "short"]));
    assert!(!checked(&["--combined", "--api-token", "short"]));
    assert!(checked(&["--api", "--api-token", TOKEN]));
    assert!(checked(&["--monitor", "--api-token", TOKEN]));
    assert!(Args::try_parse_from(["immich-analyze", "--api", "--monitor"]).is_err());
}
