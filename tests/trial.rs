//! `--try`: a few assets of an album or a date range, described by several models, without a
//! single write to Immich.

use chrono::{DateTime, Local, NaiveDate, TimeDelta, Utc};
use clap::Parser as _;
use immich_analyze::{
    args::Args,
    immich_api::{ApiProvider, AssetRef},
    state::pass_fingerprint,
    trial::{Photo, album_id, collect, run, spread, summary},
    utils::validate_args,
};
use serde_json::{Value, json};
use std::{
    io::Cursor,
    sync::{Arc, Mutex, PoisonError},
};
use uuid::Uuid;
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate, matchers::any};

const ALBUM: &str = "7f1e4a52-9c0d-4b7a-8a55-3b1f1c2d3e4f";
const ASSETS: u128 = 12;

/// Albums as (ID, name); `None` when the key may not list them.
type Albums<'a> = Option<&'a [(&'a str, &'a str)]>;

/// Immich and Ollama in one: twelve photos in one album; the models `small` and `large`.
#[derive(Clone)]
struct FakeServers {
    new_api: bool,
    /// Albums as (ID, name); `None` when the key may not list them.
    albums: Option<Vec<(String, String)>>,
    /// Method, path and body of every request.
    seen: Arc<Mutex<Vec<(String, String, Value)>>>,
}

impl FakeServers {
    fn search(&self) -> ResponseTemplate {
        let items: Vec<Value> = (1..=ASSETS)
            .map(|number| json!({ "id": Uuid::from_u128(number), "thumbhash": "x" }))
            .collect();
        let mut assets = json!({ "items": items, "nextPage": null });
        if self.new_api
            && let Some(fields) = assets.as_object_mut()
        {
            fields.insert("nextCursor".to_owned(), Value::Null);
        }
        ResponseTemplate::new(200).set_body_json(json!({ "assets": assets }))
    }

    fn list_albums(&self) -> ResponseTemplate {
        self.albums.as_ref().map_or_else(
            || {
                ResponseTemplate::new(403)
                    .set_body_json(json!({ "message": "Missing required permission: album.read" }))
            },
            |albums| {
                let list: Vec<Value> = albums
                    .iter()
                    .map(|(id, name)| json!({ "id": id, "albumName": name }))
                    .collect();
                ResponseTemplate::new(200).set_body_json(list)
            },
        )
    }

    /// Requests to `route`, as (method, body).
    fn requests(&self, route: &str) -> Vec<(String, Value)> {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|(_, path, _)| path == route)
            .map(|(method, _, body)| (method.clone(), body.clone()))
            .collect()
    }

    fn assert_nothing_written(&self) {
        let seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        let allowed = ["/api/search/metadata", "/api/chat"];
        for (method, path, _) in seen.iter() {
            assert!(
                method == "GET" || method == "POST" && allowed.contains(&path.as_str()),
                "{method} {path}"
            );
        }
        drop(seen);
    }
}

fn png() -> Vec<u8> {
    let mut bytes = Vec::new();
    image::DynamicImage::new_rgb8(4, 4)
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .expect("encodes");
    bytes
}

impl Respond for FakeServers {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let route = request.url.path().to_owned();
        let body: Value = request.body_json().unwrap_or(Value::Null);
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((request.method.to_string(), route.clone(), body.clone()));
        if route.ends_with("/thumbnail") {
            return ResponseTemplate::new(200).set_body_bytes(png());
        }
        match route.as_str() {
            "/api/server/version" => {
                let major = if self.new_api { 4_u8 } else { 2 };
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "major": major, "minor": 1_u8, "patch": 0_u8 }))
            }
            "/api/albums" => self.list_albums(),
            "/api/search/metadata" => self.search(),
            "/api/tags" => ResponseTemplate::new(200)
                .set_body_json(json!({ "models": [{ "name": "small" }, { "name": "large" }] })),
            "/api/chat" => {
                let model = body.get("model").and_then(Value::as_str).unwrap_or("?");
                ResponseTemplate::new(200).set_body_json(
                    json!({ "message": { "content": format!("{model} sees a cat") } }),
                )
            }
            _ => {
                let id = route.rsplit('/').next().unwrap_or_default();
                ResponseTemplate::new(200).set_body_json(json!({
                    "id": id,
                    "originalFileName": "IMG_1.jpg",
                    "localDateTime": "2024-07-03T18:20:11.000Z",
                    "exifInfo": { "description": "Our cat" }
                }))
            }
        }
    }
}

struct Setup {
    fake: FakeServers,
    server: MockServer,
}

async fn servers(new_api: bool, albums: Albums<'_>) -> Setup {
    let fake = FakeServers {
        new_api,
        albums: albums.map(|list| {
            list.iter()
                .map(|&(id, name)| (id.to_owned(), name.to_owned()))
                .collect()
        }),
        seen: Arc::default(),
    };
    let server = MockServer::start().await;
    Mock::given(any())
        .respond_with(fake.clone())
        .mount(&server)
        .await;
    Setup { fake, server }
}

