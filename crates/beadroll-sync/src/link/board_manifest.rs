use std::ffi::OsStr;

use beadroll_core::board::{BoardManifest, BoardManifestError};
use beadroll_core::json::Value;
use beadroll_core::published::MANIFEST;
use beadroll_git::{
    MAX_TAG_DEPTH, ObjectKind, Oid, ReadError, TreeListing, VerifiedObject, WalkError, root_tree,
    walk_tree_with_subtrees,
};

use super::board::BoardManifestPolicy;
use super::read::{BoundedBlob, allow_fallback};
use super::{Link, LinkKind};
use crate::error::Error;

const MAX_BOARD_MANIFEST_BYTES: usize = 256 * 1024;

impl Link<'_> {
    pub(crate) fn check_board_manifest(&mut self, tip: &Oid) -> Result<(), Error> {
        let policy = match &self.kind {
            LinkKind::Board(board) => board.policy.clone(),
            LinkKind::Tracker { .. } => return Ok(()),
        };
        self.verify_board_root_objects(tip)?;
        let (shown_ref, url) = (self.ref_name.clone(), self.url_text());
        let Some((manifest_oid, bytes)) = self.read_board_manifest(tip)? else {
            return Err(Error::ManifestMissing(format!(
                "{shown_ref} on {url} has no manifest; refusing to adopt it"
            )));
        };
        let validated = BoardManifest::parse(&bytes).and_then(|manifest| {
            match &policy {
                BoardManifestPolicy::Discover { expected_kind } => {
                    manifest.validate_against(expected_kind, None, None)?;
                }
                BoardManifestPolicy::Pinned {
                    kind,
                    workspace,
                    prefix,
                } => {
                    manifest.validate_against(kind, Some(workspace), Some(prefix))?;
                }
            }
            Ok(manifest)
        });
        let manifest = match validated {
            Ok(manifest) => manifest,
            Err(err) => {
                return Err(map_board_manifest_error(err, &shown_ref, &url));
            }
        };
        if let LinkKind::Board(board) = &mut self.kind {
            board.validated_manifest = Some((tip.clone(), manifest_oid, manifest));
        }
        Ok(())
    }

    pub(super) fn walk_board_tip(&mut self, tip: &Oid) -> Result<TreeListing, Error> {
        let mut oversized_subtree: Option<Oid> = None;
        let primary = root_tree(&mut self.helpers.objects, tip).and_then(|root| {
            walk_tree_with_subtrees(root, |oid, max_bytes| {
                let res = self.helpers.objects.get_bounded(oid, max_bytes);
                if matches!(res, Err(WalkError::TooLarge))
                    || matches!(&res, Ok(obj) if obj.data.len() > max_bytes)
                {
                    oversized_subtree = Some(oid.clone());
                }
                res
            })
        });
        match primary {
            Ok(listing) => return Ok(listing),
            Err(WalkError::Read(error)) => allow_fallback(error)?,
            Err(WalkError::MalformedCommit) => {}
            Err(WalkError::TooLarge) => {
                self.verify_board_oversized_on_walk(tip, oversized_subtree.as_ref())?;
                return Err(self.walk_error(tip, WalkError::TooLarge));
            }
            Err(error) => {
                return Err(self.walk_error(
                    tip,
                    error.map_read(|error| Error::GitError(error.to_string())),
                ));
            }
        }
        let root = match self.fallback_root_tree(tip) {
            Ok(root) => root,
            Err(WalkError::TooLarge) => {
                self.verify_board_oversized_root(tip)?;
                return Err(self.walk_error(tip, WalkError::TooLarge));
            }
            Err(error) => return Err(self.walk_error(tip, error)),
        };
        oversized_subtree = None;
        match walk_tree_with_subtrees(root, |oid, max_bytes| {
            let res = self.read_object_bounded(tip, oid, max_bytes);
            if matches!(res, Err(WalkError::TooLarge))
                || matches!(&res, Ok(obj) if obj.data.len() > max_bytes)
            {
                oversized_subtree = Some(oid.clone());
            }
            res
        }) {
            Ok(listing) => Ok(listing),
            Err(WalkError::TooLarge) => {
                self.verify_board_oversized_on_walk(tip, oversized_subtree.as_ref())?;
                Err(self.walk_error(tip, WalkError::TooLarge))
            }
            Err(error) => Err(self.walk_error(tip, error)),
        }
    }

    fn verify_board_oversized_on_walk(
        &mut self,
        tip: &Oid,
        subtree_oid: Option<&Oid>,
    ) -> Result<(), Error> {
        if let Some(oid) = subtree_oid {
            let verified = self.verify_board_oversized_object(oid)?;
            if verified.kind != ObjectKind::Tree {
                return Err(self.walk_error(
                    tip,
                    WalkError::NotTree {
                        kind: verified.kind,
                        oid: oid.clone(),
                    },
                ));
            }
            return Ok(());
        }
        self.verify_board_oversized_root(tip)
    }

    fn verify_board_root_objects(&mut self, tip: &Oid) -> Result<(), Error> {
        match root_tree(&mut self.helpers.objects, tip) {
            Ok(_) => return Ok(()),
            Err(WalkError::Read(error)) => allow_fallback(error)?,
            Err(WalkError::MalformedCommit) => {}
            Err(WalkError::TooLarge) => {
                self.verify_board_oversized_root(tip)?;
                return Err(self.walk_error(tip, WalkError::TooLarge));
            }
            Err(error) => {
                return Err(self.walk_error(
                    tip,
                    error.map_read(|error| Error::GitError(error.to_string())),
                ));
            }
        }
        let root = match self.fallback_root_tree(tip) {
            Ok(root) => root,
            Err(WalkError::TooLarge) => {
                self.verify_board_oversized_root(tip)?;
                return Err(self.walk_error(tip, WalkError::TooLarge));
            }
            Err(error) => return Err(self.walk_error(tip, error)),
        };
        if !root.matches_name() {
            return Err(self.damage(&format!(
                "{} {} does not hash to its name",
                root.kind, root.oid
            )));
        }
        if root.kind != ObjectKind::Tree {
            return Err(self.walk_error(
                tip,
                WalkError::NotTree {
                    kind: root.kind,
                    oid: root.oid,
                },
            ));
        }
        Ok(())
    }

    fn verify_board_oversized_object(&mut self, oid: &Oid) -> Result<VerifiedObject, Error> {
        match self.helpers.objects.verify_object_hash(oid) {
            Ok(verified) if verified.matches => Ok(verified),
            Ok(_) => Err(self.damage(&format!("object {oid} does not hash to its name"))),
            Err(ReadError::Cancelled) => Err(beadroll_store::Error::Cancelled.into()),
            Err(ReadError::Timeout) => Err(beadroll_store::Error::Timeout.into()),
            Err(ReadError::Missing | ReadError::Rejected | ReadError::BrokenSession) => {
                Err(self.damage(&format!("object {oid} in sync.git could not be verified")))
            }
        }
    }

    fn verify_board_oversized_root(&mut self, tip: &Oid) -> Result<(), Error> {
        let mut current = tip.clone();
        for _ in 0..=MAX_TAG_DEPTH {
            let verified = self.verify_board_oversized_object(&current)?;
            let first = std::str::from_utf8(&verified.first_line).ok();
            match verified.kind {
                ObjectKind::Tag => {
                    let Some(next) = first
                        .and_then(|line| line.strip_prefix("object "))
                        .and_then(Oid::parse)
                        .filter(|oid| oid.format() == current.format())
                    else {
                        return Ok(());
                    };
                    current = next;
                }
                ObjectKind::Commit => {
                    if let Some(tree_oid) = first
                        .and_then(|line| line.strip_prefix("tree "))
                        .and_then(Oid::parse)
                        .filter(|oid| oid.format() == current.format())
                    {
                        let tree_verified = self.verify_board_oversized_object(&tree_oid)?;
                        if tree_verified.kind != ObjectKind::Tree {
                            return Err(self.walk_error(
                                tip,
                                WalkError::NotTree {
                                    kind: tree_verified.kind,
                                    oid: tree_oid,
                                },
                            ));
                        }
                    }
                    return Ok(());
                }
                ObjectKind::Tree | ObjectKind::Blob => {
                    return Err(self.walk_error(
                        tip,
                        WalkError::NotCommit {
                            kind: verified.kind,
                        },
                    ));
                }
            }
        }
        Ok(())
    }

    fn read_board_manifest(&mut self, tip: &Oid) -> Result<Option<(Oid, Vec<u8>)>, Error> {
        let name = format!("{tip}:{MANIFEST}");
        let oid = match self.helpers.objects.header(&name) {
            Ok(header) if header.kind == ObjectKind::Blob => Some(header.oid),
            Ok(header) => {
                if let Some(expected_oid) = self.fallback_manifest_blob_oid(tip, &name)? {
                    if expected_oid == header.oid {
                        let _ = self.verify_board_oversized_object(&expected_oid)?;
                        return Err(self.remote_tree_damaged(
                            tip,
                            &format!(
                                "references {} object {expected_oid} as {MANIFEST} blob",
                                header.kind
                            ),
                        ));
                    }
                    return Err(self.damage(&format!(
                        "{MANIFEST} is a blob ({expected_oid}) in tree {tip}, but {} is {}",
                        header.oid, header.kind
                    )));
                }
                None
            }
            Err(error) => {
                allow_fallback(error)?;
                self.fallback_manifest_blob_oid(tip, &name)?
            }
        };
        let Some(oid) = oid else {
            return Ok(None);
        };
        match self.blob_bounded(tip, &oid, MAX_BOARD_MANIFEST_BYTES)? {
            BoundedBlob::Bytes(bytes) => Ok(Some((oid, bytes))),
            BoundedBlob::TooLarge => {
                let _ = self.verify_board_oversized_object(&oid)?;
                Err(Error::ManifestMissing(format!(
                    "{} on {} has an oversized manifest",
                    self.ref_name,
                    self.url_text()
                )))
            }
        }
    }

    fn fallback_manifest_blob_oid(&self, tip: &Oid, name: &str) -> Result<Option<Oid>, Error> {
        let args = [
            OsStr::new("ls-tree"),
            OsStr::new("-z"),
            OsStr::new("--full-tree"),
            tip.as_ref(),
            OsStr::new("--"),
            OsStr::new(MANIFEST),
        ];
        let ls = self.run(&args)?;
        if !ls.success() {
            if ls.killed() {
                return Err(ls.failed(&args).into());
            }
            return match self.lost(tip, Some(name), &ls)? {
                Some(lost) => Err(self.damage(&lost)),
                None => Err(ls.failed(&args).into()),
            };
        }
        if ls.stdout.is_empty() {
            return Ok(None);
        }
        let first = ls.stdout.split(|&b| b == 0).next().unwrap_or_default();
        let Some(tab) = first.iter().position(|&b| b == b'\t') else {
            return Err(self.damage("git ls-tree returned a malformed entry for manifest.json"));
        };
        let meta = std::str::from_utf8(&first[..tab])
            .map_err(|_| self.damage("git ls-tree returned non-UTF-8 metadata"))?;
        let mut parts = meta.split(' ');
        let _mode = parts.next();
        let kind = parts.next().unwrap_or_default();
        let oid_str = parts.next().unwrap_or_default();
        if kind != "blob" {
            return Ok(None);
        }
        Ok(Some(Self::parse_oid(oid_str)?))
    }
}

