use regex_lite::Regex;

const COMMANDS_TESTS: &str = "crates/beadroll/tests/cli/commands/";

fn raw_bead_commands(name: &str, text: &str) -> Vec<String> {
    if !name.starts_with(COMMANDS_TESTS) {
        return Vec::new();
    }
    let pattern = Regex::new(
        r#"(?s)\bCommand::new\(\s*(?:[^();]*\.(?:bead|executable)\(\s*\)|(?:[a-z_][a-z0-9_]*::)*built_bead\(\s*\)|env!\(\s*"CARGO_BIN_EXE_bead"\s*\))"#,
    )
    .expect("a valid pattern");
    pattern
        .find_iter(text)
        .map(|found| {
            let line = text[..found.start()].matches('\n').count() + 1;
            let summary: String = found
                .as_str()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            format!("{name}:{line}: {summary}")
        })
        .collect()
}

#[test]
fn cli_command_tests_use_sandbox_or_machine_cmd_instead_of_raw_command() {
    let found: Vec<String> = (super::rust_sources().iter())
        .flat_map(|(name, text)| raw_bead_commands(name, text))
        .collect();
    assert!(
        found.is_empty(),
        "use Sandbox::cmd or Machine::cmd instead of raw Command::new for bead:\n{}",
        found.join("\n")
    );
}

#[test]
fn raw_bead_command_check_catches_raw_bead_and_ignores_other_tools() {
    let sample = "let a = Command::new(sandbox.bead());\n\
                  let b = std::process::Command::new(\n\
                      s.bead()\n\
                  );\n\
                  let c = Command::new(machine.executable());\n\
                  let d = Command::new(built_bead());\n\
                  let e = Command::new(env!(\"CARGO_BIN_EXE_bead\"));\n\
                  let ok1 = Command::new(\"chmod\");\n\
                  let ok2 = Command::new(\"python3\");\n\
                  let ok3 = sandbox.cmd([\"help\"]).run();\n";
    let file = "crates/beadroll/tests/cli/commands/example.rs";
    assert_eq!(
        raw_bead_commands(file, sample),
        [
            format!("{file}:1: Command::new(sandbox.bead()"),
            format!("{file}:2: Command::new( s.bead()"),
            format!("{file}:5: Command::new(machine.executable()"),
            format!("{file}:6: Command::new(built_bead()"),
            format!("{file}:7: Command::new(env!(\"CARGO_BIN_EXE_bead\")"),
        ]
    );
    assert!(raw_bead_commands("crates/beadroll/tests/cli/parity.rs", sample).is_empty());
}
