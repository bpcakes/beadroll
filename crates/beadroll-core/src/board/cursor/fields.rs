use crate::id::EventId;
use crate::json::{Object, Value};

pub(in super::super) enum FieldError {
    MissingString(&'static str),
    MissingInteger(&'static str),
    IntegerOutOfRange(&'static str),
    MissingArray(&'static str),
    NonStringId(&'static str),
    InvalidId(&'static str, String),
}

pub(in super::super) fn require_str<'a>(
    obj: &'a Object,
    field: &'static str,
) -> Result<&'a str, FieldError> {
    obj.get(field)
        .and_then(Value::as_str)
        .ok_or(FieldError::MissingString(field))
}

pub(in super::super) fn require_u64(obj: &Object, field: &'static str) -> Result<u64, FieldError> {
    let Some(Value::Int(int)) = obj.get(field) else {
        return Err(FieldError::MissingInteger(field));
    };
    u64::try_from(int.as_i128()).map_err(|_| FieldError::IntegerOutOfRange(field))
}

pub(in super::super) fn parse_id(text: &str, field: &'static str) -> Result<EventId, FieldError> {
    EventId::parse(text).ok_or_else(|| FieldError::InvalidId(field, text.to_owned()))
}

pub(in super::super) fn decode_ids<C: FromIterator<EventId>>(
    value: Option<&Value>,
    field: &'static str,
) -> Result<C, FieldError> {
    let Some(Value::Array(items)) = value else {
        return Err(FieldError::MissingArray(field));
    };
    items
        .iter()
        .map(|item| {
            let text = item.as_str().ok_or(FieldError::NonStringId(field))?;
            parse_id(text, field)
        })
        .collect()
}

pub(in super::super) fn encode_ids<'a>(ids: impl IntoIterator<Item = &'a EventId>) -> Value {
    Value::Array(
        ids.into_iter()
            .map(|id| Value::from(id.to_string()))
            .collect(),
    )
}
