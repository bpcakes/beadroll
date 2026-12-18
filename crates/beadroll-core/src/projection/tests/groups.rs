use super::super::codec::Reader;
use super::super::{Projection, decode_state, decode_state_with, project};
use super::fixture::{HERE, THERE, at, event, fields, journal, record};
use super::{TextFile, WriteBack, read_back};
use crate::journal::JournalOrder;
use crate::json::{Fields, Object, Value};

fn built(count: usize) -> Projection {
    let mut records = vec![at(1, HERE, &[], "init", 1, Object::new())];
    for n in 2..count as u128 + 2 {
        let mut data = fields(&format!("issue {n}"));
        data.insert("key".into(), Value::from(format!("pr-{n}")));
        records.push(at(n, HERE, &[n - 1], "create", n, data));
    }
    project(journal(&records)).unwrap()
}

fn directory(bytes: &[u8]) -> usize {
    let mut r = Reader::tabled(bytes).unwrap().records;
    r.optional_value().unwrap();
    r.optional_value().unwrap();
    assert_eq!(r.count().unwrap(), 4099);
    r.at()
}

#[test]
fn issue_groups_preserve_order_and_refuse_changed_lengths() {
    let (encoded, _) = built(4099).encode(32);
    let bytes = &encoded.state;
    let reference = decode_state(bytes).unwrap();
    assert_eq!(reference.issues.len(), 4099);
    let mut prepared = 0;
    for spare in [0, 1, 3, 4] {
        let parallel = decode_state_with(bytes, spare, |groups, keys| {
            assert!(keys.is_none());
            assert_eq!(groups.len(), if spare == 1 { 2 } else { 4 });
            for group in groups.flatten().rev().skip(1) {
                group.decode();
                group.decode();
                prepared += 1;
            }
        })
        .unwrap();
        assert!(parallel.issues.iter().eq(reference.issues.iter()));
        assert!(parallel.by_key.iter().eq(reference.by_key.iter()));
        assert!(
            parallel
                .knowledge
                .events
                .iter()
                .eq(reference.knowledge.events.iter())
        );
        assert_eq!(parallel.unconfirmed_issues, reference.unconfirmed_issues);
    }
    assert_eq!(prepared, 9);
    let from = directory(bytes);
    for (offset, len) in [(0, 0), (1, 1), (2, u64::MAX), (3, 0)] {
        let mut corrupt = bytes.clone();
        let start = from + 8 * offset;
        corrupt[start..start + 8].copy_from_slice(&len.to_le_bytes());
        assert!(decode_state(&corrupt).is_err());
        assert!(decode_state_with(&corrupt, 3, |_, _| {}).is_err());
    }
    let mut shifted = bytes.clone();
    for (idx, delta) in [(0, 1_i64), (8, -1)] {
        let part = &mut shifted[from + idx..from + idx + 8];
        let len = i64::from_le_bytes((&*part).try_into().unwrap());
        part.copy_from_slice(&(len + delta).to_le_bytes());
    }
    assert!(decode_state(&shifted).is_err());
    assert!(decode_state_with(&shifted, 3, |_, _| {}).is_err());
    let restored = Projection::decode(encoded.clone()).unwrap();
    let (saved, _) = restored.encode(32);
    assert_eq!(saved.state, encoded.state);
    assert_eq!(saved.index, encoded.index);
}

#[test]
fn small_outlines_need_no_preparation() {
    let (encoded, _) = built(1023).encode(32);
    let mut calls = 0;
    let state = decode_state_with(&encoded.state, usize::MAX, |_, _| calls += 1).unwrap();
    assert_eq!(calls, 0);
    assert_eq!(state.issues.len(), 1023);
}

