mod attempts;
mod rotation;

use beadroll_core::code::Code;
use beadroll_store::{Configuration, Error, Workspace};
use std::path::Path;

#[track_caller]
fn io_failure<T: std::fmt::Debug>(result: Result<T, Error>) -> String {
    let error = result.expect_err("the operation must fail");
    assert_eq!(error.code(), Code::Io, "{error}");
    error.to_string()
}

#[track_caller]
fn refuses_symlink(result: Result<(), Error>) {
    let message = io_failure(result);
    assert!(message.contains("not symbolic links"), "{message}");
}

fn workspace(home: &Path, name: &str, vars: &[(&str, &str)]) -> Workspace {
    Workspace::new(
        crate::settings(home, vars),
        name,
        None,
        None,
        Configuration::default(),
    )
    .expect("a test workspace")
}

mod metadata {
    use super::workspace;
    use beadroll_core::json::{self, Format, Int, Value};
    use beadroll_store::SyncMeta;
    use beadroll_test_support::json;

    #[test]
    fn metadata_writes_keep_empty_publications_and_honor_explicit_removals() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path(), "writes", &[]);
        std::fs::create_dir_all(&ws.dir).unwrap();
        let path = ws.dir.join("meta.json");
        let read = || beadroll_store::json_text(&std::fs::read(&path).unwrap()).unwrap();
        let initial = br#"{"name":"kept","published_to":"old","other":1,"published":{"a":2}}"#;
        let updates = [
            ("name", Value::from("")),
            ("published", json!({})),
            ("published_to", Value::Null),
            ("other", json!({})),
            ("new", Value::from("added")),
        ];
        let expected = json!({"name":"kept","other":1,"published":{},"new":"added"});

        std::fs::write(&path, initial).unwrap();
        ws.save_meta(&updates).unwrap();
        let saved = read();
        assert!(json::identical(&saved, &expected), "{saved:?}");

        std::fs::write(&path, initial).unwrap();
        ws.record_sync_meta(&SyncMeta::empty(), &updates);
        let Value::Object(mut synced) = read() else {
            unreachable!()
        };
        assert!(matches!(
            synced.shift_remove("last_sync"),
            Some(Value::Str(_))
        ));
        let synced = Value::Object(synced);
        assert!(json::identical(&synced, &expected), "{synced:?}");
    }

    #[test]
    fn typed_metadata_preserves_rewrites_and_refreshes_after_replacement() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path(), "typed", &[]);
        std::fs::create_dir_all(&ws.dir).unwrap();
        let path = ws.dir.join("meta.json");
        let original = br#"{"unknown":{"keep":[1]},"published":{"a":2,"legacy":"3","bad":[1]},"name":"before"}"#;
        std::fs::write(&path, original).unwrap();
        let before = ws.metadata(beadroll_store::MetadataRead::Strict).unwrap();
        assert_eq!(
            before.published().unwrap().count("legacy"),
            Some(Int::from(3))
        );
        assert_eq!(before.published().unwrap().count("bad"), None);
        assert!(std::sync::Arc::ptr_eq(
            &before,
            &ws.metadata(beadroll_store::MetadataRead::Strict).unwrap()
        ));

        ws.save_meta(&[("name", Value::from("after"))]).unwrap();
        let Value::Object(mut expected) = json::parse(original).unwrap().value else {
            unreachable!()
        };
        expected.insert("name".into(), Value::from("after"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            json::write(&Value::Object(expected), Format::INDENTED).unwrap()
        );
        assert_eq!(
            ws.metadata(beadroll_store::MetadataRead::Strict)
                .unwrap()
                .value("name"),
            Some(&Value::from("after"))
        );
        let replacement = ws.dir.join("replacement");
        std::fs::write(&replacement, br#"{"published":{"a":9},"name":"next"}"#).unwrap();
        std::fs::rename(replacement, path).unwrap();
        assert_eq!(
            ws.metadata(beadroll_store::MetadataRead::Strict)
                .unwrap()
                .published()
                .unwrap()
                .count("a"),
            Some(Int::from(9))
        );
        assert_eq!(
            ws.metadata(beadroll_store::MetadataRead::Strict)
                .unwrap()
                .value("name"),
            Some(&Value::from("next"))
        );
        assert_eq!(before.value("name"), Some(&Value::from("before")));
    }

    #[test]
    fn typed_metadata_retains_strict_errors_and_lenient_empty_results() {
        let root = tempfile::tempdir().unwrap();
        let ws = workspace(root.path(), "typed", &[]);
        std::fs::create_dir_all(&ws.dir).unwrap();
        for bytes in [b"[]".as_slice(), br#"{"remote":false}"#, b"{\xff}"] {
            let temp = ws.dir.join("replacement");
            std::fs::write(&temp, bytes).unwrap();
            std::fs::rename(temp, ws.dir.join("meta.json")).unwrap();
            let error = ws
                .metadata(beadroll_store::MetadataRead::Strict)
                .unwrap_err()
                .to_string();
            let diagnostic = if bytes.contains(&255) {
                beadroll_store::json_text(bytes).unwrap_err()
            } else {
                "not an object with a string remote".to_owned()
            };
            assert!(error.contains(&diagnostic), "{error}");
            assert!(
                ws.metadata(beadroll_store::MetadataRead::Lenient)
                    .unwrap()
                    .is_empty()
            );
        }
    }
}

