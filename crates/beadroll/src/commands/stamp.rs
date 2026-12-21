const WITH_OFFSET: usize = 35;

pub(crate) fn to_minute(at: &str) -> String {
    cut(at, 16)
}

pub(crate) fn to_second(at: &str) -> String {
    cut(at, 19)
}

/// An imported time may carry an offset, which cutting would drop, so only UTC is shortened.
fn cut(at: &str, kept: usize) -> String {
    if at.ends_with('Z') && at.chars().count() > kept {
        at.chars().take(kept).chain(['Z']).collect()
    } else {
        at.chars().take(WITH_OFFSET).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{to_minute, to_second};

    #[test]
    fn a_shortened_time_still_says_it_is_utc() {
        assert_eq!(to_minute("2026-01-01T10:20:30.456Z"), "2026-01-01T10:20Z");
        assert_eq!(
            to_second("2026-01-01T10:20:30.456Z"),
            "2026-01-01T10:20:30Z"
        );
        assert_eq!(to_second("2026-01-01T10:20:30Z"), "2026-01-01T10:20:30Z");
    }

    #[test]
    fn a_time_with_an_offset_and_a_missing_one_are_kept_as_given() {
        assert_eq!(
            to_minute("2026-01-01T10:20:30+02:00"),
            "2026-01-01T10:20:30+02:00"
        );
        assert_eq!(to_minute("?"), "?");
        assert_eq!(to_second(""), "");
    }
}
