use crate::id::EventId;

const PREFIX: &str = "v1:";

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "invalid cursor: {0}; obtain one from `bead prime --json`, `bead sync --json` or `bead diff --json`"
)]
pub struct CursorError(String);

pub fn encode_cursor(frontier: &[EventId]) -> String {
    let mut ids: Vec<EventId> = frontier.to_vec();
    ids.sort_unstable();
    ids.dedup();
    let parts: Vec<String> = ids.into_iter().map(|id| id.to_string()).collect();
    format!("{PREFIX}{}", parts.join(","))
}

pub fn decode_cursor(text: &str) -> Result<Vec<EventId>, CursorError> {
    let Some(rest) = text.strip_prefix(PREFIX) else {
        return Err(CursorError("expected a cursor starting with 'v1:'".into()));
    };
    if rest.is_empty() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for part in rest.split(',') {
        let Some(id) = EventId::parse(part) else {
            return Err(CursorError(format!("malformed event id '{part}'")));
        };
        ids.push(id);
    }
    ids.sort_unstable();
    ids.dedup();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_round_trip_sorted_and_deduplicated() {
        let a = EventId::parse("01950000-0001-7000-8000-000000000001").unwrap();
        let b = EventId::parse("01950000-0002-7000-8000-000000000002").unwrap();
        let encoded = encode_cursor(&[b, a, b]);
        assert_eq!(encoded, format!("v1:{a},{b}"));
        assert_eq!(decode_cursor(&encoded), Ok(vec![a, b]));
        assert_eq!(encode_cursor(&[]), "v1:");
        assert_eq!(decode_cursor("v1:"), Ok(Vec::new()));
    }

    #[test]
    fn invalid_cursors_are_rejected() {
        for bad in [
            "",
            "v2:",
            "v1:not-a-uuid",
            "v1:01950000-0001-7000-8000-000000000001,",
        ] {
            assert!(decode_cursor(bad).is_err(), "{bad:?}");
        }
    }
}
