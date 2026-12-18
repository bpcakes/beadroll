use std::time::Duration;

use beadroll_test_support::os_args;

use super::*;

#[test]
fn dates_are_civil_utc() {
    assert_eq!(utc(UNIX_EPOCH), "1970-01-01T00:00:00Z");
    assert_eq!(
        utc(UNIX_EPOCH + Duration::from_secs(951_782_400)),
        "2000-02-29T00:00:00Z"
    );
    assert_eq!(
        utc(UNIX_EPOCH + Duration::from_secs(1_791_558_245)),
        "2026-10-09T15:04:05Z"
    );
    assert_eq!(
        utc(UNIX_EPOCH + Duration::from_secs(4_102_444_799)),
        "2099-12-31T23:59:59Z"
    );
}

#[test]
fn a_record_is_one_json_object() {
    let record = Record {
        label: Some("replay \"10k\""),
        command: &[OsString::from("cargo"), OsString::from("bench")],
        status: ExitStatus::from_raw(0),
        seconds: 1.5,
        context: Context {
            started: UNIX_EPOCH,
            commit: None,
            dirty: Some(false),
        },
    };
    let json = record.to_json();
    assert!(json.starts_with(
        "{\"label\": \"replay \\\"10k\\\"\", \"command\": [\"cargo\", \"bench\"], \"status\": 0, \
         \"seconds\": 1.500, \"started\": \"1970-01-01T00:00:00Z\", \"commit\": null, \"dirty\": false"
    ), "{json}");
    assert!(!json.contains('\n'));
    let parsed = beadroll_core::json::parse(json.as_bytes()).unwrap().value;
    for key in ["started", "commit", "dirty", "os", "arch", "cpus"] {
        assert!(parsed.get(key).is_some(), "{key}");
    }
}

#[track_caller]
fn parsed(words: &[&str]) -> Options {
    parse(os_args(words)).unwrap()
}

#[track_caller]
fn expect_usage(words: &[&str]) -> String {
    match parse(os_args(words)) {
        Err(Failure::Usage(text)) => text,
        other => panic!("{words:?}: {:?}", other.map(|options| options.mode)),
    }
}

#[test]
fn the_command_follows_two_dashes() {
    let options = parsed(&["--label", "x", "--", "sleep", "--label"]);
    assert_eq!(options.label.as_deref(), Some("x"));
    assert_eq!(options.command, os_args(["sleep", "--label"]));
    expect_usage(&["--label", "x"]);
    expect_usage(&["sleep"]);
}

#[test]
fn sync_takes_a_count_a_shape_and_a_rotation() {
    let options = parsed(&["--sync", "200", "--ownership", "--rotate", "4096"]);
    assert_eq!(options.mode, Some(Mode::Sync(200)));
    assert_eq!(options.rotate, Some(4096));
    assert_eq!(options.shape, history::Shape::Ownership);
    assert_eq!(parsed(&["--sync", "10"]).rotate, None);
    for wrong in [
        &["--sync", "ten"][..],
        &["--sync", "10", "--replay", "10"],
        &["--sync", "10", "--rotate", "0"],
        &["--replay", "10", "--rotate", "4096"],
        &["--rotate", "4096", "--", "true"],
    ] {
        expect_usage(wrong);
    }
}

#[test]
fn concurrent_goes_with_merge() {
    let options = parsed(&["--merge", "500", "--concurrent", "--text"]);
    assert!(options.concurrent);
    assert!(parse(os_args(["--read", "500", "--concurrent"])).is_err());
}

#[test]
fn contend_takes_machines_writes_and_a_latency() {
    let options = parsed(&["--contend", "4", "--writes", "50", "--latency", "0"]);
    assert_eq!(options.mode, Some(Mode::Contend(4)));
    assert_eq!(options.writes, Some(50));
    assert_eq!(options.latency, Some(0));
    for alone in [
        &["--writes", "5"][..],
        &["--latency", "100"],
        &["--contend", "0"],
    ] {
        assert!(parse(os_args(alone)).is_err(), "{alone:?}");
    }
    assert!(parse(os_args(["--contend", "2", "--read", "10"])).is_err());
}

fn single_measurement(words: &[&str], expected: Mode) -> Options {
    let options = parsed(words);
    assert_eq!(options.mode, Some(expected));
    let flag = words[0];
    expect_usage(&[flag]);
    expect_usage(&[flag, "many"]);
    expect_usage(&[flag, "10", "--rotate", "4096"]);
    for other in MODES {
        if other.flag != flag {
            expect_usage(&[flag, "10", other.flag, "10"]);
        }
    }
    options
}

