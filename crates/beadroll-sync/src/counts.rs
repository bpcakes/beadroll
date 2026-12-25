use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use beadroll_core::json::{Int, Object, Value};
use beadroll_core::metadata::{Counts, Metadata};
use beadroll_core::published::JournalPath;
use beadroll_store::{
    Endpoint, Error as StoreError, Memo, MetadataRead, Workspace, claim_files, layout,
    published_to_checked, relative, relative_name, segment_files,
};

use crate::error::Error;

pub(crate) trait Baseline {
    fn segment_count(&self, name: &str) -> Result<Int, Error>;
    fn has_claim(&self, name: &str) -> bool;
    fn segment_overflow(&self) -> Error;
    fn claim_overflow(&self) -> Error;
}

impl Baseline for HashMap<String, usize> {
    fn segment_count(&self, name: &str) -> Result<Int, Error> {
        Ok(Int::from(self.get(name).copied().unwrap_or(0) as i64))
    }

    fn has_claim(&self, name: &str) -> bool {
        self.contains_key(name)
    }

    fn segment_overflow(&self) -> Error {
        Error::Validation(
            "the remote counts put the unpublished count beyond what bead counts".to_owned(),
        )
    }

    fn claim_overflow(&self) -> Error {
        Error::Validation(
            "the attempt files put the unpublished count beyond what bead counts".to_owned(),
        )
    }
}

struct Stored<'a> {
    ws: &'a Workspace,
    counts: &'a Counts,
}

impl Stored<'_> {
    fn unreadable(&self, what: String) -> Error {
        Error::Store(beadroll_store::Error::io_message(format!(
            "{}: {what}; repair it, or run `bead sync`",
            self.ws.dir.join(layout::META).display()
        )))
    }
}

impl Baseline for Stored<'_> {
    fn segment_count(&self, name: &str) -> Result<Int, Error> {
        self.counts.count(name).ok_or_else(|| {
            self.unreadable(format!("the published count of {name} is not a number"))
        })
    }

    fn has_claim(&self, name: &str) -> bool {
        self.counts.contains_key(name)
    }

    fn segment_overflow(&self) -> Error {
        self.unreadable(
            "the published counts put the unpublished count beyond what bead counts".to_owned(),
        )
    }

    fn claim_overflow(&self) -> Error {
        self.unreadable(
            "the attempt files put the unpublished count beyond what bead counts".to_owned(),
        )
    }
}

fn segment_stream(ws: &Workspace) -> Result<impl Iterator<Item = (PathBuf, String)> + '_, Error> {
    Ok(segment_files(ws)?.into_iter().filter_map(|path| {
        let name = relative(ws, &path);
        JournalPath::is_canonical_segment(&name).then_some((path, name))
    }))
}

pub(crate) fn unpublished_against(
    ws: &Workspace,
    segments: impl IntoIterator<Item = (PathBuf, String)>,
    memo: &mut Memo,
    baseline: &impl Baseline,
) -> Result<Int, Error> {
    let zero = Int::from(0);
    let mut count = Int::from(0);
    for (path, name) in segments {
        let lines = Int::from(memo.lines(&name, &path)? as i64);
        let known = baseline.segment_count(&name)?;
        let behind = lines
            .sub(&known)
            .ok_or_else(|| baseline.segment_overflow())?;
        if behind > zero {
            count = count
                .add(&behind)
                .ok_or_else(|| baseline.segment_overflow())?;
        }
    }
    for path in claim_files(ws)?.iter() {
        let name = relative_name(ws, path);
        if JournalPath::is_canonical_attempt(&name) && !baseline.has_claim(&name) {
            count = count
                .add(&Int::from(1))
                .ok_or_else(|| baseline.claim_overflow())?;
        }
    }
    Ok(count)
}

pub(crate) fn unpublished_with_remote(
    ws: &Workspace,
    memo: &mut Memo,
    remote_counts: &HashMap<String, usize>,
) -> Result<i64, Error> {
    let count = unpublished_against(ws, segment_stream(ws)?, memo, remote_counts)?;
    Ok(count.as_i64().unwrap_or(i64::MAX))
}

