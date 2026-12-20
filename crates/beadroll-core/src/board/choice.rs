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
}

fn question_details(msg: &BoardMessage) -> Option<MessageDetails> {
    let (_, details) = MessageDetails::parse(&msg.body)?;
    (!details.options.is_empty()).then_some(details)
}

fn field(hash: &mut Sha256, text: &str) {
    hash.update((text.len() as u64).to_be_bytes());
    hash.update(text);
}

// Rekey rewrites event IDs and reply_to together, leaving these fields intact.
fn hash_message(hash: &mut Sha256, thread: &BoardThread, message: &BoardMessage) {
    field(hash, &message.actor.name);
    field(hash, message.actor.agent.as_deref().unwrap_or_default());
    field(hash, message.actor.thread.as_deref().unwrap_or_default());
    field(hash, message.actor.project.as_deref().unwrap_or_default());
    field(hash, &message.body);
    let recipients = request_op(thread, message.uid)
        .map(requested_handles)
        .unwrap_or_default();
    field(hash, &recipients.len().to_string());
    for handle in recipients {
        field(hash, handle);
    }
}

struct QuestionContext<'a> {
    thread: &'a BoardThread,
    messages: &'a BTreeMap<EventId, BoardMessage>,
    prefix: Option<Sha256>,
    parents: BTreeMap<EventId, Option<[u8; 32]>>,
}

impl<'a> QuestionContext<'a> {
    fn new(thread: &'a BoardThread, messages: &'a BTreeMap<EventId, BoardMessage>) -> Self {
        Self {
            thread,
            messages,
            prefix: None,
            parents: BTreeMap::new(),
        }
    }

    fn question(&mut self, msg: &BoardMessage, details: MessageDetails) -> Option<Question> {
        let root = self.messages.get(&self.thread.uid)?;
        let mut hash = self
            .prefix
            .get_or_insert_with(|| {
                let mut hash = Sha256::new_with_prefix(b"bead board question v1");
                field(&mut hash, &self.thread.channel);
                field(&mut hash, &self.thread.opening_kind);
                hash_message(&mut hash, self.thread, root);
                hash
            })
            .clone();
        hash_message(&mut hash, self.thread, msg);
        if let Some(parent) = msg.reply_to {
            hash.update(self.parent_digest(parent)?);
        }
        Some(Question {
            uid: msg.uid,
            details,
            fingerprint: format!("{:x}", hash.finalize()),
        })
    }

