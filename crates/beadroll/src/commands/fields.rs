use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::json::{Object, Value};
use beadroll_core::query::SortOrder;
use beadroll_core::text::repr_str;

use super::{Failure, split_args, text};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectTarget {
    Root,
    ArrayKey(&'static str),
}

pub(crate) fn parse_fields(raw: &[OsString]) -> Result<Option<Vec<String>>, Failure> {
    if raw.is_empty() {
        return Ok(None);
    }
    let parts = split_args(raw);
    if parts.is_empty() {
        return Err(Failure::new(
            Code::Validation,
            "--fields needs at least one field name, such as id,title,status",
        ));
    }
    let mut fields = Vec::with_capacity(parts.len());
    for part in parts {
        let name = text(&part)?;
        if !fields.contains(&name) {
            fields.push(name);
        }
    }
    Ok(Some(fields))
}

pub(crate) fn project_value(value: Value, fields: &[String], target: ProjectTarget) -> Value {
    match (target, value) {
        (ProjectTarget::Root, Value::Array(items)) => Value::Array(
            items
                .into_iter()
                .map(|item| project_object(item, fields))
                .collect(),
        ),
        (ProjectTarget::Root, obj @ Value::Object(_)) => project_object(obj, fields),
        (ProjectTarget::ArrayKey(key), Value::Object(mut members)) => {
            if let Some(Value::Array(items)) = members.get_mut(key) {
                let projected: Vec<Value> = std::mem::take(items)
                    .into_iter()
                    .map(|item| project_object(item, fields))
                    .collect();
                *items = projected;
            }
            Value::Object(members)
        }
        (_, other) => other,
    }
}

fn project_object(value: Value, fields: &[String]) -> Value {
    let Value::Object(mut members) = value else {
        return value;
    };
    let mut out = Object::with_capacity(fields.len());
    for field in fields {
        if let Some(val) = members.shift_remove(field.as_str()) {
            out.insert(field.clone(), val);
        }
    }
    Value::from(out)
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

    use super::{ProjectTarget, project_value};

    fn fields(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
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