/// What a version comes to that holds all that the store does, and the attempt sent with it.
pub(crate) fn published_counts(
    ws: &Workspace,
    memo: &mut Memo,
    sent: Option<&Path>,
) -> Result<Object, Error> {
    let mut counts = Object::new();
    for (path, name) in segment_stream(ws)? {
        let lines = memo.lines(&name, &path)? as i64;
        counts.insert(name, Value::from(lines));
    }
    let recorded = claim_files(ws)?;
    let mut claims: Vec<&Path> = recorded.iter().map(PathBuf::as_path).chain(sent).collect();
    claims.sort();
    for path in claims {
        let name = relative(ws, path);
        if JournalPath::is_canonical_attempt(&name) {
            counts.insert(name, Value::from(1));
        }
    }
    Ok(counts)
}

pub(crate) fn remote_published_counts(counts: &HashMap<String, usize>) -> Object {
    let mut sorted: Vec<(&str, usize)> = counts.iter().map(|(k, &v)| (k.as_str(), v)).collect();
    sorted.sort_unstable_by(|&(a, _), &(b, _)| {
        a.ends_with(".json")
            .cmp(&b.ends_with(".json"))
            .then_with(|| a.split('/').cmp(b.split('/')))
    });
    let mut published = Object::new();
    for (name, held) in sorted {
        published.insert(name.to_owned(), Value::from(held as i64));
    }
    published
}

pub fn unpublished_count(ws: &Workspace) -> Result<Option<Int>, Error> {
    let endpoint = match ws.endpoint(None) {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => return Ok(None),
        Err(error @ (StoreError::Cancelled | StoreError::Timeout)) => return Err(error.into()),
        Err(_) => return Ok(None),
    };
    let meta = ws.metadata(MetadataRead::Lenient)?;
    unpublished_count_from(ws, &endpoint, &meta)
}

pub fn unpublished_count_strict(ws: &Workspace) -> Result<Option<Int>, Error> {
    let Some(endpoint) = ws.endpoint(None)? else {
        return Ok(None);
    };
    let meta = ws.metadata(MetadataRead::Strict)?;
    unpublished_count_from(ws, &endpoint, &meta)
}