#[test]
fn copied_records_follow_new_group_boundaries_when_the_issue_count_grows() {
    let mut file = TextFile::new();
    let mut projection = read_back(&built(1023), &mut file, WriteBack::Encoded);
    for n in 1025..=1029 {
        let mut data = fields(&format!("issue {n}"));
        data.insert("key".into(), Value::from(format!("pr-{n}")));
        let added = at(n, HERE, &[n - 1], "create", n, data);
        let extended = projection.extend_from(&file, vec![added]).unwrap();
        projection = read_back(&extended, &mut file, WriteBack::Encoded);
        let (encoded, _) = projection.encode(file.len() as u64);
        let decoded = decode_state_with(&encoded.state, 3, |groups, keys| {
            assert!(keys.is_none());
            assert_eq!(groups.len(), 2);
            for lane in groups.rev() {
                assert_eq!(lane.len(), 2);
                for group in lane {
                    group.decode();
                }
            }
        })
        .unwrap();
        assert_eq!(decoded.issues.len() as u128, n - 1);
        assert!(decoded.issues.iter().eq(projection.state().issues.iter()));
    }
}

#[test]
fn the_optional_key_reader_keeps_the_cursor_and_rejects_duplicate_or_invalid_records() {
    let (encoded, _) = built(8192).encode(32);
    let bytes = &encoded.state;
    let reference = decode_state(bytes).unwrap();
    for spare in [3, 4, usize::MAX] {
        let parallel = decode_state_with(bytes, spare, |groups, keys| {
            assert_eq!(keys.is_some(), spare >= 4);
            if let Some(keys) = keys {
                keys.decode();
                keys.decode();
            }
            assert_eq!(groups.len(), 4);
            groups.flatten().rev().for_each(|group| group.decode());
        })
        .unwrap();
        assert!(parallel.by_key.iter().eq(reference.by_key.iter()));
        assert!(parallel.issues.iter().eq(reference.issues.iter()));
        assert_eq!(parallel.placed_heads, reference.placed_heads);
        assert!(
            parallel
                .last_by_thread
                .iter()
                .eq(reference.last_by_thread.iter())
        );
        let local = decode_state_with(bytes, spare, |_, _| {}).unwrap();
        assert!(local.by_key.iter().eq(reference.by_key.iter()));
    }

    let mut r = Reader::tabled(bytes).unwrap().records;
    r.optional_value().unwrap();
    r.optional_value().unwrap();
    assert_eq!(r.count().unwrap(), 8192);
    let mut len = 0;
    for _ in 0..4 {
        let part = r.take(8).unwrap();
        len += u64::from_le_bytes(part.try_into().unwrap()) as usize;
    }
    r.take(len).unwrap();
    let count = r.at();
    assert_eq!(r.count().unwrap(), 8192);
    let first = r.text().unwrap();
    r.id().unwrap();
    let second = r.text().unwrap();
    assert_eq!(first.len(), second.len());
    let mut duplicate = bytes.clone();
    duplicate[r.at() - second.len()..r.at()].copy_from_slice(first.as_bytes());
    let mut invalid = bytes.clone();
    invalid[count..count + 10].fill(0xff);
    let mut bad_key = bytes.clone();
    bad_key[r.at() - 1] = 0xff;
    for broken in [duplicate, invalid, bad_key] {
        assert!(decode_state(&broken).is_err());
        assert!(decode_state_with(&broken, 4, |_, keys| keys.unwrap().decode()).is_err());
        assert!(decode_state_with(&broken, 4, |_, _| {}).is_err());
    }
}

