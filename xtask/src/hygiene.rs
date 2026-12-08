mod deferred;
mod markdown;
mod raw_bead_commands;

pub(crate) fn tracked(pathspecs: &[&str], expected: &str) -> Vec<String> {
    let listed = std::process::Command::new("git")
        .args(["ls-files", "-z", "--"])
        .args(pathspecs)
        .current_dir(crate::workspace::root())
        .output()
        .expect("git runs");
    assert!(listed.status.success(), "git ls-files failed");
    let names = String::from_utf8(listed.stdout).expect("UTF-8 file names");
    let names: Vec<String> = (names.split('\0'))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    assert!(
        names.iter().any(|name| name == expected),
        "{expected} not listed"
    );
    names
}

pub(crate) fn sources(pathspecs: &[&str], expected: &str) -> Vec<(String, String)> {
    let root = crate::workspace::root();
    (tracked(pathspecs, expected).into_iter())
        .map(|name| {
            let text = std::fs::read_to_string(root.join(&name))
                .unwrap_or_else(|error| panic!("{name}: {error}"));
            (name, text)
        })
        .collect()
}

fn rust_sources() -> Vec<(String, String)> {
    sources(&["*.rs"], "xtask/src/hygiene.rs")
}

mod repository_hygiene {
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use regex_lite::Regex;

    use crate::workspace;

    const SHAPES: [(&str, &str); 3] = [
        (
            "a home directory",
            r"/(?:Users|home)/[A-Za-z][A-Za-z0-9._-]*/",
        ),
        ("a .local hostname", r"\b[a-z0-9][a-z0-9-]*\.local\b"),
        (
            "an ssh target",
            r"\b[a-z][a-z0-9_-]*@[a-z0-9][a-z0-9-]*(?:-[0-9]+)\b",
        ),
    ];

    const ALLOWED: [&str; 4] = [
        "/Users/<name>/",
        "/home/<name>/",
        "/home/hostname/",
        "<hostname>.local",
    ];

    fn findings<'n>(
        root: &Path,
        names: impl IntoIterator<Item = &'n str>,
    ) -> Result<Vec<String>, String> {
        let shapes: Vec<(&str, Regex)> = (SHAPES.iter())
            .map(|&(what, pattern)| (what, Regex::new(pattern).expect("a valid pattern")))
            .collect();
        let mut found = Vec::new();
        for name in names {
            let path = root.join(name);
            let skipped = [".png", ".jsonl"]
                .iter()
                .any(|suffix| name.ends_with(suffix));
            if !path.is_file() || skipped {
                continue;
            }
            let bytes = std::fs::read(&path).map_err(|error| format!("{name}: {error}"))?;
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            for (what, shape) in &shapes {
                for shown in shape.find_iter(&text) {
                    if ALLOWED.contains(&shown.as_str()) {
                        continue;
                    }
                    let line = text[..shown.start()].matches('\n').count() + 1;
                    found.push(format!("{name}:{line}: {what}: {}", shown.as_str()));
                }
            }
        }
        Ok(found)
    }

    #[test]
    fn tracked_files_name_no_machine_or_user() {
        let names = super::tracked(&[], "README.md");
        let found = findings(&workspace::root(), names.iter().map(String::as_str))
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(found.is_empty(), "\n{}", found.join("\n"));
    }

    #[test]
    fn only_text_that_is_not_utf8_is_passed_over() {
        let dir = tempfile::tempdir().expect("a scratch directory");
        let home = format!("/{}/{}/", "Users", "someone");
        let latin1 = [b"caf\xe9 ".as_slice(), home.as_bytes()].concat();
        std::fs::write(dir.path().join("latin1.txt"), latin1).expect("a Latin-1 file");
        let skipped = findings(dir.path(), ["latin1.txt"]);
        assert_eq!(skipped, Ok(Vec::new()));
        let locked = dir.path().join("locked.txt");
        std::fs::write(&locked, &home).expect("a text file");
        std::fs::set_permissions(&locked, Permissions::from_mode(0o000)).expect("its mode");
        if std::fs::read(&locked).is_ok() {
            return;
        }
        let failed = findings(dir.path(), ["locked.txt"]);
        let error = failed.expect_err("an unreadable file fails the scan");
        assert!(error.starts_with("locked.txt: "), "{error}");
    }

    #[test]
    fn each_shape_finds_what_it_names() {
        let finds = |what: &str, text: &str| {
            let (_, pattern) = SHAPES
                .iter()
                .find(|(name, _)| *name == what)
                .expect("a shape");
            let shape = Regex::new(pattern).expect("a valid pattern");
            shape
                .find_iter(text)
                .map(|m| m.as_str().to_owned())
                .collect::<Vec<_>>()
        };
        let home = format!("cd /{}/{}/src", "Users", "someone");
        assert_eq!(
            finds("a home directory", &home),
            [format!("/{}/{}/", "Users", "someone")]
        );
        let host = format!("ping {}.{} now", "box-2", "local");
        assert_eq!(
            finds("a .local hostname", &host),
            [format!("{}.{}", "box-2", "local")]
        );
        let ssh = format!("ssh {}@{}-{}-x", "dev", "linux", "3");
        assert_eq!(
            finds("an ssh target", &ssh),
            [format!("{}@{}-{}", "dev", "linux", "3")]
        );
        assert!(finds("an ssh target", "bead@localhost and git@github.com").is_empty());
        assert!(finds("a .local hostname", "Box.locally").is_empty());
    }
}

