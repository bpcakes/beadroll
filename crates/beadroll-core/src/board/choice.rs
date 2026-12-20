use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest as _, Sha256};

use super::{
    ActionableTag, AwaitOpKind, BoardMessage, BoardProjection, BoardThread, HandoffKind,
    MessageDetails, QuestionOption,
};
use crate::id::EventId;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    pub uid: EventId,
    pub details: MessageDetails,
    fingerprint: String,
}

impl Question {
    pub fn answer(&self, option: &QuestionOption) -> String {
        format!(
            "Choice: {} {}\n[bead choice v1 {}]",
            option.key,
            option.quoted_label(),
            self.fingerprint,
        )
    }

    fn from_message(thread: &BoardThread, root: &BoardMessage, msg: &BoardMessage) -> Option<Self> {
        let (_, details) = MessageDetails::parse(msg.visible_body()?)?;
        if details.options.is_empty() {
            return None;
        }
        // Rekey rewrites event IDs and reply_to together, leaving these fields intact.
        let mut hash = Sha256::new();
        hash.update(b"bead board question v1");
        let mut field = |text: &str| {
            hash.update((text.len() as u64).to_be_bytes());
            hash.update(text);
        };
        field(&thread.channel);
        field(&thread.opening_kind);
        for message in [root, msg] {
            field(&message.actor.name);
            field(message.actor.agent.as_deref().unwrap_or_default());
            field(message.actor.thread.as_deref().unwrap_or_default());
            field(message.actor.project.as_deref().unwrap_or_default());
            field(&message.body);
        }
        Some(Self {
            uid: msg.uid,
            details,
            fingerprint: format!("{:x}", hash.finalize()),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChoiceReport {
    Matched {
        question: EventId,
        option: QuestionOption,
    },
    Conflict {
        question: EventId,
        option: QuestionOption,
    },
    Unavailable,
    Mismatch,
}

impl BoardProjection {
    /// Any message, including a previous answer or clear, can later be retracted.
    /// Only permanent thread operations can permanently discharge a different ask.
    pub fn has_other_explicit_request(
        &self,
        thread: &BoardThread,
        handle: &str,
        request: EventId,
    ) -> bool {
        let removed = self
            .ancestry()
            .strict_past_clock(thread.await_ops.iter().filter_map(|op| {
                let clears = match &op.kind {
                    AwaitOpKind::ThreadClose => true,
                    AwaitOpKind::ThreadAwait {
                        await_clear,
                        await_replace,
                        ..
                    } => {
                        await_clear.is_clear()
                            || await_replace
                                .as_ref()
                                .is_some_and(|keep| !keep.iter().any(|entry| entry == handle))
                    }
                    _ => false,
                };
                clears.then_some(op.event_id)
            }));
        thread.await_ops.iter().any(|op| {
            let adds = match &op.kind {
                AwaitOpKind::ThreadOpen { awaiting } => awaiting,
                AwaitOpKind::MessageAdd { await_add, .. }
                | AwaitOpKind::ThreadAwait { await_add, .. } => await_add,
                AwaitOpKind::ThreadClose => return false,
            };
            op.event_id != request
                && adds.iter().any(|entry| entry == handle)
                && self
                    .ancestry()
                    .get(op.event_id)
                    .is_none_or(|node| !removed.reaches_node(self.ancestry(), node))
        })
    }

    pub fn question_for(&self, thread: &BoardThread, tag: &ActionableTag) -> Option<Question> {
        if tag.handoff != HandoffKind::Explicit {
            return None;
        }
        let root = self.message(thread.uid)?;
        root.visible_body()?;
        let mut found = None;
        for &uid in &thread.message_order {
            let message = self.message(uid)?;
            let Some((_, details)) = MessageDetails::parse(&message.body) else {
                continue;
            };
            if details.options.is_empty() {
                continue;
            }
            if found.is_some()
                || tag.origin_msg.is_some_and(|id| id != uid)
                || !self.ancestry().reaches_or_eq(tag.event_id, uid)
            {
                return None;
            }
            found = Some(Question::from_message(thread, root, message)?);
        }
        found
    }

    pub fn choices(&self, thread: &BoardThread) -> BTreeMap<EventId, ChoiceReport> {
        let mut reports = BTreeMap::new();
        let mut questions = BTreeMap::new();
        let mut answers = BTreeMap::<EventId, BTreeSet<String>>::new();
        for op in &thread.await_ops {
            let AwaitOpKind::MessageAdd { await_answer, .. } = &op.kind else {
                continue;
            };
            let Some(reply) = self.message(op.event_id) else {
                continue;
            };
            let Some(body) = reply.visible_body().filter(|body| looks_like_choice(body)) else {
                continue;
            };
            let Some(id) = reply.reply_to else { continue };
            let report = reports
                .entry(reply.uid)
                .or_insert(ChoiceReport::Unavailable);
            let Some(question) = self.message(id).filter(|msg| !msg.is_retracted()) else {
                continue;
            };
            let Some(root) = self.message(thread.uid).filter(|msg| !msg.is_retracted()) else {
                continue;
            };
            *report = ChoiceReport::Mismatch;
            if !await_answer.is_some_and(|kind| kind.includes_explicit())
                || question.thread_uid != thread.uid
                || !self.ancestry().reaches(reply.uid, id)
            {
                continue;
            }
            let Some(source) = questions
                .entry(id)
                .or_insert_with(|| Question::from_message(thread, root, question))
            else {
                continue;
            };
            if let Some(option) = source
                .details
                .options
                .iter()
                .find(|opt| source.answer(opt) == body)
            {
                answers.entry(id).or_default().insert(option.key.clone());
                *report = ChoiceReport::Matched {
                    question: id,
                    option: option.clone(),
                };
            }
        }
        for state in reports.values_mut() {
            if let ChoiceReport::Matched { question, option } = state
                && answers.get(question).is_some_and(|keys| keys.len() > 1)
            {
                *state = ChoiceReport::Conflict {
                    question: *question,
                    option: option.clone(),
                };
            }
        }
        reports
    }
}

fn looks_like_choice(body: &str) -> bool {
    let Some((label, digest)) = body
        .strip_suffix(']')
        .and_then(|b| b.split_once("\n[bead choice v1 "))
    else {
        return false;
    };
    label.starts_with("Choice: ")
        && !label.contains('\n')
        && digest.len() == 64
        && digest.bytes().all(|b| b.is_ascii_hexdigit())
}
