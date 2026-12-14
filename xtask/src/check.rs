use std::ffi::OsString;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};
use std::time::Instant;

use beadroll_core::json;

use crate::workspace::{self, Failure};

const COMPAT_REAL: &str =
    "test(=compat::real_exports::all_available_real_exports_and_br_bv_consumers)";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Options {
    stress: bool,
    real: bool,
}

fn parse(args: Vec<OsString>) -> Result<Options, Failure> {
    let [stress, real] = workspace::flags(args, ["--stress", "--real"])?;
    Ok(Options { stress, real })
}

pub(crate) fn main(args: Vec<OsString>) -> Result<ExitCode, Failure> {
    let options = parse(args)?;
    let root = workspace::root();
    let out = workspace::output_dir("check")?;
    let home = out.join("home");
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).map_err(|error| Failure::io("cannot create", &home, &error))?;
    let bead = if options.real {
        Some(workspace::bead()?)
    } else {
        None
    };
    let setup = Setup {
        root,
        cargo: workspace::cargo(),
        python: workspace::python(),
        home,
        logs: out,
        bead,
    };
    let passed = run(
        &steps(&setup, options),
        &setup,
        &mut io::stdout(),
        &mut io::stderr(),
    )
    .map_err(|error| Failure::unreported(&error))?;
    Ok(if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

pub(crate) fn build(root: &Path) -> Result<PathBuf, Failure> {
    let profile = workspace::profile_dir()?;
    let output = build_command(root, &profile)?
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| Failure::Failed(format!("cannot run cargo: {error}")))?;
    if !output.status.success() {
        return Err(Failure::Failed(format!(
            "building bead failed ({})",
            output.status
        )));
    }
    built_executable(&String::from_utf8_lossy(&output.stdout))
}

fn build_command(root: &Path, profile: &Path) -> Result<Command, Failure> {
    let Some(name) = profile.file_name().and_then(|name| name.to_str()) else {
        return Err(Failure::Failed(format!(
            "no profile in {}",
            profile.display()
        )));
    };
    let mut command = Command::new(workspace::cargo());
    command
        .args([
            "build",
            "--locked",
            "--package",
            "beadroll",
            "--bin",
            "bead",
        ])
        .arg("--message-format=json-render-diagnostics")
        .current_dir(root);
    if name != "debug" {
        command.args(["--profile", name]);
    }
    Ok(command)
}

fn bead_artifact(line: &str) -> Option<String> {
    let message = json::parse(line.as_bytes()).ok()?.value;
    let target = message.get("target")?;
    let [kind] = target.get("kind")?.as_array()? else {
        return None;
    };
    if message.get("reason")?.as_str()? != "compiler-artifact"
        || target.get("name")?.as_str()? != "bead"
        || kind.as_str()? != "bin"
    {
        return None;
    }
    Some(message.get("executable")?.as_str()?.to_owned())
}

fn built_executable(messages: &str) -> Result<PathBuf, Failure> {
    let found: Vec<_> = messages.lines().filter_map(bead_artifact).collect();
    match found.as_slice() {
        [executable] => Ok(PathBuf::from(executable)),
        _ => Err(Failure::Failed(format!(
            "cargo reported {} executables for bead, not one",
            found.len()
        ))),
    }
}

pub(crate) struct Setup {
    pub(crate) root: PathBuf,
    pub(crate) cargo: OsString,
    pub(crate) python: OsString,
    pub(crate) home: PathBuf,
    pub(crate) logs: PathBuf,
    pub(crate) bead: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Nextest,
    Optional,
    Doctests,
    Unittest,
    Roundtrip,
    Plain,
}

