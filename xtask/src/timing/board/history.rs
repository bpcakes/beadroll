use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use beadroll_core::board::{
    ActorMeta, AwaitAnswerKind, BoardEvent, BoardJournal, BoardOp, ClearAwaiting,
    MessageAwaitDelta, RetractState, ThreadAwaitDelta, ThreadStatus, encode_board_event,
};
use beadroll_core::id::{EventId, ReplicaId};

use super::super::history::{ROTATE_BYTES, segments};
use crate::workspace::Failure;

const REPLICAS: [&str; 4] = ["b0000001", "b0000002", "b0000003", "b0000004"];
const HANDLES: [&str; 4] = ["alice", "bob", "carol", "dave"];
const CHANNELS: [&str; 4] = [
    "alpha/decisions",
    "beta/incidents",
    "ops/releases",
    "general",
];
const KINDS: [&str; 5] = ["approval", "question", "decision", "fyi", "blocker"];
const BASE_MILLIS: u64 = 1_765_000_000_000;

pub(crate) struct BoardReplicaFile {
    pub(crate) replica: ReplicaId,
    pub(crate) bytes: Vec<u8>,
}

#[derive(Default)]
pub(crate) struct BoardLayout {
    pub(crate) segments: usize,
    pub(crate) replicas: usize,
    pub(crate) bytes: usize,
}

fn board_event_id(seq: usize) -> EventId {
    let millis = BASE_MILLIS + seq as u64;
    let raw = (u128::from(millis) << 80) | (7 << 76) | (2 << 62) | u128::from((seq as u64) + 1);
    EventId::from_u128(raw)
}

struct Generator {
    replicas: [ReplicaId; 4],
    buffers: [Vec<u8>; 4],
    own_last: [Option<EventId>; 4],
    frontier: Vec<EventId>,
    threads: Vec<EventId>,
    messages: Vec<(EventId, EventId)>,
    retracted_msg: Option<EventId>,
}

impl Generator {
    fn new() -> Result<Self, Failure> {
        let mut parsed = Vec::with_capacity(REPLICAS.len());
        for text in REPLICAS {
            let id = ReplicaId::parse(text)
                .ok_or_else(|| Failure::Failed(format!("invalid benchmark replica {text:?}")))?;
            parsed.push(id);
        }
        let replicas: [ReplicaId; 4] = parsed
            .try_into()
            .map_err(|_| Failure::Failed("unexpected replica count".into()))?;
        Ok(Self {
            replicas,
            buffers: std::array::from_fn(|_| Vec::new()),
            own_last: [None; 4],
            frontier: Vec::new(),
            threads: Vec::new(),
            messages: Vec::new(),
            retracted_msg: None,
        })
    }

    fn deps_for(&mut self, slot: usize, seq: usize, required: &[EventId]) -> Vec<EventId> {
        let mut deps = Vec::new();
        if let Some(prev) = self.own_last[slot] {
            deps.push(prev);
        }
        if seq.is_multiple_of(12) {
            deps.extend(self.frontier.iter().copied());
        }
        deps.extend(required.iter().copied());
        deps.sort_unstable();
        deps.dedup();
        deps
    }

    fn record_id(&mut self, slot: usize, id: EventId, deps: &[EventId]) {
        self.own_last[slot] = Some(id);
        self.frontier.retain(|head| !deps.contains(head));
        self.frontier.push(id);
    }

    fn build_reply_op(&mut self, slot: usize, seq: usize, id: EventId) -> (BoardOp, Vec<EventId>) {
        let (reply_uid, thread_uid) = self.messages[(seq * 7) % self.messages.len()];
        let await_delta = match seq % 5 {
            0 => MessageAwaitDelta {
                await_answer: Some(AwaitAnswerKind::Explicit),
                await_add: Vec::new(),
                await_clear: ClearAwaiting::Keep,
            },
            1 => MessageAwaitDelta {
                await_answer: Some(AwaitAnswerKind::Auto),
                await_add: vec![HANDLES[(slot + 1) % HANDLES.len()].to_owned()],
                await_clear: ClearAwaiting::Keep,
            },
            2 => MessageAwaitDelta {
                await_answer: None,
                await_add: Vec::new(),
                await_clear: ClearAwaiting::Clear,
            },
            _ => MessageAwaitDelta::default(),
        };
        let body = format!(
            "Reply #{seq} by {} referencing @{}: details and follow-up checks.",
            HANDLES[slot],
            HANDLES[(slot + 2) % HANDLES.len()]
        );
        self.messages.push((id, thread_uid));
        (
            BoardOp::MessageAdd {
                thread_uid,
                body,
                reply_to: Some(reply_uid),
                await_delta,
            },
            vec![thread_uid, reply_uid],
        )
    }

