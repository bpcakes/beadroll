use crate::code::Code;
use crate::event::FORMAT;
use crate::id::ReplicaId;
use crate::journal::{Journal, JournalOrder};
use crate::json::{self, Value};
use crate::text::{is_ascii_digits, repr, str_of};

pub const MANIFEST: &str = "manifest.json";

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum ManifestError {
    #[error("unreadable manifest")]
    Unreadable,
    #[error("manifest belongs to workspace {}", str_of(.0))]
    WorkspaceMismatch(Value),
    #[error("unsupported format {0}")]
    Format(String),
}

pub fn validate_manifest(bytes: &[u8], expected: &str) -> Result<(), ManifestError> {
    let parsed = json::parse(bytes).map_err(|_| ManifestError::Unreadable)?;
    let Value::Object(mut members) = parsed.value else {
        return Err(ManifestError::Unreadable);
    };
    let found = members.swap_remove("workspace").unwrap_or(Value::Null);
    if found.as_str() != Some(expected) {
        return Err(ManifestError::WorkspaceMismatch(found));
    }
    let format = members.get("format").unwrap_or(&Value::Null);
    if format.as_i64() != Some(FORMAT) {
        return Err(ManifestError::Format(repr(format)));
    }
    Ok(())
}

pub fn manifest_is_format_one(bytes: &[u8]) -> bool {
    let Ok(parsed) = json::parse(bytes) else {
        return false;
    };
    let Value::Object(members) = parsed.value else {
        return false;
    };
    members.get("format").and_then(Value::as_i64) == Some(FORMAT)
}

#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum TreeError {
    #[error("the published journal has no manifest; refusing to adopt it")]
    NoManifest,
    #[error("the published journal has an unreadable manifest")]
    UnreadableManifest,
    #[error("the published journal belongs to workspace {found}, not {expected}")]
    WorkspaceMismatch { found: String, expected: String },
    #[error(
        "the published journal is in format {0}; this version of bead reads format 1 only and will not rewrite it"
    )]
    Format(String),
}

impl TreeError {
    pub fn code(&self) -> Code {
        match self {
            TreeError::NoManifest | TreeError::UnreadableManifest => Code::ManifestMissing,
            TreeError::WorkspaceMismatch { .. } => Code::WorkspaceMismatch,
            TreeError::Format(_) => Code::FormatUnsupported,
        }
    }
}

pub fn is_segment_file(name: &str) -> bool {
    name.strip_suffix(".jsonl").is_some_and(is_ascii_digits)
}

