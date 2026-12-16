use clap::Parser as _;
use immich_analyze::{
    args::{Args, Interface, OverwritePolicy, ThumbnailSize},
    config::MonitorConfig,
    utils::validate_args,
};

fn parse(extra: &[&str]) -> Args {
    try_parse(extra).expect("arguments parse successfully")
}

fn try_parse(extra: &[&str]) -> Result<Args, clap::Error> {
    let mut argv = vec!["immich-analyze"];
    argv.extend_from_slice(extra);
    Args::try_parse_from(argv)
}

#[test]
fn explicit_values_override_defaults() {
    let args = parse(&[
        "--monitor",
        "--overwrite-existing",
        "--preserve-human",
        "--enrich-prompt",
        "--interface",
        "llamacpp",
        "--thumbnail-size",
        "thumbnail",
        "--api-poll-interval",
        "42",
        "--max-concurrent",
        "8",
        "--max-image-size",
        "1024",
        "--max-retries",
        "3",
        "--model-name",
        "custom-model",
    ]);

    assert!(args.monitor);
    assert!(args.overwrite_existing);
    assert!(args.preserve_human);
    assert!(args.enrich_prompt);
    assert_eq!(args.interface, Interface::Llamacpp);
    assert_eq!(args.thumbnail_size, ThumbnailSize::Thumbnail);
    assert_eq!(args.api_poll_interval, 42);
    assert_eq!(args.max_concurrent, 8);
    assert_eq!(args.max_image_size, 1024);
    assert_eq!(args.max_retries, 3);
    assert_eq!(args.model_name, "custom-model");
}

#[test]
fn overwrite_policy_takes_precedence_over_the_legacy_flag() {
    assert_eq!(
        parse(&["--overwrite-existing"]).effective_overwrite_policy(),
        OverwritePolicy::All
    );
    assert_eq!(
        parse(&["-O", "missing-ai"]).effective_overwrite_policy(),
        OverwritePolicy::MissingAi
    );
    assert_eq!(
        parse(&["-O", "none", "--overwrite-existing"]).effective_overwrite_policy(),
        OverwritePolicy::None
    );
}

#[test]
fn comma_separated_values_are_split() {
    let args = parse(&["--hosts", "http://a.example.com,http://b.example.com"]);

    assert_eq!(args.hosts, ["http://a.example.com", "http://b.example.com"]);

    let keys = parse(&["--immich-api-keys", "key-one,key-two"]).immich_api_keys;
    assert!(keys.contains(&"key-one".to_owned()));
    assert!(keys.contains(&"key-two".to_owned()));
}

#[test]
fn openrouter_defaults_to_their_own_host() {
    let args = parse(&["--interface", "openrouter"]);

    assert_eq!(args.interface, Interface::OpenRouter);
    assert_eq!(args.hosts, ["https://openrouter.ai/api"]);
}

#[test]
fn mutually_exclusive_flags_are_rejected() {
    assert!(try_parse(&["--preserve-human", "--disable-ai-wrapper"]).is_err());
}

#[test]
fn unknown_enum_values_are_rejected() {
    assert!(try_parse(&["--interface", "not-an-interface"]).is_err());
    assert!(try_parse(&["--overwrite-policy", "sometimes"]).is_err());
}

#[test]
fn validation_rejects_combined_with_monitor() {
    let args = parse(&["--combined", "--monitor"]);

    let error = validate_args(&args).expect_err("combined and monitor cannot be combined");

    assert_eq!(error.to_string(), "incompatible flags");
}

#[test]
fn monitor_config_is_derived_from_args() {
    let args = parse(&[
        "--monitor",
        "--enrich-prompt",
        "--preserve-human",
        "--thumbnail-size",
        "fullsize",
        "--api-poll-interval",
        "7",
        "-O",
        "all",
    ]);

    let config = MonitorConfig::from_args(&args);

    assert_eq!(config.overwrite_policy, OverwritePolicy::All);
    assert_eq!(config.api_poll_interval, 7);
    assert!(config.enrich_prompt);
    assert!(config.preserve_human);
    assert!(!config.disable_ai_wrapper);
    assert_eq!(config.thumbnail_size, ThumbnailSize::Fullsize);
}