pub(crate) struct Step {
    pub(crate) name: &'static str,
    pub(crate) kind: Kind,
    pub(crate) program: OsString,
    pub(crate) args: Vec<OsString>,
    pub(crate) env: Vec<(&'static str, OsString)>,
}

impl Step {
    pub(crate) fn new<I: IntoIterator<Item = S>, S: Into<OsString>>(
        name: &'static str,
        kind: Kind,
        program: &OsString,
        args: I,
    ) -> Step {
        Step {
            name,
            kind,
            program: program.clone(),
            args: args.into_iter().map(Into::into).collect(),
            env: Vec::new(),
        }
    }
}

fn steps(setup: &Setup, options: Options) -> Vec<Step> {
    let (cargo, python) = (&setup.cargo, &setup.python);
    let mut steps = vec![
        Step::new(
            "tests",
            Kind::Nextest,
            cargo,
            ["nextest", "run", "--workspace", "--locked"],
        ),
        Step::new(
            "doctests",
            Kind::Doctests,
            cargo,
            ["test", "--workspace", "--doc", "--locked"],
        ),
        Step::new(
            "infra",
            Kind::Unittest,
            python,
            [
                "-m",
                "unittest",
                "discover",
                "-s",
                "infra",
                "-p",
                "test_*.py",
            ],
        ),
    ];
    if options.stress {
        let stress = [
            "nextest",
            "run",
            "--workspace",
            "--locked",
            "--run-ignored",
            "only",
        ];
        let filter = ["-E", "test(/^stress::/)"];
        steps.push(Step::new(
            "stress",
            Kind::Nextest,
            cargo,
            stress.into_iter().chain(filter),
        ));
    }
    if let (true, Some(bead)) = (options.real, &setup.bead) {
        let compat = ["nextest", "run", "--package", "beadroll", "--locked"];
        let ignored = ["--run-ignored", "only", "-E", COMPAT_REAL];
        let shown = ["--success-output", "final"];
        let mut compat = Step::new(
            "compat real",
            Kind::Optional,
            cargo,
            compat.into_iter().chain(ignored).chain(shown),
        );
        compat
            .env
            .push(("BEAD_UNDER_TEST", bead.clone().into_os_string()));
        steps.push(compat);
        let script = setup.root.join("infra").join("roundtrip.py");
        let mut roundtrip = Step::new("roundtrip", Kind::Roundtrip, python, [script]);
        roundtrip
            .env
            .push(("BEAD_UNDER_TEST", bead.clone().into_os_string()));
        roundtrip
            .env
            .push(("RT_HOME", setup.home.join("roundtrip").into_os_string()));
        steps.push(roundtrip);
    }
    steps
}

pub(crate) fn run(
    steps: &[Step],
    setup: &Setup,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> io::Result<bool> {
    let mut passed = true;
    for step in steps {
        let started = Instant::now();
        let output = Command::new(&step.program)
            .args(&step.args)
            .current_dir(&setup.root)
            .env("BEAD_HOME", &setup.home)
            .envs(step.env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::null())
            .output();
        let seconds = started.elapsed().as_secs();
        let output = match output {
            Ok(output) => output,
            Err(error) => {
                passed = false;
                let program = step.program.to_string_lossy();
                writeln!(out, "{:<14} cannot run {program}: {error}", step.name)?;
                continue;
            }
        };
        let ok = output.status.success();
        passed &= ok;
        let log = setup
            .logs
            .join(format!("{}.log", step.name.replace(' ', "-")));
        let kept = std::fs::write(&log, [&output.stdout[..], &output.stderr[..]].concat()).is_ok();
        if step.kind == Kind::Roundtrip {
            report_roundtrip(&output, out, err)?;
            continue;
        }
        let summary = summary(step.kind, &output).unwrap_or_else(|| status(&output));
        writeln!(out, "{:<14} {summary} ({seconds}s)", step.name)?;
        if !ok {
            for line in diagnostics(step.kind, &output) {
                writeln!(out, "    {line}")?;
            }
            if kept {
                writeln!(out, "    the whole output: {}", log.display())?;
            }
        }
    }
    Ok(passed)
}

fn report_roundtrip(output: &Output, out: &mut dyn Write, err: &mut dyn Write) -> io::Result<()> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    if output.status.success() {
        if let Some(last) = stdout.lines().last() {
            writeln!(out, "{last}")?;
        }
    } else {
        out.write_all(stdout.as_bytes())?;
        if !stdout.ends_with('\n') && !stdout.is_empty() {
            writeln!(out)?;
        }
    }
    err.write_all(&output.stderr)
}

fn summary(kind: Kind, output: &Output) -> Option<String> {
    let text = [&output.stdout[..], &output.stderr[..]].concat();
    let text = String::from_utf8_lossy(&text);
    let nextest = || {
        text.lines()
            .rev()
            .find_map(|line| line.trim().strip_prefix("Summary ["))
            .and_then(|rest| rest.split_once("] "))
            .map(|(_, counts)| counts.to_owned())
    };
    match kind {
        Kind::Nextest => nextest(),
        Kind::Optional => {
            let skipped = (text.lines())
                .map(str::trim)
                .find(|line| line.starts_with("skipped: "));
            match skipped {
                Some(line) if output.status.success() => Some(line.to_owned()),
                _ => nextest(),
            }
        }
        Kind::Doctests => {
            let results: Vec<&str> = text
                .lines()
                .filter_map(|line| line.trim().strip_prefix("test result: "))
                .collect();
            (!results.is_empty()).then(|| {
                let count = |word: &str| -> u64 {
                    results
                        .iter()
                        .filter_map(|result| counted(result, word))
                        .sum()
                };
                format!("{} passed, {} failed", count("passed"), count("failed"))
            })
        }
        Kind::Unittest => {
            let lines: Vec<&str> = text
                .lines()
                .filter(|l| l.starts_with("Ran ") || l.starts_with("OK") || l.starts_with("FAILED"))
                .collect();
            (!lines.is_empty()).then(|| lines.join(" "))
        }
        Kind::Roundtrip => None,
        Kind::Plain if output.status.success() => Some("done".to_owned()),
        Kind::Plain => Some(format!("failed, {}", ended(output))),
    }
}

fn counted(result: &str, word: &str) -> Option<u64> {
    let suffix = format!(" {word}");
    let part = result
        .split(';')
        .find(|part| part.trim_end().ends_with(&suffix))?;
    part.trim_end()
        .strip_suffix(&suffix)?
        .rsplit(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

fn status(output: &Output) -> String {
    format!("{}, no summary", ended(output))
}

fn ended(output: &Output) -> String {
    match output.status.code() {
        Some(code) => format!("exit {code}"),
        None => output.status.to_string(),
    }
}

fn diagnostics(kind: Kind, output: &Output) -> Vec<String> {
    let text = [&output.stdout[..], &output.stderr[..]].concat();
    let progress = ["PASS [", "START ", "SLOW [", "LEAK [", "SETUP ["];
    String::from_utf8_lossy(&text)
        .lines()
        .filter(|line| {
            !matches!(kind, Kind::Nextest | Kind::Optional)
                || !progress.iter().any(|p| line.trim_start().starts_with(p))
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod check_script;
#[cfg(test)]
mod tests;
