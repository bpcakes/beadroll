use std::fmt;

use indexmap::IndexMap;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};

use crate::json::{self, Object, ParseError, Value};
use crate::text::repr_str;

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
}

impl ConfigurationError {
    pub fn message(&self, origin: &str) -> String {
        match self {
            Self::InvalidJson(_) | Self::NotObject => format!("{origin} {self}"),
            Self::WrongType { .. } | Self::Empty { .. } => format!("{origin}: {self}"),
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
    workspace: Option<String>,
    ref_name: Option<String>,
    remote: Option<String>,
    where_capture: Option<WhereCapture>,
    members: IndexMap<String, Slot>,
}

#[derive(Clone, Debug, PartialEq)]
enum Slot {
    Workspace,
    Ref,
    Remote,
    Where,
    Other(Value),
}

struct RawConfiguration(Configuration);

pub fn read(bytes: &[u8]) -> Result<Configuration, ConfigurationError> {
    Configuration::read(bytes)
}

impl Configuration {
    pub fn read(bytes: &[u8]) -> Result<Self, ConfigurationError> {
        if let Ok(RawConfiguration(config)) = json::deserialize::<RawConfiguration>(bytes) {
            return config.validated();
        }
        let parsed = json::parse(bytes)?;
        Self::from_value(parsed.value)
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
                if text.is_empty() {
                    return Err(ConfigurationError::Empty { key });
                }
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
        let mut config = Self {
            members: IndexMap::with_capacity(members.len()),
            ..Self::default()
        };
        for (name, value) in members {
            let slot = match (name.as_str(), value) {
                ("workspace", Value::Str(text)) => {
                    config.workspace = Some(text);
                    Slot::Workspace
                }
                ("ref", Value::Str(text)) => {
                    config.ref_name = Some(text);
                    Slot::Ref
                }
                ("remote", Value::Str(text)) => {
                    config.remote = Some(text);
                    Slot::Remote
                }
                ("where", Value::Bool(true)) => {
                    config.where_capture = Some(WhereCapture::Enabled);
                    Slot::Where
                }
                ("where", Value::Bool(false)) => {
                    config.where_capture = Some(WhereCapture::Disabled);
                    Slot::Where
                }
                (_, value) => Slot::Other(value),
            };
            config.members.insert(name, slot);
        }
        Ok(config)
    }

    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    pub fn workspace(&self) -> Option<&str> {
        self.workspace.as_deref()
    }

    pub fn ref_name(&self) -> Option<&str> {
        self.ref_name.as_deref()
    }

    pub fn remote(&self) -> Option<&str> {
        self.remote.as_deref()
    }

    pub fn where_capture(&self) -> Option<WhereCapture> {
        self.where_capture
    }

    pub fn set_workspace(
        &mut self,
        workspace: impl Into<String>,
    ) -> Result<(), ConfigurationError> {
        let workspace = workspace.into();
        if workspace.is_empty() {
            return Err(ConfigurationError::Empty { key: "workspace" });
        }
        self.workspace = Some(workspace);
        self.members.insert("workspace".into(), Slot::Workspace);
        Ok(())
    }

    pub fn set_ref_name(&mut self, ref_name: impl Into<String>) -> Result<(), ConfigurationError> {
        let ref_name = ref_name.into();
        if ref_name.is_empty() {
            return Err(ConfigurationError::Empty { key: "ref" });
        }
        self.ref_name = Some(ref_name);
        self.members.insert("ref".into(), Slot::Ref);
        Ok(())
    }

    pub fn set_remote(&mut self, remote: impl Into<String>) -> Result<(), ConfigurationError> {
        let remote = remote.into();
        if remote.is_empty() {
            return Err(ConfigurationError::Empty { key: "remote" });
        }
        self.remote = Some(remote);
        self.members.insert("remote".into(), Slot::Remote);
        Ok(())
    }

    pub fn set_where_capture(&mut self, capture: WhereCapture) {
        self.where_capture = Some(capture);
        self.members.insert("where".into(), Slot::Where);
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
        let mut out = Object::with_capacity(self.members.len());
        for (name, slot) in &self.members {
            let value = match slot {
                Slot::Workspace => match &self.workspace {
                    Some(workspace) => Value::from(workspace.as_str()),
                    None => continue,
                },
                Slot::Ref => match &self.ref_name {
                    Some(ref_name) => Value::from(ref_name.as_str()),
                    None => continue,
                },
                Slot::Remote => match &self.remote {
                    Some(remote) => Value::from(remote.as_str()),
                    None => continue,
                },
                Slot::Where => match self.where_capture {
                    Some(capture) => Value::Bool(capture.is_enabled()),
                    None => continue,
                },
                Slot::Other(value) => value.clone(),
            };
            out.insert(name.clone(), value);
        }
        out
    }

    pub fn into_object(mut self) -> Object {
        let mut out = Object::with_capacity(self.members.len());
        for (name, slot) in self.members {
            let value = match slot {
                Slot::Workspace => match self.workspace.take() {
                    Some(workspace) => Value::Str(workspace),
                    None => continue,
                },
                Slot::Ref => match self.ref_name.take() {
                    Some(ref_name) => Value::Str(ref_name),
                    None => continue,
                },
                Slot::Remote => match self.remote.take() {
                    Some(remote) => Value::Str(remote),
                    None => continue,
                },
                Slot::Where => match self.where_capture.take() {
                    Some(capture) => Value::Bool(capture.is_enabled()),
                    None => continue,
                },
                Slot::Other(value) => value,
            };
            out.insert(name, value);
        }
        out
    }

    fn validated(self) -> Result<Self, ConfigurationError> {
        for (key, value) in [
            ("workspace", self.workspace.as_deref()),
            ("ref", self.ref_name.as_deref()),
            ("remote", self.remote.as_deref()),
        ] {
            if value == Some("") {
                return Err(ConfigurationError::Empty { key });
            }
        }
        Ok(self)
    }
}

impl From<&Configuration> for Value {
    fn from(config: &Configuration) -> Value {
        Value::from(config.to_object())
    }
}

impl From<Configuration> for Value {
    fn from(config: Configuration) -> Value {
        Value::from(config.into_object())
    }
}

impl<'de> Deserialize<'de> for RawConfiguration {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Read;
        impl<'de> Visitor<'de> for Read {
            type Value = RawConfiguration;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tracked configuration")
            }
            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<RawConfiguration, A::Error> {
                let mut config = Configuration {
                    members: IndexMap::with_capacity(map.size_hint().unwrap_or(0)),
                    ..Configuration::default()
                };
                while let Some(name) = map.next_key::<String>()? {
                    let slot = match name.as_str() {
                        "workspace" => {
                            config.workspace = Some(map.next_value::<String>()?);
                            Slot::Workspace
                        }
                        "ref" => {
                            config.ref_name = Some(map.next_value::<String>()?);
                            Slot::Ref
                        }
                        "remote" => {
                            config.remote = Some(map.next_value::<String>()?);
                            Slot::Remote
                        }
                        "where" => {
                            let capture = if map.next_value::<bool>()? {
                                WhereCapture::Enabled
                            } else {
                                WhereCapture::Disabled
                            };
                            config.where_capture = Some(capture);
                            Slot::Where
                        }
                        _ => Slot::Other(map.next_value::<Value>()?),
                    };
                    config.members.insert(name, slot);
                }
                Ok(RawConfiguration(config))
            }
        }
        deserializer.deserialize_map(Read)
    }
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
}
