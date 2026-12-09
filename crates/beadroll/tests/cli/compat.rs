mod import_dry_run;

mod compat_custom_statuses {
    use std::collections::{BTreeMap, BTreeSet};

    use beadroll_core::json::Object;
    use beadroll_test_support::{
        Json, Machine, code, json, json_ids, json_line, json_lines, parse_json,
    };

    fn record(id: &str, title: &str, status: &str, fields: &Object) -> Json {
        let mut members = Object::new();
        members.insert("id".to_owned(), Json::from(id));
        members.insert("title".to_owned(), Json::from(title));
        members.insert("status".to_owned(), Json::from(status));
        members.extend(fields.clone());
        Json::from(members)
    }

    fn statuses(export: &str) -> BTreeMap<String, String> {
        let status = |line: &str| {
            let record = parse_json(line).expect("a record");
            let text = |key: &str| record[key].as_str().expect("a string").to_owned();
            (text("id"), text("status"))
        };
        export.lines().map(status).collect()
    }

    #[test]
    fn imported_custom_statuses_are_kept_and_never_ready() {
        let sandbox = crate::sandbox();
        let base = json!({
            "priority": 2, "issue_type": "task", "created_at": "2026-03-23T02:55:33Z",
            "created_by": "someone", "updated_at": "2026-03-23T02:55:42Z", "source_repo": ".",
            "compaction_level": 0, "original_size": 0
        });
        let base = base.as_object().expect("an object");
        let mut unattributed = base.clone();
        unattributed.shift_remove("created_by");
        let records = [
            record("ex-open", "Open", "open", base),
            record("ex-pin", "Pinned", "pinned", base),
            record("ex-odd", "Test issue", "invalid", &unattributed),
            json!({
                "id": "ex-bad", "title": "Bad", "status": "Not A Status", "issue_type": "task",
                "priority": 2
            }),
        ];
        let source = sandbox.root().join("issues.jsonl");
        let lines = json_lines(&records[..3]);
        std::fs::write(&source, lines).expect("the Beads export");
        let source_arg = source.to_str().expect("a UTF-8 path");
        let a = Machine::new(&sandbox, "a");
        let init = a.bead(["init", "--prefix", "ex", "--import", source_arg]);
        assert_eq!(
            init.expect("bead init prints a record")["imported"],
            json!(3)
        );
        let wanted = [
            ("ex-open", "open"),
            ("ex-pin", "pinned"),
            ("ex-odd", "invalid"),
        ];
        let wanted = wanted.map(|(id, status)| (id.to_owned(), status.to_owned()));
        assert_eq!(statuses(&a.export()), BTreeMap::from(wanted));
        assert_eq!(a.ready(), BTreeSet::from(["ex-open".to_owned()]));
        assert_eq!(a.bead(["blocked"]), Some(json!([])));
        let listed = a
            .bead(["list", "--limit", "0"])
            .expect("bead list prints a page");
        let ids: BTreeSet<String> = json_ids(&listed["issues"]).into_iter().collect();
        assert_eq!(
            ids,
            ["ex-open", "ex-pin", "ex-odd"].map(String::from).into()
        );
        assert_eq!(a.show("ex-odd")["status"], json!("invalid"));
        let export = a.export();
        let odd = export.lines().find(|line| line.contains(r#""ex-odd""#));
        let odd = parse_json(odd.expect("ex-odd in the export")).expect("a record");
        assert!(odd.get("created_by").is_none(), "{}", json_line(&odd));
        let shown = a.run(["show", "ex-odd"]);
        assert!(shown.stdout.contains("by unknown"), "{}", shown.stdout);
        a.bead(["update", "ex-odd", "--title", "still custom"]);
        assert_eq!(a.show("ex-odd")["status"], json!("invalid"));
        let refused = a.run(["update", "ex-open", "--status", "invalid", "--json"]);
        assert_eq!(
            (refused.returncode(), code(&refused).as_str()),
            (1, "VALIDATION")
        );
        a.bead(["close", "ex-odd"]);
        assert_eq!(a.show("ex-odd")["status"], json!("closed"));
        std::fs::write(&source, json_line(&records[3]) + "\n").expect("the malformed export");
        let malformed = a.run(["import", source_arg, "--json"]);
        assert_eq!(
            (malformed.returncode(), code(&malformed).as_str()),
            (1, "VALIDATION")
        );
        assert!(
            malformed.stderr.contains("unknown status"),
            "{}",
            malformed.stderr
        );
        let created = a.bead(["create", "needs the pin", "--deps", "ex-pin"]);
        let created = created.expect("bead create prints a record");
        let held = created["id"].as_str().expect("an id").to_owned();
        assert!(!a.ready().contains(&held), "{held}");
        let blocked = a.bead(["blocked"]).expect("bead blocked prints a list");
        assert_eq!(json_ids(&blocked), [held], "{blocked:?}");
    }
}

mod real_exports {
    use crate::compat::CheckResult;

    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use std::time::Duration;

    use beadroll_test_support::{
        Json, ProcessGroup, Run, Spawned, UNDER_TEST, json, json_line, parse_json,
    };
    use rustix::fs::{Access, access};

    fn helper() -> PathBuf {
        let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut candidates = crate_dir
            .ancestors()
            .map(|dir| dir.join("infra").join("compat_real.py"));
        let found = candidates.find(|path| path.is_file());
        found.expect("infra/compat_real.py in the source tree")
    }

    fn expanded(rest: &str) -> PathBuf {
        let home = std::env::var_os("HOME").or_else(|| {
            let user = nix::unistd::User::from_uid(nix::unistd::Uid::current());
            user.ok().flatten().map(|user| user.dir.into_os_string())
        });
        let Some(home) = home else {
            return Path::new("~").join(rest);
        };
        let mut path = home.into_vec();
        while path.last() == Some(&b'/') {
            path.pop();
        }
        path.push(b'/');
        path.extend_from_slice(rest.as_bytes());
        PathBuf::from(OsString::from_vec(path))
    }

    fn which(name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH").filter(|path| !path.is_empty())?;
        let mut candidates = std::env::split_paths(&path).map(|dir| dir.join(name));
        candidates
            .find(|file| access(file, Access::EXISTS | Access::EXEC_OK).is_ok() && !file.is_dir())
    }

    fn installed(name: &str) -> bool {
        which(name).is_some() || expanded(&format!(".local/bin/{name}")).exists()
    }

    fn exports() -> Vec<PathBuf> {
        let Ok(entries) = std::fs::read_dir(expanded("Documents")) else {
            return Vec::new();
        };
        let dirs = entries.filter_map(Result::ok).map(|entry| entry.path());
        let exports = dirs
            .filter(|dir| dir.is_dir())
            .map(|dir| dir.join(".beads").join("issues.jsonl"));
        let mut found: Vec<PathBuf> = exports
            .filter(|export| export.symlink_metadata().is_ok())
            .collect();
        found.sort();
        found
    }

    fn run(command: Command, timeout: Duration) -> Run {
        Spawned::start(command, ProcessGroup::Inherited).communicate(timeout)
    }

    fn field<'v>(value: &'v Json, key: &str) -> Result<&'v Json, String> {
        value.get(key).ok_or_else(|| format!("KeyError: {key:?}"))
    }

