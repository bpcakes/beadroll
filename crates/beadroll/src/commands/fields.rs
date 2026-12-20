use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::json::{Object, Value};
use beadroll_core::query::SortOrder;
use beadroll_core::text::repr_str;
use beadroll_core::view::{Brief, Detail};

use super::{Failure, split_args, text};

pub(crate) const BRIEF_FIELDS: &[&[&str]] = &[Brief::FIELD_NAMES];
pub(crate) const READY_FIELDS: &[&[&str]] = &[Brief::FIELD_NAMES, &["leverage", "landed"]];
pub(crate) const SEARCH_FIELDS: &[&[&str]] = &[Brief::FIELD_NAMES, &["matches"]];
pub(crate) const DETAIL_FIELDS: &[&[&str]] =
    &[Detail::FIELD_NAMES, &["claim_history", "reopen_reason"]];
pub(crate) const TREE_FIELDS: &[&[&str]] = &[&[
    "id",
    "uid",
    "title",
    "status",
    "priority",
    "issue_type",
    "depth",
    "parent",
    "blocked",
    "blocked_by",
    "claim_owner",
    "provisional_owners",
    "branch",
    "children_done",
    "children_total",
    "cycle",
    "shared",
]];
pub(crate) const CONTEXT_FIELDS: &[&[&str]] = &[&[
    "issue",
    "leverage",
    "ancestors",
    "predecessors",
    "dependents",
    "active_siblings",
    "git",
    "unpublished",
]];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectTarget {
    Root,
    ArrayKey(&'static str),
    ArrayKeys(&'static [&'static str]),
    ObjectKey(&'static str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProjectionVariant {
    pub(crate) when: &'static str,
    pub(crate) target: ProjectTarget,
    pub(crate) fields: &'static [&'static [&'static str]],
}

impl ProjectionVariant {
    pub(crate) const fn root(
        when: &'static str,
        fields: &'static [&'static [&'static str]],
    ) -> ProjectionVariant {
        ProjectionVariant {
            when,
            target: ProjectTarget::Root,
            fields,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ProjectionSpec {
    pub(crate) target: ProjectTarget,
    pub(crate) fields: &'static [&'static [&'static str]],
    pub(crate) variants: &'static [ProjectionVariant],
}

impl ProjectionSpec {
    pub(crate) const fn root(fields: &'static [&'static [&'static str]]) -> ProjectionSpec {
        ProjectionSpec {
            target: ProjectTarget::Root,
            fields,
            variants: &[],
        }
    }

    pub(crate) const fn array_key(
        key: &'static str,
        fields: &'static [&'static [&'static str]],
    ) -> ProjectionSpec {
        ProjectionSpec {
            target: ProjectTarget::ArrayKey(key),
            fields,
            variants: &[],
        }
    }

    pub(crate) const fn variants(
        mut self,
        variants: &'static [ProjectionVariant],
    ) -> ProjectionSpec {
        self.variants = variants;
        self
    }
}

pub(crate) fn parse_fields(
    raw: &[OsString],
    allowed: &[&[&str]],
) -> Result<Option<Vec<String>>, Failure> {
    if raw.is_empty() {
        return Ok(None);
    }
    let examples = || {
        allowed
            .iter()
            .flat_map(|group| group.iter().copied())
            .take(3)
            .collect::<Vec<_>>()
            .join(",")
    };
    let parts = split_args(raw);
    if parts.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            format!(
                "--fields needs at least one field name, such as {}",
                examples()
            ),
        ));
    }
    let mut seen = BTreeSet::new();
    let mut fields = Vec::with_capacity(parts.len());
    for part in parts {
        let name = text(&part)?;
        if !valid_field_name(&name) {
            return Err(Failure::new(
                Code::Validation,
                format!(
                    "invalid field name {}. Use names such as {}",
                    repr_str(&name),
                    examples(),
                ),
            ));
        }
        require_field(&name, allowed)?;
        if seen.insert(name.clone()) {
            fields.push(name);
        }
    }
    Ok(Some(fields))
}

pub(super) fn require_field(name: &str, allowed: &[&[&str]]) -> Result<(), Failure> {
    if allowed.iter().any(|group| group.contains(&name)) {
        return Ok(());
    }
    let known: Vec<&str> = allowed
        .iter()
        .flat_map(|group| group.iter().copied())
        .collect();
    Err(Failure::new(
        Code::Validation,
        format!(
            "unknown field {}; valid fields: {}",
            repr_str(name),
            known.join(", ")
        ),
    ))
}

fn valid_field_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(crate) fn project_value(mut value: Value, fields: &[String], target: ProjectTarget) -> Value {
    match (target, &mut value) {
        (ProjectTarget::Root, Value::Array(items)) => project_rows(items, fields),
        (ProjectTarget::Root, obj) => project_object(obj, fields),
        (ProjectTarget::ArrayKey(key), Value::Object(members)) => {
            project_array(members, key, fields)
        }
        (ProjectTarget::ArrayKeys(keys), Value::Object(members)) => {
            for key in keys {
                project_array(members, key, fields);
            }
        }
        (ProjectTarget::ObjectKey(key), Value::Object(members)) => {
            if let Some(item) = members.get_mut(key) {
                project_object(item, fields);
            }
        }
        _ => {}
    }
    value
}

fn project_array(members: &mut Object, key: &str, fields: &[String]) {
    if let Some(Value::Array(items)) = members.get_mut(key) {
        project_rows(items, fields);
    }
}

fn project_rows(items: &mut [Value], fields: &[String]) {
    for item in items {
        project_object(item, fields);
    }
}

fn project_object(value: &mut Value, fields: &[String]) {
    let Value::Object(members) = value else {
        return;
    };
    let mut out = Object::with_capacity(fields.len().min(members.len()));
    for field in fields {
        if let Some(val) = members.shift_remove(field.as_str()) {
            out.insert(field.clone(), val);
        }
    }
    **members = out;
}

pub(crate) fn parse_sort(raw: Option<&OsStr>) -> Result<SortOrder, Failure> {
    let Some(raw) = raw else {
        return Ok(SortOrder::Priority);
    };
    let name = text(raw)?;
    SortOrder::named(&name).ok_or_else(|| {
        Failure::new(
            Code::Validation,
            format!(
                "unknown sort {}: --sort takes {}",
                repr_str(&name),
                SortOrder::NAMES.join(", ")
            ),
        )
    })
}

#[cfg(test)]
mod tests {
    use beadroll_core::json::{Fields, Value};

    use super::{BRIEF_FIELDS, ProjectTarget, parse_fields, project_value};

    fn fields(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn parse_fields_rejects_flag_like_or_unknown_names_and_deduplicates_in_order() {
        let raw = |items: &[&str]| {
            items
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>()
        };
        let parsed = parse_fields(&raw(&["id,title", "title,status,id"]), BRIEF_FIELDS).unwrap();
        assert_eq!(parsed, Some(fields(&["id", "title", "status"])));
        for bad in ["--offline", "-a", "id,--offline", "a.b", "has space", "iud"] {
            let err = parse_fields(&raw(&[bad]), BRIEF_FIELDS).expect_err(bad);
            assert_eq!(err.code, beadroll_core::code::Code::Validation, "{bad}");
        }
    }

    #[test]
    fn root_target_projects_arrays_and_objects_directly() {
        let array = Value::Array(vec![
            Fields::new()
                .with("id", "ex-1")
                .with("title", "First")
                .with("status", "open")
                .into_value(),
            Fields::new()
                .with("id", "ex-2")
                .with("title", "Second")
                .with("status", "closed")
                .into_value(),
        ]);
        let projected_array = project_value(array, &fields(&["title", "id"]), ProjectTarget::Root);
        let items = projected_array.as_array().expect("array result");
        assert_eq!(items.len(), 2);
        let keys: Vec<&str> = items[0]
            .as_object()
            .expect("object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, ["title", "id"]);

        let bundle = Fields::new()
            .with("issue", Fields::new().with("id", "ex-1").into_value())
            .with(
                "issues",
                Value::Array(vec![Fields::new().with("id", "ex-2").into_value()]),
            )
            .with("git", Fields::new().with("branch", "main").into_value())
            .into_value();
        let projected_bundle = project_value(bundle, &fields(&["issue"]), ProjectTarget::Root);
        let obj = projected_bundle.as_object().expect("root object");
        let root_keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        assert_eq!(
            root_keys,
            ["issue"],
            "Root target must not special-case an inner 'issues' key"
        );
    }

    #[test]
    fn array_key_target_keeps_outer_envelope_and_projects_inner_rows() {
        let page = Fields::new()
            .with(
                "issues",
                Value::Array(vec![
                    Fields::new()
                        .with("id", "ex-1")
                        .with("title", "Alpha")
                        .with("priority", 1_i64)
                        .into_value(),
                ]),
            )
            .with("total", 1_i64)
            .with("limit", 50_i64)
            .with("offset", 0_i64)
            .with("has_more", false)
            .into_value();
        let projected = project_value(
            page,
            &fields(&["id", "title"]),
            ProjectTarget::ArrayKey("issues"),
        );
        assert_eq!(projected.get("total").and_then(Value::as_i64), Some(1));
        assert_eq!(
            projected.get("has_more").and_then(Value::as_bool),
            Some(false)
        );
        let rows = projected
            .get("issues")
            .and_then(Value::as_array)
            .expect("issues array");
        let row_keys: Vec<&str> = rows[0]
            .as_object()
            .expect("row object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(row_keys, ["id", "title"]);

        let tree = Fields::new()
            .with("roots", vec!["ex-1"])
            .with(
                "nodes",
                Value::Array(vec![
                    Fields::new()
                        .with("id", "ex-1")
                        .with("depth", 0_i64)
                        .with("title", "Epic")
                        .into_value(),
                ]),
            )
            .into_value();
        let projected_tree = project_value(
            tree,
            &fields(&["id", "depth"]),
            ProjectTarget::ArrayKey("nodes"),
        );
        assert_eq!(
            projected_tree
                .get("roots")
                .and_then(Value::as_array)
                .map(<[_]>::len),
            Some(1)
        );
        let nodes = projected_tree
            .get("nodes")
            .and_then(Value::as_array)
            .expect("nodes array");
        let node_keys: Vec<&str> = nodes[0]
            .as_object()
            .expect("node object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(node_keys, ["id", "depth"]);
    }
}
