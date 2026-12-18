use sha2::{Digest as _, Sha256};

use crate::json::{self, Format, Object, Value, WriteError};
use crate::text::repr;

pub const BOARD_FORMAT: i64 = 2;
pub const BOARD_KIND_DRAFT: &str = "board-draft";
pub const BOARD_KIND_FROZEN: &str = "board";
pub const BOARD_KIND_CURRENT: &str = BOARD_KIND_FROZEN;
pub const DEFAULT_BOARD_REF: &str = "refs/beads/board";
pub const DEFAULT_BOARD_PREFIX: &str = "msg";

const REF_PREFIX: &str = "refs/beads/";
const RESERVED_REF_SLUGS: [&str; 6] = ["journal", "remote", "fetch", "claims", "heads", "tags"];

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BoardManifestError {
    #[error("unreadable board manifest")]
    Unreadable,
    #[error("unsupported board format {0}")]
    UnsupportedFormat(String),
    #[error("board manifest kind is {found:?}, expected {expected:?}")]
    KindMismatch { found: String, expected: String },
    #[error("invalid board workspace {0:?}")]
    InvalidWorkspace(String),
    #[error("invalid board prefix {0:?}")]
    InvalidPrefix(String),
    #[error("board manifest belongs to workspace {found:?}, expected {expected:?}")]
    WorkspaceMismatch { found: String, expected: String },
    #[error("board manifest uses prefix {found:?}, expected {expected:?}")]
    PrefixMismatch { found: String, expected: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoardManifest {
    pub format: i64,
    pub kind: String,
    pub prefix: String,
    pub workspace: String,
}

impl BoardManifest {
    pub fn new(workspace: String, prefix: String) -> Result<Self, BoardManifestError> {
        Self::with_kind(workspace, prefix, BOARD_KIND_CURRENT.to_owned())
    }

    pub fn with_kind(
        workspace: String,
        prefix: String,
        kind: String,
    ) -> Result<Self, BoardManifestError> {
        if !is_valid_board_kind(&kind) {
            return Err(BoardManifestError::KindMismatch {
                found: kind,
                expected: BOARD_KIND_CURRENT.to_owned(),
            });
        }
        if !is_valid_board_workspace(&workspace) {
            return Err(BoardManifestError::InvalidWorkspace(workspace));
        }
        if !is_valid_board_prefix(&prefix) {
            return Err(BoardManifestError::InvalidPrefix(prefix));
        }
        Ok(Self {
            format: BOARD_FORMAT,
            kind,
            prefix,
            workspace,
        })
    }

    pub fn encode(&self) -> Result<Vec<u8>, WriteError> {
        let mut obj = Object::new();
        obj.insert("format".to_owned(), Value::from(self.format));
        obj.insert("kind".to_owned(), Value::from(self.kind.as_str()));
        obj.insert("prefix".to_owned(), Value::from(self.prefix.as_str()));
        obj.insert("workspace".to_owned(), Value::from(self.workspace.as_str()));
        let mut text = json::write(&Value::from(obj), Format::SORTED_ASCII)?;
        text.push('\n');
        Ok(text.into_bytes())
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, BoardManifestError> {
        if std::str::from_utf8(bytes).is_err() {
            return Err(BoardManifestError::Unreadable);
        }
        let parsed = json::parse_strict(bytes).map_err(|_| BoardManifestError::Unreadable)?;
        let Value::Object(members) = parsed.value else {
            return Err(BoardManifestError::Unreadable);
        };
        let Some(format_val) = members.get("format") else {
            return Err(BoardManifestError::Unreadable);
        };
        if format_val.as_i64() != Some(BOARD_FORMAT) {
            return Err(BoardManifestError::UnsupportedFormat(repr(format_val)));
        }
        let kind = members
            .get("kind")
            .and_then(Value::as_str)
            .ok_or(BoardManifestError::Unreadable)?
            .to_owned();
        let workspace = members
            .get("workspace")
            .and_then(Value::as_str)
            .ok_or(BoardManifestError::Unreadable)?
            .to_owned();
        if !is_valid_board_workspace(&workspace) {
            return Err(BoardManifestError::InvalidWorkspace(workspace));
        }
        let prefix = members
            .get("prefix")
            .and_then(Value::as_str)
            .ok_or(BoardManifestError::Unreadable)?
            .to_owned();
        if !is_valid_board_prefix(&prefix) {
            return Err(BoardManifestError::InvalidPrefix(prefix));
        }
        Ok(Self {
            format: BOARD_FORMAT,
            kind,
            prefix,
            workspace,
        })
    }

    pub fn validate_against(
        &self,
        expected_kind: &str,
        expected_workspace: Option<&str>,
        expected_prefix: Option<&str>,
    ) -> Result<(), BoardManifestError> {
        if self.format != BOARD_FORMAT {
            return Err(BoardManifestError::UnsupportedFormat(
                self.format.to_string(),
            ));
        }
        if self.kind != expected_kind {
            return Err(BoardManifestError::KindMismatch {
                found: self.kind.clone(),
                expected: expected_kind.to_owned(),
            });
        }
        if let Some(expected) = expected_workspace
            && self.workspace != expected
        {
            return Err(BoardManifestError::WorkspaceMismatch {
                found: self.workspace.clone(),
                expected: expected.to_owned(),
            });
        }
        if let Some(expected) = expected_prefix
            && self.prefix != expected
        {
            return Err(BoardManifestError::PrefixMismatch {
                found: self.prefix.clone(),
                expected: expected.to_owned(),
            });
        }
        Ok(())
    }
}

pub fn is_valid_board_kind(kind: &str) -> bool {
    matches!(kind, BOARD_KIND_DRAFT | BOARD_KIND_FROZEN)
}

pub fn is_valid_board_ref(name: &str) -> bool {
    let Some(slug) = name.strip_prefix(REF_PREFIX) else {
        return false;
    };
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    if !bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-'))
    {
        return false;
    }
    !RESERVED_REF_SLUGS.contains(&slug)
}

pub fn is_valid_board_workspace(workspace: &str) -> bool {
    let bytes = workspace.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn is_valid_board_prefix(prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    if bytes.is_empty() || bytes.len() > 16 || prefix == "m" {
        return false;
    }
    if !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

pub fn is_valid_board_alias(alias: &str) -> bool {
    let bytes = alias.as_bytes();
    if bytes.is_empty() || bytes.len() > 32 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn is_valid_board_handle(handle: &str) -> bool {
    let bytes = handle.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || handle == "all" {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    if bytes.len() == 1 {
        return true;
    }
    let last = bytes[bytes.len() - 1];
    if !(last.is_ascii_lowercase() || last.is_ascii_digit() || last == b'_') {
        return false;
    }
    bytes[1..bytes.len() - 1]
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn board_store_id(ref_name: &str, workspace: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ref_name.as_bytes());
    hasher.update(b"\0");
    hasher.update(workspace.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(16);
    for byte in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn board_manifest_encodes_sorted_ascii_with_lf_and_parses_additive_fields() {
        assert_eq!(DEFAULT_BOARD_REF, "refs/beads/board");
        assert_eq!(BOARD_KIND_CURRENT, BOARD_KIND_FROZEN);
        let m = BoardManifest::new("board-0195a3f1abcd".to_owned(), "msg".to_owned()).unwrap();
        let encoded = m.encode().unwrap();
        assert_eq!(
            String::from_utf8(encoded.clone()).unwrap(),
            "{\"format\": 2, \"kind\": \"board\", \"prefix\": \"msg\", \"workspace\": \"board-0195a3f1abcd\"}\n"
        );
        let parsed = BoardManifest::parse(&encoded).unwrap();
        assert_eq!(parsed, m);
        parsed
            .validate_against(BOARD_KIND_CURRENT, Some("board-0195a3f1abcd"), Some("msg"))
            .unwrap();

        // Additive unknown fields (including >u64 integers) are ignored during parsing.
        let additive = br#"{"format": 2, "kind": "board", "prefix": "msg", "workspace": "board-0195a3f1abcd", "extra": 99999999999999999999999999, "nested": {"ok": true}}
"#;
        assert_eq!(BoardManifest::parse(additive).unwrap(), m);
    }

    #[test]
    fn board_manifest_rejects_bad_formats_kinds_duplicates_and_mismatches() {
        assert_eq!(
            BoardManifest::parse(br#"{"format": 1, "workspace": "w"}"#),
            Err(BoardManifestError::UnsupportedFormat("1".to_owned()))
        );
        assert_eq!(
            BoardManifest::parse(
                br#"{"format": 3, "kind": "board", "prefix": "msg", "workspace": "board-1"}"#
            ),
            Err(BoardManifestError::UnsupportedFormat("3".to_owned()))
        );
        assert_eq!(
            BoardManifest::parse(b"\xff"),
            Err(BoardManifestError::Unreadable)
        );
        assert_eq!(
            BoardManifest::parse(
                br#"{"format": 2, "format": 2, "kind": "board", "prefix": "msg", "workspace": "board-1"}"#
            ),
            Err(BoardManifestError::Unreadable)
        );
        let draft = BoardManifest::with_kind(
            "board-1".to_owned(),
            "msg".to_owned(),
            BOARD_KIND_DRAFT.to_owned(),
        )
        .unwrap();
        assert_eq!(
            draft.validate_against(BOARD_KIND_CURRENT, None, None),
            Err(BoardManifestError::KindMismatch {
                found: BOARD_KIND_DRAFT.to_owned(),
                expected: BOARD_KIND_FROZEN.to_owned(),
            })
        );
        let frozen = BoardManifest::with_kind(
            "board-1".to_owned(),
            "msg".to_owned(),
            BOARD_KIND_FROZEN.to_owned(),
        )
        .unwrap();
        assert_eq!(
            frozen.validate_against(BOARD_KIND_DRAFT, None, None),
            Err(BoardManifestError::KindMismatch {
                found: BOARD_KIND_FROZEN.to_owned(),
                expected: BOARD_KIND_DRAFT.to_owned(),
            })
        );
        assert_eq!(
            frozen.validate_against(BOARD_KIND_FROZEN, Some("board-2"), None),
            Err(BoardManifestError::WorkspaceMismatch {
                found: "board-1".to_owned(),
                expected: "board-2".to_owned(),
            })
        );
        assert_eq!(
            frozen.validate_against(BOARD_KIND_FROZEN, Some("board-1"), Some("ops")),
            Err(BoardManifestError::PrefixMismatch {
                found: "msg".to_owned(),
                expected: "ops".to_owned(),
            })
        );
    }

    #[test]
    fn ref_and_prefix_grammars_match_contract() {
        for ok_ref in [
            DEFAULT_BOARD_REF,
            "refs/beads/board",
            "refs/beads/a",
            "refs/beads/team_01-ops",
            &format!("refs/beads/{}", "a".repeat(64)),
        ] {
            assert!(is_valid_board_ref(ok_ref), "{ok_ref}");
        }
        for bad_ref in [
            "",
            "refs/beads/",
            "refs/beads/journal",
            "refs/beads/remote",
            "refs/beads/fetch",
            "refs/beads/claims",
            "refs/beads/heads",
            "refs/beads/tags",
            "refs/beads/journal/extra",
            "refs/beads/nested/board",
            "refs/beads/has.dot",
            "refs/beads/Upper",
            "refs/beads/-dash",
            "refs/beads/_under",
            "refs/heads/board",
            &format!("refs/beads/{}", "a".repeat(65)),
        ] {
            assert!(!is_valid_board_ref(bad_ref), "{bad_ref}");
        }

        for ok_prefix in ["msg", "a", "b2", "team123456789012"] {
            assert!(is_valid_board_prefix(ok_prefix), "{ok_prefix}");
        }
        for bad_prefix in ["", "m", "1a", "Msg", "a-b", "a_b", "a.b", &"a".repeat(17)] {
            assert!(!is_valid_board_prefix(bad_prefix), "{bad_prefix}");
        }
    }

    #[test]
    fn workspace_alias_grammars_and_store_id_match_contract() {
        for ok_ws in ["board-0195a3f1abcd", "0", "a.b_c-1", &"a".repeat(64)] {
            assert!(is_valid_board_workspace(ok_ws), "{ok_ws}");
        }
        for bad_ws in [
            "",
            ".board",
            "-board",
            "_board",
            "Board",
            "a/b",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_board_workspace(bad_ws), "{bad_ws}");
        }

        for ok_alias in ["company", "team-1", "a.b_c", &"a".repeat(32)] {
            assert!(is_valid_board_alias(ok_alias), "{ok_alias}");
        }
        for bad_alias in [
            "",
            ".boards",
            "-alias",
            "_alias",
            "Company",
            "a/b",
            &"a".repeat(33),
        ] {
            assert!(!is_valid_board_alias(bad_alias), "{bad_alias}");
        }

        let id1 = board_store_id("refs/beads/board", "board-0195a3f1abcd");
        let id2 = board_store_id("refs/beads/board", "board-0195a3f1abcd");
        let id3 = board_store_id("refs/beads/board-draft", "board-0195a3f1abcd");
        assert_eq!(id1.len(), 16);
        assert!(id1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_eq!(id1, id2);
        assert_ne!(id1, id3);

        for ok_handle in [
            "a",
            "0",
            "georg",
            "claude-beadroll",
            "user.name_1",
            "trailing_",
            &"a".repeat(64),
        ] {
            assert!(is_valid_board_handle(ok_handle), "{ok_handle}");
        }
        for bad_handle in [
            "",
            "all",
            "Georg",
            "bad handle",
            "name-",
            "name.",
            "-lead",
            ".lead",
            "_lead",
            "a\nb",
            &"a".repeat(65),
        ] {
            assert!(!is_valid_board_handle(bad_handle), "{bad_handle}");
        }
    }
}
