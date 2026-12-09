use beadroll_core::id::EventId;
use beadroll_core::journal::JournalOrder;
use beadroll_core::json::{Object, Value};
use beadroll_core::projection::{
    COMPACTED, Encoded, Extended, Projection, Record, decode_state, project,
};

use super::history::{Shape, event_id, history};
use super::world::profile;
use super::{heap, memory};
use crate::workspace::{Failure, json_string};

pub(super) const RUNS: usize = 7;

pub(super) fn fastest<T>(mut run: impl FnMut() -> Result<T, Failure>) -> Result<f64, Failure> {
    fastest_of(|| (), |()| run())
}

pub(super) fn fastest_of<G, T>(
    given: impl FnMut() -> G,
    run: impl FnMut(G) -> Result<T, Failure>,
) -> Result<f64, Failure> {
    super::fastest_of(RUNS, given, run).map(|(best, _)| best)
}

fn encodes(projection: &Projection) -> Result<(f64, f64), Failure> {
    let copying = fastest(|| Ok(projection.encode(0)))?;
    let mut whole = projection.clone();
    whole.let_go();
    Ok((copying, fastest(|| Ok(whole.encode(0)))?))
}

pub(crate) fn measure(count: usize, shape: Shape, label: Option<&str>) -> Result<String, Failure> {
    let dir = super::scratch(&format!("decode-{}-{count}", shape.name()))?;
    memory::write_files(&dir, &history(count, shape))?;
    let journal = memory::load(&dir)?;
    std::fs::remove_dir_all(&dir).map_err(|error| Failure::io("cannot remove", &dir, &error))?;
    let projection =
        project(journal).map_err(|error| Failure::Failed(format!("replay failed: {error}")))?;
    let issues = projection.state().issues().count();
    let (encoded, _) = projection.encode(0);
    let unreadable = |error| Failure::Failed(format!("the projection does not read back: {error}"));
    let state_seconds = fastest(|| decode_state(&encoded.state).map_err(unreadable))?;
    let projection_seconds = fastest_of(
        || encoded.clone(),
        |bytes| Projection::decode(bytes).map_err(unreadable),
    )?;
    let before = heap::held();
    let state = decode_state(&encoded.state).map_err(unreadable)?;
    let state_heap = heap::held().saturating_sub(before);
    drop(state);
    let projection_heap = held_whole(&encoded)?;
    let read = Projection::decode(encoded.clone()).map_err(unreadable)?;
    let once = taken(read, &encoded.texts, &comments(&projection, 1))?;
    let (encode_seconds, whole_encode_seconds) = encodes(&once)?;
    drop(once);
    let known = projection.known();
    let read = Projection::decode(encoded.clone()).map_err(unreadable)?;
    let worst = taken(
        read,
        &encoded.texts,
        &comments(&projection, known / COMPACTED),
    )?;
    if worst.compaction_due() {
        return Err(Failure::Failed("the worst point compacts".into()));
    }
    let (worst_encoded, _) = worst.encode(0);
    let worst_known = worst.known();
    let (worst_encode_seconds, worst_whole_encode_seconds) = encodes(&worst)?;
    drop(worst);
    let read = Projection::decode(encoded.clone()).map_err(unreadable)?;
    let more = comments(&projection, known / COMPACTED + 1);
    let past = taken(read, &encoded.texts, &more)?;
    drop(projection);
    if !past.compaction_due() {
        return Err(Failure::Failed(
            "one comment past the worst point does not compact".into(),
        ));
    }
    let compacting_seconds = fastest(|| Ok(past.encode(0)))?;
    drop(past);
    let worst_seconds = fastest_of(
        || worst_encoded.clone(),
        |bytes| Projection::decode(bytes).map_err(unreadable),
    )?;
    let worst_heap = held_whole(&worst_encoded)?;
    let label = label.map_or_else(
        || format!("decode of {count} {}", shape.events()),
        str::to_owned,
    );
    Ok(format!(
        "{{\"label\": {}, \"shape\": {}, \"events\": {count}, \"issues\": {issues}, \
         \"profile\": {}, \"runs\": {RUNS}, \"state_seconds\": {state_seconds:.4}, \
         \"projection_seconds\": {projection_seconds:.4}, \"state_heap_bytes\": {state_heap}, \
         \"state_bytes\": {}, \"index_bytes\": {}, \"texts_bytes\": {}, \
         \"projection_heap_bytes\": {projection_heap}, \"known\": {known}, \
         \"encode_seconds\": {encode_seconds:.4}, \
         \"whole_encode_seconds\": {whole_encode_seconds:.4}, \
         \"compacting_encode_seconds\": {compacting_seconds:.4}, \
         \"worst_known\": {worst_known}, \"worst_index_bytes\": {}, \
         \"worst_projection_seconds\": {worst_seconds:.4}, \
         \"worst_projection_heap_bytes\": {worst_heap}, \
         \"worst_encode_seconds\": {worst_encode_seconds:.4}, \
         \"worst_whole_encode_seconds\": {worst_whole_encode_seconds:.4}, ",
        json_string(&label),
        json_string(shape.name()),
        json_string(profile()),
        encoded.state.len(),
        encoded.index.len(),
        encoded.texts.len(),
        worst_encoded.index.len(),
    ))
}

