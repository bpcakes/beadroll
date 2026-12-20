use beadroll_core::board::{ActionableTag, BoardProjection, BoardThread};
use beadroll_core::id::EventId;
use beadroll_git::IoError;
use sha2::{Digest as _, Sha256};

use super::{BoardBinding, BoardIdentity, BoardStore, boards_root};
use crate::{Error, FileKey, layout};

pub struct BoardRequestScope(Sha256);
pub struct BoardRequestTokens(Sha256);

impl BoardRequestScope {
    pub fn new(
        store: &BoardStore,
        selected_key: Option<FileKey>,
        alias: &str,
        binding: &BoardBinding,
        identity: &BoardIdentity,
    ) -> Result<Self, Error> {
        // Rejoining a retained store can reuse both its generation and its binding epoch.
        // Any atomic registry replacement therefore expires earlier local reviews.
        let settings = &store.workspace().settings;
        let root = boards_root(settings)?;
        let dir_fd = super::dir_io::open_existing_dir_nofollow(&root)?;
        let path = root.join(layout::BOARD_REGISTRY);
        let (_, meta) =
            crate::fs::open_regular_at(dir_fd, layout::BOARD_REGISTRY, "board registry")
                .map_err(|err| IoError::at(&err, &path))?;
        let key = selected_key
            .filter(|key| Some(*key) == FileKey::of_meta(&meta))
            .ok_or_else(|| {
                Error::Config(
                    "board registry changed during review, select the board again".to_owned(),
                )
            })?;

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
            identity.actor.thread.as_deref().unwrap_or_default(),
            identity.actor.project.as_deref().unwrap_or_default(),
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field);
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
        let mut record = |kind: u8, id: EventId| {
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
        };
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

fn include_tag(hash: &mut Sha256, tag: &ActionableTag) {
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