mod lint_exemptions {
    use regex_lite::Regex;

    const OUTER: &str = r"(?m)^[ \t]*#\[(?:allow|expect)\(";

    const ACCEPTED: [(&str, &str); 2] = [
        ("crates/beadroll-git/src/runner.rs", "unsafe_code"),
        (
            "crates/beadroll/tests/cli/sweep.rs",
            "clippy::module_inception",
        ),
    ];

    fn unaccepted(name: &str, text: &str) -> Vec<String> {
        let outer = Regex::new(OUTER).expect("a valid pattern");
        outer
            .find_iter(text)
            .filter(|found| {
                let after = &text[found.end()..];
                let lint = after
                    .trim_start()
                    .split([',', ')'])
                    .next()
                    .unwrap_or_default()
                    .trim();
                !ACCEPTED.contains(&(name, lint))
            })
            .map(|found| {
                let line = text[..found.start()].matches('\n').count() + 1;
                format!("{name}:{line}")
            })
            .collect()
    }

    #[test]
    fn exemptions_sit_at_a_crate_or_module_root() {
        let found: Vec<String> = (super::rust_sources().iter())
            .flat_map(|(name, text)| unaccepted(name, text))
            .collect();
        assert!(
            found.is_empty(),
            "item-level exemptions:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn an_item_level_exemption_is_found_unless_accepted() {
        let attribute = |inner: &str, lint: &str| format!("{}{inner}[allow(\n    {lint},\n", '#');
        let item = format!(
            "fn a() {{}}\n    {}",
            attribute("", "clippy::too_many_lines")
        );
        assert_eq!(unaccepted("x.rs", &item), ["x.rs:2"]);
        assert!(unaccepted("x.rs", &attribute("!", "clippy::too_many_lines")).is_empty());
        let (name, lint) = ACCEPTED[0];
        assert!(unaccepted(name, &attribute("", lint)).is_empty());
        assert_eq!(
            unaccepted(name, &attribute("", "dead_code")),
            [format!("{name}:1")]
        );
    }
}

mod file_lengths {

    const LIMIT: usize = 800;

    fn too_long<'s>(sources: impl IntoIterator<Item = (&'s str, &'s str)>) -> Vec<String> {
        sources
            .into_iter()
            .map(|(name, text)| (name, text.lines().count()))
            .filter(|&(_, lines)| lines > LIMIT)
            .map(|(name, lines)| format!("{name}: {lines} lines"))
            .collect()
    }

    #[test]
    fn no_source_is_past_the_line_to_split_it() {
        let sources = super::rust_sources();
        let found = too_long(
            sources
                .iter()
                .map(|(name, text)| (name.as_str(), text.as_str())),
        );
        assert!(
            found.is_empty(),
            "split these by subject:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn the_limit_counts_lines() {
        let at = "x\n".repeat(LIMIT);
        let over = format!("{at}y");
        assert!(too_long([("a.rs", at.as_str()), ("b.rs", at.trim_end())]).is_empty());
        assert_eq!(
            too_long([("c.rs", over.as_str())]),
            [format!("c.rs: {} lines", LIMIT + 1)]
        );
    }
}

mod finding_names {
    use regex_lite::Regex;

