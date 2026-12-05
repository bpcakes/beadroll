//! The growth guards only time can keep (X15): ignored by every other run, they run nightly, in
//! release and one at a time, or not at all; and core's differential tests over many seeds,
//! ignored too, which run nightly in release across matrix shards as well.

use std::collections::BTreeSet;

use regex_lite::Regex;

use super::{job, read, step_with, uncommented, workflow};

#[test]
fn the_nightly_times_the_growth_guards_in_release_one_at_a_time() {
    let nightly = workflow(".github/workflows/rust-nightly.yml");
    let step = nightly
        .lines()
        .find(|line| line.contains("test(/^timing::growth::/)"))
        .expect("the nightly runs no growth guard");
    for part in [
        "--release",
        "--run-ignored only",
        "--test-threads 1",
        "--package xtask",
    ] {
        assert!(
            step.contains(part),
            "the growth guards run without `{part}`: {step}"
        );
    }
}

/// The shard test names declared in `crates/beadroll-core/src/projection/tests/flawed.rs`.
fn flawed_seed_shards(source: &str) -> Vec<&str> {
    source
        .lines()
        .filter_map(|line| {
            let (name, _) = line.trim().split_once(" => ")?;
            name.starts_with("many_seeds_past_integrity_entries_shard_")
                .then_some(name)
        })
        .collect()
}

/// Active `[[profile.default.overrides]]` sections of a nextest config, comments removed.
fn default_overrides(nextest: &str) -> Vec<String> {
    let text = uncommented(nextest);
    let mut sections = Vec::new();
    let mut current: Option<Vec<&str>> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed == "[[profile.default.overrides]]" {
            if let Some(lines) = current.take() {
                sections.push(lines.join("\n"));
            }
            current = Some(Vec::new());
        } else if trimmed.starts_with('[') {
            if let Some(lines) = current.take() {
                sections.push(lines.join("\n"));
            }
        } else if let Some(lines) = current.as_mut() {
            lines.push(line);
        }
    }
    if let Some(lines) = current {
        sections.push(lines.join("\n"));
    }
    sections
}

/// Result of checking whether a nextest override `filter` matches a concrete test name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FilterMatch {
    Matched,
    Unmatched,
    Unknown,
}

/// Parsed fields of one active `[[profile.default.overrides]]` section.
struct Override {
    filter: Option<String>,
    timeout: Option<String>,
    has_platform: bool,
}

/// Extracts `filter`, `slow-timeout`, and `platform` from one override section.
fn parse_override(section: &str) -> Override {
    let mut filter: Option<String> = None;
    let mut in_multiline = false;
    let mut timeout: Option<String> = None;
    let mut has_platform = false;
    for line in section.lines() {
        let trimmed = line.trim();
        if in_multiline {
            if let Some(before) = trimmed.strip_suffix("\"\"\"") {
                filter.get_or_insert_default().push_str(before);
                in_multiline = false;
            } else {
                let piece = trimmed.strip_suffix('\\').unwrap_or(trimmed);
                filter.get_or_insert_default().push_str(piece);
            }
            continue;
        }
        let Some((raw_key, raw_value)) = trimmed.split_once('=') else {
            continue;
        };
        let (key, value) = (raw_key.trim(), raw_value.trim());
        match key {
            "filter" => {
                if let Some(after) = value.strip_prefix("\"\"\"") {
                    if let Some(inline) = after.strip_suffix("\"\"\"") {
                        filter = Some(inline.to_owned());
                    } else {
                        filter = Some(after.strip_suffix('\\').unwrap_or(after).to_owned());
                        in_multiline = true;
                    }
                } else {
                    filter = Some(value.trim_matches(['"', '\'']).to_owned());
                }
            }
            "slow-timeout" => timeout = Some(value.to_owned()),
            "platform" => has_platform = true,
            _ => {}
        }
    }
    Override {
        filter,
        timeout,
        has_platform,
    }
}

