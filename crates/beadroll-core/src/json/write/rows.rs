use indexmap::IndexMap;

use super::{Format, WriteError, write_str, write_value};
use crate::json::{Object, Value};

#[derive(Debug)]
pub struct SpacedRows {
    text: String,
    page: Option<(&'static str, Object)>,
}

impl SpacedRows {
    pub fn encode<T>(
        items: &[T],
        columns: &[&str],
        field: impl Fn(&T, &str) -> Option<Value>,
        page: Option<(&'static str, Object)>,
    ) -> Result<Self, WriteError> {
        let mut keys = IndexMap::with_capacity(columns.len());
        for &name in columns {
            let mut key = String::new();
            write_key(&mut key, name);
            keys.insert(name, key);
        }
        let mut text = String::new();
        // Field values sit inside a row and its array, plus the page object when present.
        let depth = if let Some((name, _)) = &page {
            text.push('{');
            write_key(&mut text, name);
            3
        } else {
            2
        };
        text.push('[');
        for (index, item) in items.iter().enumerate() {
            if index > 0 {
                text.push_str(", ");
            }
            text.push('{');
            let mut separator = "";
            for (&name, key) in &keys {
                if let Some(value) = field(item, name) {
                    text.push_str(separator);
                    text.push_str(key);
                    spaced(&mut text, &value, depth)?;
                    separator = ", ";
                }
            }
            text.push('}');
        }
        text.push(']');
        Ok(Self { text, page })
    }

    pub fn fields_mut(&mut self) -> Option<&mut Object> {
        self.page.as_mut().map(|(_, fields)| fields)
    }

    pub fn finish(mut self) -> Result<String, WriteError> {
        if let Some((array, fields)) = self.page {
            for (name, value) in &fields {
                if name != array {
                    self.text.push_str(", ");
                    write_key(&mut self.text, name);
                    spaced(&mut self.text, value, 1)?;
                }
            }
            self.text.push('}');
        }
        Ok(self.text)
    }
}

fn write_key(text: &mut String, name: &str) {
    write_str(text, name, Format::SPACED);
    text.push_str(": ");
}

fn spaced(text: &mut String, value: &Value, depth: usize) -> Result<(), WriteError> {
    write_value(text, value, Format::SPACED, depth, &|_, _| Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::write::WRITE_DEPTH;
    use crate::json::{Fields, parse, write};

    #[test]
    fn rows_match_spaced_json_for_absent_repeated_and_escaped_columns() {
        let json = r#"[{"a\"":null,"é\n":["🤔",1.5,{"key":true}]},{},{"é\n":"é\\"}]"#;
        let value = parse(json.as_bytes()).unwrap().value;
        let items = value.as_array().unwrap();
        let names = ["missing", "a\"", "é\n", "a\""];
        let field = |item: &Value, name: &str| item.get(name).cloned();
        let mut rows = SpacedRows::encode(items, &names, field, None).unwrap();
        assert!(rows.fields_mut().is_none());
        assert_eq!(rows.finish(), write(&value, Format::SPACED));

        let fields = Fields::new().with("count", 3_i64).into_object();
        let page = Some(("i\n", fields));
        let mut rows = SpacedRows::encode(items, &names, field, page).unwrap();
        let fields = rows.fields_mut().unwrap();
        fields.insert("i\n".to_owned(), Value::Null);
        fields.insert("late".to_owned(), Value::from("added"));
        let expected = Fields::new()
            .with("i\n", value)
            .with("count", 3_i64)
            .with("late", "added")
            .into_value();
        assert_eq!(rows.finish(), write(&expected, Format::SPACED));
    }

    #[test]
    fn empty_pages_keep_the_array_and_validate_trailing_fields() {
        let empty = || {
            SpacedRows::encode::<()>(&[], &[], |_, _| None, Some(("rows", Object::new()))).unwrap()
        };
        assert_eq!(empty().finish().unwrap(), r#"{"rows": []}"#);
        let mut page = empty();
        page.fields_mut()
            .unwrap()
            .insert("invalid".to_owned(), Value::Float(f64::INFINITY));
        assert_eq!(page.finish(), Err(WriteError::NotFinite("inf")));
    }

    #[test]
    fn row_depth_includes_the_enclosing_page() {
        let value = (2..WRITE_DEPTH).fold(Value::Null, |v, _| Value::Array(vec![v]));
        let items = [value];
        let field = |item: &Value, _: &str| Some(item.clone());
        let bare = SpacedRows::encode(&items, &["x"], field, None).unwrap();
        assert!(bare.finish().is_ok());
        let page = Some(("rows", Object::new()));
        assert_eq!(
            SpacedRows::encode(&items, &["x"], field, page).unwrap_err(),
            WriteError::TooDeep
        );
    }
}
