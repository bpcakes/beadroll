use super::*;

fn receipt(list: &[&str]) -> String {
    parsed(list).asked().unwrap()
}

#[test]
fn receipt_text_and_lists_replace_each_invalid_byte() {
    let raw = OsString::from_vec(vec![b'x', 0xe2, 0x82]);
    let Parsed::Command(ns, _) = parse(&["close".into(), raw.clone(), "-r".into(), raw]) else {
        panic!("close accepts an issue and a reason");
    };
    let signed = ns.asked().unwrap();
    assert!(signed.contains(r#""ids": ["x\ufffd\ufffd"]"#), "{signed}");
    assert!(signed.contains(r#""reason": "x\ufffd\ufffd""#), "{signed}");
}

#[test]
fn a_receipt_signs_every_destination_with_its_value_or_default() {
    assert_eq!(
        receipt(&["claim", "A", "B"]),
        "{\"command\": \"claim\", \"ids\": [\"A\", \"B\"], \"offline\": false, \"remote\": null}"
    );
    assert_eq!(
        receipt(&["close", "A", "-r", "done", "--force"]),
        "{\"command\": \"close\", \"force\": true, \"ids\": [\"A\"], \"offline\": false, \
         \"reason\": \"done\", \"recursive\": false, \"remote\": null}"
    );
}

#[test]
fn a_receipt_signs_an_argument_its_command_gained_later_only_when_given() {
    assert_eq!(
        receipt(&["claim", "--next"]),
        "{\"command\": \"claim\", \"ids\": null, \"next\": true, \"offline\": false, \
         \"remote\": null}"
    );
    assert_eq!(
        receipt(&["claim", "A", "--next", "--remote", "r"]),
        "{\"command\": \"claim\", \"ids\": [\"A\"], \"next\": true, \"offline\": false, \
         \"remote\": \"r\"}"
    );
}

#[test]
fn by_uid_receipts_sign_flag_and_normalize_uid_case() {
    let lower = "01a11621-e285-7398-ab1c-b9af4864eaa2";
    let upper = "01A11621-E285-7398-AB1C-B9AF4864EAA2";
    let parent_upper = "01B22732-F396-7409-BC2D-C0BF5975FBB3";
    let parent_lower = "01b22732-f396-7409-bc2d-c0bf5975fbb3";

    for (command, option) in [("duplicate", "--of"), ("supersede", "--with")] {
        let signed = receipt(&[command, "--by-uid", upper, option, parent_upper]);
        assert_eq!(
            signed,
            receipt(&[command, "--by-uid", lower, option, parent_lower])
        );
        assert_ne!(
            signed,
            receipt(&[command, "--by-uid", lower, option, lower])
        );
    }

    assert_eq!(
        receipt(&["claim", "--by-uid", upper]),
        receipt(&["claim", "--by-uid", lower])
    );
    assert_eq!(
        receipt(&["claim", "--by-uid", upper]),
        format!(
            "{{\"by_uid\": true, \"command\": \"claim\", \"ids\": [\"{lower}\"], \
             \"offline\": false, \"remote\": null}}"
        )
    );
    assert_ne!(
        receipt(&["claim", "--by-uid", lower]),
        receipt(&["claim", lower])
    );
    assert_eq!(
        receipt(&["claim", "--next"]),
        receipt(&["claim", "--next", "--by-uid"])
    );
    assert_ne!(
        receipt(&["claim", "--next", lower]),
        receipt(&["claim", "--next", "--by-uid", lower])
    );
    assert_eq!(
        receipt(&["claim", "--next", "--by-uid", upper]),
        receipt(&["claim", "--next", "--by-uid", lower])
    );
    assert_eq!(
        receipt(&[
            "update",
            "--by-uid",
            upper,
            "--parent",
            parent_upper,
            "--claim"
        ]),
        receipt(&[
            "update",
            "--by-uid",
            lower,
            "--parent",
            parent_lower,
            "--claim"
        ])
    );
}

#[test]
fn claim_next_filter_flags_are_signed_only_when_given() {
    let base = receipt(&["claim", "--next"]);
    assert_eq!(
        base,
        "{\"command\": \"claim\", \"ids\": null, \"next\": true, \"offline\": false, \
         \"remote\": null}"
    );
    let filtered = receipt(&[
        "claim",
        "--next",
        "-t",
        "bug",
        "--label-any",
        "waiting:*,ready",
        "--sort",
        "leverage",
        "--uncontested",
        "--include-excluded",
        "--context",
        "--fields",
        "id,title",
    ]);
    for part in [
        "\"type\": [\"bug\"]",
        "\"label_any\": [\"waiting:*,ready\"]",
        "\"sort\": \"leverage\"",
        "\"uncontested\": true",
        "\"include_excluded\": true",
    ] {
        assert!(filtered.contains(part), "missing {part} in {filtered}");
    }
    for omitted in ["\"context\"", "\"fields\""] {
        assert!(
            !filtered.contains(omitted),
            "output flag {omitted} must stay unsigned in {filtered}"
        );
    }
    let upper = "01B22732-F396-7409-BC2D-C0BF5975FBB3";
    let lower = "01b22732-f396-7409-bc2d-c0bf5975fbb3";
    let with_parent = receipt(&["claim", "--next", "--parent", upper, "--by-uid"]);
    assert!(with_parent.contains("\"by_uid\": true"), "{with_parent}");
    assert!(
        with_parent.contains(&format!("\"parent\": \"{lower}\"")),
        "{with_parent}"
    );
}
