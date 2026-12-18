use std::collections::BTreeSet;
use std::path::Path;

use beadroll_core::published::is_segment_file;

use super::{MAX_ARCHIVE_NAME_BYTES, RekeyManifest, is_valid_archive_name, is_valid_sha256_hex};
use crate::error::Error;

impl RekeyManifest {
    pub(in super::super) fn validate(&self, path: &Path) -> Result<(), Error> {
        if self.old_replica == self.new_replica {
            return Err(Error::Config(format!(
                "{}: rekey old_replica and new_replica must differ",
                path.display()
            )));
        }
        if self.binding_epoch == 0 {
            return Err(Error::Config(format!(
                "{}: rekey binding_epoch must be at least 1",
                path.display()
            )));
        }

        let mut seen_segments: BTreeSet<&str> = BTreeSet::new();
        for seg in &self.segments {
            if !is_segment_file(&seg.file)
                || seg.file.len() > MAX_ARCHIVE_NAME_BYTES
                || !is_valid_sha256_hex(&seg.sha256)
                || !seen_segments.insert(seg.file.as_str())
            {
                return Err(Error::Config(format!(
                    "{}: invalid or duplicate staged segment entry {:?}",
                    path.display(),
                    seg.file
                )));
            }
        }

        let mut seen_install: BTreeSet<&str> = BTreeSet::new();
        for seg in &self.install_old {
            let prior_valid = match (seg.prior_len, seg.prior_sha256.as_deref()) {
                (None, None) => true,
                (Some(_), Some(sha)) => is_valid_sha256_hex(sha),
                _ => false,
            };
            if !is_segment_file(&seg.file)
                || seg.file.len() > MAX_ARCHIVE_NAME_BYTES
                || !is_valid_sha256_hex(&seg.sha256)
                || !prior_valid
                || !seen_install.insert(seg.file.as_str())
            {
                return Err(Error::Config(format!(
                    "{}: invalid or duplicate staged old-replica segment entry {:?}",
                    path.display(),
                    seg.file
                )));
            }
        }

        let mut seen_old_archives: BTreeSet<&str> = BTreeSet::new();
        for q in &self.quarantine {
            if !is_valid_archive_name(&q.file)
                || !is_valid_sha256_hex(&q.sha256)
                || !seen_old_archives.insert(q.file.as_str())
            {
                return Err(Error::Config(format!(
                    "{}: invalid or duplicate staged quarantine entry {:?}",
                    path.display(),
                    q.file
                )));
            }
        }

        let mut seen_cleanup: BTreeSet<&str> = BTreeSet::new();
        for trunc in &self.truncate_old {
            if !is_segment_file(&trunc.file)
                || trunc.file.len() > MAX_ARCHIVE_NAME_BYTES
                || !is_valid_archive_name(&trunc.archive_name)
                || trunc.keep_len >= trunc.orig_len
                || !is_valid_sha256_hex(&trunc.keep_sha256)
                || !is_valid_sha256_hex(&trunc.archive_sha256)
                || !seen_cleanup.insert(trunc.file.as_str())
                || !seen_old_archives.insert(trunc.archive_name.as_str())
            {
                return Err(Error::Config(format!(
                    "{}: invalid, duplicate, or overlapping truncate_old entry {:?}",
                    path.display(),
                    trunc.file
                )));
            }
        }
        for rem in &self.remove_old {
            if !is_segment_file(&rem.file)
                || rem.file.len() > MAX_ARCHIVE_NAME_BYTES
                || !is_valid_archive_name(&rem.archive_name)
                || !is_valid_sha256_hex(&rem.archive_sha256)
                || !seen_cleanup.insert(rem.file.as_str())
                || !seen_old_archives.insert(rem.archive_name.as_str())
            {
                return Err(Error::Config(format!(
                    "{}: invalid, duplicate, or overlapping remove_old entry {:?}",
                    path.display(),
                    rem.file
                )));
            }
        }
        Ok(())
    }
}
