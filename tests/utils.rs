use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use clap::Parser as _;
use immich_analyze::{
    args::{Args, Interface, OverwritePolicy},
    error::AnalysisError,
    host_manager::ImageAnalysisResult,
    immich_api::ApiProvider,
    utils::{
        BLOCKED_MARKER_PREFIX, OverwriteDecision, ProviderMessageClass, blocked_marker_text,
        build_final_description, check_overwrite_policy, classify_provider_message, closest_name,
        default_headers, excerpt, extract_blocked_reason, format_error_chain, get_ai_block_pattern,
        human_text, image_bytes_to_png_base64, is_model_served, log_text, merge_ai_block,
        redact_url_credentials, validate_args,
    },
};
use reqwest::{StatusCode, header::USER_AGENT};
use std::{error::Error, fmt, io::Cursor};
use uuid::Uuid;

/// Nothing listens on port 1, so any request aimed here fails instantly with a connection error.
const UNREACHABLE_IMMICH_URL: &str = "http://127.0.0.1:1";

fn unreachable_provider() -> ApiProvider {
    ApiProvider::new(UNREACHABLE_IMMICH_URL, &["test-key".to_owned()]).expect("valid configuration")
}

fn analysis(description: &str) -> ImageAnalysisResult {
    ImageAnalysisResult {
        description: description.to_owned(),
        asset_id: Uuid::from_u128(1),
    }
}

fn png_bytes(width: u32, height: u32) -> Bytes {
    let picture = image::RgbImage::from_pixel(width, height, image::Rgb([12, 34, 56]));
    let mut encoded = Vec::new();
    picture
        .write_to(&mut Cursor::new(&mut encoded), image::ImageFormat::Png)
        .expect("in-memory PNG encoding works");
    Bytes::from(encoded)
}

fn decoded_dimensions(base64_png: &str) -> (u32, u32) {
    let raw = STANDARD.decode(base64_png).expect("result is valid base64");
    let picture = image::load_from_memory(&raw).expect("result decodes as an image");
    (picture.width(), picture.height())
}

#[test]
fn an_avif_original_says_what_to_change() {
    let avif = Bytes::from_static(b"\0\0\0\x20ftypavif\0\0\0\0");
    let err = image_bytes_to_png_base64(avif, Uuid::from_u128(1), 0).expect_err("not decodable");
    assert!(err.to_string().contains("AVIF"), "{err}");
}

/// Real files, written by libjxl: 8 bits per sample, as Immich's thumbnails have, 16 bits, and
/// floating point. The colors are what ffmpeg reads at three places in each.
#[test]
fn jpeg_xl_can_be_read() {
    const PLACES: [(u32, u32); 3] = [(4, 4), (32, 10), (60, 4)];
    const INTEGER: [[u8; 3]; 3] = [[0, 2, 2], [250, 255, 69], [253, 255, 255]];
    const FLOAT: [[u8; 3]; 3] = [[0, 0, 0], [255, 255, 0], [250, 255, 255]];
    let asset = Uuid::from_u128(1);
    for (jxl, colors) in [
        (&include_bytes!("fixtures/thumbnail.jxl")[..], INTEGER),
        (include_bytes!("fixtures/16-bit.jxl"), INTEGER),
        (include_bytes!("fixtures/float.jxl"), FLOAT),
    ] {
        let result = image_bytes_to_png_base64(Bytes::from_static(jxl), asset, 0)
            .expect("JPEG XL is decodable");
        assert_eq!(decoded_dimensions(&result), (64, 48));
        let png = STANDARD.decode(&result).expect("result is valid base64");
        let picture = image::load_from_memory(&png).expect("a PNG").into_rgb8();
        for ((x_pos, y_pos), expected) in PLACES.into_iter().zip(colors) {
            let color = picture.get_pixel(x_pos, y_pos).0;
            let close = color
                .iter()
                .zip(expected)
                .all(|(found, wanted)| found.abs_diff(wanted) <= 6);
            assert!(close, "{color:?} at {x_pos},{y_pos}, not {expected:?}");
        }

        let smaller = image_bytes_to_png_base64(Bytes::from_static(jxl), asset, 32)
            .expect("JPEG XL can be scaled down");
        assert_eq!(decoded_dimensions(&smaller), (32, 24));

        let cut_off = Bytes::from_static(jxl.get(..40).expect("longer than that"));
        assert!(image_bytes_to_png_base64(cut_off, asset, 0).is_err());
    }
}

