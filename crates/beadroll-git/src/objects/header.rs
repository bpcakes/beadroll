use crate::Oid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectKind {
    Blob,
    Tree,
    Commit,
    Tag,
}

impl ObjectKind {
    pub fn parse(kind: &str) -> Option<Self> {
        match kind {
            "blob" => Some(Self::Blob),
            "tree" => Some(Self::Tree),
            "commit" => Some(Self::Commit),
            "tag" => Some(Self::Tag),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Blob => "blob",
            Self::Tree => "tree",
            Self::Commit => "commit",
            Self::Tag => "tag",
        }
    }
}

impl std::fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectHeader {
    pub oid: Oid,
    pub kind: ObjectKind,
    // A valid decimal beyond u64 still exceeds every read limit.
    pub size: Option<u64>,
}

impl ObjectHeader {
    pub fn parse(line: &str) -> Option<Self> {
        let (oid, rest) = line.split_once(' ')?;
        let (kind, size) = rest.split_once(' ')?;
        if size.is_empty() || !size.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Some(Self {
            oid: Oid::parse(oid)?,
            kind: ObjectKind::parse(kind)?,
            size: size.parse().ok(),
        })
    }

    pub fn exceeds(&self, max_bytes: usize) -> bool {
        self.size.is_none_or(|size| size > max_bytes as u64)
    }

    pub fn for_object(line: &str, expected: &Oid) -> Option<Self> {
        Self::parse(line).filter(|header| &header.oid == expected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_complete_header_for_the_expected_object_can_supply_a_size() {
        let oid = Oid::parse(&"a".repeat(40)).unwrap();
        let other = Oid::parse(&"b".repeat(40)).unwrap();
        for kind in [
            ObjectKind::Blob,
            ObjectKind::Tree,
            ObjectKind::Commit,
            ObjectKind::Tag,
        ] {
            let line = format!("{oid} {kind} 17");
            let parsed = ObjectHeader::for_object(&line, &oid).unwrap();
            assert_eq!(parsed.kind, kind);
            assert_eq!(parsed.size, Some(17));
            assert!(!parsed.exceeds(17));
            assert!(parsed.exceeds(16));
            assert!(ObjectHeader::for_object(&line, &other).is_none());
        }
        for suffix in [
            "missing",
            "tree ",
            "tree -1",
            "tree +3",
            "tree 1 ",
            "Tree 10",
            "unknown 3",
            "blob 3 extra",
        ] {
            assert!(ObjectHeader::parse(&format!("{oid} {suffix}")).is_none());
        }
        assert!(ObjectHeader::parse("HEAD blob 0").is_none());
        let huge = format!("{oid} blob 18446744073709551616");
        assert!(ObjectHeader::parse(&huge).unwrap().exceeds(usize::MAX));
    }
}
