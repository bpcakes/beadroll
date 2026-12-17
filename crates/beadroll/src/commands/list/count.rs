use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::code::Code;
use beadroll_core::event::Field;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::Issue;
use beadroll_core::text::repr_str;

use super::{Context, Failure, ListArgs, OutputMode, Reply, with_matches};
use crate::commands::{Line, text};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CountBy {
    Status,
    Label,
    Type,
    Priority,
    Assignee,
}

type Groups<'a> = BTreeMap<Option<Cow<'a, str>>, i64>;

impl CountBy {
    pub(crate) const NAMES: [&'static str; 5] = ["status", "label", "type", "priority", "assignee"];

    fn parse(raw: &OsStr) -> Result<Self, Failure> {
        let name = text(raw)?;
        match name.as_str() {
            "status" => Ok(Self::Status),
            "label" => Ok(Self::Label),
            "type" => Ok(Self::Type),
            "priority" => Ok(Self::Priority),
            "assignee" => Ok(Self::Assignee),
            _ => Err(Failure::new(
                Code::Validation,
                format!(
                    "unknown grouping {} for --by, expected {}",
                    repr_str(&name),
                    Self::NAMES.join(", ")
                ),
            )),
        }
    }

    fn tally<'a>(self, items: &[&'a Issue]) -> Result<Groups<'a>, Failure> {
        let mut groups = Groups::new();
        for issue in items {
            let key = match self {
                Self::Status => Some(issue.status().into()),
                Self::Type => Some(issue.issue_type().into()),
                Self::Priority => Some(format!("P{}", issue.priority()).into()),
                Self::Assignee => issue
                    .read_field(Field::Assignee)?
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .map(Cow::Borrowed),
                Self::Label if issue.labels().is_empty() => None,
                Self::Label => {
                    for label in issue.labels() {
                        *groups.entry(Some(label.as_str().into())).or_default() += 1;
                    }
                    continue;
                }
            };
            *groups.entry(key).or_default() += 1;
        }
        Ok(groups)
    }

    fn human(self, total: usize, groups: Groups<'_>) -> Reply {
        let missing = if self == Self::Label {
            "(unlabeled)"
        } else {
            "(unassigned)"
        };
        let mut lines = vec![format!("{total} total")];
        for (key, n) in groups {
            let name = match key {
                Some(name) if name == missing || name.is_empty() => Cow::Owned(repr_str(&name)),
                Some(name) => name,
                None => Cow::Borrowed(missing),
            };
            lines.push(format!("  {n}  {name}"));
        }
        Reply::new(Value::Null, lines)
    }
}

fn json(total: usize, groups: Option<Groups<'_>>) -> Reply {
    let rows = groups.map(|groups| {
        groups
            .into_iter()
            .map(|(key, n)| Fields::new().with("key", key.as_deref()).with("count", n))
            .collect::<Vec<_>>()
    });
    let result = Fields::new()
        .with("count", total as i64)
        .with_some("groups", rows);
    Reply::new(result, Vec::<Line>::new())
}

pub(crate) fn count(
    ctx: &Context<'_>,
    args: &ListArgs,
    by: Option<&OsStr>,
) -> Result<Reply, Failure> {
    let by = by.map(CountBy::parse).transpose()?;
    with_matches(ctx, args, |_, items| {
        let total = items.len();
        let reply = match ctx.output {
            OutputMode::Human => match by {
                None => Reply::new(Value::Null, vec![total.to_string()]),
                Some(field) => field.human(total, field.tally(&items)?),
            },
            OutputMode::Json => json(total, by.map(|field| field.tally(&items)).transpose()?),
        };
        Ok(reply.settled())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::texts;
    use beadroll_test_support::json;

    #[test]
    fn missing_groups_stay_distinct_from_literal_keys() {
        for (field, name) in [
            (CountBy::Label, "(unlabeled)"),
            (CountBy::Assignee, "(unassigned)"),
        ] {
            let groups = Groups::from([(Some(name.into()), 1), (None, 2)]);
            let human = field.human(3, groups.clone());
            assert_eq!(
                texts(&human.lines),
                [
                    "3 total".to_owned(),
                    format!("  2  {name}"),
                    format!("  1  '{name}'")
                ]
            );
            assert_eq!(
                json(3, Some(groups)).result(),
                json!({
                    "count": 3,
                    "groups": [{"key": null, "count": 2}, {"key": name, "count": 1}]
                })
            );
        }
    }
}
