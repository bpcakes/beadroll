use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::rc::Rc;
use std::time::Duration;

use beadroll_core::board::choice::Question;
use beadroll_core::board::{
    ActionableTag, BoardProjection, BoardThread, HandoffKind, MessageDetails, QuestionOption,
    ThreadStatus,
};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_store::BoardIdentityMode;
use beadroll_sync::{BoardWriteMode, ReplyAwaitMode};

use super::requests::RequestViewer;
use super::write::{self, guard};
use super::{
    AckArgs, AckMode, BoardCommandOutput, BoardContext, ChoiceArgs, PendingArgs, PullMode,
    ReadSnapshot, ReplyArgs, SelectedBoard, SnoozeArgs, UnreadGuard, choose, derive_identity,
    queue, read, reviewed_reply, snooze,
};
use crate::commands::{Failure, Line, Outcome, OutputMode, Tone};

struct Board {
    selected: SelectedBoard,
    snap: ReadSnapshot,
    viewer: RequestViewer,
}

pub(crate) struct Item {
    board: Rc<Board>,
    uid: EventId,
}

pub(crate) struct Review<'a> {
    pub(crate) lines: Vec<Line>,
    pub(crate) notices: Vec<Line>,
    pub(crate) request: Option<Request>,
    snap: &'a ReadSnapshot,
    thread: &'a BoardThread,
    sources: BTreeSet<EventId>,
}

pub(crate) struct Request {
    pub(crate) options: Vec<QuestionOption>,
    pub(crate) can_ack: bool,
    token: String,
    board: String,
    thread_id: String,
    as_handle: Option<OsString>,
    summary: String,
    effect: String,
}

pub(crate) enum Answer {
    Ack,
    Choose(QuestionOption),
    Reply(String),
}

pub(crate) fn load(
    ctx: &BoardContext,
    args: &PendingArgs,
) -> Result<(Vec<Item>, Vec<Failure>), Failure> {
    let mut boards = BTreeMap::new();
    let queue = queue::load(
        ctx,
        args,
        OutputMode::Human,
        None,
        |selected, snap, viewer| {
            boards.insert(
                selected.alias.clone(),
                Rc::new(Board {
                    selected,
                    snap,
                    viewer,
                }),
            );
        },
    )?;
    let (requests, warnings) = queue.into_requests();
    let items = requests
        .map(|(alias, uid)| {
            Ok(Item {
                board: boards.get(&alias).cloned().ok_or_else(guard::changed)?,
                uid,
            })
        })
        .collect::<Result<_, Failure>>()?;
    Ok((items, warnings))
}

fn message_chunks<'a>(
    snap: &'a ReadSnapshot,
    thread: &'a BoardThread,
    sources: Option<&'a BTreeSet<EventId>>,
) -> impl Iterator<Item = Vec<Line>> + 'a {
    let projection = &snap.projection;
    let mut reports = None;
    thread.message_order.iter().filter_map(move |&uid| {
        if sources.is_some_and(|ids| !ids.contains(&uid)) {
            return None;
        }
        let message = projection.message(uid)?;
        let reports = reports.get_or_insert_with(|| projection.choices(thread));
        let mut lines = Vec::new();
        read::render_message(
            projection,
            &snap.binding.prefix,
            message,
            None,
            reports.get(&uid),
            &mut lines,
        );
        Some(lines)
    })
}

impl Review<'_> {
    pub(crate) fn messages(&self) -> impl Iterator<Item = Vec<Line>> + '_ {
        message_chunks(self.snap, self.thread, Some(&self.sources))
    }
}

fn context_question(
    projection: &BoardProjection,
    thread: &BoardThread,
    tags: &[ActionableTag],
) -> Option<Question> {
    if let [tag] = tags {
        return projection.question_for(thread, tag);
    }
    // Message-backed requests already include their sources. Locate the one
    // possible question once, even when many standalone asks overlap.
    let mut standalone = tags
        .iter()
        .filter(|tag| tag.origin_msg.is_none())
        .peekable();
    standalone.peek()?;
    let question = thread.message_order.iter().copied().find(|&uid| {
        projection
            .message(uid)
            .and_then(|msg| msg.visible_body())
            .and_then(MessageDetails::parse)
            .is_some_and(|(_, details)| !details.options.is_empty())
    })?;
    let tag = standalone.find(|tag| projection.ancestry().reaches_or_eq(tag.event_id, question))?;
    projection.question_for(thread, tag)
}

