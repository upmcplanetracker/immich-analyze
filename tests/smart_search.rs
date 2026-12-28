//! `--wait-for-smart-search`: analysis pauses while Immich's machine learning has work.

use immich_analyze::{
    immich_api::ApiProvider,
    smart_search::{Pause, Work, jobs_left},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::Instant;
use wiremock::{
    Mock, MockServer, ResponseTemplate, Times,
    matchers::{header, method, path},
};

const POLL: Duration = Duration::from_secs(60);

fn queue(name: &str, active: u64, waiting: u64, paused: bool) -> Value {
    json!({
        "name": name,
        "isPaused": paused,
        "statistics": { "active": active, "waiting": waiting, "completed": 9_u8, "failed": 9_u8 }
    })
}

/// Answers `works` one after the other, then "nothing left".
fn answers(works: Vec<Work>) -> impl Fn() -> std::future::Ready<Work> + Send {
    let left = Mutex::new(works.into_iter());
    move || {
        let next = left.lock().expect("not poisoned").next();
        std::future::ready(next.unwrap_or(Work::Left(0)))
    }
}

/// How long analysis is held up when Immich answers `works`.
async fn held_up(works: Vec<Work>) -> Duration {
    let started = Instant::now();
    Pause::new(POLL).until_idle(answers(works)).await;
    started.elapsed()
}

#[test]
fn jobs_are_counted_in_the_new_and_the_old_answer() {
    let new = json!([
        queue("smartSearch", 1, 5, false),
        queue("ocr", 0, 2, false),
        queue("thumbnailGeneration", 3, 100, false),
    ]);
    assert_eq!(jobs_left(&new), Some(8));

    let old = json!({
        "smartSearch": {
            "jobCounts": { "active": 1_u8, "waiting": 4_u8 },
            "queueStatus": { "isActive": true, "isPaused": false }
        },
        "faceDetection": {
            "jobCounts": { "active": 0_u8, "waiting": 2_u8 },
            "queueStatus": { "isActive": false, "isPaused": false }
        }
    });
    assert_eq!(jobs_left(&old), Some(7));
}

/// Jobs in a paused queue wait for a person, which can take forever.
#[test]
fn a_paused_queue_only_counts_what_is_running() {
    let new = json!([queue("smartSearch", 1, 500, true)]);
    assert_eq!(jobs_left(&new), Some(1));
    let old = json!({ "smartSearch": {
        "jobCounts": { "active": 0_u8, "waiting": 500_u16 },
        "queueStatus": { "isPaused": true }
    }});
    assert_eq!(jobs_left(&old), Some(0));
}

#[test]
fn anything_else_is_not_an_answer() {
    for other in [
        json!({ "status": "starting" }),
        json!([]),
        json!("ok"),
        json!([{ "name": "smartSearch" }]),
        json!({ "smartSearch": { "jobCounts": { "active": "many" } } }),
    ] {
        assert_eq!(jobs_left(&other), None, "{other}");
    }
}

#[tokio::test(start_paused = true)]
async fn analysis_waits_until_nothing_is_left() {
    assert_eq!(held_up(vec![]).await, Duration::ZERO);
    assert_eq!(held_up(vec![Work::Left(9), Work::Left(3)]).await, POLL * 2);
}

/// Immich restarts in the middle of the wait: a few missing answers do not end it, but an Immich
/// that stays away does not hold analysis up forever either.
#[tokio::test(start_paused = true)]
async fn missing_answers_are_waited_out_only_during_a_wait() {
    let unclear = || Work::Unclear("HTTP 502".to_owned());
    assert_eq!(held_up(vec![unclear()]).await, Duration::ZERO);
    assert_eq!(
        held_up(vec![Work::Left(1), unclear(), unclear(), Work::Left(1)]).await,
        POLL * 4
    );
    let gone = std::iter::once(Work::Left(1)).chain(std::iter::repeat_with(unclear).take(100));
    assert_eq!(held_up(gone.collect()).await, POLL * 10);
}

/// Four assets start at once: Immich is asked once, and none of them slips through.
#[tokio::test(start_paused = true)]
async fn assets_starting_together_share_one_wait() {
    let pause = Arc::new(Pause::new(POLL));
    let asked = Arc::new(Mutex::new(0_u32));
    let started = Instant::now();
    let mut assets = Vec::new();
    for _ in 0..4_u8 {
        let (shared, count) = (Arc::clone(&pause), Arc::clone(&asked));
        assets.push(tokio::spawn(async move {
            shared
                .until_idle(|| {
                    let mut calls = count.lock().expect("not poisoned");
                    *calls += 1;
                    std::future::ready(Work::Left(u64::from(*calls < 3)))
                })
                .await;
            started.elapsed()
        }));
    }
    for asset in assets {
        assert!(asset.await.expect("no panic") >= POLL * 2);
    }
    assert_eq!(*asked.lock().expect("not poisoned"), 3);
}

/// Without the permission the feature is off, rather than asking again for every asset.
#[tokio::test(start_paused = true)]
async fn a_refusal_turns_the_wait_off() {
    let pause = Pause::new(POLL);
    pause
        .until_idle(answers(vec![Work::Refused("HTTP 403".to_owned())]))
        .await;
    let started = Instant::now();
    pause.until_idle(answers(vec![Work::Left(5)])).await;
    assert_eq!(started.elapsed(), Duration::ZERO);
}

async fn mount(
    server: &MockServer,
    key: &str,
    route: &str,
    response: ResponseTemplate,
    calls: impl Into<Times>,
) {
    Mock::given(method("GET"))
        .and(path(route))
        .and(header("x-api-key", key))
        .respond_with(response)
        .expect(calls)
        .mount(server)
        .await;
}

fn provider(server: &MockServer) -> ApiProvider {
    ApiProvider::new(&server.uri(), &["user".to_owned(), "admin".to_owned()])
        .expect("valid provider")
}

/// Only an admin may read the queues; any of the keys can be the admin's.
#[tokio::test]
async fn the_admin_key_is_found() {
    let server = MockServer::start().await;
    let body = json!([queue("smartSearch", 2, 0, false)]);
    mount(
        &server,
        "user",
        "/api/queues",
        ResponseTemplate::new(403),
        1,
    )
    .await;
    let response = ResponseTemplate::new(200).set_body_json(body);
    mount(&server, "admin", "/api/queues", response, 1).await;
    assert_eq!(
        provider(&server).machine_learning_work().await,
        Work::Left(2)
    );
}

/// Before 2.4 Immich has no `/api/queues`.
#[tokio::test]
async fn an_older_immich_is_asked_the_old_way() {
    let server = MockServer::start().await;
    let counts = json!({ "active": 0_u8, "waiting": 7_u8 });
    let body = json!({ "smartSearch": { "jobCounts": counts, "queueStatus": {} } });
    let response = ResponseTemplate::new(200).set_body_json(body);
    mount(&server, "user", "/api/jobs", ResponseTemplate::new(403), 1).await;
    mount(&server, "admin", "/api/jobs", response, 1).await;
    assert_eq!(
        provider(&server).machine_learning_work().await,
        Work::Left(7)
    );
}

#[tokio::test]
async fn a_refusal_and_a_failure_are_told_apart() {
    let server = MockServer::start().await;
    let refused = provider(&server).machine_learning_work().await;
    assert!(matches!(refused, Work::Refused(_)), "{refused:?}");

    mount(
        &server,
        "admin",
        "/api/queues",
        ResponseTemplate::new(502),
        1,
    )
    .await;
    let failed = provider(&server).machine_learning_work().await;
    assert!(matches!(failed, Work::Unclear(_)), "{failed:?}");
}