#[test]
fn every_format_immich_serves_can_be_read() {
    use image::ImageFormat::{Bmp, Gif, Jpeg, Png, WebP};
    let picture = image::RgbImage::from_pixel(8, 6, image::Rgb([12, 34, 56]));
    for format in [Bmp, Gif, Jpeg, Png, WebP] {
        let mut encoded = Vec::new();
        picture
            .write_to(&mut Cursor::new(&mut encoded), format)
            .expect("in-memory encoding works");
        let result = image_bytes_to_png_base64(Bytes::from(encoded), Uuid::from_u128(1), 0)
            .expect("decodable");
        assert_eq!(decoded_dimensions(&result), (8, 6), "{format:?}");
    }
}

#[test]
fn blocked_marker_text_records_status_for_failures() {
    let text = blocked_marker_text(StatusCode::BAD_REQUEST, "PROHIBITED_CONTENT");

    assert!(text.starts_with(BLOCKED_MARKER_PREFIX));
    assert_eq!(
        text,
        "IMMICH-ANALYZE:BLOCKED: PROHIBITED_CONTENT (HTTP 400 Bad Request)"
    );
}

#[test]
fn blocked_marker_text_omits_status_for_success() {
    assert_eq!(
        blocked_marker_text(StatusCode::OK, "odd but harmless"),
        "IMMICH-ANALYZE:BLOCKED: odd but harmless"
    );
}

#[test]
fn extract_blocked_reason_reads_back_what_was_written() {
    let text = blocked_marker_text(StatusCode::UNPROCESSABLE_ENTITY, "PROHIBITED_CONTENT");

    assert_eq!(
        extract_blocked_reason(&text).as_deref(),
        Some("PROHIBITED_CONTENT (HTTP 422 Unprocessable Entity)")
    );
}

#[test]
fn extract_blocked_reason_strips_the_ai_wrapper() {
    let wrapped = format!("[AI]{BLOCKED_MARKER_PREFIX}: NSFW[/AI]");

    assert_eq!(extract_blocked_reason(&wrapped).as_deref(), Some("NSFW"));
}

#[test]
fn extract_blocked_reason_ignores_regular_descriptions() {
    assert_eq!(extract_blocked_reason("A sunny beach"), None);
    assert_eq!(extract_blocked_reason("[AI]\nA sunny beach\n[/AI]"), None);
}

#[test]
fn extract_blocked_reason_rejects_markers_without_a_reason() {
    assert_eq!(extract_blocked_reason(BLOCKED_MARKER_PREFIX), None);
    assert_eq!(extract_blocked_reason("IMMICH-ANALYZE:BLOCKED:    "), None);
}

#[test]
fn extract_blocked_reason_finds_marker_inside_a_longer_description() {
    let description = "Human note\n[AI]IMMICH-ANALYZE:BLOCKED: blocked[/AI]\nmore text";

    assert_eq!(
        extract_blocked_reason(description).as_deref(),
        Some("blocked")
    );
}

#[test]
fn default_headers_identify_the_client() {
    let headers = default_headers();

    let expected = format!("immich-analyze/{}", immich_analyze::VERSION);
    assert_eq!(
        headers.get(USER_AGENT).map(|value| value.to_str().ok()),
        Some(Some(expected.as_str()))
    );
}

#[test]
fn ai_block_pattern_matches_a_block_spanning_several_lines() {
    assert!(get_ai_block_pattern().is_match("[AI]\nfirst line\nsecond line\n[/AI]"));
}