    const NON_FINDING_PREFIXES: [&str; 11] = [
        "b36", "u8", "u16", "u32", "u64", "i8", "i16", "i32", "i64", "f32", "f64",
    ];

    const NON_ISSUE_SUFFIXES: [&str; 4] = ["back", "over", "down", "into"];

    fn named_for_a_finding(name: &str, text: &str) -> Vec<String> {
        let item = Regex::new(
            r"(?m)^[ \t]*(?:pub(?:\([a-z]+\))? )?(?:fn|mod) ([a-z]{1,2}[0-9]{2})_[a-z0-9_]*",
        )
        .expect("a valid pattern");
        (item.captures_iter(text))
            .filter(|found| !NON_FINDING_PREFIXES.contains(&&found[1]))
            .map(|found| {
                let at = found.get(0).expect("the match").start();
                let line = text[..at].matches('\n').count() + 1;
                format!("{name}:{line}: {}", found[0].trim())
            })
            .collect()
    }

    fn named_for_an_issue(name: &str, text: &str) -> Vec<String> {
        let item = Regex::new(
            r"(?m)^[ \t]*(?:pub(?:\([a-z]+\))? )?(?:fn|mod) (?:[a-z0-9_]*_)?roll_([a-z0-9]{4})(?:_[a-z0-9_]*)?\b",
        )
        .expect("a valid pattern");
        (item.captures_iter(text))
            .filter(|found| !NON_ISSUE_SUFFIXES.contains(&&found[1]))
            .map(|found| {
                let at = found.get(0).expect("the match").start();
                let line = text[..at].matches('\n').count() + 1;
                format!("{name}:{line}: {}", found[0].trim())
            })
            .collect()
    }

    fn private_code_references(name: &str, text: &str) -> Vec<String> {
        let pattern = Regex::new(r"\b(?:roll-[a-z0-9]{4}|X[0-9]{2})\b").expect("a valid pattern");
        (pattern.find_iter(text))
            .map(|found| {
                let line = text[..found.start()].matches('\n').count() + 1;
                format!("{name}:{line}: {}", found.as_str())
            })
            .collect()
    }

