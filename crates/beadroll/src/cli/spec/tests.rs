use std::collections::BTreeSet;
use std::ffi::OsString;

use super::{COMMANDS, find};
use crate::cli::help::page;
use crate::cli::layout::lay_out;
use crate::cli::paint::Color;
use crate::cli::parse::{Page, Parsed, parse};
use crate::cli::texts::OVERVIEW;

#[test]
fn every_command_has_help() {
    let names: BTreeSet<&str> = COMMANDS.iter().map(|command| command.name).collect();
    assert_eq!(names.len(), COMMANDS.len(), "two commands share a name");
    assert!(names.len() > 20, "{names:?}");
    let overview = lay_out(OVERVIEW, None);
    let words: BTreeSet<&str> = overview
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .collect();
    for name in names {
        assert!(find(name).is_some(), "help {name} finds no command");
        assert!(words.contains(name), "overview omits command {name:?}");
        let spec = match parse(&[OsString::from(name), OsString::from("--help")]) {
            Parsed::Help(Page::Command(spec), _) if spec.name == name => spec,
            other => panic!("{name} --help: {other:?}"),
        };
        let text = page(spec, Some(80), Color::Plain);
        assert!(text.contains(&format!("Usage: bead {name}")), "{text}");
    }
}
