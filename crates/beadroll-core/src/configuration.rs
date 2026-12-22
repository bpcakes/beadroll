use crate::json::{self, Object, ParseError, Value};
use crate::label::is_valid_dimension;
use crate::text::{repr_str, strip};

pub fn is_workspace_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    (1..=100).contains(&bytes.len())
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ConfigurationError {
    #[error("is not valid JSON")]
    InvalidJson(#[from] ParseError),
    #[error("must hold a JSON object")]
    NotObject,
    #[error("{} must be a {expected}", repr_str(key))]
    WrongType {
        key: &'static str,
        expected: &'static str,
    },
    #[error("{} must not be empty", repr_str(key))]
    Empty { key: &'static str },
    #[error("{} entries must not be empty", repr_str(key))]
    EmptyItem { key: &'static str },
    #[error(
        "{} entry {} must not contain commas, control characters, or surrounding whitespace",
        repr_str(key),
        repr_str(value)
    )]
    InvalidLabelPattern { key: &'static str, value: String },
    #[error(
        "{} entry {} is not a valid dimension name",
        repr_str(key),
        repr_str(value)
    )]
    InvalidDimension { key: &'static str, value: String },
}

impl ConfigurationError {
    pub fn message(&self, origin: &str) -> String {
        match self {
            Self::InvalidJson(_) | Self::NotObject => format!("{origin} {self}"),
            Self::WrongType { .. }
            | Self::Empty { .. }
            | Self::EmptyItem { .. }
            | Self::InvalidLabelPattern { .. }
            | Self::InvalidDimension { .. } => format!("{origin}: {self}"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhereCapture {
    Enabled,
    Disabled,
}

impl WhereCapture {
    const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// ```compile_fail,E0277
/// use beadroll_core::configuration::Configuration;
/// fn bypass<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Configuration, D::Error> {
///     <Configuration as serde::Deserialize<'de>>::deserialize(d)
/// }
/// ```
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Configuration {
    members: Object,
}

fn nonempty(key: &'static str, text: &str) -> Result<(), ConfigurationError> {
    if text.is_empty() {
        return Err(ConfigurationError::Empty { key });
    }
    Ok(())
}

fn validate_label_list(key: &'static str, value: &Value) -> Result<(), ConfigurationError> {
    let Value::Array(items) = value else {
        return Err(ConfigurationError::WrongType {
            key,
            expected: "list of str",
        });
    };
    for item in items {
        let Value::Str(text) = item else {
            return Err(ConfigurationError::WrongType {
                key,
                expected: "list of str",
            });
        };
        if strip(text).is_empty() {
            return Err(ConfigurationError::EmptyItem { key });
        }
        if strip(text) != text || text.contains(',') || text.chars().any(char::is_control) {
            return Err(ConfigurationError::InvalidLabelPattern {
                key,
                value: text.clone(),
            });
        }
    }
    Ok(())
}

fn validate_dimension_list(key: &'static str, value: &Value) -> Result<(), ConfigurationError> {
    validate_label_list(key, value)?;
    if let Value::Array(items) = value {
        for item in items {
            if let Value::Str(text) = item
                && !is_valid_dimension(text)
            {
                return Err(ConfigurationError::InvalidDimension {
                    key,
                    value: text.clone(),
                });
            }
        }
    }
    Ok(())
}

fn string_list<'a>(members: &'a Object, key: &str) -> Vec<&'a str> {
    let Some(Value::Array(items)) = json::member(members, key) else {
        return Vec::new();
    };
    items.iter().filter_map(Value::as_str).collect()
}

pub fn read(bytes: &[u8]) -> Result<Configuration, ConfigurationError> {
    Configuration::read(bytes)
}

impl Configuration {
    pub fn read(bytes: &[u8]) -> Result<Self, ConfigurationError> {
        Self::from_value(json::parse(bytes)?.value)
    }

    pub fn from_value(value: Value) -> Result<Self, ConfigurationError> {
        let Value::Object(members) = value else {
            return Err(ConfigurationError::NotObject);
        };
        Self::from_object(*members)
    }

    pub fn from_object(members: Object) -> Result<Self, ConfigurationError> {
        for key in ["workspace", "ref", "remote"] {
            if let Some(value) = members.get(key) {
                let Value::Str(text) = value else {
                    return Err(ConfigurationError::WrongType {
                        key,
                        expected: "str",
                    });
                };
                nonempty(key, text)?;
            }
        }
        if let Some(value) = members.get("where")
            && !matches!(value, Value::Bool(_))
        {
            return Err(ConfigurationError::WrongType {
                key: "where",
                expected: "bool",
            });
        }
        if let Some(value) = members.get("ready_exclude_labels") {
            validate_label_list("ready_exclude_labels", value)?;
        }
        if let Some(value) = members.get("exclusive_dimensions") {
            validate_dimension_list("exclusive_dimensions", value)?;
        }
        if let Some(value) = members.get("lint_closed_dimensions") {
            validate_dimension_list("lint_closed_dimensions", value)?;
        }
        Ok(Self { members })
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    pub fn workspace(&self) -> Option<&str> {
        json::member(&self.members, "workspace").and_then(Value::as_str)
    }

    pub fn ref_name(&self) -> Option<&str> {
        json::member(&self.members, "ref").and_then(Value::as_str)
    }

    pub fn remote(&self) -> Option<&str> {
        json::member(&self.members, "remote").and_then(Value::as_str)
    }

    pub fn project(&self) -> Option<&str> {
        json::member(&self.members, "project")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
    }

    pub fn where_capture(&self) -> Option<WhereCapture> {
        json::member(&self.members, "where")
            .and_then(Value::as_bool)
            .map(|enabled| {
                if enabled {
                    WhereCapture::Enabled
                } else {
                    WhereCapture::Disabled
                }
            })
    }

    pub fn ready_exclude_labels(&self) -> Vec<&str> {
        string_list(&self.members, "ready_exclude_labels")
    }

    pub fn exclusive_dimensions(&self) -> Option<Vec<&str>> {
        let Value::Array(items) = json::member(&self.members, "exclusive_dimensions")? else {
            return None;
        };
        Some(items.iter().filter_map(Value::as_str).collect())
    }

    pub fn lint_closed_dimensions(&self) -> Vec<&str> {
        string_list(&self.members, "lint_closed_dimensions")
    }

    fn set_text(&mut self, key: &'static str, text: String) -> Result<(), ConfigurationError> {
        nonempty(key, &text)?;
        self.members.insert(key.to_owned(), Value::Str(text));
        Ok(())
    }

    pub fn set_workspace(
        &mut self,
        workspace: impl Into<String>,
    ) -> Result<(), ConfigurationError> {
        self.set_text("workspace", workspace.into())
    }

    pub fn set_ref_name(&mut self, ref_name: impl Into<String>) -> Result<(), ConfigurationError> {
        self.set_text("ref", ref_name.into())
    }

    pub fn set_remote(&mut self, remote: impl Into<String>) -> Result<(), ConfigurationError> {
        self.set_text("remote", remote.into())
    }

    pub fn set_where_capture(&mut self, capture: WhereCapture) {
        self.members
            .insert("where".into(), Value::Bool(capture.is_enabled()));
    }

    pub fn with_ref_name(
        mut self,
        ref_name: impl Into<String>,
    ) -> Result<Self, ConfigurationError> {
        self.set_ref_name(ref_name)?;
        Ok(self)
    }

    pub fn with_remote(mut self, remote: impl Into<String>) -> Result<Self, ConfigurationError> {
        self.set_remote(remote)?;
        Ok(self)
    }

    pub fn to_object(&self) -> Object {
        self.members.clone()
    }

    pub fn into_object(self) -> Object {
        self.members
    }
}

crate::json::from_object! {
    &Configuration => to_object,
    Configuration => into_object,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::{Format, write};

    #[test]
    fn typed_configuration_preserves_order_and_validates_known_keys() {
        for text in [
            r#"{"workspace":"w","unknown":[1],"where":true,"remote":"r","ref":"refs/beads/journal"}"#,
            r#"{"where":null,"unknown":1,"where":false,"workspace":{},"workspace":"w"}"#,
            r#"{"a":1,"workspace":"first","a":2,"workspace":"second"}"#,
        ] {
            let config = read(text.as_bytes()).unwrap();
            let borrowed = write(&Value::from(&config), Format::COMPACT).unwrap();
            let owned = write(&Value::from(config), Format::COMPACT).unwrap();
            let generic = write(
                &json::parse(text.as_bytes()).unwrap().value,
                Format::COMPACT,
            )
            .unwrap();
            assert_eq!(borrowed, generic, "{text}");
            assert_eq!(owned, generic, "{text}");
        }
        let config = read(
            br#"{"workspace":"w","unknown":[1],"where":false,"remote":"r","ref":"refs/beads/journal"}"#,
        )
        .unwrap();
        assert_eq!(config.workspace(), Some("w"));
        assert_eq!(config.remote(), Some("r"));
        assert_eq!(config.ref_name(), Some("refs/beads/journal"));
        assert_eq!(config.where_capture(), Some(WhereCapture::Disabled));

        let error = |text: &str| read(text.as_bytes()).unwrap_err().message("p");
        assert_eq!(error("{"), "p is not valid JSON");
        assert_eq!(error("{} trailing"), "p is not valid JSON");
        assert_eq!(error("[]"), "p must hold a JSON object");
        assert_eq!(error("null"), "p must hold a JSON object");
        assert_eq!(error(r#"{"ref": 1}"#), "p: 'ref' must be a str");
        assert_eq!(error(r#"{"where": "yes"}"#), "p: 'where' must be a bool");
        assert_eq!(error(r#"{"remote": ""}"#), "p: 'remote' must not be empty");
        assert_eq!(
            error(r#"{"remote": "", "ref": ""}"#),
            "p: 'ref' must not be empty"
        );
        assert_eq!(
            error(r#"{"where": "bad", "workspace": true}"#),
            "p: 'workspace' must be a str"
        );
    }

    #[test]
    fn duplicate_configuration_keys_are_validated_at_their_last_value() {
        let bytes = br#"{"ref":false,"remote":"origin","ref":"refs/heads/topic","where":null,"where":true}"#;
        let mut config = read(bytes).unwrap();
        assert_eq!(config.where_capture(), Some(WhereCapture::Enabled));
        assert_eq!(
            config.set_remote(""),
            Err(ConfigurationError::Empty { key: "remote" })
        );
        assert_eq!(config.remote(), Some("origin"));
        assert_eq!(
            write(&Value::from(config), Format::COMPACT).unwrap(),
            r#"{"ref":"refs/heads/topic","remote":"origin","where":true}"#
        );
        assert_eq!(
            read(br#"{"workspace":"one","workspace":""}"#),
            Err(ConfigurationError::Empty { key: "workspace" })
        );
    }

    #[test]
    fn configuration_setters_and_many_unknown_keys_keep_member_order() {
        let mut config = read(br#"{"unknown":7,"remote":"origin"}"#).unwrap();
        assert_eq!(
            config.set_workspace(""),
            Err(ConfigurationError::Empty { key: "workspace" })
        );
        assert_eq!(
            config.set_ref_name(""),
            Err(ConfigurationError::Empty { key: "ref" })
        );
        assert_eq!(
            config.set_remote(""),
            Err(ConfigurationError::Empty { key: "remote" })
        );
        config.set_remote("upstream").unwrap();
        config.set_workspace("ws-1").unwrap();
        config.set_where_capture(WhereCapture::Enabled);
        let written = write(&Value::from(config), Format::COMPACT).unwrap();
        assert_eq!(
            written,
            r#"{"unknown":7,"remote":"upstream","workspace":"ws-1","where":true}"#
        );

        let mut large = String::from(r#"{"workspace":"many""#);
        for index in 0..2_000 {
            large.push_str(&format!(r#","ext_{index}":{index}"#));
        }
        large.push('}');
        let parsed = read(large.as_bytes()).unwrap();
        assert_eq!(parsed.workspace(), Some("many"));
        assert_eq!(write(&Value::from(parsed), Format::COMPACT).unwrap(), large);
    }

    #[test]
    fn optional_project_is_lenient_and_never_tightens_configuration_parsing() {
        let valid = read(br#"{"workspace":"w","project":"Alpha-Service"}"#).unwrap();
        assert_eq!(valid.project(), Some("Alpha-Service"));

        for text in [
            r#"{"workspace":"w"}"#,
            r#"{"workspace":"w","project":""}"#,
            r#"{"workspace":"w","project":123}"#,
            r#"{"workspace":"w","project":null}"#,
            r#"{"workspace":"w","project":["a"]}"#,
            r#"{"workspace":"w","project":true}"#,
        ] {
            let parsed = read(text.as_bytes()).unwrap();
            assert_eq!(parsed.workspace(), Some("w"), "{text}");
            assert_eq!(parsed.project(), None, "{text}");
        }
    }

    #[test]
    fn ready_exclude_labels_and_lint_closed_dimensions_validate_and_roundtrip() {
        let config = read(
            br#"{"ready_exclude_labels":["waiting:*","blocked-external"],"exclusive_dimensions":["waiting"],"lint_closed_dimensions":["waiting","review"]}"#,
        )
        .unwrap();
        assert_eq!(
            config.ready_exclude_labels(),
            ["waiting:*", "blocked-external"]
        );
        assert_eq!(config.exclusive_dimensions(), Some(vec!["waiting"]));
        assert_eq!(config.lint_closed_dimensions(), ["waiting", "review"]);

        let empty = read(
            br#"{"ready_exclude_labels":[],"exclusive_dimensions":[],"lint_closed_dimensions":[]}"#,
        )
        .unwrap();
        assert!(empty.ready_exclude_labels().is_empty());
        assert_eq!(empty.exclusive_dimensions(), Some(Vec::new()));
        assert!(empty.lint_closed_dimensions().is_empty());
        assert_eq!(read(br#"{}"#).unwrap().exclusive_dimensions(), None);

        let error = |text: &str| read(text.as_bytes()).unwrap_err().message("p");
        assert_eq!(
            error(r#"{"ready_exclude_labels":"waiting:*"}"#),
            "p: 'ready_exclude_labels' must be a list of str"
        );
        assert_eq!(
            error(r#"{"ready_exclude_labels":[1]}"#),
            "p: 'ready_exclude_labels' must be a list of str"
        );
        assert_eq!(
            error(r#"{"ready_exclude_labels":["waiting:*","  "]}"#),
            "p: 'ready_exclude_labels' entries must not be empty"
        );
        assert_eq!(
            error(r#"{"ready_exclude_labels":[" waiting:* "]}"#),
            "p: 'ready_exclude_labels' entry ' waiting:* ' must not contain commas, control characters, or surrounding whitespace"
        );
        assert_eq!(
            error(r#"{"ready_exclude_labels":["waiting:*,review:*"]}"#),
            "p: 'ready_exclude_labels' entry 'waiting:*,review:*' must not contain commas, control characters, or surrounding whitespace"
        );
        assert_eq!(
            error(r#"{"exclusive_dimensions":["waiting:owner"]}"#),
            "p: 'exclusive_dimensions' entry 'waiting:owner' is not a valid dimension name"
        );
        assert_eq!(
            error(r#"{"lint_closed_dimensions":"waiting"}"#),
            "p: 'lint_closed_dimensions' must be a list of str"
        );
        assert_eq!(
            error(r#"{"lint_closed_dimensions":["waiting:owner"]}"#),
            "p: 'lint_closed_dimensions' entry 'waiting:owner' is not a valid dimension name"
        );
        assert_eq!(
            error(r#"{"lint_closed_dimensions":["waiting*"]}"#),
            "p: 'lint_closed_dimensions' entry 'waiting*' is not a valid dimension name"
        );
        assert_eq!(
            error(r#"{"lint_closed_dimensions":[""]}"#),
            "p: 'lint_closed_dimensions' entries must not be empty"
        );
    }
}