pub fn is_attempt_file(name: &str) -> bool {
    name.strip_suffix(".json").is_some_and(|stem| {
        !stem.is_empty()
            && stem
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-'))
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JournalEntryPath<'a, R = ReplicaId> {
    pub replica: R,
    pub kind: JournalOrder,
    pub file: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JournalPath<'a> {
    Canonical(JournalEntryPath<'a>),
    Legacy(JournalEntryPath<'a, &'a str>),
}

impl<'a> JournalPath<'a> {
    pub fn parse(path: &'a str) -> Option<Self> {
        let rest = path.strip_prefix("events/")?;
        let (replica, name) = rest.split_once('/')?;
        if replica.is_empty() || matches!(replica, "." | "..") {
            return None;
        }
        let (kind, file, canonical_file) = match name.split_once('/') {
            Some(("claims", file)) => {
                if file.contains('/')
                    || matches!(file, "." | "..")
                    || !file
                        .strip_suffix(".json")
                        .is_some_and(|stem| !stem.is_empty())
                {
                    return None;
                }
                (JournalOrder::Attempt, file, is_attempt_file(file))
            }
            Some(_) => return None,
            None => {
                if matches!(name, "." | "..")
                    || !name
                        .strip_suffix(".jsonl")
                        .is_some_and(|stem| !stem.is_empty())
                {
                    return None;
                }
                (JournalOrder::Sequenced, name, is_segment_file(name))
            }
        };
        Some(match ReplicaId::parse(replica) {
            Some(replica) if canonical_file => Self::Canonical(JournalEntryPath {
                replica,
                kind,
                file,
            }),
            _ => Self::Legacy(JournalEntryPath {
                replica,
                kind,
                file,
            }),
        })
    }

    pub fn canonical(path: &'a str) -> Option<JournalEntryPath<'a>> {
        match Self::parse(path)? {
            Self::Canonical(entry) => Some(entry),
            Self::Legacy(_) => None,
        }
    }

    pub fn legacy(path: &'a str) -> Option<JournalEntryPath<'a, &'a str>> {
        match Self::parse(path)? {
            Self::Legacy(entry) => Some(entry),
            Self::Canonical(_) => None,
        }
    }

    pub fn is_canonical_segment(path: &'a str) -> bool {
        matches!(
            Self::canonical(path),
            Some(JournalEntryPath {
                kind: JournalOrder::Sequenced,
                ..
            })
        )
    }

    pub fn is_canonical_attempt(path: &'a str) -> bool {
        matches!(
            Self::canonical(path),
            Some(JournalEntryPath {
                kind: JournalOrder::Attempt,
                ..
            })
        )
    }
}

#[derive(Clone, Debug)]
struct JournalFile {
    path: String,
    replica: ReplicaId,
    kind: JournalOrder,
    bytes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub struct Tree {
    workspace: String,
    files: Vec<JournalFile>,
}

impl Tree {
    pub fn read(
        entries: impl IntoIterator<Item = (String, Vec<u8>)>,
        expected: &str,
    ) -> Result<Tree, TreeError> {
        let mut manifest = None;
        let mut files = Vec::new();
        for (path, bytes) in entries {
            if path == MANIFEST {
                manifest = Some(bytes);
            } else if let Some(entry) = JournalPath::canonical(&path) {
                let replica = entry.replica;
                let kind = entry.kind;
                files.push(JournalFile {
                    path,
                    replica,
                    kind,
                    bytes,
                });
            }
        }
        let manifest = manifest.ok_or(TreeError::NoManifest)?;
        validate_manifest(&manifest, expected).map_err(|error| match error {
            ManifestError::Unreadable => TreeError::UnreadableManifest,
            ManifestError::WorkspaceMismatch(found) => TreeError::WorkspaceMismatch {
                found: str_of(&found),
                expected: expected.to_owned(),
            },
            ManifestError::Format(format) => TreeError::Format(format),
        })?;
        files.sort_by(|a, b| (a.kind, &a.replica, &a.path).cmp(&(b.kind, &b.replica, &b.path)));
        Ok(Tree {
            workspace: expected.to_owned(),
            files,
        })
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn snapshot(&self) -> Result<crate::snapshot::Snapshot, crate::state::KeySpace> {
        crate::snapshot::Snapshot::from_journal(self.journal())
    }

    pub fn journal(&self) -> Journal {
        let mut journal = Journal::new();
        for file in &self.files {
            match file.kind {
                JournalOrder::Attempt => {
                    journal.add_attempt(&file.bytes, file.replica.as_str(), &file.path)
                }
                JournalOrder::Sequenced => {
                    journal.add_segment(&file.bytes, file.replica.as_str(), &file.path)
                }
            }
        }
        journal.settle();
        journal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WORKSPACE: &str = "01a11621-e285-7398-ab1c-b9af4864eaa2";

    fn manifest(text: &str) -> (String, Vec<u8>) {
        ("manifest.json".into(), text.as_bytes().to_vec())
    }

    fn entries(manifest_text: &str) -> Vec<(String, Vec<u8>)> {
        vec![manifest(manifest_text)]
    }

    fn refusal(entries: Vec<(String, Vec<u8>)>) -> TreeError {
        Tree::read(entries, WORKSPACE).err().unwrap()
    }

    #[test]
    fn a_manifest_is_read_as_link_fetch_reads_it() {
        let good = format!("{{\"format\": 1, \"workspace\": \"{WORKSPACE}\"}}\n");
        assert_eq!(
            Tree::read(entries(&good), WORKSPACE).unwrap().workspace(),
            WORKSPACE
        );
        assert_eq!(refusal(Vec::new()), TreeError::NoManifest);
        for unreadable in ["", "[1]", "{\"format\": NaN}", "{", "\"x\""] {
            assert_eq!(
                refusal(entries(unreadable)),
                TreeError::UnreadableManifest,
                "{unreadable}"
            );
        }
        let other = refusal(entries("{\"format\": 1, \"workspace\": \"elsewhere\"}"));
        assert_eq!(other.code(), Code::WorkspaceMismatch);
        assert_eq!(
            refusal(entries("{\"format\": 1}")).code(),
            Code::WorkspaceMismatch
        );
        for (format, shown) in [
            ("true", "True"),
            ("1.0", "1.0"),
            ("\"1\"", "'1'"),
            ("2", "2"),
            ("null", "None"),
        ] {
            let text = format!("{{\"format\": {format}, \"workspace\": \"{WORKSPACE}\"}}");
            assert_eq!(
                refusal(entries(&text)),
                TreeError::Format(shown.into()),
                "{format}"
            );
        }
        let missing = format!("{{\"workspace\": \"{WORKSPACE}\"}}");
        assert_eq!(refusal(entries(&missing)).code(), Code::FormatUnsupported);
    }

    #[test]
    fn manifest_preserves_the_workspace_value_and_checks_it_before_the_format() {
        for found in [
            Value::from(false),
            Value::from(1),
            Value::Null,
            Value::from("other"),
        ] {
            let shown = json::write(&found, json::Format::COMPACT).unwrap();
            let text = format!(r#"{{"workspace":{shown},"format":2}}"#);
            assert_eq!(
                validate_manifest(text.as_bytes(), WORKSPACE),
                Err(ManifestError::WorkspaceMismatch(found.clone()))
            );
            assert_eq!(
                refusal(entries(&text)),
                TreeError::WorkspaceMismatch {
                    found: str_of(&found),
                    expected: WORKSPACE.to_owned(),
                }
            );
        }
    }

    #[test]
    fn the_journal_is_read_as_load_journal_reads_a_store() {
        let id = |n: u64| format!("019a5555-5555-7000-8000-{n:012x}");
        let line = |n: u64, replica: &str, deps: &str| {
            format!(
                "{{\"v\":1,\"id\":\"{}\",\"replica\":\"{replica}\",\"deps\":[{deps}],\"op\":\"comment\",\"data\":{{}}}}\n",
                id(n)
            )
        };
        let mut files = vec![
            manifest(&format!(
                "{{\"format\": 1, \"workspace\": \"{WORKSPACE}\"}}"
            )),
            (
                "events/bbbb0002/000001.jsonl".into(),
                line(3, "bbbb0002", "").into_bytes(),
            ),
            (
                "events/aaaa0001/000002.jsonl".into(),
                format!("{}{{\"torn", line(2, "aaaa0001", &format!("\"{}\"", id(1)))).into_bytes(),
            ),
            (
                "events/aaaa0001/000001.jsonl".into(),
                line(1, "aaaa0001", "").into_bytes(),
            ),
            (
                "events/aaaa0001/claims/019a5555-5555-7000-8000-000000000009.json".into(),
                line(9, "aaaa0001", "").into_bytes(),
            ),
        ];
        for path in [
            "events/aaaa0001/\u{661}.jsonl",
            "events/aaaa0001/claims/ABC.json",
            "events/aaaa0001/x/1.jsonl",
            "events/a/000001.jsonl",
            "events/../000001.jsonl",
            "events/./000001.jsonl",
            "events/AAAA0001/000001.jsonl",
            "events/bad\nname/000001.jsonl",
            "events/arbitrary/claims/019a5555-5555-7000-8000-000000000007.json",
            "notes.jsonl",
        ] {
            files.push((path.into(), line(7, "aaaa0001", "").into_bytes()));
        }
        let tree = Tree::read(files, WORKSPACE).unwrap();
        let mut journal = tree.journal();
        let journal = journal.settled_view();
        let order: Vec<String> = journal
            .order()
            .get("aaaa0001")
            .unwrap()
            .iter()
            .map(ToString::to_string)
            .collect();
        assert_eq!(order, [id(1), id(2)]);
        assert!(journal.events().keys().any(|e| e.to_string() == id(9)));
        assert!(!journal.events().keys().any(|e| e.to_string() == id(7)));
        let invalid = journal.invalid();
        assert!(invalid.is_empty(), "{invalid:?}");
    }

    #[test]
    fn journal_path_parses_canonical_and_legacy_entries_and_rejects_traversal() {
        assert_eq!(
            JournalPath::parse("events/aaaa0001/000001.jsonl"),
            Some(JournalPath::Canonical(JournalEntryPath {
                replica: ReplicaId::parse("aaaa0001").unwrap(),
                kind: JournalOrder::Sequenced,
                file: "000001.jsonl",
            }))
        );
        assert_eq!(
            JournalPath::parse("events/aaaa0001/claims/019a5555-5555-7000-8000-000000000009.json"),
            Some(JournalPath::Canonical(JournalEntryPath {
                replica: ReplicaId::parse("aaaa0001").unwrap(),
                kind: JournalOrder::Attempt,
                file: "019a5555-5555-7000-8000-000000000009.json",
            }))
        );
        assert_eq!(
            JournalPath::legacy("events/legacy-box/000001.jsonl"),
            Some(JournalEntryPath {
                replica: "legacy-box",
                kind: JournalOrder::Sequenced,
                file: "000001.jsonl",
            })
        );
        assert_eq!(
            JournalPath::legacy("events/0000AB01/claims/019a5555-5555-7000-8000-000000000009.json"),
            Some(JournalEntryPath {
                replica: "0000AB01",
                kind: JournalOrder::Attempt,
                file: "019a5555-5555-7000-8000-000000000009.json",
            })
        );
        assert_eq!(
            JournalPath::legacy("events/legacy-box/notes.jsonl"),
            Some(JournalEntryPath {
                replica: "legacy-box",
                kind: JournalOrder::Sequenced,
                file: "notes.jsonl",
            })
        );
        assert_eq!(
            JournalPath::legacy("events/legacy-box/claims/UPPER.json"),
            Some(JournalEntryPath {
                replica: "legacy-box",
                kind: JournalOrder::Attempt,
                file: "UPPER.json",
            })
        );
        assert_eq!(
            JournalPath::legacy("events/aaaa0001/notes.jsonl"),
            Some(JournalEntryPath {
                replica: "aaaa0001",
                kind: JournalOrder::Sequenced,
                file: "notes.jsonl",
            })
        );
        for rejected in [
            "events//000001.jsonl",
            "events/./000001.jsonl",
            "events/../000001.jsonl",
            "events/../claims/019a5555-5555-7000-8000-000000000009.json",
            "events/legacy-box/.jsonl",
            "events/legacy-box/claims/.json",
            "events/legacy-box/claims/sub/a.json",
            "events/legacy-box/notes.txt",
            "manifest.json",
        ] {
            assert_eq!(JournalPath::parse(rejected), None, "{rejected}");
        }
        for canonical in [
            "events/aaaa0001/000001.jsonl",
            "events/aaaa0001/claims/019a5555-5555-7000-8000-000000000009.json",
        ] {
            assert_eq!(JournalPath::legacy(canonical), None, "{canonical}");
        }

        let missing = "019a5555-5555-7000-8000-000000000001";
        let present = "019a5555-5555-7000-8000-000000000002";
        let child = "019a5555-5555-7000-8000-000000000003";
        let seg = format!(
            "{{\"v\":1,\"id\":\"{present}\",\"replica\":\"aaaa0001\",\"deps\":[],\"op\":\"comment\",\"data\":{{}}}}\n\
             {{\"v\":1,\"id\":\"{child}\",\"replica\":\"aaaa0001\",\"deps\":[\"{present}\",\"{missing}\"],\"op\":\"comment\",\"data\":{{}}}}\n"
        );
        let mut journal = Journal::new();
        journal.add_segment(seg.as_bytes(), "aaaa0001", "events/aaaa0001/000001.jsonl");
        let unresolved = journal.settled_view().unresolved_deps();
        assert_eq!(
            unresolved
                .into_iter()
                .map(|id| id.to_string())
                .collect::<Vec<_>>(),
            [missing]
        );
    }
}