/// Splits a nextest filter expression on top-level `|` operators, ignoring `|` inside `(...)` or
/// `/.../` regex literals.
fn split_union(filter: &str) -> Vec<&str> {
    let (mut parts, mut start, mut depth, mut in_regex, mut escaped) =
        (Vec::new(), 0, 0usize, false, false);
    for (at, ch) in filter.char_indices() {
        if in_regex {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '/' {
                in_regex = false;
            }
            continue;
        }
        match ch {
            '/' => in_regex = true,
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            '|' if depth == 0 => {
                parts.push(&filter[start..at]);
                start = at + ch.len_utf8();
            }
            _ => {}
        }
    }
    parts.push(&filter[start..]);
    parts
}

/// Evaluates one `|`-separated nextest filter atom against `test_name` (in `beadroll-core`),
/// preserving literal whitespace inside exact matchers.
fn atom_matches(atom: &str, test_name: &str) -> FilterMatch {
    let atom = atom.trim();
    if atom == "all()" {
        return FilterMatch::Matched;
    }
    if let Some(pkg) = atom
        .strip_prefix("package(")
        .and_then(|s| s.strip_suffix(')'))
    {
        return match pkg.strip_prefix('=') {
            Some("beadroll-core") => FilterMatch::Matched,
            Some(_) => FilterMatch::Unmatched,
            None if pkg == "beadroll-core" => FilterMatch::Matched,
            None => FilterMatch::Unknown,
        };
    }
    if let Some(expr) = atom.strip_prefix("test(").and_then(|s| s.strip_suffix(')')) {
        if let Some(exact) = expr.strip_prefix('=') {
            return if test_name == exact {
                FilterMatch::Matched
            } else {
                FilterMatch::Unmatched
            };
        }
        if let Some(pattern) = expr.strip_prefix('/').and_then(|s| s.strip_suffix('/')) {
            return match Regex::new(pattern) {
                Ok(re) if re.is_match(test_name) => FilterMatch::Matched,
                Ok(_) => FilterMatch::Unmatched,
                Err(_) => FilterMatch::Unknown,
            };
        }
    }
    FilterMatch::Unknown
}

/// Whether `test_name`'s effective `slow-timeout` in `nextest` — the first active
/// `[[profile.default.overrides]]` matching `test_name` that sets `slow-timeout` — keeps an
/// unconditional 60-minute ceiling (`period = "60s"`, `terminate-after = 60`).
fn effective_seed_timeout_is_sixty_minutes(nextest: &str, test_name: &str) -> bool {
    let period = Regex::new(r#"\bperiod\s*=\s*"60s""#).expect("a valid pattern");
    let count = Regex::new(r"\bterminate-after\s*=\s*60\b").expect("a valid pattern");
    for section in default_overrides(nextest) {
        let parsed = parse_override(&section);
        let Some(timeout) = parsed.timeout else {
            continue;
        };
        let matched = match parsed.filter.as_deref() {
            None => FilterMatch::Matched,
            Some(filter) => {
                let mut saw_unknown = false;
                let mut hit = FilterMatch::Unmatched;
                for atom in split_union(filter) {
                    match atom_matches(atom, test_name) {
                        FilterMatch::Matched => {
                            hit = FilterMatch::Matched;
                            break;
                        }
                        FilterMatch::Unmatched => {}
                        FilterMatch::Unknown => saw_unknown = true,
                    }
                }
                if hit == FilterMatch::Matched {
                    FilterMatch::Matched
                } else if saw_unknown {
                    FilterMatch::Unknown
                } else {
                    FilterMatch::Unmatched
                }
            }
        };
        match matched {
            FilterMatch::Unmatched => continue,
            FilterMatch::Unknown => return false,
            FilterMatch::Matched => {
                return !parsed.has_platform
                    && period.is_match(&timeout)
                    && count.is_match(&timeout);
            }
        }
    }
    false
}

/// The projection's differential tests over 10,000 flawed seeds (sharded across matrix jobs) and
/// over histories whose journals the frontier leaves are ignored by every run but the nightly's:
/// in release, each shard on its own runner under nextest's 60-minute hang ceiling.
#[test]
fn the_nightly_runs_cores_many_seeds_in_release() {
    let flawed = read("crates/beadroll-core/src/projection/tests/flawed.rs");
    let shards = flawed_seed_shards(&flawed);
    assert!(
        shards.len() >= 2,
        "flawed seeds are not sharded across multiple tests: {shards:?}"
    );

    let nightly = workflow(".github/workflows/rust-nightly.yml");
    let (head, steps) = job(&nightly, "seeds");
    assert!(
        head.iter().any(|line| line.trim() == "fail-fast: false"),
        "the seeds matrix cancels sibling shards on first failure"
    );

    let matrix_tests: Vec<&str> = head
        .iter()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed
                .strip_prefix("- ")
                .unwrap_or(trimmed)
                .strip_prefix("test: ")
        })
        .collect();
    let mut expected: Vec<String> = shards
        .iter()
        .map(|name| format!("projection::tests::flawed::{name}"))
        .collect();
    expected.push("projection::tests::chained::many_chained_seeds".to_owned());
    let actual_set: BTreeSet<&str> = matrix_tests.iter().copied().collect();
    let expected_set: BTreeSet<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(
        matrix_tests.len(),
        actual_set.len(),
        "duplicate matrix entries in seeds: {matrix_tests:?}"
    );
    assert_eq!(
        actual_set, expected_set,
        "seeds matrix does not match declared seed tests"
    );

    let at = step_with(&steps, &["cargo nextest run", "test(=${{ matrix.test }})"]);
    let run_line = steps[at]
        .iter()
        .find(|line| line.contains("cargo nextest run"))
        .expect("the seeds step runs nextest");
    for part in ["--release", "--run-ignored only", "--package beadroll-core"] {
        assert!(
            run_line.contains(part),
            "core's many seeds run without `{part}`: {run_line}"
        );
    }

    let nextest = read(".config/nextest.toml");
    for test_name in &expected {
        assert!(
            effective_seed_timeout_is_sixty_minutes(&nextest, test_name),
            ".config/nextest.toml does not give `{test_name}` an effective 60-minute hang ceiling"
        );
    }
}

