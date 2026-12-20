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
        let (_, details) = MessageDetails::parse(&msg.body)?;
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
            let recipients = request_op(thread, message.uid)
                .map(requested_handles)
                .unwrap_or_default();
            field(&recipients.len().to_string());
            for handle in recipients {
                field(handle);
            }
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

    /// A return originates in an explicit answer to a request from this handle.
    /// Both the request and its answer can reappear when a retraction is undone.
    pub fn has_other_auto_request(
        &self,
        thread: &BoardThread,
        handle: &str,
        request: EventId,
    ) -> bool {
        #[derive(Default)]
        struct Exchange {
            requests: Vec<EventId>,
            answers: Vec<EventId>,
        }

        let ancestry = self.ancestry();
        // Replacing the list retires all observed returns, even for kept handles.
        let retired = ancestry.strict_past_clock(thread.await_ops.iter().filter_map(|op| {
            let clears = match &op.kind {
                AwaitOpKind::ThreadClose => true,
                AwaitOpKind::ThreadAwait {
                    await_clear,
                    await_replace,
                    ..
                } => await_clear.is_clear() || await_replace.is_some(),
                _ => false,
            };
            clears.then_some(op.event_id)
        }));
        let mut exchanges = BTreeMap::<&str, Exchange>::new();
        for op in &thread.await_ops {
            if op.actor.name != handle
                && op.event_id != request
                && let AwaitOpKind::MessageAdd {
                    await_answer: Some(answer),
                    ..
                } = op.kind
                && answer.includes_explicit()
                && ancestry
                    .get(op.event_id)
                    .is_none_or(|node| !retired.reaches_node(ancestry, node))
            {
                exchanges
                    .entry(&op.actor.name)
                    .or_default()
                    .answers
                    .push(op.event_id);
            }
        }
        if exchanges.is_empty() {
            return false;
        }
        for op in thread.await_ops.iter().filter(|op| op.actor.name == handle) {
            for recipient in requested_handles(&op.kind) {
                if let Some(exchange) = exchanges.get_mut(recipient.as_str()) {
                    exchange.requests.push(op.event_id);
                }
            }
        }
        exchanges.into_values().any(|exchange| {
            if exchange.requests.is_empty() {
                return false;
            }
            let past = ancestry.strict_past_clock(exchange.answers);
            exchange.requests.into_iter().any(|id| {
                ancestry
                    .get(id)
                    .is_none_or(|node| past.reaches_node(ancestry, node))
            })
        })
    }

    pub fn has_question_history(&self, thread: &BoardThread) -> bool {
        thread.message_order.iter().any(|id| {
            self.message(*id).is_some_and(|msg| {
                MessageDetails::parse(&msg.body)
                    .is_some_and(|(_, details)| !details.options.is_empty())
            })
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
            message.visible_body()?;
            found = Some(Question::from_message(thread, root, message)?);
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
    let Some(root) = messages.get(&thread.uid) else {
        return;
    };
    let mut questions = BTreeMap::new();
    for &uid in &thread.message_order {
        let Some(reply) = messages.get(&uid) else {
            continue;
        };
        let Some(id) = reply.reply_to else { continue };
        let Some((option, digest)) = decoded_choice(&reply.body) else {
            continue;
        };
        match request_op(thread, uid) {
            Some(AwaitOpKind::MessageAdd {
                await_answer: Some(super::AwaitAnswerKind::Explicit),
                await_clear: super::ClearAwaiting::Keep,
                await_add,
            }) if await_add.is_empty() => {}
            None => {
                visit(uid, id, None);
                continue;
            }
            _ => continue,
        }
        let source = questions
            .entry(id)
            .or_insert_with(|| Question::from_message(thread, root, messages.get(&id)?));
        let matches = source
            .as_ref()
            .is_some_and(|q| digest == q.fingerprint && q.details.options.contains(&option));
        visit(uid, id, matches.then_some(option));
    }
}

pub(super) fn drop_mismatched_answers(
    thread: &mut BoardThread,
    messages: &BTreeMap<EventId, BoardMessage>,
) {
    let mut invalid = BTreeSet::new();
    check_answers(thread, messages, |uid, _, option| {
        if option.is_none() {
            invalid.insert(uid);
        }
    });
    if !invalid.is_empty() {
        thread
            .await_ops
            .retain(|op| !invalid.contains(&op.event_id));
    }
}
