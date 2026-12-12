use crate::commands::fixtures::record_fields;

mod non_utf8_identity_and_text {
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt as _;

    use beadroll_test_support::{Machine, json, parse_json};

    type Variable<'a> = (&'a str, &'a [u8]);

    #[test]
    fn non_utf8_identity_and_text_are_validation_and_write_nothing() {
        let sandbox = crate::sandbox();
        let machine = Machine::new(&sandbox, "non-utf8-id").initialized("ex");
        let key = machine.create("x");
        machine.bead(["sync"]);
        let before = machine.export();
        let key = key.as_bytes();
        let cases: [(&[&[u8]], Option<Variable<'_>>); 6] = [
            (
                &[b"--actor", b"n\xff", b"comments", b"add", key, b"hi"],
                None,
            ),
            (&[b"claim", key], Some(("BEAD_THREAD", b"t\xff"))),
            (&[b"create", b"y"], Some(("BEAD_AGENT", b"a\xff"))),
            (&[b"create", b"y"], Some(("BEAD_ACTOR", b"a\xff"))),
            (
                &[b"comments", b"add", key, b"hi", b"--author", b"z\xff"],
                None,
            ),
            (
                &[b"update", key, b"--claim"],
                Some(("BEAD_THREAD", b"t\xff")),
            ),
        ];
        for (argv, extra) in cases {
            let mut args: Vec<&OsStr> = argv.iter().map(|arg| OsStr::from_bytes(arg)).collect();
            args.push(OsStr::new("--json"));
            let mut invocation = machine.cmd(args);
            if let Some((name, value)) = extra {
                invocation = invocation.env(name, OsString::from(OsStr::from_bytes(value)));
            }
            let run = invocation.run();
            let words: Vec<_> = argv.iter().map(|a| String::from_utf8_lossy(a)).collect();
            let label = match extra {
                Some((name, value)) => {
                    format!(
                        "{} with {name}={}",
                        words.join(" "),
                        String::from_utf8_lossy(value)
                    )
                }
                None => words.join(" "),
            };
            assert!(!run.crashed(), "{label}: {}", run.stderr);
            assert_eq!(run.returncode(), 1, "{label}: {}", run.stderr);
            let error = parse_json(&run.stderr).expect("a JSON error");
            let hint = beadroll_core::code::Code::Validation.spec().default_hint;
            assert_eq!(
                error["error"],
                json!({
                    "code": "VALIDATION",
                    "message": "text is not valid UTF-8",
                    "retryable": false,
                    "hint": hint
                }),
                "{label}"
            );
        }
        assert_eq!(machine.export(), before);
        let info = machine.bead(["info"]).expect("info");
        assert_eq!(info["pending_ownership"], json!([]));
    }
}

mod import_shape_errors {
    use beadroll_core::json::{Format, Object, write};
    use beadroll_test_support::{Json, Machine, code, json};

    fn comment(id: Json, text: Json) -> Json {
        json!({"id": id, "author": "a", "text": text, "created_at": null})
    }

    #[test]
    fn import_shape_errors_are_validation() {
        let sandbox = crate::sandbox();
        let machine = Machine::new(&sandbox, "import-shape").initialized("ex");
        let cases = [
            ("labels-str", json!({"labels": "a,b"})),
            ("labels-int", json!({"labels": [1]})),
            ("deps-dict", json!({"dependencies": {"depends_on_id": "x"}})),
            ("deps-str", json!({"dependencies": "x"})),
            (
                "c-id-float",
                json!({"comments": [(comment(Json::Float(1.5), json!("t")))]}),
            ),
            (
                "c-text-int",
                json!({"comments": [(comment(json!(1), json!(5)))]}),
            ),
        ];
        for (name, extra) in cases {
            let mut record = Object::new();
            record.insert("id".into(), Json::from(format!("ex-{name}")));
            record.insert("title".into(), Json::from(name));
            for part in [super::record_fields(), extra] {
                let Json::Object(members) = part else {
                    panic!("{part:?} is not an object")
                };
                record.extend(*members);
            }
            let source = sandbox.root().join(format!("{name}.jsonl"));
            let line = write(&Json::from(record), Format::ASCII).expect("a record");
            std::fs::write(&source, line + "\n").unwrap();
            let run = machine.run(["import", source.to_str().unwrap(), "--json"]);
            assert!(!run.crashed(), "{name}: {}", run.stderr);
            assert_ne!(run.returncode(), 0, "{name}: {}", run.stdout);
            assert_eq!(code(&run), "VALIDATION", "{name}: {}", run.stderr);
        }
        let info = machine.bead(["info"]).expect("info");
        assert_eq!(info["integrity"], json!([]));
        let listed = machine
            .bead(["list", "--all", "--limit", "0"])
            .expect("a list");
        assert_eq!(listed["total"].as_i64(), Some(0), "{listed:?}");
    }
}

mod foreign_folder_default_quote_path {
    use beadroll_test_support::Machine;