#[test]
fn the_seed_timeout_check_catches_shortened_shadowed_and_malformed_overrides() {
    let shard = "projection::tests::flawed::many_seeds_past_integrity_entries_shard_0";
    let valid = "\
[[profile.default.overrides]]
filter = \"\"\"\\
    test(/^projection::tests::flawed::many_seeds_past_integrity_entries_shard_/) \\
    | test(=projection::tests::chained::many_chained_seeds)\"\"\"
slow-timeout = { period = \"60s\", terminate-after = 60 }
";
    assert!(effective_seed_timeout_is_sixty_minutes(valid, shard));

    for bad in [
        valid.replace(r#"period = "60s""#, r#"period = "5s""#),
        valid.replace("slow-timeout =", "# slow-timeout ="),
        format!(
            "[[profile.default.overrides]]\nfilter = \"test(={shard} )\"\nslow-timeout = {{ period = \"60s\", terminate-after = 60 }}\n"
        ),
        format!(
            "[[profile.default.overrides]]\nplatform = 'cfg(target_os = \"macos\")'\nfilter = \"test(={shard})\"\nslow-timeout = {{ period = \"60s\", terminate-after = 60 }}\n"
        ),
        format!(
            "[[profile.default.overrides]]\nfilter=\"test(/^projection::tests::/)\"\nslow-timeout={{ period = \"60s\", terminate-after = 5 }}\n\n{valid}"
        ),
        format!(
            "[[profile.default.overrides]]\nfilter = \"package(=beadroll-core)\"\nslow-timeout = {{ period = \"60s\", terminate-after = 5 }}\n\n{valid}"
        ),
        format!(
            "[[profile.default.overrides]]\nfilter = \"package(beadroll*)\"\nslow-timeout = {{ period = \"60s\", terminate-after = 5 }}\n\n{valid}"
        ),
    ] {
        assert!(
            !effective_seed_timeout_is_sixty_minutes(&bad, shard),
            "should reject:\n{bad}"
        );
    }

    let non_shadowing = format!(
        "\
[[profile.default.overrides]]
filter = \"test(/^projection::tests::/)\"
threads-required = \"num-cpus\"

[[profile.default.overrides]]
filter = \"test(/^stress::(reference_model|concurrent_commands)::/)\"
slow-timeout = {{ period = \"60s\", terminate-after = 10 }}

{valid}"
    );
    assert!(effective_seed_timeout_is_sixty_minutes(
        &non_shadowing,
        shard
    ));
}
