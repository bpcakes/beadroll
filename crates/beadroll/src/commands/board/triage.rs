use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::rc::Rc;

use beadroll_core::board::{HandoffKind, QuestionOption};
use beadroll_core::code::Code;
use beadroll_core::id::EventId;
use beadroll_sync::{BoardWriteMode, ReplyAwaitMode};

use super::requests::RequestViewer;
use super::write::guard;
use super::{
    BoardCommandOutput, BoardContext, ChoiceArgs, PendingArgs, PullMode, ReadSnapshot, ReplyArgs,
    SelectedBoard, choose, queue, read, reviewed_reply,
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

pub(crate) struct Review {
    pub(crate) lines: Vec<Line>,
    pub(crate) request: Option<Request>,
}

pub(crate) struct Request {
    pub(crate) options: Vec<QuestionOption>,
    token: String,
    board: String,
    thread_id: String,
    as_handle: Option<OsString>,
    summary: String,
    effect: String,
}

pub(crate) enum Answer {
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

impl Item {
    pub(crate) fn thread(&self) -> Result<Vec<Line>, Failure> {
        let board = &self.board;
        Ok(read::render_single_thread(
            &board.selected.alias,
            &board.snap,
            self.uid,
            None,
            Some(&board.viewer),
            None,
        )?
        .lines)
    }

    pub(crate) fn review(&self, args: &PendingArgs) -> Result<Review, Failure> {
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
        let question = match tags.as_slice() {
            [tag] => projection.question_for(thread, tag),
            _ => None,
        };
        if let Some(question) = &question {
            sources.insert(question.uid);
        }
        let reports = projection.choices(thread);
        for &uid in &thread.message_order {
            if sources.contains(&uid)
                && let Some(message) = projection.message(uid)
            {
                read::render_message(
                    projection,
                    prefix,
                    message,
                    None,
                    reports.get(&uid),
                    &mut lines,
                );
            }
        }

        let mut review = Review {
            lines,
            request: None,
        };
        if args.pull == PullMode::Local {
            review.lines.push(Line::from(
                "Local review only. Run without --local to reply.",
            ));
        } else if snap.freshness.is_stale() {
            review
                .lines
                .push(Line::from("Cached review only. Refresh before replying."));
        } else {
            let item = guard::request(
                selected,
                projection,
                &snap.binding,
                &viewer.identity,
                &self.uid.to_string(),
                None,
            );
            match item {
                Ok(Some(item)) if question.is_some() || !item.requires_choice(projection) => {
                    review.request = Some(Request {
                        options: question.map_or_else(Vec::new, |q| q.details.options),
                        token: item.token,
                        board: alias.clone(),
                        thread_id: self.uid.to_string(),
                        as_handle: args.as_handle.clone(),
                        summary,
                        effect: effect(item.tag.handoff, &item.tag.by, handle),
                    });
                }
                Ok(_) => review.lines.push(Line::toned(
                    Tone::Warning,
                    "No single open question to answer. Check the full thread.",
                )),
                Err(error) if error.code == Code::AmbiguousTarget => review.lines.push(Line::toned(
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

impl Request {
    pub(crate) fn confirmation(&self, answer: &Answer) -> Vec<Line> {
        let action = match answer {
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
            Answer::Choose(option) => choose(
                ctx,
                &ChoiceArgs {
                    board: Some(self.board),
                    thread_id: self.thread_id,
                    as_handle: self.as_handle,
                    reply_to: None,
                    key: option.key,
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
                    await_mode: ReplyAwaitMode::Default,
                    write_mode: BoardWriteMode::RequirePull,
                },
                &self.token,
            ),
        }
        .map_err(|error| {
            if error.code == Code::ExpectationMismatch {
                error.with_hint("Run bead board triage again to review the current request.")
            } else {
                error
            }
        })?;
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
