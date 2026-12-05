use beadroll_test_support::Machine;

#[test]
fn arabic_letter_mark_is_escaped_like_the_other_bidi_controls() {
    let sandbox = crate::sandbox();
    let machine = Machine::new(&sandbox, "bidi");
    machine.bead(["init", "--prefix", "ex"]);
    let (alm, rlm) = ("\u{061c}", "\u{200f}");
    let created = machine.run([
        "create",
        &format!("alm{alm}mark rlm{rlm}mark"),
        "-d",
        &format!("desc{alm}d"),
    ]);
    assert_eq!(created.returncode(), 0, "{}", created.stderr);
    let words: Vec<&str> = created.stdout.split_whitespace().collect();
    let key = words.get(2).expect("a third word").trim_end_matches(':');
    let outputs = [
        ("create", created.stdout.clone()),
        ("list", machine.run(["list"]).stdout),
        ("show", machine.run(["show", key]).stdout),
        (
            "error",
            machine.run(["show", &format!("ex-{alm}zz")]).stderr,
        ),
    ];
    for (name, output) in &outputs {
        assert!(!output.trim().is_empty(), "{name} printed nothing");
        assert!(!output.contains(rlm), "{name}: {output:?}");
        assert!(
            !output.contains(alm),
            "{name} printed U+061C raw instead of as \\u061c: {output:?}"
        );
        assert!(output.contains("\\u061c"), "{name}: {output:?}");
    }
}