#[test]
fn ai_block_pattern_ignores_text_without_a_closing_marker() {
    let pattern = get_ai_block_pattern();

    assert!(!pattern.is_match("[AI]\nno closing marker"));
    assert!(!pattern.is_match("no markers at all"));
}

#[test]
fn ai_block_pattern_matches_two_blocks_separately() {
    let description = "[AI]\nfirst\n[/AI] between [AI]\nsecond\n[/AI]";

    assert_eq!(get_ai_block_pattern().find_iter(description).count(), 2);
}

#[test]
fn closest_name_suggests_near_misses_only() {
    let available = ["llava:latest".to_owned(), "qwen3-vl:8b".to_owned()];

    assert_eq!(
        closest_name("qwen3-vl:8b", &available).as_deref(),
        Some("qwen3-vl:8b")
    );
    assert_eq!(
        closest_name("qwen3-vl:8c", &available).as_deref(),
        Some("qwen3-vl:8b")
    );
    assert_eq!(closest_name("completely-different", &available), None);
    assert_eq!(closest_name("llava:latest", &[]), None);
}

#[test]
fn ollama_treats_bare_model_names_as_latest_aliases() {
    let available = ["llava:latest".to_owned()];

    assert!(is_model_served(Interface::Ollama, "llava", &available));
    assert!(is_model_served(
        Interface::Ollama,
        "llava:latest",
        &available
    ));
    assert!(!is_model_served(Interface::Ollama, "llava:7b", &available));
}

#[test]
fn openai_compatible_interfaces_compare_model_names_verbatim() {
    let available = ["llava:latest".to_owned()];

    assert!(is_model_served(
        Interface::Llamacpp,
        "llava:latest",
        &available
    ));
    assert!(!is_model_served(Interface::Llamacpp, "llava", &available));
    assert!(!is_model_served(Interface::OpenRouter, "llava", &available));
}

#[test]
fn provider_messages_are_classified_by_cause() {
    for message in [
        "PROHIBITED_CONTENT",
        "This violates our Content Policy",
        "blocked content detected",
        "input disallowed by provider",
    ] {
        assert_eq!(
            classify_provider_message(message),
            ProviderMessageClass::ContentPolicyBlock,
            "{message} should be a permanent block"
        );
    }

    for message in [
        "model is not loaded yet",
        "rate limit reached, try again",
        "server overloaded",
        "service temporarily unavailable",
    ] {
        assert_eq!(
            classify_provider_message(message),
            ProviderMessageClass::Transient,
            "{message} should be transient"
        );
    }

    for message in ["something went wrong", "", "GPU out of memory"] {
        assert_eq!(
            classify_provider_message(message),
            ProviderMessageClass::Unknown,
            "{message} should be unknown"
        );
    }
}

#[test]
fn content_policy_blocks_win_over_transient_wording() {
    assert_eq!(
        classify_provider_message("content policy violation, please retry later"),
        ProviderMessageClass::ContentPolicyBlock
    );
}

#[derive(Debug)]
struct ErrorLayer {
    message: &'static str,
    source: Option<Box<Self>>,
}

impl fmt::Display for ErrorLayer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message)
    }
}

