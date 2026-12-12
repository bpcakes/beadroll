use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;

use beadroll_core::json::{self, Fields, Format, Value as Json, WriteError};
use beadroll_core::text::json_text_bytes;

use super::super::spec::{ArgRole, ArgSpec, CommandId, Signed, WorkspaceCommand};
use super::{Namespace, Value, default};
use crate::commands::{Lookup, parse_uid_os};

impl Namespace {
    pub(crate) fn asked(&self) -> Result<String, WriteError> {
        let lookup = crate::cli::args::lookup(self);
        let unscoped_claim_next = self.spec.id == CommandId::Workspace(WorkspaceCommand::Claim)
            && self.flag("next")
            && self.texts("ids").is_empty()
            && self.text("parent").is_none();
        let mut entries = Fields::new().with("command", self.spec.id.as_str());
        for (dest, value) in &self.values {
            let arg = self.spec.args.iter().find(|arg| arg.dest == *dest);
            let omitted = (*dest == "by_uid" && unscoped_claim_next)
                || arg.is_some_and(|arg| match arg.role {
                    ArgRole::Presentation => true,
                    ArgRole::Semantic(Signed::Given) => *value == default(arg),
                    ArgRole::Semantic(Signed::Always) => false,
                });
            if !omitted {
                let lookup = if arg.is_some_and(ArgSpec::is_issue_ref) {
                    lookup
                } else {
                    Lookup::Key
                };
                entries.set(dest, asked_json(value, lookup));
            }
        }
        json::write(&entries.into_value(), Format::SORTED_ASCII)
    }
}

fn asked_json(value: &Value, lookup: Lookup) -> Json {
    let text = |raw: &OsStr| {
        if lookup == Lookup::Uid
            && let Some(uid) = parse_uid_os(raw)
        {
            return uid.to_string();
        }
        json_text_bytes(raw.as_bytes())
    };
    match value {
        Value::None => Json::Null,
        Value::Bool(flag) => Json::Bool(*flag),
        Value::Int(int) => Json::Int(int.clone()),
        Value::Text(raw) => Json::Str(text(raw)),
        Value::List(items) => Json::Array(items.iter().map(|item| Json::Str(text(item))).collect()),
    }
}
