use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;

use beadroll_core::code::{Code, RetryPolicy};
use beadroll_core::json;

use super::{ArgRole, COMMANDS, find};
use crate::cli::help::page;
use crate::cli::layout::lay_out;
use crate::cli::paint::Color;
use crate::cli::parse::{Page, Parsed, parse};
use crate::cli::report::json_error;
use crate::cli::schema::error_schema;
use crate::cli::texts;
use crate::commands::Failure;

#[test]
fn every_command_has_help() {
    let names: BTreeSet<&str> = COMMANDS.iter().map(|command| command.id.as_str()).collect();
    assert_eq!(names.len(), COMMANDS.len(), "two commands share a name");
    assert!(names.len() > 20, "{names:?}");
    let overview = lay_out(texts::OVERVIEW, None);
    let words: BTreeSet<&str> = overview
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .collect();
    for name in names {
        assert!(find(name).is_some(), "help {name} finds no command");
        assert!(words.contains(name), "overview omits command {name:?}");
        let spec = match parse(&[OsString::from(name), OsString::from("--help")]) {
            Parsed::Help(Page::Command(spec), _) if spec.id.as_str() == name => spec,
            other => panic!("{name} --help: {other:?}"),
        };
        let text = page(spec, Some(80), Color::Plain);
        assert!(text.contains(&format!("Usage: bead {name}")), "{text}");
    }
}

#[test]
fn overview_covers_every_command_in_spec() {
    let rendered = lay_out(texts::OVERVIEW, None);
    let tokens: BTreeSet<&str> = rendered
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|token| !token.is_empty())
        .collect();
    let missing: Vec<&str> = COMMANDS
        .iter()
        .map(|spec| spec.id.as_str())
        .filter(|name| !tokens.contains(name))
        .collect();
    assert_eq!(missing, Vec::<&str>::new(), "OVERVIEW omits commands");
}

#[test]
fn command_specs_have_valid_constraints_roles_and_projection_targets() {
    for spec in &COMMANDS {
        let dests: BTreeSet<&str> = spec.args.iter().map(|arg| arg.dest).collect();
        assert_eq!(
            dests.len(),
            spec.args.len(),
            "{} duplicate dest",
            spec.id.as_str()
        );
        let has_fields = spec.args.iter().any(|arg| arg.dest == "fields");
        assert_eq!(
            spec.project_target.is_some(),
            has_fields,
            "{} project_target must match --fields support",
            spec.id.as_str()
        );
        if let Some(target) = spec.project_target {
            for variant in target.variants {
                assert!(
                    dests.contains(variant.when),
                    "{} project_target variant references missing arg {}",
                    spec.id.as_str(),
                    variant.when
                );
            }
        }
        let mut groups: BTreeMap<&str, usize> = BTreeMap::new();
        for arg in spec.args {
            if let Some(required) = arg.requires {
                assert!(
                    dests.contains(required),
                    "{}.{} requires missing arg {}",
                    spec.id.as_str(),
                    arg.dest,
                    required
                );
            }
            if let Some(group) = arg.exclusive_group {
                *groups.entry(group).or_default() += 1;
            }
            if matches!(arg.dest, "fields" | "context") {
                assert_eq!(
                    arg.role,
                    ArgRole::Presentation,
                    "{}.{} must be Presentation so receipts never sign output flags",
                    spec.id.as_str(),
                    arg.dest
                );
            }
        }
        for (group, count) in groups {
            assert!(
                !dests.contains(group),
                "{} exclusive_group '{}' conflicts with an arg dest of the same name",
                spec.id.as_str(),
                group
            );
            assert!(
                count >= 2,
                "{} exclusive_group '{}' has only {count} member(s)",
                spec.id.as_str(),
                group
            );
        }
    }
}

#[test]
fn code_spec_drives_prime_schema_and_report_consistently() {
    let prime = texts::prime_text();
    let errors_section = prime
        .split_once("\nErrors  ")
        .map(|(_, rest)| rest)
        .expect("prime includes Errors section");
    for code in Code::ALL {
        let spec = code.spec();
        let group_line = errors_section
            .lines()
            .find(|line| line.contains(spec.group.label()))
            .unwrap_or_else(|| panic!("prime missing group {}", spec.group.label()));
        assert!(
            group_line.contains(code.as_str()),
            "{code} missing from prime group '{}': {group_line}",
            spec.group.label()
        );
        let schema = error_schema(code);
        assert_eq!(
            schema.get("code").and_then(json::Value::as_str),
            Some(code.as_str())
        );
        assert!(schema.get("retryable").is_none(), "{code}: {schema:?}");
        assert_eq!(
            schema.get("retryability").and_then(json::Value::as_str),
            Some(spec.retryability.as_str())
        );
        assert_eq!(
            schema.get("human_required").and_then(json::Value::as_bool),
            Some(spec.human_required)
        );
        assert_eq!(
            schema.get("group").and_then(json::Value::as_str),
            Some(spec.group.label())
        );
        assert_eq!(
            schema.get("recovery").and_then(json::Value::as_str),
            Some(spec.default_hint)
        );
        let reported =
            json::parse(json_error(&Failure::new(code, "example")).as_bytes()).expect("error json");
        let err = reported.value.get("error").expect("error object");
        assert_eq!(
            err.get("retryable").and_then(json::Value::as_bool),
            Some(spec.retryability == RetryPolicy::Always)
        );
        assert_eq!(
            err.get("hint").and_then(json::Value::as_str),
            Some(spec.default_hint)
        );
    }
}

#[test]
fn prime_keeps_unresolved_out_of_unconditionally_retryable_group() {
    let prime = texts::prime_text();
    let retryable_line = prime
        .lines()
        .find(|line| line.contains("Retryable"))
        .expect("prime prints Retryable row");
    assert!(
        !retryable_line.contains("UNRESOLVED"),
        "UNRESOLVED must not be grouped as unconditionally Retryable: {retryable_line}"
    );
    assert!(
        prime.contains("UNRESOLVED: check retryable and hint"),
        "prime must direct readers to check retryable and hint for UNRESOLVED: {prime}"
    );
}
