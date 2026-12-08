use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

use beadroll_core::code::Code;
use beadroll_core::json::{Fields, Value};
use beadroll_core::op::OpName;
use beadroll_core::text::{str_of, strip};
use beadroll_store::view_selecting;
use beadroll_sync::writing_spent;

use super::{
    Context, Failure, Line, Lookup, Outcome, arg_text, encodable, holds_nothing, need_tracker,
    read_utf8, written,
};
use crate::commands::args::TextValidity;

const USAGE: &str =
    "usage: bead comments [list] ISSUE; to add a comment, use: bead comments add ISSUE TEXT";

pub(crate) struct CommentArgs {
    pub(crate) words: Vec<OsString>,
    pub(crate) message: Option<OsString>,
    pub(crate) file: Option<OsString>,
    pub(crate) author: Option<OsString>,
    pub(crate) lookup: Lookup,
}

pub(crate) fn comments(ctx: &Context<'_>, args: &CommentArgs) -> Result<Outcome, Failure> {
    let (action, words) = match args.words.split_first() {
        Some((first, rest)) if matches!(first.as_bytes(), b"add" | b"list") => {
            (first.as_bytes(), rest)
        }
        _ => (&b"list"[..], &args.words[..]),
    };
    let Some(key) = words.first() else {
        let usage = if action == b"add" {
            "usage: bead comments add ISSUE TEXT"
        } else {
            USAGE
        };
        return Err(Failure::new(Code::Validation, usage));
    };
    if action == b"add" {
        return add(ctx, args, key, &words[1..]);
    }
    if words.len() != 1 || args.message.is_some() || args.file.is_some() || args.author.is_some() {
        return Err(Failure::new(Code::Validation, USAGE));
    }
    let target = args.lookup.parse(key)?;
    let (st, uid) = view_selecting(ctx.ws, |st| {
        need_tracker(st)?;
        let uid = target.resolve(st)?.uid();
        Ok::<_, Failure>((uid, vec![uid]))
    })?;
    let issue = st
        .issue(uid)
        .ok_or_else(|| super::issue_not_found(uid.to_string().as_bytes()))?;
    let comments = st.comments(issue.hydrated()?);
    let mut lines: Vec<Line> = Vec::new();
    let mut result = Vec::with_capacity(comments.len());
    for comment in comments {
        let or = |value: &Value| {
            if value.truthy() {
                str_of(value)
            } else {
                "?".to_owned()
            }
        };
        let created: String = or(&comment.created_at).chars().take(16).collect();
        lines.extend(written(
            "",
            &format!("[{created}] {}:", or(&comment.author)),
            &str_of(&comment.text),
        ));
        result.push(Value::from(comment));
    }
    if lines.is_empty() {
        lines.push("No comments".into());
    }
    Ok(Outcome::new(Value::Array(result), lines).answered_from(st))
}

struct CommentAdded {
    id: String,
    issue_id: String,
    text: String,
}

impl From<CommentAdded> for Value {
    fn from(added: CommentAdded) -> Value {
        Fields::new()
            .with("id", added.id)
            .with("issue_id", added.issue_id)
            .with("text", added.text)
            .into_value()
    }
}

fn add(
    ctx: &Context<'_>,
    args: &CommentArgs,
    key: &OsString,
    rest: &[OsString],
) -> Result<Outcome, Failure> {
    let given = [
        args.message.as_ref().is_some_and(|m| !m.is_empty()),
        args.file.as_ref().is_some_and(|f| !f.is_empty()),
        !rest.is_empty(),
    ];
    if given.iter().filter(|given| **given).count() > 1 {
        return Err(Failure::usage(
            "give the comment's text one way: as words, with -m or with -f",
            "",
        ));
    }
    let target = args.lookup.parse(key)?;
    let (text, valid) = match (&args.message, &args.file) {
        (Some(message), _) if !message.is_empty() => arg_text(message),
        (_, Some(file)) if !file.is_empty() => (
            read_utf8(file, OsStr::new("the comment file"))?,
            TextValidity::Utf8,
        ),
        _ => {
            let joined = rest
                .iter()
                .map(|w| w.as_bytes())
                .collect::<Vec<_>>()
                .join(&b' ');
            arg_text(&OsString::from_vec(joined))
        }
    };
    if strip(&text).is_empty() {
        return Err(Failure::new(Code::Validation, "comment text is required"));
    }
    if args.author.as_deref().is_some_and(holds_nothing) {
        return Err(Failure::new(Code::Validation, "--author needs a name"));
    }
    let author = args.author.as_deref().map(arg_text);
    let ((id, issue_key), spent) = writing_spent(ctx.ws, ctx.actor, |tx| {
        let (uid, issue_key) = {
            let st = tx.state()?;
            need_tracker(st)?;
            let issue = target.resolve(st)?;
            (issue.uid().to_string(), issue.key().to_owned())
        };
        let data = Fields::new()
            .with("text", text.as_str())
            .with_some("author", author.as_ref().map(|(author, _)| author.as_str()))
            .into_object();
        let id = tx
            .emit(OpName::Comment, Some(&uid), data, None)?
            .to_string();
        let author_valid = author.as_ref().map_or(TextValidity::Utf8, |(_, ok)| *ok);
        encodable(valid.and(author_valid))?;
        Ok::<_, Failure>((id, issue_key))
    })?;
    let line = format!("Comment added to {issue_key}");
    let result = CommentAdded {
        id,
        issue_id: issue_key,
        text,
    };
    Ok(Outcome::new(result, vec![line]).wrote_in(spent))
}