    fn check(holds: CheckResult, what: &str) -> Result<(), String> {
        if holds == CheckResult::Passed {
            Ok(())
        } else {
            Err(what.to_owned())
        }
    }

    fn verdict(row: &Json) -> Result<(), String> {
        let zero = json!(0);
        check(
            if field(row, "bead_import_rc")? == &zero {
                CheckResult::Passed
            } else {
                CheckResult::Failed
            },
            "bead_import_rc != 0",
        )?;
        check(
            if field(row, "roundtrip_equal")?.truthy() {
                CheckResult::Passed
            } else {
                CheckResult::Failed
            },
            "not roundtrip_equal",
        )?;
        if field(row, "br_source_import_rc")? == &zero {
            check(
                if field(row, "ready_equal")?.truthy() {
                    CheckResult::Passed
                } else {
                    CheckResult::Failed
                },
                "not ready_equal",
            )?;
            check(
                if field(row, "blocked_equal")?.truthy() {
                    CheckResult::Passed
                } else {
                    CheckResult::Failed
                },
                "not blocked_equal",
            )?;
        } else {
            let rc = field(row, "br_bead_export_import_rc")?;
            check(
                if rc != &zero {
                    CheckResult::Passed
                } else {
                    CheckResult::Failed
                },
                "br_bead_export_import_rc == 0",
            )?;
        }
        let passed = json!({"rc": 0, "valid_json": true});
        for mode in ["triage", "plan", "insights"] {
            let outcome = field(field(row, "bv")?, mode)?;
            let what = format!("bv[{mode:?}] != {{'rc': 0, 'valid_json': True}}");
            check(
                if outcome == &passed {
                    CheckResult::Passed
                } else {
                    CheckResult::Failed
                },
                &what,
            )?;
        }
        Ok(())
    }

    fn shown(value: &Json) -> String {
        json_line(value)
    }

    fn missing(exports: &[PathBuf]) -> Vec<&'static str> {
        let tools = ["br", "bv"].into_iter().filter(|tool| !installed(tool));
        let data = exports
            .is_empty()
            .then_some("real Beads exports (~/Documents/*/.beads)");
        tools.chain(data).collect()
    }

    #[test]
    #[ignore = "needs br, bv and real Beads exports"]
    fn all_available_real_exports_and_br_bv_consumers() {
        let exports = exports();
        let missing = missing(&exports);
        if !missing.is_empty() {
            eprintln!(
                "skipped: {} unavailable on this machine",
                missing.join(", ")
            );
            return;
        }
        let sandbox = crate::sandbox();
        let tmp = sandbox.root().join("bead-compat-real");
        std::fs::create_dir(&tmp).expect("the helper's scratch directory");
        let script = helper();
        let mut command = Command::new("python3");
        command.arg(&script).arg("--out").arg(&tmp);
        command.env(UNDER_TEST, sandbox.bead());
        let proc = run(command, Duration::from_secs(180));
        assert_eq!(proc.returncode(), 0, "{}", proc.stderr);
        let summary = proc.stdout.lines().last().unwrap_or_default();
        let (script, bead) = (script.display(), sandbox.bead().display());
        eprintln!("{script} with {bead}: {summary}");
        let results = std::fs::read_to_string(tmp.join("results.json"));
        let results = parse_json(&results.expect("the helper's results.json"));
        let results = results.expect("results.json is JSON");
        let rows = results.as_array().expect("a list of trackers");
        assert!(!rows.is_empty(), "no tracker in results.json");
        let mut failures = Vec::new();
        for row in rows {
            let tracker = row.get("name").expect("every row names its tracker");
            if let Err(failed) = verdict(row) {
                let (tracker, row) = (shown(tracker), shown(row));
                failures.push(format!("tracker={tracker}: {failed}\n  {row}"));
            }
        }
        assert!(
            failures.is_empty(),
            "{} of {} trackers failed:\n{}",
            failures.len(),
            rows.len(),
            failures.join("\n")
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CheckResult {
    Failed,
    Passed,
}