impl Item {
    pub(crate) fn thread(&self) -> Result<impl Iterator<Item = Vec<Line>> + '_, Failure> {
        let board = &self.board;
        let thread = board
            .snap
            .projection
            .thread(self.uid)
            .ok_or_else(guard::changed)?;
        let mut lines = Vec::new();
        read::thread_header(&board.snap, thread, Some(&board.viewer), &mut lines);
        Ok(std::iter::once(lines).chain(message_chunks(&board.snap, thread, None)))
    }

    fn request(
        &self,
        ctx: &BoardContext,
        args: &PendingArgs,
    ) -> Result<Option<guard::Request<'_>>, Failure> {
        let board = &self.board;
        let identity = derive_identity(
            ctx,
            &board.selected,
            board.snap.binding.replica,
            args.as_handle.as_deref(),
            BoardIdentityMode::Write,
        )?;
        if identity != board.viewer.identity {
            return Err(guard::changed());
        }
        guard::request(
            &board.selected,
            &board.snap.projection,
            &board.snap.binding,
            &identity,
            &self.uid.to_string(),
            None,
        )
    }

    pub(crate) fn review(
        &self,
        ctx: &BoardContext,
        args: &PendingArgs,
    ) -> Result<Review<'_>, Failure> {
        let Board {
            selected,
            snap,
            viewer,
        } = self.board.as_ref();
        let projection = &snap.projection;
        let thread = projection.thread(self.uid).ok_or_else(guard::changed)?;
        let alias = &selected.alias;
        let handle = viewer.handle();
        let prefix = &snap.binding.prefix;
        let id = super::display_thread_id(projection, prefix, self.uid);
        let summary = format!("[{alias}] {id}  #{}  as {handle}", thread.channel);
        let mut lines = vec![
            Line::toned(Tone::Heading, &summary),
            Line::from(format!("{} · {}", thread.kind(), thread.status().as_str())),
        ];
        viewer.read_requests(snap, thread, Some(&mut lines));
        let tags = projection.actionable_for(self.uid, handle).tags;
        if tags.iter().any(|tag| tag.handoff == HandoffKind::Auto) {
            lines.push(Line::from(
                "An answer automatically returned this thread to you.",
            ));
        }
        let mut sources = BTreeSet::from([self.uid]);
        sources.extend(tags.iter().filter_map(|tag| tag.origin_msg));
        let question = context_question(projection, thread, &tags);
        if let Some(question) = &question {
            sources.insert(question.uid);
        }
        let mut review = Review {
            lines,
            notices: Vec::new(),
            request: None,
            snap,
            thread,
            sources,
        };
        if thread.status() != ThreadStatus::Open {
            review.notices.push(Line::toned(
                Tone::Warning,
                format!(
                    "This thread is {}. Reopen it before replying.",
                    thread.status().as_str()
                ),
            ));
        } else if args.pull == PullMode::Local {
            review.notices.push(Line::from(
                "Local review only. Run without --local to reply.",
            ));
        } else if snap.freshness.is_stale() {
            review
                .notices
                .push(Line::from("Cached review only. Refresh before replying."));
        } else {
            match self.request(ctx, args) {
                Ok(Some(item)) if question.is_some() || !item.requires_choice(projection) => {
                    review.request = Some(Request {
                        can_ack: !write::requires_decision(projection, thread),
                        options: question.map_or_else(Vec::new, |q| q.details.options),
                        token: item.token,
                        board: alias.clone(),
                        thread_id: self.uid.to_string(),
                        as_handle: args.as_handle.clone(),
                        summary,
                        effect: effect(item.tag.handoff, &item.tag.by, handle),
                    });
                }
                Ok(Some(_)) => review.notices.push(Line::toned(
                    Tone::Warning,
                    "No single open question to answer. Check the full thread.",
                )),
                Ok(None) => review.notices.push(Line::toned(
                    Tone::Warning,
                    "No active request. Refresh to see the current queue.",
                )),
                Err(error) if error.code == Code::ExpectationMismatch => review.notices.push(Line::toned(
                    Tone::Warning,
                    "Board configuration or identity changed. Refresh before replying.",
                )),
                Err(error) if error.code == Code::Config => review.notices.push(Line::toned(
                    Tone::Warning,
                    format!("Review only. Cannot reply as {handle}. {}", error.message),
                )),
                Err(error) if error.code == Code::AmbiguousTarget => review.notices.push(Line::toned(
                    Tone::Warning,
                    "A reply could answer several requests. Check the thread or use bead board reply with --keep-awaiting.",
                )),
                Err(error) => return Err(error),
            }
        }
        Ok(review)
    }
}