mod journal_lines {
    use beadroll_core::journal::{Problem, read_attempt, read_segment};
    use beadroll_core::json::{self, Value};
    use beadroll_store::encode_events;
    use beadroll_test_support::events::{Event, id};
    use beadroll_test_support::json;
    use beadroll_test_support::values::{Rng, identical};

    #[test]
    fn segments_have_one_newline_per_compact_record_or_report_the_first_error() {
        let values = [json!({"z": "ü\nx", "a": true}), Value::Null];
        let expected = "{\"z\":\"ü\\nx\",\"a\":true}\nnull\n".as_bytes();
        assert_eq!(encode_events(&values).unwrap(), expected);
        assert!(encode_events(&values[..0]).unwrap().is_empty());
        let invalid = [
            Value::Null,
            Value::Float(f64::INFINITY),
            Value::Float(f64::NAN),
        ];
        let error = encode_events(invalid).unwrap_err();
        assert_eq!(error.code(), beadroll_core::code::Code::Validation);
        assert!(error.to_string().contains("inf"), "{error}");
    }

    #[test]
    fn a_segment_reads_back_the_values_its_lines_were_written_from() {
        for seed in 0..500 {
            let mut rng = Rng::new(seed);
            let values: Vec<Value> = (0..1 + rng.below(8)).map(|_| rng.value(4)).collect();
            let segment = encode_events(&values).unwrap();
            let mut problems: Vec<Problem> = Vec::new();
            let read = read_segment(&segment, "events/a/000001.jsonl", Some(&mut problems));
            assert!(problems.is_empty(), "seed {seed}: {problems:?}");
            assert!(json::all_identical(&read, &values), "seed {seed}");
            let last = segment.len() - 1;
            let start = segment[..last]
                .iter()
                .rposition(|b| *b == b'\n')
                .map_or(0, |at| at + 1);
            let cut = &segment[..start + rng.below(last - start)];
            let read = read_segment(cut, "events/a/000001.jsonl", Some(&mut problems));
            assert!(problems.is_empty(), "seed {seed}: {problems:?}");
            let kept = &values[..values.len() - 1];
            let tail = json::parse(&cut[start..]).ok().map(|parsed| parsed.value);
            match tail {
                Some(tail) if !cut[start..].is_empty() => {
                    assert!(
                        json::all_identical(&read[..kept.len()], kept),
                        "seed {seed}"
                    );
                    assert!(identical(&read[kept.len()], &tail), "seed {seed}");
                }
                _ => assert!(json::all_identical(&read, kept), "seed {seed}"),
            }
        }
    }

    #[test]
    fn an_attempt_reads_back_the_events_it_was_written_from() {
        for seed in 0..500 {
            let mut rng = Rng::new(seed);
            let events: Vec<Value> = (0..1 + rng.below(4))
                .map(|n| {
                    let data = json!({"text": (rng.text(40)), "author": (rng.text(8))});
                    let mut data = data.as_object().unwrap().clone();
                    data.extend(rng.object(3));
                    Event::new(&id(n as u64 + 2), "comment")
                        .issue(&id(1))
                        .deps(&[&id(1)])
                        .data(Value::from(data))
                        .json()
                })
                .collect();
            let attempt = encode_events(&events).unwrap();
            let mut problems: Vec<Problem> = Vec::new();
            let read = read_attempt(&attempt, "events/a/claims/x.json", Some(&mut problems));
            assert!(problems.is_empty(), "seed {seed}: {problems:?}");
            assert!(json::all_identical(&read, &events), "seed {seed}");
        }
    }
}