fn map_board_manifest_error(error: BoardManifestError, shown_ref: &str, url: &str) -> Error {
    match error {
        BoardManifestError::UnsupportedFormat(version) => Error::FormatUnsupported(format!(
            "{shown_ref} on {url} uses unsupported board format {version}"
        )),
        BoardManifestError::KindMismatch { found, expected } => Error::FormatUnsupported(format!(
            "{shown_ref} on {url} has board kind {found:?}, expected {expected:?}"
        )),
        BoardManifestError::WorkspaceMismatch { found, expected } => Error::WorkspaceMismatch {
            message: format!(
                "{shown_ref} on {url} belongs to board workspace {found:?}, expected {expected:?}"
            ),
            found: Value::from(found),
            adopt_eligible: false,
        },
        BoardManifestError::PrefixMismatch { found, expected } => Error::WorkspaceMismatch {
            message: format!(
                "{shown_ref} on {url} uses board prefix {found:?}, expected {expected:?}"
            ),
            found: Value::from(found),
            adopt_eligible: false,
        },
        BoardManifestError::Unreadable
        | BoardManifestError::InvalidWorkspace(_)
        | BoardManifestError::InvalidPrefix(_) => Error::ManifestMissing(format!(
            "{shown_ref} on {url} has an unreadable or invalid board manifest: {error}"
        )),
    }
}
