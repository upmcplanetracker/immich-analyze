//! Which Immich API is used, for every version and when the version is unknown or wrong.

use immich_analyze::immich_api::ApiProvider;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::any};

const PAGES: [u128; 2] = [1, 2];

/// Answers like the given version. From 5 on it knows only the new API. Search fields a version
/// does not know are ignored without an error, as Immich does.
struct FakeImmich {
    /// The real version, which a test can change.
    version: Arc<Mutex<(u32, u32)>>,
    /// What `server/version` says.
    reported: Option<(u32, u32)>,
    maintenance: bool,
}

impl FakeImmich {
    fn search(version: (u32, u32), body: &Value) -> ResponseTemplate {
        let structured = version >= (3, 2) && body.get("filter").is_some();
        let second = if structured {
            body.get("cursor").is_some()
        } else {
            version < (5, 0) && body.get("page").and_then(Value::as_u64) == Some(2)
        };
        let [first_id, second_id] = PAGES;
        let id = if second { second_id } else { first_id };
        let items = json!([{ "id": Uuid::from_u128(id), "thumbhash": "x" }]);
        let mut assets = serde_json::Map::from_iter([("items".to_owned(), items)]);
        if version < (5, 0) {
            let next = json!((!second && !structured).then_some("2"));
            assets.insert("nextPage".to_owned(), next);
        }
        if version >= (3, 2) {
            let next = json!((!second && structured).then_some("c"));
            assets.insert("nextCursor".to_owned(), next);
        }
        ResponseTemplate::new(200).set_body_json(json!({ "assets": assets }))
    }
}

impl Respond for FakeImmich {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let version = *self.version.lock().expect("not poisoned");
        let route = request.url.path();
        let refused = || {
            let message = format!("Cannot {} {route}", request.method);
            ResponseTemplate::new(404).set_body_json(json!({ "message": message }))
        };
        match (request.method.as_str(), route) {
            ("GET", "/api/server/ping") => {
                ResponseTemplate::new(200).set_body_json(json!({ "res": "pong" }))
            }
            ("GET", "/api/server/version") => self.reported.map_or_else(refused, |(major, minor)| {
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "major": major, "minor": minor, "patch": 1_i32, "prerelease": null }))
            }),
            ("GET", "/api/admin/maintenance/status") => ResponseTemplate::new(200)
                .set_body_json(json!({ "active": self.maintenance, "action": "end" })),
            ("POST", "/api/search/metadata") => {
                Self::search(version, &request.body_json().expect("JSON"))
            }
            ("PUT", _) if version < (5, 0) => ResponseTemplate::new(200),
            ("PATCH", _) if version >= (3, 0) => ResponseTemplate::new(200),
            _ => refused(),
        }
    }
}

async fn serve(fake: FakeImmich) -> (MockServer, ApiProvider) {
    let server = MockServer::start().await;
    Mock::given(any()).respond_with(fake).mount(&server).await;
    let provider = ApiProvider::new(&server.uri(), &["key".to_owned()]).expect("valid");
    (server, provider)
}

async fn assert_works(provider: &ApiProvider, context: &str) {
    let assets = provider.get_assets().await.expect(context);
    let ids: Vec<u128> = assets.iter().map(|asset| asset.id.as_u128()).collect();
    assert_eq!(ids, PAGES, "{context}");
    provider
        .update_description(&Uuid::from_u128(1), "text")
        .await
        .expect(context);
}

#[tokio::test]
async fn every_version_works_with_the_api_that_fits_it() {
    let versions = [(2, 7), (3, 1), (3, 2), (3, 4), (4, 0), (5, 0)];
    for version in versions {
        for reported in [Some(version), None, Some((3, 1))] {
            let context = format!("{version:?} reported as {reported:?}");
            let (server, provider) = serve(FakeImmich {
                version: Arc::new(Mutex::new(version)),
                reported,
                maintenance: false,
            })
            .await;
            provider.detect_version().await;
            assert_works(&provider, &context).await;
            if reported != Some(version) {
                continue;
            }
            // No request was wasted on the other API.
            let requests = server.received_requests().await.expect("recorded");
            let calls: Vec<String> = requests
                .iter()
                .skip(1)
                .map(|request| match request.method.as_str() {
                    "POST" => {
                        let body: Value = request.body_json().expect("JSON");
                        let kind = if body.get("filter").is_some() {
                            "filter"
                        } else {
                            "page"
                        };
                        kind.to_owned()
                    }
                    other => other.to_owned(),
                })
                .collect();
            let expected = if version >= (3, 2) {
                ["filter", "filter", "PATCH"]
            } else {
                ["page", "page", "PUT"]
            };
            assert_eq!(calls, expected, "{context}");
        }
    }
}

#[tokio::test]
async fn an_update_while_running_is_noticed() {
    let version = Arc::new(Mutex::new((3, 1)));
    let (_server, provider) = serve(FakeImmich {
        version: Arc::clone(&version),
        reported: Some((3, 1)),
        maintenance: false,
    })
    .await;
    provider.detect_version().await;
    assert_works(&provider, "before").await;
    *version.lock().expect("not poisoned") = (5, 0);
    assert_works(&provider, "after").await;
}

/// `/api/server/config` is deprecated; without it maintenance mode must still be seen.
#[tokio::test]
async fn maintenance_mode_is_seen_without_the_deprecated_route() {
    for maintenance in [true, false] {
        let (_server, provider) = serve(FakeImmich {
            version: Arc::new(Mutex::new((5, 0))),
            reported: Some((5, 0)),
            maintenance,
        })
        .await;
        let ready = provider.wait_until_ready(1, 1).await;
        assert_eq!(ready.is_err(), maintenance, "{ready:?}");
    }
}
