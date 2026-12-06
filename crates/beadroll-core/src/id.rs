use std::fmt;

pub fn is_replica_id(id: &str) -> bool {
    id.len() == 8 && crate::text::is_lower_hex(id.as_bytes())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EventId(u128);

const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];

impl EventId {
    pub fn parse(text: &str) -> Option<EventId> {
        let bytes = text.as_bytes();
        if bytes.len() != 36 {
            return None;
        }
        let mut value = 0u128;
        let mut at = 0;
        for (index, width) in GROUPS.into_iter().enumerate() {
            if index > 0 {
                if bytes.get(at) != Some(&b'-') {
                    return None;
                }
                at += 1;
            }
            for _ in 0..width {
                let digit = match bytes.get(at)? {
                    byte @ b'0'..=b'9' => byte - b'0',
                    byte @ b'a'..=b'f' => byte - b'a' + 10,
                    _ => return None,
                };
                value = (value << 4) | u128::from(digit);
                at += 1;
            }
        }
        Some(EventId(value))
    }

    pub fn from_u128(value: u128) -> EventId {
        EventId(value)
    }

    pub fn as_u128(self) -> u128 {
        self.0
    }

    pub fn millis(self) -> u64 {
        (self.0 >> 80) as u64
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let hex = format!("{:032x}", self.0);
        let mut at = 0;
        for (index, width) in GROUPS.into_iter().enumerate() {
            if index > 0 {
                f.write_str("-")?;
            }
            f.write_str(hex.get(at..at + width).unwrap_or_default())?;
            at += width;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_ids_are_eight_lowercase_hex_digits() {
        for good in ["00000000", "0123abcd", "deadbeef", "ffffffff"] {
            assert!(is_replica_id(good), "{good:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "0000ab0",
            "0000ab012",
            "0000AB01",
            "0000ab0g",
            "0000ab0\n",
            "0000ab0\t",
            "\"0000ab\"",
            "0000ab0 ",
            "0000/b01",
            "0000ab0\0",
            "0000ab0\x01",
            "café0001",
        ] {
            assert!(!is_replica_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn ids_have_the_uuid_shape_exactly() {
        let text = "01a11621-e285-7398-ab1c-b9af4864eaa2";
        let id = EventId::parse(text).unwrap();
        assert_eq!(id.to_string(), text);
        assert_eq!(id.millis(), 0x01a1_1621_e285);
        for bad in [
            "01a11621-e285-7398-ab1c-b9af4864eaa2\n",
            "01A11621-e285-7398-ab1c-b9af4864eaa2",
            "01a11621e2857398ab1cb9af4864eaa2",
            "01a11621-e285-7398-ab1c-b9af4864eaa",
            "01a11621-e285-7398-ab1c_b9af4864eaa2",
            "",
        ] {
            assert!(EventId::parse(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn ids_order_as_their_strings() {
        let mut texts = [
            "019a5555-5555-7000-8000-00000000000a",
            "019a5555-5555-7000-8000-000000000009",
            "ffffffff-ffff-7fff-bfff-ffffffffffff",
            "00000000-0000-7000-8000-000000000000",
        ];
        let mut ids: Vec<EventId> = texts.iter().filter_map(|t| EventId::parse(t)).collect();
        texts.sort_unstable();
        ids.sort_unstable();
        let shown: Vec<String> = ids.iter().map(EventId::to_string).collect();
        assert_eq!(shown, texts);
    }
}
