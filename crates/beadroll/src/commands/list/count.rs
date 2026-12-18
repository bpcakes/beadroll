use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsStr;

use beadroll_core::code::Code;
use beadroll_core::event::Field;
use beadroll_core::json::{Fields, Value};
use beadroll_core::state::Issue;
use beadroll_core::text::{repr_str, strip};

use super::{Context, Failure, ListArgs, OutputMode, Reply, with_matches};
use crate::cli::visible;
use crate::commands::{Line, text};

const UNLABELED: &str = "(unlabeled)";
const UNASSIGNED: &str = "(unassigned)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CountBy {
    Status,
    Label,
    Type,
    Priority,
    Assignee,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum GroupKey<'a> {
    Missing(&'static str),
    Named(Cow<'a, str>),
}

impl GroupKey<'_> {
    fn as_json(&self) -> Option<&str> {
        match self {
            Self::Missing(_) => None,
            Self::Named(name) => Some(name.as_ref()),
        }
    }
}

type Groups<'a> = BTreeMap<GroupKey<'a>, i64>;

impl CountBy {
    const ALL: [Self; 5] = [
        Self::Status,
        Self::Label,
        Self::Type,
        Self::Priority,
        Self::Assignee,
    ];

    pub(crate) const NAMES: [&'static str; 5] = [
        Self::Status.as_str(),
        Self::Label.as_str(),
        Self::Type.as_str(),
        Self::Priority.as_str(),
        Self::Assignee.as_str(),
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Status => "status",
            Self::Label => "label",
            Self::Type => "type",
            Self::Priority => "priority",
            Self::Assignee => "assignee",
        }
    }

    const fn missing_label(self) -> Option<&'static str> {
        match self {
            Self::Label => Some(UNLABELED),
            Self::Assignee => Some(UNASSIGNED),
            Self::Status | Self::Type | Self::Priority => None,
        }
    }

    fn parse(raw: &OsStr) -> Result<Self, Failure> {
        let name = text(raw)?;
        Self::ALL
            .into_iter()
            .find(|field| field.as_str() == name)
            .ok_or_else(|| {
                Failure::new(
                    Code::Validation,
                    format!(
                        "unknown grouping {} for --by, expected {}",
                        repr_str(&name),
                        Self::NAMES.join(", ")
                    ),
                )
            })
    }

    fn tally<'a>(self, items: &[&'a Issue]) -> Result<Groups<'a>, Failure> {
        let mut groups = Groups::new();
        for issue in items {
            let key = match self {
                Self::Status => GroupKey::Named(issue.status().into()),
                Self::Type => GroupKey::Named(issue.issue_type().into()),
                Self::Priority => GroupKey::Named(format!("P{}", issue.priority()).into()),
                Self::Assignee => match issue
                    .read_field(Field::Assignee)?
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                {
                    Some(name) => GroupKey::Named(Cow::Borrowed(name)),
                    None => GroupKey::Missing(UNASSIGNED),
                },
                Self::Label if issue.labels().is_empty() => GroupKey::Missing(UNLABELED),
                Self::Label => {
                    for label in issue.labels() {
                        *groups
                            .entry(GroupKey::Named(label.as_str().into()))
                            .or_default() += 1;
                    }
                    continue;
                }
            };
            *groups.entry(key).or_default() += 1;
        }
        Ok(groups)
    }

    fn human(self, total: usize, groups: Groups<'_>) -> Reply {
        let missing = self.missing_label();
        let mut lines = vec![format!("{total} total")];
        for (key, n) in groups {
            let name = match key {
                GroupKey::Missing(label) => Cow::Borrowed(label),
                GroupKey::Named(name) if needs_quotes(&name, missing) => {
                    Cow::Owned(repr_str(&name))
                }
                GroupKey::Named(name) => name,
            };
            lines.push(format!("  {n}  {name}"));
        }
        Reply::new(Value::Null, lines)
    }
}

fn needs_quotes(name: &str, missing: Option<&str>) -> bool {
    missing == Some(name)
        || name.is_empty()
        || strip(name) != name
        || name.starts_with(['\'', '"'])
        || visible(name) != name
}

fn json(total: usize, groups: Option<Groups<'_>>) -> Reply {
    let rows = groups.map(|groups| {
        groups
            .into_iter()
            .map(|(key, n)| Fields::new().with("key", key.as_json()).with("count", n))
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
    use std::ffi::OsStr;

    use super::*;
    use crate::testing::texts;
    use beadroll_test_support::json;

    #[test]
    fn every_advertised_grouping_name_parses_to_its_variant() {
        assert_eq!(CountBy::ALL.len(), CountBy::NAMES.len());
        for (field, name) in CountBy::ALL.into_iter().zip(CountBy::NAMES) {
            assert_eq!(CountBy::parse(OsStr::new(name)).unwrap(), field);
        }
    }

    #[test]
    fn missing_and_quoted_literal_keys_render_distinctly() {
        for (field, missing) in [(CountBy::Label, UNLABELED), (CountBy::Assignee, UNASSIGNED)] {
            let quoted = repr_str(missing);
            let double_quoted = format!("\"{missing}\"");
            let groups = Groups::from([
                (GroupKey::Missing(missing), 2),
                (GroupKey::Named(Cow::Borrowed(" ")), 1),
                (GroupKey::Named(Cow::Borrowed(missing)), 1),
                (GroupKey::Named(Cow::Borrowed(&quoted)), 1),
                (GroupKey::Named(Cow::Borrowed(&double_quoted)), 1),
            ]);
            let human = field.human(6, groups.clone());
            assert_eq!(
                texts(&human.lines),
                [
                    "6 total".to_owned(),
                    format!("  2  {missing}"),
                    "  1  ' '".to_owned(),
                    format!("  1  '{double_quoted}'"),
                    format!("  1  \"{quoted}\""),
                    format!("  1  {quoted}"),
                ]
            );
            assert_eq!(
                json(6, Some(groups)).result(),
                json!({
                    "count": 6,
                    "groups": [
                        {"key": null, "count": 2},
                        {"key": " ", "count": 1},
                        {"key": double_quoted, "count": 1},
                        {"key": quoted, "count": 1},
                        {"key": missing, "count": 1}
                    ]
                })
            );
        }
    }

    #[test]
    fn dimensions_without_missing_groups_leave_sentinel_literals_unquoted() {
        for field in [CountBy::Status, CountBy::Type, CountBy::Priority] {
            let groups = Groups::from([
                (GroupKey::Named(Cow::Borrowed(UNASSIGNED)), 1),
                (GroupKey::Named(Cow::Borrowed(UNLABELED)), 2),
            ]);
            let human = field.human(3, groups);
            assert_eq!(
                texts(&human.lines),
                [
                    "3 total".to_owned(),
                    format!("  1  {UNASSIGNED}"),
                    format!("  2  {UNLABELED}"),
                ]
            );
        }
    }
}
