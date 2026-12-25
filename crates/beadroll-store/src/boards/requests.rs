use beadroll_core::board::{ActionableTag, BoardProjection, BoardThread};
use beadroll_core::id::EventId;
use sha2::{Digest as _, Sha256};

use super::{BoardBinding, BoardIdentity, BoardStore};
use crate::{Error, FileKey};

pub struct BoardRequestScope(Sha256);
pub struct BoardRequestTokens(Sha256);

impl BoardRequestScope {
    /// Check the atomic registry file without reversing registry and store lock order.
    pub fn still_selected(
        store: &BoardStore,
        selected_key: Option<FileKey>,
    ) -> Result<bool, Error> {
        let root = super::boards_root(&store.workspace().settings)?;
        let dir_fd = super::dir_io::open_existing_dir_nofollow(&root)?;
        let name = crate::layout::BOARD_REGISTRY;
        let (_, meta) = crate::fs::open_regular_at(dir_fd, name, "board registry")
            .map_err(|err| beadroll_git::IoError::at(&err, root.join(name)))?;
        Ok(selected_key.is_some() && selected_key == FileKey::of_meta(&meta))
    }

    pub fn new(
        store: &BoardStore,
        selected_key: Option<FileKey>,
        alias: &str,
        binding: &BoardBinding,
        identity: &BoardIdentity,
    ) -> Result<Self, Error> {
        // Bind to the registry that selected this board, even if a rejoin
        // has already expired the review while the snapshot was loading.
        let settings = &store.workspace().settings;
        let key = selected_key
            .ok_or_else(|| Error::Config("missing board registry selection".to_owned()))?;

        let mut hash = Sha256::new();
        hash.update(b"bead board request v1");
        hash.update(key.bytes());
        hash.update(binding.binding_epoch.to_be_bytes());
        for field in [
            alias,
            &binding.workspace,
            &binding.ref_name,
            &binding.generation,
            binding.replica.as_str(),
            identity.caller.key(),
            &identity.actor.name,
            identity.actor.agent.as_deref().unwrap_or_default(),
            identity.review_thread().unwrap_or_default(),
            identity.actor.project.as_deref().unwrap_or_default(),
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field);
        }
        if identity.review_thread().is_none()
            && let Some(raw_thread) = settings.var("BEAD_THREAD").filter(|v| !v.is_empty())
        {
            let bytes = raw_thread.as_encoded_bytes();
            hash.update(b"raw_bead_thread");
            hash.update((bytes.len() as u64).to_be_bytes());
            hash.update(bytes);
        }
        // An explicit handle can be shared by nested harness sessions.
        if settings.var("BEAD_AGENT").is_none() && settings.var("BEAD_THREAD").is_none() {
            for (agent, session) in crate::actor::detect_harness_env(settings) {
                if let Some(session) = session {
                    let bytes = session.as_encoded_bytes();
                    hash.update((agent.len() as u64).to_be_bytes());
                    hash.update(agent);
                    hash.update((bytes.len() as u64).to_be_bytes());
                    hash.update(bytes);
                }
            }
        }
        Ok(Self(hash))
    }

    pub fn for_thread(
        &self,
        projection: &BoardProjection,
        thread: &BoardThread,
        tags: &[ActionableTag],
    ) -> BoardRequestTokens {
        let mut hash = self.0.clone();
        let mut record = |kind, id| include_event(&mut hash, projection, kind, id);
        for &id in &thread.message_order {
            record(b'm', id);
            if let Some(message) = projection.message(id) {
                for (&head, _) in &message.retract_heads {
                    record(b'r', head);
                }
            }
        }
        for (&id, _) in &thread.status_heads {
            record(b's', id);
        }
        for (&id, _) in &thread.kind_heads {
            record(b'k', id);
        }
        for op in &thread.await_ops {
            record(b'h', op.event_id);
        }
        for tag in tags {
            include_tag(&mut hash, tag);
        }
        BoardRequestTokens(hash)
    }
}

pub(super) fn include_event(
    hash: &mut Sha256,
    projection: &BoardProjection,
    kind: u8,
    id: EventId,
) {
    hash.update([kind]);
    hash.update(id.as_u128().to_be_bytes());
    // Each ancestry digest covers the original event bytes and their transitive history.
    hash.update(
        projection
            .ancestry()
            .ancestry_digest(id)
            .unwrap_or_default()
            .as_bytes(),
    );
}

pub(super) fn include_tag(hash: &mut Sha256, tag: &ActionableTag) {
    hash.update(tag.handoff.as_str());
    hash.update(tag.event_id.as_u128().to_be_bytes());
}

impl BoardRequestTokens {
    pub fn token(&self, tag: &ActionableTag) -> String {
        let mut hash = self.0.clone();
        include_tag(&mut hash, tag);
        format!("{:x}", hash.finalize())
    }
}