#[test]
fn extend_takes_a_count_of_issues_and_is_a_measurement_of_its_own() {
    single_measurement(&["--extend", "8000"], Mode::Extend(8000));
}

#[test]
fn dangling_takes_a_count_of_issues_and_is_a_measurement_of_its_own() {
    single_measurement(&["--dangling", "16000"], Mode::Dangling(16000));
}

#[test]
fn ready_takes_a_count_of_issues_and_is_a_measurement_of_its_own() {
    single_measurement(&["--ready", "4000"], Mode::Ready(4000));
}

#[test]
fn details_takes_a_count_of_issues_and_is_a_measurement_of_its_own() {
    single_measurement(&["--details", "8000"], Mode::Details(8000));
}

#[test]
fn renames_takes_a_count_of_copies_and_is_a_measurement_of_its_own() {
    single_measurement(&["--renames", "8000"], Mode::Renames(8000));
}

#[test]
fn decode_takes_a_count_of_events_a_shape_and_is_a_measurement_of_its_own() {
    let options = single_measurement(
        &["--decode", "200000", "--ownership"],
        Mode::Decode(200_000),
    );
    assert_eq!(options.shape, history::Shape::Ownership);
}

#[test]
fn parse_takes_a_count_of_files_a_shape_and_is_a_measurement_of_its_own() {
    let options = single_measurement(&["--parse", "92000", "--ownership"], Mode::Parse(92_000));
    assert_eq!(options.shape, history::Shape::Ownership);
}

#[test]
fn board_takes_a_count_of_events_and_load_board_selects_its_mode() {
    single_measurement(&["--board", "4000"], Mode::Board(4_000));
    let cold = parsed(&["--load-board", "dir"]);
    assert_eq!(cold.load_board, Some(PathBuf::from("dir")));
    assert!(!cold.no_replay && !cold.snapshot);
    let journal = parsed(&["--load-board", "dir", "--no-replay"]);
    assert!(journal.no_replay && !journal.snapshot);
    let snap = parsed(&["--load-board", "dir", "--snapshot"]);
    assert!(snap.snapshot && !snap.no_replay);
    for wrong in [
        &["--load-board"][..],
        &["--snapshot"],
        &["--load", "dir", "--snapshot"],
        &["--load-board", "dir", "--snapshot", "--no-replay"],
        &["--load", "a", "--load-board", "b"],
        &["--board", "40", "--load-board", "dir"],
        &["--load-board", "dir", "--", "true"],
    ] {
        expect_usage(wrong);
    }
}

#[test]
fn ownership_shapes_a_replay_and_load_names_a_directory() {
    let options = parsed(&["--replay", "10", "--ownership"]);
    assert_eq!(options.mode, Some(Mode::Replay(10)));
    assert_eq!(options.shape, history::Shape::Ownership);
    assert_eq!(parsed(&["--replay", "10"]).shape, history::Shape::Plain);
    let options = parsed(&["--load", "dir", "--no-replay"]);
    assert_eq!(options.load, Some(PathBuf::from("dir")));
    assert!(options.no_replay);
    for wrong in [
        &["--ownership", "--", "true"][..],
        &["--replay", "10", "--no-replay"],
        &["--load"],
    ] {
        expect_usage(wrong);
    }
}

#[test]
fn measurements_are_named_once_and_one_at_a_time() {
    assert_eq!(
        expect_usage(&["--label", "x"]),
        "timing needs --replay N, --sync N, --read N, --merge N, --contend M, --import N, \
         --plan N, --extend N, --dangling N, --ready N, --details N, --renames N, --decode N, \
         --parse N, --board N, or a command after --"
    );
    assert_eq!(
        expect_usage(&["--plan", "1", "--parse", "1"]),
        "one of --replay N, --sync N, --read N, --merge N, --contend M, --import N, \
         --plan N, --extend N, --dangling N, --ready N, --details N, --renames N, \
         --decode N, --parse N and --board N"
    );
    let options = parsed(&["--plan", "1", "--plan", "5"]);
    assert_eq!(options.mode, Some(Mode::Plan(5)));
    assert!(expect_usage(&["--import", "many"]).contains("--import"));
}