impl Setup {
    fn args(&self, extra: &[&str]) -> Args {
        let url = self.server.uri();
        let base = [
            "immich-analyze",
            "--try",
            "--immich-api-url",
            &url,
            "--hosts",
            &url,
        ];
        let mut args = Args::try_parse_from(base.iter().chain(extra)).expect("arguments parse");
        args.normalize();
        args
    }

    async fn provider(&self) -> ApiProvider {
        let provider =
            ApiProvider::new(&self.server.uri(), &["key".to_owned()]).expect("valid address");
        provider.detect_version().await;
        provider
    }

    async fn collect(&self, extra: &[&str]) -> Result<Vec<Photo>, String> {
        collect(&self.args(extra), &self.provider().await)
            .await
            .map_err(|err| err.to_string())
    }
}

#[tokio::test]
async fn every_model_describes_the_same_photos_and_nothing_is_written() {
    let setup = servers(true, None).await;
    let link = format!("https://photos.example.com/albums/{ALBUM}");
    let extra = [
        "--try-album",
        &link,
        "--try-models",
        "small, large,",
        "--try-count",
        "3",
    ];
    let photos = setup.collect(&extra).await.expect("works");

    // Spread over the album, not the first three.
    let ids: Vec<u128> = photos.iter().map(|photo| photo.id.as_u128()).collect();
    assert_eq!(ids, [1, 5, 9]);
    for photo in &photos {
        assert_eq!(photo.title, "IMG_1.jpg, taken 2024-07-03");
        assert_eq!(photo.current.as_deref(), Some("Our cat"));
        let answers: Vec<_> = photo
            .answers
            .iter()
            .map(|answer| (answer.model.as_str(), answer.result.as_deref()))
            .collect();
        assert_eq!(
            answers,
            [
                ("small", Ok("small sees a cat")),
                ("large", Ok("large sees a cat"))
            ]
        );
    }
    // One model after the other, so that the server loads each only once.
    let asked: Vec<String> = setup
        .fake
        .requests("/api/chat")
        .iter()
        .filter_map(|(_, body)| Some(body.get("model")?.as_str()?.to_owned()))
        .collect();
    assert_eq!(
        asked,
        ["small", "small", "small", "large", "large", "large"]
    );
    setup.fake.assert_nothing_written();

    let text = summary(&photos);
    assert!(text.contains("small: 3 of 3 described"), "{text}");
    run(&setup.args(&extra), &setup.provider().await)
        .await
        .expect("works");
    setup.fake.assert_nothing_written();
}

/// Midnight in the time zone of this machine.
fn local_midnight(year: i32, month: u32, day: u32) -> DateTime<Utc> {
    NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .and_then(|time| time.and_local_timezone(Local).earliest())
        .expect("a valid time")
        .with_timezone(&Utc)
}

#[tokio::test]
async fn album_and_days_are_sent_in_the_form_the_server_knows() {
    let from = local_midnight(2024, 7, 1);
    let to = local_midnight(2024, 8, 1)
        .checked_sub_signed(TimeDelta::milliseconds(1))
        .expect("in range");
    let text = |time: DateTime<Utc>| time.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string();
    let extra = [
        "--model-name",
        "small",
        "--try-album",
        ALBUM,
        "--try-from",
        "2024-07-01",
        "--try-to",
        "2024-07-31",
    ];

    let new = servers(true, None).await;
    new.collect(&extra).await.expect("works");
    let (_, body) = new.fake.requests("/api/search/metadata").remove(0);
    assert_eq!(
        body.get("filter"),
        Some(&json!({
            "trashedAt": { "eq": null },
            "albumIds": { "any": [ALBUM] },
            "takenAt": { "gte": text(from), "lte": text(to) }
        })),
    );

    let old = servers(false, None).await;
    old.collect(&extra).await.expect("works");
    let (_, body) = old.fake.requests("/api/search/metadata").remove(0);
    assert_eq!(body.get("albumIds"), Some(&json!([ALBUM])));
    assert_eq!(body.get("takenAfter"), Some(&json!(text(from))));
    assert_eq!(body.get("takenBefore"), Some(&json!(text(to))));
    assert_eq!(body.get("filter"), None);
}

