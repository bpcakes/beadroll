use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::text::json_ascii_bytes;

use super::super::spec::{ArgRole, ArgSpec, CommandId, Signed, WorkspaceCommand};
use super::{Namespace, Value, default};
use crate::commands::{Lookup, parse_uid_os};

impl Namespace {
    pub(crate) fn asked(&self) -> String {
        let lookup = if self.flag("by_uid") {
            Lookup::Uid
        } else {
            Lookup::Key
        };
        let unscoped_claim_next = self.spec.id == CommandId::Workspace(WorkspaceCommand::Claim)
            && self.flag("next")
            && self.texts("ids").is_empty()
            && self.text("parent").is_none();
        let mut entries: Vec<(&str, String)> = vec![(
            "command",
            json_ascii_bytes(self.spec.id.as_str().as_bytes()),
        )];
        for (dest, value) in &self.values {
            let arg = self.spec.args.iter().find(|arg| arg.dest == *dest);
            let omitted = (*dest == "by_uid" && unscoped_claim_next)
                || arg.is_some_and(|arg| match arg.role {
                    ArgRole::Presentation => true,
                    ArgRole::Semantic(Signed::Given) => *value == default(arg),
                    ArgRole::Semantic(Signed::Always) => false,
                });
            if !omitted {
                let encoded = match arg {
                    Some(arg) => asked_json(arg, value, lookup),
                    None => json_of(value),
                };
                entries.push((*dest, encoded));
            }
        }
        entries.sort_by(|a, b| a.0.cmp(b.0));
        let members: Vec<String> = entries
            .iter()
            .map(|(dest, value)| format!("{}: {value}", json_ascii_bytes(dest.as_bytes())))
            .collect();
        format!("{{{}}}", members.join(", "))
    }
}

fn asked_json(arg: &ArgSpec, value: &Value, lookup: Lookup) -> String {
    if lookup == Lookup::Uid && arg.is_issue_ref() {
        let normalized = |raw: &OsStr| match parse_uid_os(raw) {
            Some(uid) => json_ascii_bytes(uid.to_string().as_bytes()),
            None => json_ascii_bytes(raw.as_bytes()),
        };
        return match value {
            Value::Text(text) => normalized(text),
            Value::List(items) => {
                let items: Vec<String> = items.iter().map(|i| normalized(i)).collect();
                format!("[{}]", items.join(", "))
            }
            _ => json_of(value),
        };
    }
    json_of(value)
}

fn json_of(value: &Value) -> String {
    match value {
        Value::None => "null".to_owned(),
        Value::Bool(true) => "true".to_owned(),
        Value::Bool(false) => "false".to_owned(),
        Value::Int(int) => int.to_string(),
        Value::Text(text) => json_ascii_bytes(text.as_bytes()),
        Value::List(items) => {
            let items: Vec<String> = items
                .iter()
                .map(|i| json_ascii_bytes(i.as_bytes()))
                .collect();
            format!("[{}]", items.join(", "))
        }
    }
}