impl Error for ErrorLayer {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source
            .as_ref()
            .map(|inner| &**inner as &(dyn Error + 'static))
    }
}

#[test]
fn format_error_chain_walks_the_whole_source_chain() {
    let leaf = ErrorLayer {
        message: "leaf",
        source: None,
    };
    let middle = ErrorLayer {
        message: "middle",
        source: Some(Box::new(leaf)),
    };
    let top = ErrorLayer {
        message: "top",
        source: Some(Box::new(middle)),
    };

    assert_eq!(
        format_error_chain(&top),
        "top. Caused by: middle. Caused by: leaf"
    );
}

#[test]
fn format_error_chain_handles_errors_without_a_source() {
    let lone = ErrorLayer {
        message: "only layer",
        source: None,
    };

    assert_eq!(format_error_chain(&lone), "only layer");
    assert_eq!(format_error_chain(&std::io::Error::other("plain")), "plain");
}

#[test]
fn image_bytes_to_png_base64_rejects_empty_input() {
    let asset = Uuid::from_u128(1);

    let result = image_bytes_to_png_base64(Bytes::new(), asset, 1024);

    assert_eq!(result, Err(AnalysisError::EmptyFile { asset_id: asset }));
}

#[test]
fn image_bytes_to_png_base64_rejects_input_that_is_not_an_image() {
    let asset = Uuid::from_u128(1);

    let result =
        image_bytes_to_png_base64(Bytes::from_static(b"this is not an image"), asset, 1024);

    assert!(
        matches!(
            &result,
            Err(AnalysisError::ProcessingError { asset_id, error })
                if *asset_id == asset && !error.is_empty()
        ),
        "a non-image must fail as a processing error naming the asset and a reason, got {result:?}"
    );
}

#[test]
fn image_bytes_to_png_base64_encodes_a_png() {
    let encoded = image_bytes_to_png_base64(png_bytes(40, 20), Uuid::from_u128(1), 0)
        .expect("valid image is re-encoded");

    assert_eq!(decoded_dimensions(&encoded), (40, 20));
}

#[test]
fn a_small_file_that_claims_to_be_huge_is_refused() {
    // Only the headers of a 24-bit BMP, 40000 pixels wide and high.
    let mut data = b"BM\0\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0".to_vec();
    data.extend(40_000_u32.to_le_bytes());
    data.extend(40_000_u32.to_le_bytes());
    data.extend(b"\x01\0\x18\0");
    data.extend([0; 24]);

    let err = image_bytes_to_png_base64(Bytes::from(data), Uuid::from_u128(1), 0)
        .expect_err("needs 4.5 GB");
    assert!(err.to_string().contains("limit"), "{err}");
}

#[test]
fn image_bytes_to_png_base64_downscales_the_longest_edge() {
    let encoded =
        image_bytes_to_png_base64(png_bytes(64, 32), Uuid::from_u128(1), 16).expect("valid image");

    assert_eq!(decoded_dimensions(&encoded), (16, 8));
}

#[test]
fn image_bytes_to_png_base64_keeps_images_that_fit_the_limit() {
    let encoded =
        image_bytes_to_png_base64(png_bytes(64, 32), Uuid::from_u128(1), 128).expect("valid image");

    assert_eq!(decoded_dimensions(&encoded), (64, 32));
}

#[tokio::test]
async fn build_final_description_wraps_ai_text_in_markers() {
    let description = build_final_description(
        &analysis("  A cat on a keyboard  "),
        &unreachable_provider(),
        false,
        None,
        false,
    )
    .await
    .expect("no lookup needed");

    assert_eq!(description, "[AI]\nA cat on a keyboard\n[/AI]");
}

#[tokio::test]
async fn build_final_description_can_skip_the_wrapper() {
    let description = build_final_description(
        &analysis("  A cat on a keyboard  "),
        &unreachable_provider(),
        true,
        None,
        true,
    )
    .await
    .expect("no lookup needed");

    assert_eq!(description, "A cat on a keyboard");
}

#[tokio::test]
async fn build_final_description_replaces_an_existing_ai_block() {
    let existing = "Human note\n[AI]\nold text\n[/AI]\nTrailing note".to_owned();

    let description = build_final_description(
        &analysis("new text"),
        &unreachable_provider(),
        true,
        Some(existing),
        false,
    )
    .await
    .expect("no lookup needed");

    assert_eq!(
        description,
        "Human note\n\n[AI]\nnew text\n[/AI]\n\nTrailing note"
    );
}

#[tokio::test]
async fn build_final_description_appends_when_there_is_no_ai_block() {
    let description = build_final_description(
        &analysis("new text"),
        &unreachable_provider(),
        true,
        Some("Human only".to_owned()),
        false,
    )
    .await
    .expect("no lookup needed");

    assert_eq!(description, "Human only\n\n[AI]\nnew text\n[/AI]");
}

#[tokio::test]
async fn build_final_description_looks_up_unknown_existing_text() {
    let result = build_final_description(
        &analysis("new text"),
        &unreachable_provider(),
        true,
        None,
        false,
    )
    .await;

    assert!(
        matches!(result, Err(AnalysisError::ImmichConnectionError { .. })),
        "a failed lookup must not silently drop the human text"
    );
}

#[tokio::test]
async fn overwrite_policy_all_analyzes_even_when_existence_cannot_be_checked() {
    let decision = check_overwrite_policy(
        &unreachable_provider(),
        &Uuid::from_u128(1),
        OverwritePolicy::All,
    )
    .await
    .expect("a failed existence check is treated as \"the asset is there\"");

    assert_eq!(decision, OverwriteDecision::AnalyzeFresh);
}

#[tokio::test]
async fn overwrite_policy_none_reports_lookup_failures() {
    let result = check_overwrite_policy(
        &unreachable_provider(),
        &Uuid::from_u128(1),
        OverwritePolicy::None,
    )
    .await;

    assert!(matches!(
        result,
        Err(AnalysisError::ImmichConnectionError { .. })
    ));
}

/// Dollar signs in the AI text are literal, not regex capture-group references.
#[tokio::test]
async fn build_final_description_keeps_dollar_signs_when_replacing_a_block() {
    let description = build_final_description(
        &analysis("Sign reads $20 off, cost $5, ${name}"),
        &unreachable_provider(),
        true,
        Some("My note\n\n[AI]\nold\n[/AI]".to_owned()),
        false,
    )
    .await
    .expect("no lookup needed");

    assert_eq!(
        description,
        "My note\n\n[AI]\nSign reads $20 off, cost $5, ${name}\n[/AI]"
    );
}

#[test]
fn merge_ai_block_handles_text_only_on_one_side() {
    assert_eq!(
        merge_ai_block("[AI]\nold\n[/AI]", "[AI]\nnew\n[/AI]"),
        "[AI]\nnew\n[/AI]"
    );
    assert_eq!(
        merge_ai_block("[AI]old[/AI]\n\n\nAfter", "[AI]\nnew\n[/AI]"),
        "[AI]\nnew\n[/AI]\n\nAfter"
    );
    assert_eq!(
        merge_ai_block("  Before  ", "[AI]\nnew\n[/AI]"),
        "Before\n\n[AI]\nnew\n[/AI]"
    );
}

#[test]
fn human_text_drops_ai_blocks_and_blocked_markers() {
    assert_eq!(
        human_text("Trip to Rome\n\n[AI]\nA fountain\n[/AI]\n\nWith Maria").as_deref(),
        Some("Trip to Rome\n\nWith Maria")
    );
    assert_eq!(human_text("[AI]\nonly AI\n[/AI]"), None);
    assert_eq!(
        human_text(&format!("{BLOCKED_MARKER_PREFIX}: nope (HTTP 400)")),
        None
    );
    assert_eq!(
        human_text("Just a person's note").as_deref(),
        Some("Just a person's note")
    );
}

#[test]
fn health_stale_limit_covers_one_ai_request() {
    use immich_analyze::health::stale_after;
    assert_eq!(stale_after(30), 120);
    assert_eq!(stale_after(300), 360);
}

#[test]
fn url_logins_are_masked_in_log_lines() {
    assert_eq!(
        redact_url_credentials(
            "request to: http://me:hu@nter2@ollama:11434/api/chat, https://k@b/"
        ),
        "request to: http://[redacted]@ollama:11434/api/chat, https://[redacted]@b/"
    );
    for harmless in [
        "http://ollama:11434/a@b",
        "mail me@example.com",
        "see a://b c@d",
    ] {
        assert_eq!(redact_url_credentials(harmless), harmless);
    }
}

#[test]
fn a_mistyped_address_is_reported_without_its_login() {
    let mut args = Args::parse_from(["immich-analyze"]);
    args.hosts = vec!["me:hunter2@ollama:11434".to_owned()];
    let error = validate_args(&args).expect_err("not a URL").to_string();
    assert!(
        error.contains("ollama:11434") && !error.contains("hunter2"),
        "{error}"
    );

    let error = ApiProvider::new("ftp://me:hunter2@immich", &["key".to_owned()])
        .expect_err("not http")
        .user_message();
    assert!(
        error.contains("immich") && !error.contains("hunter2"),
        "{error}"
    );
}

#[test]
fn text_from_outside_stays_inside_its_log_line() {
    let forged =
        "Eve\n2026-12-28 09:00:00.000 -05:00 ERROR fake\r\n\u{1b}[2J\u{202e}x\u{2028}y\u{0}";
    let line = log_text(&format!("Immich key #1 belongs to {forged}"), &[]);
    assert_eq!(
        line,
        "Immich key #1 belongs to Eve\n    2026-12-28 09:00:00.000 -05:00 ERROR fake\n    [2Jx y"
    );
    for harmless in [
        "INFO      Finished processing: [Zoë 家族] 82e3… (took 40s)",
        "👨\u{200d}👩\u{200d}👧 می\u{200c}خواهم",
        "",
    ] {
        assert_eq!(log_text(harmless, &[]), harmless);
    }
}

#[test]
fn keys_quoted_by_a_server_are_masked_in_the_log() {
    let keys = ["sk-long-key-1234567".to_owned(), "sk-long-key".to_owned()];
    assert_eq!(
        log_text(
            "Received API Key = sk-long-key-1234567 from http://a:b@h/",
            &keys
        ),
        "Received API Key = [redacted] from http://[redacted]@h/"
    );
}

#[test]
fn long_error_pages_are_shortened() {
    assert_eq!(excerpt("  \n"), "empty answer");
    assert_eq!(excerpt(" short "), "short");
    let page = "é".repeat(5000);
    assert_eq!(excerpt(&page).chars().count(), 501);
}

/// A 32x16 JPEG, red on the left and blue on the right, with an EXIF orientation.
fn jpeg_with_orientation(orientation: u8) -> Bytes {
    let picture = image::RgbImage::from_fn(32, 16, |x, _| {
        image::Rgb(if x < 16 { [250, 0, 0] } else { [0, 0, 250] })
    });
    let mut encoded = Vec::new();
    picture
        .write_to(&mut Cursor::new(&mut encoded), image::ImageFormat::Jpeg)
        .expect("in-memory JPEG encoding works");
    // SOI, then an APP1 segment holding a TIFF header with one tag: 0x0112, SHORT, 1 value.
    let mut data = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x22];
    data.extend_from_slice(b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0");
    data.extend_from_slice(&[orientation, 0, 0, 0, 0, 0, 0]);
    data.extend(encoded.into_iter().skip(2));
    Bytes::from(data)
}

#[test]
fn a_photo_stored_sideways_is_sent_upright() {
    let sent = |orientation| {
        let encoded =
            image_bytes_to_png_base64(jpeg_with_orientation(orientation), Uuid::from_u128(1), 0)
                .expect("valid image");
        let raw = STANDARD.decode(encoded).expect("valid base64");
        image::load_from_memory(&raw).expect("a PNG").into_rgb8()
    };
    let is_red = |pixel: &image::Rgb<u8>| pixel.0[0] > 200 && pixel.0[2] < 50;

    let plain = sent(1);
    assert_eq!(plain.dimensions(), (32, 16));
    assert!(is_red(plain.get_pixel(2, 8)));

    // 6: turn it 90 degrees clockwise, so the left side ends up at the top.
    let turned = sent(6);
    assert_eq!(turned.dimensions(), (16, 32));
    assert!(is_red(turned.get_pixel(8, 2)) && !is_red(turned.get_pixel(8, 29)));
}