#[tokio::test]
async fn an_album_is_found_by_its_name() {
    let other = "11111111-2222-4333-8444-555555555555";
    let cases: [(Albums<'_>, &[&str]); 4] = [
        (
            Some(&[(ALBUM, "Summer trips")]),
            &["did you mean \"Summer trips\""],
        ),
        (
            Some(&[(ALBUM, "Summer trip"), (other, "summer trip")]),
            &[ALBUM, other],
        ),
        (Some(&[]), &["no album called"]),
        (None, &["album.read"]),
    ];
    for (albums, expected) in cases {
        let setup = servers(true, albums).await;
        let found = setup.provider().await.find_album("summer Trip ").await;
        let problem = found.expect_err("not one album").user_message();
        for part in expected {
            assert!(problem.contains(part), "{problem}");
        }
    }
    let setup = servers(true, Some(&[(ALBUM, "Summer trip"), (other, "Cats")])).await;
    let found = setup.provider().await.find_album("summer Trip ").await;
    assert_eq!(found.map(|id| id.to_string()).as_deref(), Ok(ALBUM));
}

#[tokio::test]
async fn a_model_that_is_not_there_does_not_stop_the_others() {
    let setup = servers(true, None).await;
    let extra = [
        "--try-album",
        ALBUM,
        "--try-count",
        "1",
        "--try-models",
        "missing,small",
    ];
    let photos = setup.collect(&extra).await.expect("works");
    let answers = &photos.first().expect("one photo").answers;
    let worked: Vec<bool> = answers.iter().map(|answer| answer.result.is_ok()).collect();
    assert_eq!(worked, [false, true]);
    assert!(summary(&photos).contains("missing: 0 of 1 described"));

    // Without any description, the trial failed.
    let args = setup.args(&["--try-album", ALBUM, "--try-models", "missing"]);
    let err = run(&args, &setup.provider().await)
        .await
        .expect_err("fails");
    assert!(err.to_string().contains("Nothing was described"), "{err}");
}

#[test]
fn links_ids_and_names_are_told_apart() {
    let id = Uuid::parse_str(ALBUM).ok();
    assert_eq!(album_id(ALBUM), id);
    assert_eq!(
        album_id(&format!("https://x.example/albums/{ALBUM}?a=b")),
        id
    );
    assert_eq!(
        album_id(&format!("http://x/albums/{ALBUM}/photos/{}", Uuid::nil())),
        id
    );
    for name in [
        "Summer 2024",
        "Trip: Rome",
        "https://x.example/photos/1",
        "albums",
    ] {
        assert_eq!(album_id(name), None, "{name}");
    }
}

#[test]
fn the_choice_is_spread_and_never_repeats() {
    let assets = |total: u128| -> Vec<AssetRef> {
        (0..total)
            .map(|number| AssetRef {
                id: Uuid::from_u128(number),
            })
            .collect()
    };
    let chosen = |total, count| -> Vec<u128> {
        spread(assets(total), count)
            .iter()
            .map(|asset| asset.id.as_u128())
            .collect()
    };
    assert_eq!(chosen(100, 4), [0, 25, 50, 75]);
    assert_eq!(chosen(3, 5), [0, 1, 2]);
    assert_eq!(chosen(5, 5), [0, 1, 2, 3, 4]);
    assert_eq!(chosen(7, 5), [0, 1, 2, 4, 5]);
}

fn parse(extra: &[&str]) -> Result<Args, String> {
    let mut args = Args::try_parse_from([&["immich-analyze"], extra].concat())
        .map_err(|err| err.to_string())?;
    args.normalize();
    validate_args(&args).map_err(|err| err.to_string())?;
    Ok(args)
}

#[test]
fn settings_that_make_no_sense_are_refused() {
    let problem = parse(&["--try"]).expect_err("which photos?");
    assert!(problem.contains("IMMICH_ANALYZE_TRY_ALBUM"), "{problem}");
    let problem = parse(&[
        "--try",
        "--try-from",
        "2024-08-01",
        "--try-to",
        "2024-07-01",
    ])
    .expect_err("the wrong way round");
    assert!(problem.contains("is after"), "{problem}");
    for wrong in [
        &["--try", "--combined", "--try-album", "x"][..],
        &["--try", "--try-from", "July"],
        &["--try", "--try-album", "x", "--try-count", "0"],
        &["--try", "--try-album", "x", "--try-count", "101"],
    ] {
        assert!(parse(wrong).is_err(), "{wrong:?}");
    }
    assert!(parse(&["--try", "--try-to", "2024-07-01"]).is_ok());
}

#[test]
fn the_language_becomes_part_of_the_prompt() {
    let plain = parse(&["--prompt", "Describe it."]).expect("parses");
    assert_eq!(plain.prompt, "Describe it.");
    let blank = parse(&["--prompt", "Describe it.", "--description-language", " "]);
    assert_eq!(blank.expect("parses").prompt, "Describe it.");
    let german = parse(&[
        "--prompt",
        "Describe it.",
        "--description-language",
        " German\r",
    ])
    .expect("parses");
    assert_eq!(
        german.prompt,
        "Describe it.\n\nWrite the whole answer in German."
    );
    // Another language starts a new overwrite-all pass.
    assert_ne!(pass_fingerprint(&plain), pass_fingerprint(&german));
}