fn effect(handoff: HandoffKind, requester: &str, handle: &str) -> String {
    match handoff {
        HandoffKind::Auto => format!("This clears your automatic return from {requester}."),
        HandoffKind::Explicit if requester == handle => "This answers your own request.".to_owned(),
        HandoffKind::Explicit => format!(
            "This answers {requester}. The thread returns to them once their other requests are answered."
        ),
    }
}

pub(crate) fn valid_snooze_duration(ctx: &BoardContext, duration: Duration) -> bool {
    !duration.is_zero() && snooze::deadline(ctx.detached.clock.real_ms(), duration).is_ok()
}

fn review_failure(error: Failure) -> Failure {
    let mismatch = match error.code {
        Code::ExpectationMismatch => error,
        Code::AmbiguousTarget => guard::changed(),
        _ => return error,
    };
    mismatch.with_hint("Run bead board triage again to review the current request.")
}

impl Request {
    pub(crate) fn snooze(
        self,
        ctx: &BoardContext,
        duration: Duration,
        mut warn: impl FnMut(&Failure),
    ) -> Result<BoardCommandOutput, Failure> {
        snooze::update(
            ctx,
            SnoozeArgs {
                board: Some(self.board),
                thread_id: self.thread_id,
                as_handle: self.as_handle,
                duration: Some(duration),
            },
            snooze::Mode::Triage {
                token: &self.token,
                warn: &mut warn,
            },
        )
        .map_err(review_failure)
    }

    pub(crate) fn confirmation(&self, answer: &Answer) -> Vec<Line> {
        let action = match answer {
            Answer::Ack => format!("Proposed reply  {}", write::RECEIPT),
            Answer::Choose(option) => format!("Proposed choice [{}] {}", option.key, option.label),
            Answer::Reply(body) => format!("Proposed reply  {body}"),
        };
        vec![
            Line::toned(Tone::Heading, &self.summary),
            Line::toned(Tone::Strong, action),
            Line::from(self.effect.clone()),
        ]
    }

    pub(crate) fn publish(
        self,
        ctx: &BoardContext,
        answer: Answer,
    ) -> Result<BoardCommandOutput, Failure> {
        let mut output = match answer {
            Answer::Ack => write::ack(
                ctx,
                &AckArgs {
                    board: Some(self.board),
                    thread_id: self.thread_id,
                    as_handle: self.as_handle,
                    mode: AckMode::Triage(self.token),
                },
            ),
            Answer::Choose(option) => choose(
                ctx,
                &ChoiceArgs {
                    board: Some(self.board),
                    thread_id: self.thread_id,
                    as_handle: self.as_handle,
                    reply_to: None,
                    key: option.key,
                    unread: UnreadGuard::Allow,
                },
                &self.token,
            ),
            Answer::Reply(body) => reviewed_reply(
                ctx,
                &ReplyArgs {
                    board: Some(self.board),
                    thread_id: self.thread_id,
                    as_handle: self.as_handle,
                    reply_to: None,
                    body,
                    ask: Vec::new(),
                    unread: UnreadGuard::Allow,
                    await_mode: ReplyAwaitMode::Default,
                    write_mode: BoardWriteMode::RequirePull,
                },
                &self.token,
            ),
        }
        .map_err(review_failure)?;
        if let Outcome::Structured(reply) = &mut output.outcome
            && let Some(publication) = output.reply_publication
            && let Some(id) = reply.lines.first_mut()
        {
            *id = Line::from("Saved reply ").then(std::mem::take(id)).with(
                Tone::Plain,
                format!(" · publication {}", super::publication_name(publication)),
            );
        }
        Ok(output)
    }
}