pub fn unpublished_count_from(
    ws: &Workspace,
    endpoint: &Endpoint,
    meta: &Metadata,
) -> Result<Option<Int>, Error> {
    let none = Counts::default();
    let elsewhere = match meta.value("published_to") {
        Some(to) => *to != published_to_checked(ws, endpoint)?,
        None => false,
    };
    let published = match meta.published() {
        Some(_) if elsewhere => &none,
        Some(published) => published,
        _ if meta.value("last_sync").is_some_and(Value::truthy) => return Ok(None),
        _ => &none,
    };
    let segments: Vec<(PathBuf, String)> = segment_stream(ws)?.collect();
    let mut memo = {
        let names: HashSet<&str> = segments.iter().map(|(_, name)| name.as_str()).collect();
        Memo::load_only(ws, &|name| name.ends_with(".jsonl") && names.contains(name))
    };
    let baseline = Stored {
        ws,
        counts: published,
    };
    unpublished_against(ws, segments, &mut memo, &baseline).map(Some)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::ffi::OsString;
    use std::sync::Arc;

    use beadroll_core::json::{Int, Object, Value};
    use beadroll_core::metadata::Metadata;
    use beadroll_git::{Cancel, Deadline};
    use beadroll_store::{Endpoint, Memo, MetadataRead, NonEmptyUrl, Workspace, layout};
    use beadroll_test_support::{Sandbox, built_bead};

    use super::{
        Error, StoreError, Stored, published_counts, segment_stream, unpublished_against,
        unpublished_count, unpublished_count_from, unpublished_with_remote,
    };
    use crate::testing::store;

    #[test]
    fn remote_and_stored_baselines_count_segments_and_claims_identically() {
        let sandbox = Sandbox::new(built_bead());
        let ws = store(&sandbox, "counts-shared");
        let machine = ws.events_dir.join("aaaa0001");
        let claims = machine.join(layout::CLAIMS);
        std::fs::create_dir_all(&claims).unwrap();
        std::fs::write(machine.join("000001.jsonl"), "{}\n{}\n{}\n").unwrap();
        std::fs::write(
            claims.join("0190a8a2-5e9a-7000-8000-000000000001.json"),
            "{}\n",
        )
        .unwrap();
        std::fs::write(
            claims.join("0190a8a2-5e9a-7000-8000-000000000002.json"),
            "{}\n",
        )
        .unwrap();

        let seg = "events/aaaa0001/000001.jsonl";
        let known_claim = "events/aaaa0001/claims/0190a8a2-5e9a-7000-8000-000000000001.json";
        let remote = HashMap::from([(seg.to_owned(), 1usize), (known_claim.to_owned(), 1usize)]);
        let mut published = Object::new();
        published.insert(seg.into(), Value::from(1));
        published.insert(known_claim.into(), Value::from(1));
        let mut meta = Object::new();
        meta.insert("published".into(), Value::from(published));
        let meta = Metadata::from_object(meta);
        let stored = Stored {
            ws: &ws,
            counts: meta.published().unwrap(),
        };

        let mut memo = Memo::load(&ws);
        let from_remote = unpublished_with_remote(&ws, &mut memo, &remote).unwrap();
        let from_stored =
            unpublished_against(&ws, segment_stream(&ws).unwrap(), &mut memo, &stored).unwrap();
        assert_eq!(from_remote, 3);
        assert_eq!(from_stored, Int::from(3));
    }

    #[test]
    fn counts_skip_non_canonical_machine_folders_and_file_names() {
        let sandbox = Sandbox::new(built_bead());
        let ws = store(&sandbox, "counts-filtered");
        let valid = ws.events_dir.join("aaaa0001");
        std::fs::create_dir_all(valid.join(layout::CLAIMS)).unwrap();
        std::fs::write(valid.join("000001.jsonl"), "{}\n{}\n").unwrap();
        std::fs::write(valid.join("notes.jsonl"), "{}\n{}\n{}\n").unwrap();
        std::fs::write(
            valid
                .join(layout::CLAIMS)
                .join("0190a8a2-5e9a-7000-8000-000000000001.json"),
            "{}\n",
        )
        .unwrap();
        std::fs::write(valid.join(layout::CLAIMS).join("UPPER.json"), "{}\n").unwrap();

        for bogus in ["arbitrary-name", "0000AB01", "bad\nname"] {
            let folder = ws.events_dir.join(bogus);
            std::fs::create_dir_all(folder.join(layout::CLAIMS)).unwrap();
            std::fs::write(folder.join("000001.jsonl"), "{}\n{}\n{}\n").unwrap();
            std::fs::write(
                folder
                    .join(layout::CLAIMS)
                    .join("0190a8a2-5e9a-7000-8000-000000000002.json"),
                "{}\n",
            )
            .unwrap();
        }

        let mut memo = Memo::load(&ws);
        let empty = HashMap::new();
        assert_eq!(unpublished_with_remote(&ws, &mut memo, &empty).unwrap(), 3);
        let counts = published_counts(&ws, &mut memo, None).unwrap();
        let keys: Vec<&str> = counts.keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "events/aaaa0001/000001.jsonl",
                "events/aaaa0001/claims/0190a8a2-5e9a-7000-8000-000000000001.json",
            ]
        );

        let sent = "events/aaaa0001/claims/0190a8a2-5e9a-7000-8000-000000000000.json";
        let with_sent = published_counts(&ws, &mut memo, Some(&ws.dir.join(sent))).unwrap();
        let with_sent: Vec<&str> = with_sent.keys().map(String::as_str).collect();
        assert_eq!(with_sent, [keys[0], sent, keys[1]]);
    }

    #[test]
    fn unpublished_count_propagates_cancellation_instead_of_misanchoring_destination() {
        let sandbox = Sandbox::new(built_bead());
        let ws = store(&sandbox, "counts-cancel");
        ws.save_meta(&[
            ("published", Value::from(Object::new())),
            ("published_to", Value::from("/repo/origin.git")),
        ])
        .unwrap();
        let meta = ws.metadata(MetadataRead::Strict).unwrap();
        let cancel = Arc::new(Cancel::new().unwrap());
        cancel.cancel();
        let mut settings = (*ws.settings).clone();
        settings.git = settings.git.with_deadline(Deadline::Never, cancel);
        let cancelled_ws = Workspace::new(
            Arc::new(settings),
            &ws.id,
            ws.name.clone(),
            Some(OsString::from("../origin.git")),
            ws.config.clone(),
        )
        .unwrap();
        let endpoint = Endpoint {
            url: NonEmptyUrl::new("../origin.git").unwrap(),
            own_push_url: false,
            name: Some(OsString::from("origin")),
        };
        assert_eq!(
            unpublished_count_from(&cancelled_ws, &endpoint, &meta),
            Err(Error::Store(StoreError::Cancelled))
        );
        assert_eq!(
            unpublished_count(&cancelled_ws),
            Err(Error::Store(StoreError::Cancelled))
        );
    }
}
