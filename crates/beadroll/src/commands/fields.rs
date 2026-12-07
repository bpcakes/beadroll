use std::ffi::{OsStr, OsString};

use beadroll_core::code::Code;
use beadroll_core::json::{Object, Value};
use beadroll_core::query::SortOrder;
use beadroll_core::text::repr_str;

use super::{Failure, split_args, text};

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

pub(crate) fn project_value(value: Value, fields: &[String]) -> Value {
    match value {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(|item| project_object(item, fields))
                .collect(),
        ),
        Value::Object(mut members) => {
            if let Some(Value::Array(issues)) = members.get_mut("issues") {
                let projected: Vec<Value> = std::mem::take(issues)
                    .into_iter()
                    .map(|item| project_object(item, fields))
                    .collect();
                *issues = projected;
                Value::Object(members)
            } else {
                project_object(Value::Object(members), fields)
            }
        }
        other => other,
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
        let choices: Vec<&str> = SortOrder::ALL.into_iter().map(SortOrder::as_str).collect();
        Failure::new(
            Code::Validation,
            format!(
                "unknown sort {}: --sort takes {}",
                repr_str(&name),
                choices.join(", ")
            ),
        )
    })
}
