use super::{Object, Value};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Fields(Object);

impl Fields {
    pub fn new() -> Fields {
        Fields(Object::new())
    }

    pub fn from_object(object: Object) -> Fields {
        Fields(object)
    }

    pub fn with(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.set(key, value);
        self
    }

    pub fn with_some<V: Into<Value>>(mut self, key: &str, value: Option<V>) -> Self {
        self.set_some(key, value);
        self
    }

    pub fn with_non_empty<V: Into<Value>>(mut self, key: &str, items: Vec<V>) -> Self {
        self.set_non_empty(key, items);
        self
    }

    pub fn set(&mut self, key: &str, value: impl Into<Value>) -> &mut Self {
        self.0.insert(key.to_owned(), value.into());
        self
    }

    pub fn set_some<V: Into<Value>>(&mut self, key: &str, value: Option<V>) -> &mut Self {
        if let Some(value) = value {
            self.0.insert(key.to_owned(), value.into());
        }
        self
    }

    pub(crate) fn set_non_empty<V: Into<Value>>(&mut self, key: &str, items: Vec<V>) -> &mut Self {
        if !items.is_empty() {
            self.0.insert(key.to_owned(), Value::from(items));
        }
        self
    }

    pub fn extend(&mut self, other: Object) -> &mut Self {
        self.0.extend(other);
        self
    }

    pub fn into_object(self) -> Object {
        self.0
    }

    pub fn into_value(self) -> Value {
        Value::from(self.0)
    }
}

impl From<Fields> for Object {
    fn from(fields: Fields) -> Object {
        fields.0
    }
}

impl From<Fields> for Value {
    fn from(fields: Fields) -> Value {
        Value::from(fields.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_insertion_order_and_skips_absent_or_empty_members() {
        let built = Fields::new()
            .with("first", "one")
            .with_some("omitted", Option::<&str>::None)
            .with_some("kept", Some(2_i64))
            .with_non_empty("empty", Vec::<&str>::new())
            .with_non_empty("items", vec!["a", "b"])
            .into_object();
        let keys: Vec<&str> = built.keys().map(String::as_str).collect();
        assert_eq!(keys, ["first", "kept", "items"]);
        assert_eq!(built["first"], Value::from("one"));
        assert_eq!(built["kept"], Value::from(2_i64));
        assert_eq!(built["items"], Value::from(vec!["a", "b"]));
    }
}
