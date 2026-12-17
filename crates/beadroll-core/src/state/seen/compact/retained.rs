use indexmap::IndexMap;

use crate::id::EventId;

pub(super) fn positions<T>(
    events: &IndexMap<EventId, T>,
    keep: impl Iterator<Item = EventId>,
) -> Vec<usize> {
    let mut marked = vec![0u64; events.len().div_ceil(64)];
    for id in keep {
        if let Some(at) = events.get_index_of(&id) {
            marked[at / 64] |= 1 << (at % 64);
        }
    }
    let count = marked.iter().map(|word| word.count_ones() as usize).sum();
    let mut at = Vec::with_capacity(count);
    for (i, mut word) in marked.into_iter().enumerate() {
        while word != 0 {
            let bit = word.trailing_zeros();
            at.push(i * 64 + bit as usize);
            word &= !(1u64 << bit);
        }
    }
    at
}

pub(super) fn selected<T: Clone>(
    events: &IndexMap<EventId, T>,
    at: &[usize],
) -> IndexMap<EventId, T> {
    let mut selected = IndexMap::with_capacity(at.len());
    for &pos in at {
        if let Some((id, event)) = events.get_index(pos) {
            selected.insert(*id, event.clone());
        }
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::{IndexMap, positions, selected};
    use crate::testing::journal_event_id as id;
    use std::collections::HashSet;

    #[test]
    fn marked_positions_span_words_without_returning_padding() {
        for n in [0usize, 1, 63, 64, 65, 127, 128, 129, 257] {
            let events: IndexMap<_, _> = (0..n).map(|i| (id(i as u64), i)).collect();
            for stride in [1, 2, 3, 7, 63, 64, 65, 128] {
                let wanted = (0..n + 65)
                    .step_by(stride)
                    .rev()
                    .flat_map(|i| [id(i as u64), id(i as u64)]);
                let expected: Vec<_> = (0..n).step_by(stride).collect();
                assert_eq!(positions(&events, wanted), expected);
            }
        }
    }

    #[test]
    fn retained_positions_preserve_event_order_and_ignore_duplicates_and_unknown_ids() {
        let ids = [9, 2, 7, 1, 4, 8, 6, 3].map(id);
        for n in 0..=ids.len() {
            let events: IndexMap<_, _> = ids[..n]
                .iter()
                .enumerate()
                .map(|(i, &key)| (key, i))
                .collect();
            for mask in 0..(1 << ids.len()) {
                let mut keep = vec![id(99)];
                for (i, key) in ids.iter().enumerate().rev() {
                    if mask & (1 << i) != 0 {
                        keep.extend([*key, *key]);
                    }
                }
                let requested: HashSet<_> = keep.iter().copied().collect();
                let expected: Vec<_> = events
                    .keys()
                    .enumerate()
                    .filter(|(_, key)| requested.contains(*key))
                    .map(|(i, _)| i)
                    .collect();
                let kept = positions(&events, keep.into_iter());
                assert_eq!(kept, expected);
                let copy = selected(&events, &kept);
                assert!(
                    copy.iter()
                        .eq(events.iter().filter(|(id, _)| requested.contains(*id)))
                );
            }
            assert!(positions(&events, std::iter::empty()).is_empty());
        }
    }
}
