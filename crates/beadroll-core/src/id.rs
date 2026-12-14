use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReplicaId([u8; 8]);

impl ReplicaId {
    pub fn from_u32(value: u32) -> Self {
        Self(std::array::from_fn(|i| {
            let digit = (value >> (4 * (7 - i))) & 0xf;
            b"0123456789abcdef"[digit as usize]
        }))
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::from_bytes(text.as_bytes())
    }

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let digits = bytes.try_into().ok()?;
        crate::text::is_lower_hex(bytes).then_some(Self(digits))
    }

    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or_default()
    }
}

impl fmt::Display for ReplicaId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<ReplicaId> for crate::json::Value {
    fn from(id: ReplicaId) -> Self {
        Self::from(id.as_str())
    }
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

impl From<EventId> for crate::json::Value {
    fn from(id: EventId) -> Self {
        Self::from(id.to_string())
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
            let parsed = ReplicaId::parse(good).unwrap();
            assert_eq!(parsed.to_string(), good);
            assert_eq!(
                parsed,
                ReplicaId::from_u32(u32::from_str_radix(good, 16).unwrap())
            );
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
            assert_eq!(ReplicaId::parse(bad), None, "{bad:?}");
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
