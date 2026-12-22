fn read(path: &str) -> String {
    let file = crate::workspace::root().join(path);
    std::fs::read_to_string(&file).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn captures(text: &str, pattern: &str) -> Vec<String> {
    regex_lite::Regex::new(pattern)
        .expect("a valid pattern")
        .captures_iter(text)
        .map(|found| found[1].to_owned())
        .collect()
}

fn workflow(path: &str) -> String {
    uncommented(&read(path))
}

fn uncommented(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(|line| {
            let code = if line.trim_start().starts_with('#') {
                ""
            } else {
                line.split(" #").next().unwrap_or(line)
            };
            code.trim_end()
        })
        .collect();
    lines.join("\n") + "\n"
}

pub(super) type Step<'w> = Vec<&'w str>;

pub(super) fn job<'w>(workflow: &'w str, job: &str) -> (Vec<&'w str>, Vec<Step<'w>>) {
    let header = format!("  {job}:");
    let lines: Vec<&str> = (workflow.lines())
        .skip_while(|line| *line != header)
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with("   "))
        .collect();
    assert!(!lines.is_empty(), "no job {job}");
    let (mut head, mut steps) = (Vec::new(), Vec::<Step<'w>>::new());
    for line in lines {
        if line.starts_with("      - ") {
            steps.push(vec![line]);
        } else if let Some(step) = steps.last_mut() {
            step.push(line);
        } else {
            head.push(line);
        }
    }
    (head, steps)
}

pub(super) fn step_with(steps: &[Step<'_>], parts: &[&str]) -> usize {
    let found: Vec<usize> = (0..steps.len())
        .filter(|at| (steps[*at].iter()).any(|line| parts.iter().all(|part| line.contains(part))))
        .collect();
    assert_eq!(found.len(), 1, "steps with {parts:?}: {found:?}");
    found[0]
}

mod coverage_report;
mod documentation;
mod fuzzing;
mod git_identity;
mod growth_guards;
mod locale_tests;
mod supported_environments;