#[test]
fn monitor_config_keeps_the_disabled_ai_wrapper_flag() {
    let args = parse(&["--monitor", "--disable-ai-wrapper"]);

    let config = MonitorConfig::from_args(&args);

    assert!(config.disable_ai_wrapper);
    assert!(!config.preserve_human);
}

/// With no `--thumbnail-size`, the small `thumbnail` rendition is used, keeping AI payloads small.
#[test]
fn thumbnail_size_defaults_to_thumbnail() {
    let args = parse(&[]);
    assert_eq!(args.thumbnail_size, ThumbnailSize::Thumbnail);
    assert_eq!(ThumbnailSize::default(), ThumbnailSize::Thumbnail);
}

#[test]
fn tag_limit_defaults_to_300_and_reaches_the_monitor_config() {
    assert_eq!(MonitorConfig::from_args(&parse(&[])).tag_limit, 300);
    for value in [0, 42] {
        let args = parse(&["--limit-tags", &value.to_string()]);

        assert_eq!(args.limit_tags, value);
        assert_eq!(MonitorConfig::from_args(&args).tag_limit, value);
    }
    assert!(try_parse(&["--limit-tags", "-1"]).is_err());
}

/// Zero would crash (`tokio::time::interval(0)` panics), hang (`buffer_unordered(0)` never
/// polls) or busy-loop, so these settings must be at least 1.
#[test]
fn zero_is_rejected_where_it_would_crash_hang_or_spin() {
    for flag in [
        "--api-poll-interval",
        "--max-concurrent",
        "--timeout",
        "--immich-timeout",
        "--wait-retry-interval",
    ] {
        assert!(
            try_parse(&[flag, "0"]).is_err(),
            "{flag} 0 must be rejected"
        );
        assert!(try_parse(&[flag, "1"]).is_ok(), "{flag} 1 must be accepted");
    }
}

#[test]
fn list_entries_are_trimmed_and_empty_or_repeated_ones_dropped() {
    let mut args = parse(&[
        "--immich-api-keys",
        "key-one, key-two,,key-one,",
        "--hosts",
        " http://a:11434 ,http://b:11434,",
    ]);

    args.normalize();

    assert_eq!(args.immich_api_keys, ["key-one", "key-two"]);
    assert_eq!(args.hosts, ["http://a:11434", "http://b:11434"]);
}

/// Without `[AI]` markers every asset looks undescribed to `missing-ai`, so each run would
/// replace every description, human captions included.
#[test]
fn validation_rejects_disabled_ai_wrapper_with_missing_ai() {
    let args = parse(&["--disable-ai-wrapper", "-O", "missing-ai"]);

    assert!(validate_args(&args).is_err());
    assert!(validate_args(&parse(&["--disable-ai-wrapper", "-O", "all"])).is_ok());
}

#[test]
fn state_dir_is_optional() {
    assert!(parse(&[]).state_dir.is_none());
    assert_eq!(
        parse(&["--state-dir", "/state"]).state_dir.as_deref(),
        Some(std::path::Path::new("/state"))
    );
}
/// `--log-heartbeat-minutes`: default 60, a custom value, and 0 for off.
#[test]
fn log_heartbeat_minutes_defaults_to_an_hour_and_zero_turns_it_off() {
    let heartbeat = |extra: &[&str]| {
        let args = parse(extra);
        MonitorConfig::from_args(&args).log_heartbeat
    };
    assert_eq!(heartbeat(&[]), Some(std::time::Duration::from_hours(1)));
    assert_eq!(
        heartbeat(&["--log-heartbeat-minutes", "15"]),
        Some(std::time::Duration::from_mins(15))
    );
    assert_eq!(heartbeat(&["--log-heartbeat-minutes", "0"]), None);
}