    fn build_op(&mut self, slot: usize, seq: usize, id: EventId) -> (BoardOp, Vec<EventId>) {
        if self.threads.is_empty() || seq.is_multiple_of(10) {
            let channel = CHANNELS[(seq / 10) % CHANNELS.len()].to_owned();
            let kind = KINDS[(seq / 10) % KINDS.len()].to_owned();
            let asked = HANDLES[(slot + 1) % HANDLES.len()].to_owned();
            let body = format!("Thread #{seq} on {channel}: review @{asked} and confirm rollout.");
            self.threads.push(id);
            self.messages.push((id, id));
            return (
                BoardOp::ThreadOpen {
                    channel,
                    body,
                    kind,
                    awaiting: vec![asked],
                },
                Vec::new(),
            );
        }
        if seq.is_multiple_of(29) {
            return (BoardOp::Checkpoint, self.frontier.clone());
        }
        if seq.is_multiple_of(19) {
            let thread_uid = self.threads[(seq / 19) % self.threads.len()];
            let status = if (seq / 19).is_multiple_of(2) {
                ThreadStatus::Resolved
            } else {
                ThreadStatus::Open
            };
            return (
                BoardOp::ThreadStatus {
                    thread_uid,
                    status,
                    reason: Some(format!("status update {seq}")),
                },
                vec![thread_uid],
            );
        }
        if seq.is_multiple_of(17) {
            let (msg_uid, state) = match self.retracted_msg.take() {
                Some(prev) => (prev, RetractState::Active),
                None => {
                    let chosen = self.messages[seq % self.messages.len()].0;
                    self.retracted_msg = Some(chosen);
                    (chosen, RetractState::Retracted)
                }
            };
            return (
                BoardOp::MessageRetract {
                    message_uid: msg_uid,
                    state,
                    reason: Some(format!("retract step {seq}")),
                },
                vec![msg_uid],
            );
        }
        if seq.is_multiple_of(13) {
            let thread_uid = self.threads[(seq / 13) % self.threads.len()];
            let asked = HANDLES[(slot + 2) % HANDLES.len()].to_owned();
            let kind = seq.is_multiple_of(26).then(|| "blocker".to_owned());
            return (
                BoardOp::ThreadAwait {
                    thread_uid,
                    delta: ThreadAwaitDelta {
                        await_replace: None,
                        await_add: vec![asked],
                        await_clear: ClearAwaiting::Keep,
                        kind,
                    },
                },
                vec![thread_uid],
            );
        }
        self.build_reply_op(slot, seq, id)
    }

    fn emit(&mut self, seq: usize) -> Result<(), Failure> {
        let slot = seq % REPLICAS.len();
        let id = board_event_id(seq);
        let replica = self.replicas[slot];
        let actor = ActorMeta::named(HANDLES[slot]);
        let (op, required) = self.build_op(slot, seq, id);
        let deps = self.deps_for(slot, seq, &required);
        let event = BoardEvent {
            id,
            replica,
            deps: deps.clone(),
            actor,
            op,
        };
        let encoded = encode_board_event(&event)
            .map_err(|err| Failure::Failed(format!("board event encode failed: {err}")))?;
        self.buffers[slot].extend_from_slice(&encoded);
        self.record_id(slot, id, &deps);
        Ok(())
    }
}

pub(crate) fn generate(count: usize) -> Result<Vec<BoardReplicaFile>, Failure> {
    let mut builder = Generator::new()?;
    for seq in 0..count {
        builder.emit(seq)?;
    }
    Ok(builder
        .replicas
        .into_iter()
        .zip(builder.buffers)
        .filter(|(_, bytes)| !bytes.is_empty())
        .map(|(replica, bytes)| BoardReplicaFile { replica, bytes })
        .collect())
}

pub(crate) fn write_files(
    events_dir: &Path,
    files: &[BoardReplicaFile],
) -> Result<BoardLayout, Failure> {
    let mut layout = BoardLayout::default();
    for file in files {
        let folder = events_dir.join(file.replica.as_str());
        std::fs::create_dir_all(&folder)
            .map_err(|error| Failure::io("cannot create", &folder, &error))?;
        let parts = segments(&file.bytes, ROTATE_BYTES);
        for (idx, part) in parts.iter().enumerate() {
            let path = folder.join(format!("{:06}.jsonl", idx + 1));
            std::fs::write(&path, part)
                .map_err(|error| Failure::io("cannot write", &path, &error))?;
            layout.bytes += part.len();
        }
        layout.segments += parts.len();
        layout.replicas += 1;
    }
    Ok(layout)
}

fn sorted_entries(dir: &Path) -> Result<Vec<PathBuf>, Failure> {
    let listing = match std::fs::read_dir(dir) {
        Ok(listing) => listing,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(Failure::io("cannot list", dir, &error)),
    };
    let mut paths = Vec::new();
    for entry in listing {
        paths.push(
            entry
                .map_err(|error| Failure::io("cannot list", dir, &error))?
                .path(),
        );
    }
    paths.sort();
    Ok(paths)
}

pub(crate) fn load_journal(events_dir: &Path) -> Result<BoardJournal, Failure> {
    let mut journal = BoardJournal::new();
    let mut replicas: BTreeMap<ReplicaId, PathBuf> = BTreeMap::new();
    for dir in sorted_entries(events_dir)? {
        if let Some(name) = dir.file_name().and_then(|n| n.to_str())
            && let Some(replica) = ReplicaId::parse(name)
        {
            replicas.insert(replica, dir);
        }
    }
    for (replica, dir) in replicas {
        for path in sorted_entries(&dir)? {
            if path.extension().is_some_and(|ext| ext == "jsonl") {
                let data = std::fs::read(&path)
                    .map_err(|error| Failure::io("cannot read", &path, &error))?;
                let origin = path.display().to_string();
                journal.add_segment(&data, replica, &origin);
            }
        }
    }
    Ok(journal)
}
