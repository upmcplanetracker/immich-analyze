//! The state directory: the monitor's resume point and the overwrite-all checkpoint, which
//! must survive restarts and crashes mid-write.

use chrono::{TimeZone as _, Utc};
use clap::Parser as _;
use immich_analyze::{
    args::Args,
    state::{StateDir, pass_fingerprint},
};
use std::{fs, path::PathBuf};
use uuid::Uuid;

/// A fresh, empty directory for one test.
fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "immich-analyze-state-{}-{name}",
        std::process::id()
    ));
    let _: std::io::Result<()> = fs::remove_dir_all(&dir);
    dir
}

#[test]
fn the_directory_is_created_and_must_be_writable() {
    let dir = fresh_dir("create").join("nested");
    let state = StateDir::open(&dir).expect("directory is created");
    assert!(dir.is_dir());
    assert!(
        fs::read_dir(&dir).expect("readable").next().is_none(),
        "the write probe is cleaned up"
    );
    drop(state);

    // A path below a regular file can never be a directory: fail at startup, not later.
    let file = fresh_dir("not-a-dir");
    fs::write(&file, "x").expect("file is created");
    assert!(StateDir::open(&file.join("state")).is_err());
}

#[test]
fn the_watermark_round_trips_and_bad_contents_are_ignored() {
    let dir = fresh_dir("watermark");
    let state = StateDir::open(&dir).expect("usable");
    let load = || state.load_watermark().expect("readable");
    assert_eq!(load(), None);

    let at = Utc
        .with_ymd_and_hms(2026, 12, 10, 23, 38, 5)
        .single()
        .expect("valid time");
    state.save_watermark(at).expect("saved");
    assert_eq!(load(), Some(at));
    assert!(
        !dir.join("monitor-watermark.tmp").exists(),
        "the temporary file is renamed away"
    );

    fs::write(dir.join("monitor-watermark"), "not a time").expect("overwritten");
    assert_eq!(load(), None);
}

#[test]
fn the_checkpoint_resumes_only_with_the_same_settings() {
    let state = StateDir::open(&fresh_dir("fingerprint")).expect("usable");
    let asset = Uuid::from_u128(1);

    let checkpoint = state.open_checkpoint("aaaa").expect("opens");
    assert!(checkpoint.is_empty());
    checkpoint.record(asset).expect("recorded");
    checkpoint.record(asset).expect("a repeat is a no-op");
    drop(checkpoint);

    let resumed = state.open_checkpoint("aaaa").expect("reopens");
    assert!(resumed.contains(&asset));
    assert_eq!(resumed.len(), 1);
    drop(resumed);

    let new_pass = state.open_checkpoint("bbbb").expect("opens");
    assert!(new_pass.is_empty(), "other settings start a new pass");
}

/// A crash mid-append leaves a partial line: it is ignored, and the next record does not get
/// glued onto it.
#[test]
fn a_torn_last_line_is_ignored_and_not_glued_onto() {
    let dir = fresh_dir("torn");
    let state = StateDir::open(&dir).expect("usable");
    let first = Uuid::from_u128(1);
    let second = Uuid::from_u128(2);
    state
        .open_checkpoint("cccc")
        .expect("opens")
        .record(first)
        .expect("recorded");
    let path = dir.join("overwrite-all-checkpoint");
    let mut text = fs::read_to_string(&path).expect("readable");
    text.push_str("00000000-0000-0000");
    fs::write(&path, text).expect("torn line written");

    let resumed = state.open_checkpoint("cccc").expect("reopens");
    assert!(resumed.contains(&first));
    assert_eq!(resumed.len(), 1);
    resumed.record(second).expect("recorded");
    drop(resumed);

    let again = state.open_checkpoint("cccc").expect("reopens");
    assert!(again.contains(&first) && again.contains(&second));
}

/// A block damaged by a power cut must not keep the app from starting.
#[test]
fn damaged_bytes_in_the_checkpoint_only_cost_their_line() {
    let dir = fresh_dir("damaged");
    let state = StateDir::open(&dir).expect("usable");
    let asset = Uuid::from_u128(1);
    state
        .open_checkpoint("dddd")
        .expect("opens")
        .record(asset)
        .expect("recorded");
    let path = dir.join("overwrite-all-checkpoint");
    let mut bytes = fs::read(&path).expect("readable");
    bytes.extend_from_slice(b"\xff\xfe\x00\n");
    fs::write(&path, bytes).expect("damaged");

    let resumed = state.open_checkpoint("dddd").expect("still opens");
    assert!(resumed.contains(&asset));
    assert_eq!(resumed.len(), 1);
}

#[test]
fn an_unreadable_watermark_is_an_error_not_a_fresh_start() {
    let dir = fresh_dir("unreadable");
    let state = StateDir::open(&dir).expect("usable");
    // Reading a directory fails for every user, root included (unlike missing permissions).
    fs::create_dir_all(dir.join("monitor-watermark")).expect("created");
    assert!(state.load_watermark().is_err());
}

#[test]
fn a_second_instance_cannot_use_the_same_directory() {
    let dir = fresh_dir("lock");
    let state = StateDir::open(&dir).expect("usable");
    let held = state.lock().expect("free").expect("locks are supported");
    let other = StateDir::open(&dir).expect("usable");
    assert!(other.lock().is_err(), "already in use");
    drop(held);
    assert!(other.lock().is_ok(), "free again");
}

#[test]
fn the_fingerprint_changes_with_what_the_pass_writes() {
    let parse = |extra: &[&str]| {
        Args::try_parse_from(std::iter::once(&"immich-analyze").chain(extra))
            .expect("arguments parse")
    };
    let base = pass_fingerprint(&parse(&["-O", "all"]));

    assert_eq!(base, pass_fingerprint(&parse(&["-O", "all"])), "stable");
    assert_eq!(base.len(), 16);
    assert_ne!(
        base,
        pass_fingerprint(&parse(&["-O", "all", "--model-name", "other"]))
    );
    assert_ne!(
        base,
        pass_fingerprint(&parse(&["-O", "all", "--prompt", "other"]))
    );
    // How many run at once does not change what is written.
    assert_eq!(
        base,
        pass_fingerprint(&parse(&["-O", "all", "--max-concurrent", "1"]))
    );
}
