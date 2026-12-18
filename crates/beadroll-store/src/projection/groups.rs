use std::thread;

use beadroll_core::projection::{IssueGroup, decode_state, decode_state_with};
use beadroll_core::state::State;

const ISSUE_STACK_BYTES: usize = 8 * 1024 * 1024;
const KEY_STACK_BYTES: usize = 2 * 1024 * 1024;

pub(super) fn decode(bytes: &[u8], spare: usize) -> Option<State> {
    if spare == 0 {
        return decode_state(bytes).ok();
    }
    decode_state_with(bytes, spare, |mut chunks, keys| {
        thread::scope(|scope| {
            let first = chunks.next().unwrap_or_default();
            let key_job = keys.and_then(|key| {
                thread::Builder::new()
                    .name("bead-keys".into())
                    .stack_size(KEY_STACK_BYTES)
                    .spawn_scoped(scope, || key.decode())
                    .ok()
            });
            let workers: Vec<_> = chunks
                .filter_map(|chunk| {
                    thread::Builder::new()
                        .name("bead-issues".into())
                        .stack_size(ISSUE_STACK_BYTES)
                        .spawn_scoped(scope, || chunk.iter().for_each(IssueGroup::decode))
                        .ok()
                })
                .collect();
            first.iter().for_each(IssueGroup::decode);
            if let Some(keys) = key_job {
                let _ = keys.join();
            }
            for worker in workers {
                let _ = worker.join();
            }
        });
    })
    .ok()
}

#[cfg(test)]
mod tests {
    use beadroll_core::journal::{Journal, JournalOrder};
    use beadroll_core::json::{Object, Value};
    use beadroll_core::projection::{decode_state, project};
    use beadroll_test_support::events::{Event, creation, ordered_id};

    use super::decode;

    const HERE: &str = "0000aa01";

    fn encoded_state(count: usize) -> Vec<u8> {
        let mut journal = Journal::new();
        let origin = format!("events/{HERE}/000001.jsonl");
        let init = Event::new(&ordered_id(1), "init")
            .replica(HERE)
            .issue(&ordered_id(1))
            .data(Value::from(Object::new()))
            .json();
        journal.add(init, HERE, &origin, JournalOrder::Sequenced);
        let mut deep = Value::from("leaf");
        for _ in 0..160 {
            deep = Value::Array(vec![deep]);
        }
        for n in 2..count as u128 + 2 {
            let mut data = creation(&format!("pr-{n}"));
            if n == count as u128 + 1 {
                let mut dangling = Object::new();
                dangling.insert("depends_on_id".into(), Value::from("pr-missing"));
                dangling.insert("metadata".into(), deep.clone());
                data.insert("dangling".into(), Value::Array(vec![Value::from(dangling)]));
                data.insert("imported".into(), Value::Bool(true));
            }
            let event = Event::new(&ordered_id(n), "create")
                .replica(HERE)
                .deps(&[ordered_id(n - 1)])
                .issue(&ordered_id(n))
                .data(Value::from(data))
                .json();
            journal.add(event, HERE, &origin, JournalOrder::Sequenced);
        }
        let (encoded, _) = project(journal).unwrap().encode(0);
        encoded.state
    }

    #[test]
    fn scoped_workers_match_serial_decode_across_group_and_key_thresholds() {
        for count in [1024, 8192] {
            let bytes = encoded_state(count);
            let reference = decode_state(&bytes).unwrap();
            assert_eq!(reference.issues().count(), count);
            assert_eq!(reference.issues().last().unwrap().dangling().len(), 1);
            for spare in [0, 1, 3, 4] {
                let decoded = decode(&bytes, spare).unwrap();
                assert!(decoded.issues().eq(reference.issues()));
                assert!(decoded.keys().iter().eq(reference.keys().iter()));
                assert_eq!(decoded.placed_heads(), reference.placed_heads());
                assert!(
                    decoded
                        .last_by_thread()
                        .iter()
                        .eq(reference.last_by_thread().iter())
                );
                assert!(
                    decoded
                        .last_by_owner()
                        .iter()
                        .eq(reference.last_by_owner().iter())
                );
            }
            let truncated = &bytes[..bytes.len() - 1];
            assert!(decode(truncated, 0).is_none());
            assert!(decode(truncated, 4).is_none());
        }
    }
}