    #[test]
    fn nothing_is_named_for_a_finding() {
        let sources = super::rust_sources();
        let found: Vec<String> = (sources.iter())
            .flat_map(|(name, text)| {
                let mut found = named_for_a_finding(name, text);
                found.extend(named_for_an_issue(name, text));
                found
            })
            .collect();
        assert!(
            found.is_empty(),
            "name these for what they check:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn no_source_cites_tracker_ids_or_private_codes() {
        let files = super::sources(
            &["*.rs", "*Cargo.toml", "fuzz/seed.sh"],
            "xtask/src/hygiene.rs",
        );
        let found: Vec<String> = (files.iter())
            .flat_map(|(name, text)| private_code_references(name, text))
            .collect();
        assert!(
            found.is_empty(),
            "remove external tracker IDs and unexplained private codes:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn a_finding_prefix_is_found_and_non_finding_prefixes_are_not() {
        let text = "fn ad01_a() {}\n    mod g25_b {}\nfn b36_c() {}\nfn u64_d() {}\npub(crate) fn g25_e() {}\n";
        assert_eq!(
            named_for_a_finding("x.rs", text),
            [
                "x.rs:1: fn ad01_a",
                "x.rs:2: mod g25_b",
                "x.rs:5: pub(crate) fn g25_e"
            ]
        );
    }

    #[test]
    fn an_issue_id_is_found_only_as_whole_words_of_a_name() {
        let text = "fn meets_roll_k2wy_18() {}\n  mod roll_lqjj {}\nfn beadroll_core_x() {}\n\
                    fn enroll_lqjj() {}\nfn roll_back() {}\nfn a_roll_lqjjx() {}\n";
        assert_eq!(
            named_for_an_issue("x.rs", text),
            ["x.rs:1: fn meets_roll_k2wy_18", "x.rs:2: mod roll_lqjj"]
        );
    }

    #[test]
    fn private_codes_are_found_and_ordinary_words_are_not() {
        let tracker = format!("{}-{}", "roll", "k2wy");
        let audit = format!("{}{}", "X", "15");
        let text = format!(
            "// see {tracker}.18 and ({audit})\nlet s = \"roll-toolong X1 X123 xroll-abcd\";\n"
        );
        assert_eq!(
            private_code_references("x.rs", &text),
            [format!("x.rs:1: {tracker}"), format!("x.rs:1: {audit}")]
        );
    }
}

mod import_lines {
    use std::collections::BTreeMap;

    use regex_lite::Regex;

    fn split(name: &str, text: &str) -> Vec<String> {
        let line = Regex::new(r"(?m)^use ([a-z_][a-z0-9_]*(?:::[a-z_][a-z0-9_]*)*)::(?:\{[^{}]*\}|[A-Za-z_][A-Za-z0-9_]*(?: as [A-Za-z_][A-Za-z0-9_]*)?);")
            .expect("a valid pattern");
        let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
        let mut found = Vec::new();
        for import in line.captures_iter(text) {
            let whole = import.get(0).expect("the match");
            let before = text[..whole.start()].trim_end_matches('\n');
            if before
                .rsplit('\n')
                .next()
                .is_some_and(|line| line.starts_with("#["))
            {
                continue;
            }
            let module = import.get(1).expect("the module").as_str();
            let count = seen.entry(module).or_default();
            *count += 1;
            if *count > 1 {
                let at = text[..whole.start()].matches('\n').count() + 1;
                found.push(format!("{name}:{at}: {module}"));
            }
        }
        found
    }

    #[test]
    fn a_modules_items_are_imported_in_one_line() {
        let found: Vec<String> = (super::rust_sources().iter())
            .flat_map(|(name, text)| split(name, text))
            .collect();
        assert!(
            found.is_empty(),
            "merge these into the module's other import:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn a_second_line_for_one_module_is_found() {
        let text = "use a::b::{C, d};\nuse a::b::E;\nuse a::c::F;\npub use a::b::G;\n\
                    #[cfg(test)]\nuse a::b::H;\nuse a::b::{i::{J}, K};\n";
        assert_eq!(split("x.rs", text), ["x.rs:2: a::b"]);
    }
}

mod pathless_errors {
    const NAMING: [&str; 2] = ["crates/beadroll-store/src/", "crates/beadroll-sync/src/"];

    fn pathless(name: &str, text: &str) -> Vec<String> {
        if !NAMING.iter().any(|crate_src| name.starts_with(crate_src)) {
            return Vec::new();
        }
        (text.lines().enumerate())
            .filter(|(_, line)| line.contains("IoError::bare("))
            .map(|(at, _)| format!("{name}:{}", at + 1))
            .collect()
    }

    #[test]
    fn the_store_and_sync_name_the_path_of_every_os_error() {
        let found: Vec<String> = (super::rust_sources().iter())
            .flat_map(|(name, text)| pathless(name, text))
            .collect();
        assert!(
            found.is_empty(),
            "name the path with IoError::at:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn a_pathless_error_is_found_only_where_a_path_is_known() {
        let line = "    file.write_all(data).map_err(|e| IoError::bare(&e))?;\n";
        let text = format!("fn a() {{}}\n{line}");
        assert_eq!(
            pathless("crates/beadroll-store/src/journal.rs", &text),
            ["crates/beadroll-store/src/journal.rs:2"]
        );
        assert!(pathless("crates/beadroll-git/src/runner.rs", &text).is_empty());
        assert!(pathless("crates/beadroll/src/commands.rs", &text).is_empty());
    }
}

mod catch_alls {
    fn catch_alls(name: &str, text: &str) -> Vec<String> {
        let every = regex_lite::Regex::new(r"^\s*except\s*(?::|\(?\s*(?:Base)?Exception\b)")
            .expect("the pattern compiles");
        (text.lines().enumerate())
            .filter(|(_, line)| every.is_match(line))
            .map(|(at, _)| format!("{name}:{}", at + 1))
            .collect()
    }

    #[test]
    fn python_names_the_exceptions_it_catches() {
        let found: Vec<String> = (super::sources(&["*.py"], "infra/drive.py").iter())
            .flat_map(|(name, text)| catch_alls(name, text))
            .collect();
        assert!(
            found.is_empty(),
            "name the exceptions expected there:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn a_catch_all_is_found_and_a_named_exception_is_not() {
        let text = "try:\n    x()\nexcept:\n    pass\n    except Exception as error:\n\
                    except (Exception, OSError):\nexcept BaseException:\nexcept ExceptionGroup:\n\
                    except (ValueError, KeyError):\nexcept OSError:\n# except Exception\n\
                    print(\"except Exception\")\n";
        assert_eq!(
            catch_alls("x.py", text),
            ["x.py:3", "x.py:5", "x.py:6", "x.py:7"]
        );
    }
}

mod modes_read_as_flags {
    use regex_lite::Regex;

    fn parameters(signature: &str) -> Vec<(String, String)> {
        let function = Regex::new(r"(?s)\bfn\s+\w+(?:<[^>]*>)?\s*\((.*?)\)\s*(?:->|\{|where|;)")
            .expect("a valid pattern");
        let Some(found) = function.captures(signature) else {
            return Vec::new();
        };
        let parameter =
            Regex::new(r"^\s*(?:mut\s+)?(\w+)\s*:\s*(.+?)\s*$").expect("a valid pattern");
        let mut depth = 0usize;
        let mut parts = vec![String::new()];
        for c in found[1].chars() {
            match c {
                '<' | '(' | '[' => depth += 1,
                '>' | ')' | ']' => depth = depth.saturating_sub(1),
                ',' if depth == 0 => {
                    parts.push(String::new());
                    continue;
                }
                _ => {}
            }
            parts.last_mut().expect("a part").push(c);
        }
        (parts.iter())
            .filter_map(|part| parameter.captures(part))
            .map(|named| (named[1].to_owned(), named[2].to_owned()))
            .collect()
    }

    fn flags(name: &str, text: &str) -> Vec<String> {
        let read_as_flag =
            Regex::new(r"\b(?:when|unless|if)\s+`(\w+)`\s*(?:[,.;:)]|$|and\b|or\b|else\b)")
                .expect("a valid pattern");
        let lines: Vec<&str> = text.lines().collect();
        let mut found = Vec::new();
        let mut at = 0;
        while at < lines.len() {
            if !lines[at].trim_start().starts_with("///") {
                at += 1;
                continue;
            }
            let start = at;
            while at < lines.len() && lines[at].trim_start().starts_with("///") {
                at += 1;
            }
            let doc = (lines[start..at].iter())
                .map(|line| line.trim_start().trim_start_matches('/').trim())
                .collect::<Vec<_>>()
                .join(" ");
            let after = (lines[at..].iter()).skip_while(|line| line.trim_start().starts_with("#["));
            let signature: String = after.take(12).copied().collect::<Vec<_>>().join("\n");
            let parameters = parameters(&signature);
            for read in read_as_flag.captures_iter(&doc) {
                let mode = (parameters.iter()).find(|(named, _)| *named == read[1]);
                if let Some((_, kind)) = mode
                    && kind != "bool"
                    && !kind.starts_with("Option<")
                {
                    found.push(format!("{name}:{}: `{}`: {kind}", start + 1, &read[1]));
                }
            }
        }
        found
    }

    #[test]
    fn no_doc_reads_a_mode_as_a_flag() {
        let found: Vec<String> = (super::rust_sources().iter())
            .flat_map(|(name, text)| flags(name, text))
            .collect();
        assert!(
            found.is_empty(),
            "say which value of the mode is meant:\n{}",
            found.join("\n")
        );
    }

    #[test]
    fn a_mode_read_as_a_flag_is_found_and_a_mode_read_as_one_is_not() {
        let text = "/// Painted when `color`.\nfn render(line: &Line, color: Color) -> String {\n\
                    }\n/// Painted when `color` says so.\nfn paint(color: Color) {}\n\
                    /// Sorted when `sorted`, kept when `kept`.\n\
                    fn sort(sorted: bool, kept: Option<Vec<u8>>) {}\n\
                    /// Fails unless `other`.\nfn check(color: Color) {}\n";
        assert_eq!(flags("x.rs", text), ["x.rs:1: `color`: Color"]);
    }
}