    use crate::fixtures::tree::{folder_names, plant_named_machine_folder};

    #[test]
    fn non_utf8_ref_folder_does_not_crash_sync_under_default_quotepath() {
        let sandbox = crate::sandbox();
        let machine = Machine::new(&sandbox, "quotepath").initialized("ex");
        machine.bead(["create", "x"]);
        machine.bead(["sync"]);
        let config = sandbox.root().join("gitconfig-empty");
        std::fs::write(&config, "").unwrap();
        let events = machine.store().join("events");
        let folders = folder_names(&events);
        assert!(!folders.is_empty());
        let blob = sandbox.origin_blob(b"");
        let folder = sandbox.origin_tree(&format!("100644 blob {blob}\t000001.jsonl\n"));
        for name in [b"caf\xe9".as_slice(), "line\u{2028}sep".as_bytes()] {
            plant_named_machine_folder(&sandbox, name, &folder);
            let run = machine
                .cmd(["sync", "--json"])
                .env("GIT_CONFIG_GLOBAL", &config)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .run();
            let shown = String::from_utf8_lossy(name);
            assert!(!run.crashed(), "{shown}: {}", run.stderr);
            assert_eq!(run.returncode(), 0, "{shown}: {}", run.stderr);
            assert_eq!(folder_names(&events), folders, "{shown}");
        }
    }
}

#[test]
fn identities_that_hold_nothing_or_print_another_label_are_refused() {
    use beadroll_test_support::{Machine, code};
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "a").initialized("ex");
    let refused: [(&str, Option<&str>, Option<&str>); 7] = [
        ("a:b", Some("c"), None),
        ("a@b", Some("c"), None),
        ("a", Some("b@c"), None),
        ("  ", Some("t"), None),
        ("a", Some("  "), None),
        ("a", Some("t"), Some("codex:t-b1@dc3faaf9")),
        ("a", Some("t"), Some("  ")),
    ];
    for (agent, thread, name) in refused {
        let mut cmd = machine.cmd(["ready", "--json"]).agent(agent);
        if let Some(thread) = thread {
            cmd = cmd.thread(thread);
        }
        if let Some(name) = name {
            cmd = cmd.env("BEAD_ACTOR", name);
        }
        let run = cmd.run();
        assert_eq!(
            code(&run),
            "VALIDATION",
            "{agent:?} {thread:?} {name:?}: {}",
            run.stderr
        );
    }
    let empty = machine
        .cmd(["--actor", "", "ready", "--json"])
        .env("BEAD_ACTOR", "bob")
        .run();
    assert_eq!(code(&empty), "VALIDATION", "{}", empty.stderr);
    let fine = machine
        .cmd(["ready", "--json"])
        .thread("b:c")
        .env("BEAD_ACTOR", "alice@example.com");
    let fine = fine.run();
    assert_eq!(fine.returncode(), 0, "{}", fine.stderr);
    let named = machine
        .cmd(["ready", "--json"])
        .agent("a:b")
        .env("BEAD_ACTOR", "alice")
        .run();
    assert_eq!(named.returncode(), 0, "{}", named.stderr);
    let help = machine.cmd(["help"]).agent("a:b").run();
    assert_eq!(
        help.returncode(),
        0,
        "help needs no identity: {}",
        help.stderr
    );
}