fn held_whole(encoded: &Encoded) -> Result<usize, Failure> {
    let before = heap::held();
    let mut projection = Projection::decode(encoded.clone())
        .map_err(|error| Failure::Failed(format!("the projection does not read back: {error}")))?;
    projection.let_go();
    let held = heap::held().saturating_sub(before);
    drop(projection);
    Ok(held)
}

fn taken(
    mut projection: Projection,
    texts: &[u8],
    records: &[Record],
) -> Result<Projection, Failure> {
    let about = (records.iter())
        .filter_map(|record| record.value.get("issue").and_then(Value::as_str))
        .filter_map(EventId::parse);
    let state = projection.state_mut();
    for (uid, place) in state.wanted_texts(about) {
        let at = usize::try_from(place.at).unwrap_or(usize::MAX);
        let bytes = (texts.get(at..at.saturating_add(place.len as usize)))
            .ok_or_else(|| Failure::Failed("the texts are not where they were placed".into()))?;
        (state.read_texts(uid, place, bytes))
            .map_err(|error| Failure::Failed(format!("the texts do not read back: {error}")))?;
    }
    match projection.prepare_extension(records.to_vec()).apply() {
        Ok(Extended::Applied(extended)) => Ok(*extended),
        Ok(Extended::Replay) => Err(Failure::Failed("the comments are declined".into())),
        Err(error) => Err(Failure::Failed(format!(
            "the comments do not apply: {error}"
        ))),
    }
}

fn comments(projection: &Projection, count: usize) -> Vec<Record> {
    let Some(first) = projection.journals().into_iter().next() else {
        return Vec::new();
    };
    let (machine, length) = (first.machine, first.events);
    let issue = (projection.state().issues().next())
        .map_or_else(String::new, |issue| issue.uid().to_string());
    let mut deps: Vec<Value> = (projection.heads().iter())
        .map(|head| Value::from(head.to_string()))
        .collect();
    let held = projection.event_count();
    let mut records = Vec::with_capacity(count);
    for n in 0..count {
        let id = event_id(held + n);
        let mut data = Object::new();
        data.insert("text".into(), Value::from(format!("taken in {n}")));
        let mut event = Object::new();
        event.insert("v".into(), Value::from(1));
        event.insert("id".into(), Value::from(id.as_str()));
        event.insert("replica".into(), Value::from(machine));
        event.insert("deps".into(), Value::Array(std::mem::take(&mut deps)));
        event.insert("op".into(), Value::from("comment"));
        event.insert("issue".into(), Value::from(issue.as_str()));
        event.insert("data".into(), Value::from(data));
        records.push(Record {
            value: Value::from(event),
            replica: machine.to_owned(),
            origin: format!("events/{machine}/{:06}.jsonl", length),
            order: JournalOrder::Sequenced,
        });
        deps = vec![Value::from(id)];
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_worst_point_is_an_eighth_more_events_than_a_compaction_leaves_and_one_more_compacts() {
        let projection = project(history_journal(2000)).unwrap();
        let known = projection.known();
        assert_eq!(known, projection.compacted());
        let (encoded, _) = projection.encode(0);
        let read = Projection::decode(encoded.clone()).unwrap();
        let worst = taken(
            read,
            &encoded.texts,
            &comments(&projection, known / COMPACTED),
        )
        .unwrap();
        assert_eq!(worst.known(), known + known / COMPACTED);
        assert!(!worst.compaction_due(), "written back as it is");
        let read = Projection::decode(encoded.clone()).unwrap();
        let more = comments(&projection, known / COMPACTED + 1);
        let past = taken(read, &encoded.texts, &more).unwrap();
        assert!(past.compaction_due(), "one comment more, and it compacts");
        let (compacted, _) = past.encode(0);
        let compacted = Projection::decode(compacted).unwrap();
        let ids: Vec<EventId> = (more.iter())
            .filter_map(|record| record.value.get("id").and_then(Value::as_str))
            .filter_map(EventId::parse)
            .collect();
        let (last, earlier) = ids.split_last().unwrap();
        assert_eq!(compacted.heads(), [*last]);
        assert!(compacted.retains(*last));
        assert!(earlier.iter().all(|id| !compacted.retains(*id)));
        assert!(compacted.known() <= known + 1);
    }

    fn history_journal(count: usize) -> beadroll_core::journal::Journal {
        let dir = tempfile::tempdir().unwrap();
        memory::write_files(dir.path(), &history(count, Shape::Plain)).unwrap();
        memory::load(dir.path()).unwrap()
    }
}