#[test]
fn grouped_decode_preserves_conflict_writers_unconfirmed_issues_and_borrowed_tables() {
    let count = 4096_u128;
    let mut records = vec![at(1, HERE, &[], "init", 1, Object::new())];
    let pad = "a".repeat(24);
    for n in 2..count + 2 {
        let mut data = fields(&format!("issue {n}"));
        data.insert("key".into(), Value::from(format!("pr-{n}")));
        let mut raw = event(n, HERE, &[n - 1], "create", n, data);
        if n < 700
            && let Value::Object(obj) = &mut raw
        {
            let actor = Fields::new()
                .with("agent", "codex")
                .with("thread", format!("thread-{n:04}-{pad}"))
                .into_object();
            obj.insert("actor".into(), Value::from(actor));
        }
        records.push(record(raw, HERE, JournalOrder::Sequenced));
    }
    let mut seq = count + 2;
    let mut here_head = count + 1;
    let mut there_head: Option<u128> = None;
    let contested = [2_u128, 1200, 2400, 3600];
    for target in contested {
        let there_deps: Vec<u128> = match there_head {
            Some(prev) => vec![prev, target],
            None => vec![target],
        };
        let mut there_raw = event(seq, THERE, &there_deps, "set", target, fields("theirs"));
        if let Value::Object(obj) = &mut there_raw {
            let actor = Fields::new()
                .with("agent", "codex")
                .with("thread", format!("writer-{THERE}-{target}"))
                .into_object();
            obj.insert("actor".into(), Value::from(actor));
        }
        records.push(record(there_raw, THERE, JournalOrder::Sequenced));
        there_head = Some(seq);
        seq += 1;

        let mut here_raw = event(seq, HERE, &[here_head], "set", target, fields("ours"));
        if let Value::Object(obj) = &mut here_raw {
            let actor = Fields::new()
                .with("agent", "codex")
                .with("thread", format!("writer-{HERE}-{target}"))
                .into_object();
            obj.insert("actor".into(), Value::from(actor));
        }
        records.push(record(here_raw, HERE, JournalOrder::Sequenced));
        here_head = seq;
        seq += 1;
    }

    let mut projection = project(journal(&records)).unwrap();
    for target in contested {
        let pending = event(seq, HERE, &[here_head], "claim", target, Object::new());
        assert!(projection.state_mut().add_unconfirmed(&pending));
        seq += 1;
    }

    let (encoded, _) = projection.encode(0);
    let bytes = &encoded.state;
    let table_start = u64::from_le_bytes(bytes[..8].try_into().unwrap()) as usize;
    let table_bytes = Reader::tabled(bytes).unwrap().trailer.at() - table_start;
    assert!(
        table_bytes > 16 * 1024,
        "expected table > 16 KiB to exercise borrowed tables, got {table_bytes}"
    );

    let reference = decode_state(bytes).unwrap();
    assert!(
        reference.knowledge.events.len() >= contested.len() * 2,
        "expected >= {} conflict writer records, got {} (issues={}, unconfirmed={})",
        contested.len() * 2,
        reference.knowledge.events.len(),
        reference.issues.len(),
        reference.unconfirmed_issues.len(),
    );
    assert_eq!(reference.unconfirmed_issues.len(), contested.len());

    for spare in [0, 1, 3, 4] {
        let parallel = decode_state_with(bytes, spare, |groups, _| {
            groups.flatten().rev().for_each(|group| group.decode());
        })
        .unwrap();
        assert!(parallel.issues.iter().eq(reference.issues.iter()));
        assert!(parallel.by_key.iter().eq(reference.by_key.iter()));
        assert!(
            parallel
                .knowledge
                .events
                .iter()
                .eq(reference.knowledge.events.iter())
        );
        assert_eq!(parallel.unconfirmed_issues, reference.unconfirmed_issues);
        for issue in parallel.issues.values() {
            let expected = reference.issue(issue.uid).unwrap();
            assert_eq!(
                parallel.disputed_fields(issue),
                reference.disputed_fields(expected)
            );
        }
    }
}

#[test]
fn grouped_decode_rejects_duplicate_issue_uids_across_groups() {
    let (encoded, _) = built(1024).encode(0);
    let bytes = &encoded.state;
    let mut r = Reader::tabled(bytes).unwrap().records;
    r.optional_value().unwrap();
    r.optional_value().unwrap();
    assert_eq!(r.count().unwrap(), 1024);
    let first_len = u64::from_le_bytes(r.take(8).unwrap().try_into().unwrap()) as usize;
    r.take(24).unwrap();
    let group0_start = r.at();
    let group1_start = group0_start + first_len;

    let mut duplicate = bytes.clone();
    let uid = bytes[group0_start..group0_start + 16].to_vec();
    duplicate[group1_start..group1_start + 16].copy_from_slice(&uid);

    assert!(decode_state(&duplicate).is_err());
    assert!(
        decode_state_with(&duplicate, 3, |groups, _| {
            groups.flatten().for_each(|group| group.decode());
        })
        .is_err()
    );
    assert!(decode_state_with(&duplicate, 3, |_, _| {}).is_err());
}