    // Visit each referenced message once, without recursion. An unfinished
    // entry also stops cycles in an unvalidated snapshot.
    fn parent_digest(&mut self, uid: EventId) -> Option<&[u8; 32]> {
        let mut path = Vec::new();
        let mut next = Some(uid);
        while let Some(id) = next {
            let std::collections::btree_map::Entry::Vacant(slot) = self.parents.entry(id) else {
                break;
            };
            slot.insert(None);
            let msg = self.messages.get(&id)?;
            if msg.thread_uid != self.thread.uid {
                return None;
            }
            path.push(msg);
            next = msg.reply_to;
        }
        for msg in path.into_iter().rev() {
            let mut hash = Sha256::new_with_prefix(b"bead board question parent v1");
            hash.update([u8::from(msg.is_root())]);
            hash_message(&mut hash, self.thread, msg);
            if let Some(parent) = msg.reply_to {
                hash.update(self.parents.get(&parent)?.as_ref()?);
            }
            self.parents.insert(msg.uid, Some(hash.finalize().into()));
        }
        self.parents.get(&uid)?.as_ref()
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

fn requested_handles(kind: &AwaitOpKind) -> &[String] {
    match kind {
        AwaitOpKind::ThreadOpen { awaiting } => awaiting,
        AwaitOpKind::MessageAdd { await_add, .. } | AwaitOpKind::ThreadAwait { await_add, .. } => {
            await_add
        }
        AwaitOpKind::ThreadClose => &[],
    }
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
            let adds = requested_handles(&op.kind);
            op.event_id != request
                && adds.iter().any(|entry| entry == handle)
                && self
                    .ancestry()
                    .get(op.event_id)
                    .is_none_or(|node| !removed.reaches_node(self.ancestry(), node))
        })
    }

    /// Ignored answer operations, including withdrawn ones. Valid answers
    /// remain part of the request history even while retracted.
    pub fn mismatched_answers(&self, thread: &BoardThread) -> BTreeSet<EventId> {
        mismatched_answers(thread, &self.messages)
    }

    /// A return originates in an explicit answer to a request from this handle.
    /// Both the request and its answer can reappear when a retraction is undone.
    pub fn has_other_auto_request(
        &self,
        thread: &BoardThread,
        handle: &str,
        request: EventId,
    ) -> bool {
        let mut excluded = self.mismatched_answers(thread);
        excluded.insert(request);
        super::awaiting::has_potential_return(&thread.await_ops, &excluded, self.ancestry(), handle)
    }

    pub fn has_question_history(&self, thread: &BoardThread) -> bool {
        thread
            .message_order
            .iter()
            .any(|id| self.message(*id).and_then(question_details).is_some())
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
            let Some(details) = question_details(message) else {
                continue;
            };
            if found.is_some()
                || tag.origin_msg.is_some_and(|id| id != uid)
                || !self.ancestry().reaches_or_eq(tag.event_id, uid)
            {
                return None;
            }
            message.visible_body()?;
            found = Some(QuestionContext::new(thread, &self.messages).question(message, details)?);
        }
        found
    }

    pub fn choices(&self, thread: &BoardThread) -> BTreeMap<EventId, ChoiceReport> {
        let mut reports = BTreeMap::new();
        let mut answers = BTreeMap::<EventId, BTreeSet<String>>::new();
        let visible = |id| self.message(id).is_some_and(|msg| !msg.is_retracted());
        check_answers(thread, &self.messages, |reply, question, option| {
            if !visible(reply) {
                return;
            }
            let report = if !visible(thread.uid) || !visible(question) {
                ChoiceReport::Unavailable
            } else if let Some(option) = option {
                answers
                    .entry(question)
                    .or_default()
                    .insert(option.key.clone());
                ChoiceReport::Matched { question, option }
            } else {
                ChoiceReport::Mismatch
            };
            reports.insert(reply, report);
        });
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

fn request_op(thread: &BoardThread, id: EventId) -> Option<&AwaitOpKind> {
    let index = thread
        .await_ops
        .binary_search_by_key(&id, |op| op.event_id)
        .ok()?;
    Some(&thread.await_ops[index].kind)
}

fn decoded_choice(body: &str) -> Option<(QuestionOption, &str)> {
    let (label, digest) = body
        .strip_prefix("Choice: ")?
        .strip_suffix(']')?
        .split_once("\n[bead choice v1 ")?;
    if digest.len() != 64
        || !digest
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    {
        return None;
    }
    Some((QuestionOption::canonical(label)?, digest))
}

// Validate against the original question even while it is retracted. Undo must
// restore only an answer to the same content and recipients.
fn check_answers(
    thread: &BoardThread,
    messages: &BTreeMap<EventId, BoardMessage>,
    mut visit: impl FnMut(EventId, EventId, Option<QuestionOption>),
) {
    let mut context = QuestionContext::new(thread, messages);
    let mut questions = BTreeMap::new();
    for op in &thread.await_ops {
        let AwaitOpKind::MessageAdd {
            await_answer: Some(super::AwaitAnswerKind::Explicit),
            await_clear: super::ClearAwaiting::Keep,
            await_add,
        } = &op.kind
        else {
            continue;
        };
        if !await_add.is_empty() {
            continue;
        }
        let uid = op.event_id;
        let Some(reply) = messages.get(&uid) else {
            continue;
        };
        let Some(id) = reply.reply_to else { continue };
        let Some((option, digest)) = decoded_choice(&reply.body) else {
            continue;
        };
        let source = questions.entry(id).or_insert_with(|| {
            let message = messages.get(&id)?;
            context.question(message, question_details(message)?)
        });
        let matches = source
            .as_ref()
            .is_some_and(|q| digest == q.fingerprint && q.details.options.contains(&option));
        visit(uid, id, matches.then_some(option));
    }
}

pub(super) fn mismatched_answers(
    thread: &BoardThread,
    messages: &BTreeMap<EventId, BoardMessage>,
) -> BTreeSet<EventId> {
    let mut invalid = BTreeSet::new();
    check_answers(thread, messages, |uid, _, option| {
        if option.is_none() {
            invalid.insert(uid);
        }
    });
    invalid
}
