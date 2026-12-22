use super::command::Required;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Nargs {
    Zero,
    One,
    Optional,
    ZeroOrMore,
    OneOrMore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Store,
    StoreTrue,
    Append,
    Once,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArgValue {
    Flag,
    Text,
    IssueRef,
    FieldList,
    Int { min: Option<i64>, max: Option<i64> },
    Choice(&'static [&'static str]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Signed {
    Always,
    Given,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArgRole {
    Semantic(Signed),
    Presentation,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HyphenValues {
    Allow,
    Reject,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct ArgSpec {
    pub(crate) flags: &'static [&'static str],
    pub(crate) aliases: &'static [&'static str],
    pub(crate) dest: &'static str,
    pub(crate) metavar: Option<&'static str>,
    pub(crate) nargs: Nargs,
    pub(crate) action: Action,
    pub(crate) value: ArgValue,
    pub(crate) default: Option<&'static str>,
    pub(crate) help: Option<&'static str>,
    pub(crate) exclusive_group: Option<&'static str>,
    pub(crate) conflicts_with: &'static [&'static str],
    pub(crate) requires: Option<&'static str>,
    pub(crate) scope_with: Option<&'static str>,
    pub(crate) required: Required,
    pub(crate) hyphen_values: HyphenValues,
    pub(crate) role: ArgRole,
}

pub(crate) const fn opt(flags: &'static [&'static str], dest: &'static str) -> ArgSpec {
    ArgSpec {
        flags,
        aliases: &[],
        dest,
        metavar: None,
        nargs: Nargs::One,
        action: Action::Store,
        value: ArgValue::Text,
        default: None,
        help: None,
        exclusive_group: None,
        conflicts_with: &[],
        requires: None,
        scope_with: None,
        required: Required::No,
        hyphen_values: HyphenValues::Allow,
        role: ArgRole::Semantic(Signed::Always),
    }
}

pub(crate) const fn flag(flags: &'static [&'static str], dest: &'static str) -> ArgSpec {
    ArgSpec {
        nargs: Nargs::Zero,
        action: Action::StoreTrue,
        value: ArgValue::Flag,
        ..opt(flags, dest)
    }
}

pub(crate) const fn positional(dest: &'static str, nargs: Nargs) -> ArgSpec {
    ArgSpec {
        nargs,
        ..opt(&[], dest)
    }
}

impl ArgSpec {
    pub(crate) const fn aliases(mut self, names: &'static [&'static str]) -> ArgSpec {
        self.aliases = names;
        self
    }

    pub(crate) const fn help(mut self, text: &'static str) -> ArgSpec {
        self.help = Some(text);
        self
    }

    pub(crate) const fn metavar(mut self, name: &'static str) -> ArgSpec {
        self.metavar = Some(name);
        self
    }

    pub(crate) const fn append(mut self) -> ArgSpec {
        self.action = Action::Append;
        self
    }

    pub(crate) const fn once(mut self) -> ArgSpec {
        self.action = Action::Once;
        self
    }

    pub(crate) const fn issue_ref(mut self) -> ArgSpec {
        self.value = ArgValue::IssueRef;
        self
    }

    pub(crate) const fn field_list(mut self) -> ArgSpec {
        self.value = ArgValue::FieldList;
        self
    }

    pub(crate) const fn int(self, default: Option<&'static str>) -> ArgSpec {
        self.int_range(default, None, None)
    }

    pub(crate) const fn int_range(
        mut self,
        default: Option<&'static str>,
        min: Option<i64>,
        max: Option<i64>,
    ) -> ArgSpec {
        self.value = ArgValue::Int { min, max };
        self.default = default;
        self
    }

    pub(crate) const fn non_negative_int(self, default: Option<&'static str>) -> ArgSpec {
        self.int_range(default, Some(0), None)
    }

    /// Listed in help and the schema. The parser passes other values on, for the command to refuse.
    pub(crate) const fn choices(mut self, values: &'static [&'static str]) -> ArgSpec {
        self.value = ArgValue::Choice(values);
        self
    }

    pub(crate) const fn default_text(mut self, value: &'static str) -> ArgSpec {
        self.default = Some(value);
        self
    }

    pub(crate) const fn exclusive_group(mut self, group: &'static str) -> ArgSpec {
        self.exclusive_group = Some(group);
        self
    }

    #[cfg(test)]
    pub(crate) const fn conflicts_with(mut self, others: &'static [&'static str]) -> ArgSpec {
        self.conflicts_with = others;
        self
    }

    pub(crate) const fn requires(mut self, other: &'static str) -> ArgSpec {
        self.requires = Some(other);
        self
    }

    pub(crate) const fn scope_with(mut self, flag: &'static str) -> ArgSpec {
        self.scope_with = Some(flag);
        self
    }

    /// Shown as required, but refused by the command itself: the parser lets it be missing.
    pub(crate) const fn required_by_command(mut self) -> ArgSpec {
        self.required = Required::ByCommand;
        self
    }

    pub(crate) const fn required_by_parser(mut self) -> ArgSpec {
        self.required = Required::ByParser;
        self
    }

    pub(crate) const fn signed_when_given(mut self) -> ArgSpec {
        self.role = ArgRole::Semantic(Signed::Given);
        self
    }

    pub(crate) const fn presentation(mut self) -> ArgSpec {
        self.role = ArgRole::Presentation;
        self
    }

    pub(crate) const fn no_hyphen_values(mut self) -> ArgSpec {
        self.hyphen_values = HyphenValues::Reject;
        self
    }

    pub(crate) const fn is_positional(&self) -> bool {
        self.flags.is_empty()
    }

    pub(crate) const fn is_required(&self) -> bool {
        !matches!(self.required, Required::No)
            || (self.is_positional()
                && self.exclusive_group.is_none()
                && matches!(self.nargs, Nargs::One | Nargs::OneOrMore))
    }

    pub(crate) const fn is_int(&self) -> bool {
        matches!(self.value, ArgValue::Int { .. })
    }

    pub(crate) const fn is_issue_ref(&self) -> bool {
        matches!(self.value, ArgValue::IssueRef)
    }

    pub(crate) const fn allows_hyphen_values(&self) -> bool {
        matches!(self.hyphen_values, HyphenValues::Allow)
            && !self.is_positional()
            && !matches!(self.nargs, Nargs::Zero)
            && !matches!(self.value, ArgValue::FieldList)
    }

    pub(crate) fn primary_flag(&self) -> &'static str {
        self.flags
            .iter()
            .copied()
            .find(|flag| flag.starts_with("--"))
            .or_else(|| self.flags.first().copied())
            .unwrap_or(self.dest)
    }
}
