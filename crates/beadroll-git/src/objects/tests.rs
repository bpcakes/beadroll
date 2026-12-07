use super::*;

fn raw(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
        .collect()
}

fn entry(mode: &str, name: &str, oid: &str) -> Vec<u8> {
    [mode.as_bytes(), b" ", name.as_bytes(), b"\0", &raw(oid)].concat()
}

const BLOB: &str = "ce013625030ba8dba906f756967f9e9ca394464a";

#[test]
fn tree_entries_are_read_as_git_reads_them() {
    let data = [
        entry("100644", "a.json", BLOB),
        entry("40000", "claims", BLOB),
    ]
    .concat();
    let entries = parse_tree_entries(&data, 20).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].mode, 0o100644);
    assert_eq!(entries[1].name, b"claims");
    assert_eq!(hex(entries[1].oid), BLOB);
    assert_eq!(parse_tree_entries(b"", 20), Ok(Vec::new()));
    for malformed in [
        entry(" 100644", "a", BLOB),
        entry("100648", "a", BLOB),
        entry("4000000000040000", "a", BLOB),
        entry("", "a", BLOB),
        entry("100644", "a", BLOB)[..20].to_vec(),
        [entry("100644", "a", BLOB), b"1".to_vec()].concat(),
        [entry("40000", "..", BLOB), b"1".to_vec()].concat(),
    ] {
        assert_eq!(
            parse_tree_entries(&malformed, 20),
            Err(TreeListError::NoAnswer),
            "{malformed:?}"
        );
    }
    for unsafe_entry in [
        entry("100644", "", BLOB),
        entry("40000", ".", BLOB),
        entry("40000", "..", BLOB),
        entry("100644", "a/b", BLOB),
        entry("100644", "/a", BLOB),
        entry("100644", "a/", BLOB),
        entry("100644", "../000001.jsonl", BLOB),
    ] {
        assert_eq!(
            parse_tree_entries(&unsafe_entry, 20),
            Err(TreeListError::UnsafeEntry),
            "{unsafe_entry:?}"
        );
    }
}

#[test]
fn a_commit_names_its_tree_as_git_reads_it() {
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let good = format!("tree {tree}\nparent {BLOB}\nauthor a <a> 1 +0000\n\nm\n");
    assert_eq!(commit_tree(good.as_bytes(), 40).as_deref(), Some(tree));
    let bare = format!("tree {tree}\nauthor a\n");
    assert_eq!(commit_tree(bare.as_bytes(), 40).as_deref(), Some(tree));
    for bad in [
        format!("tree {tree}\n"),
        format!("tree {}\nauthor a\n", tree.to_uppercase()),
        format!("tree {tree} \nauthor a\n"),
        format!("parent {BLOB}\ntree {tree}\n"),
        format!("tree {tree}\nparent {BLOB}\n"),
        format!("tree {tree}\nparent {BLOB}x\nauthor a\n"),
        format!("tree {tree}\nparent {tree}\nauthor a\n"),
    ] {
        assert_eq!(commit_tree(bad.as_bytes(), 40), None, "{bad:?}");
    }
}

fn ls_tree(env: &Env, commit: &str) -> Vec<(Vec<u8>, String)> {
    let listing = env.git(["ls-tree", "-r", "-z", commit]).check().unwrap();
    let rows = listing
        .stdout
        .split(|b| *b == 0)
        .filter(|row| !row.is_empty());
    rows.map(|row| {
        let tab = row.iter().position(|b| *b == b'\t').unwrap();
        let meta = String::from_utf8(row[..tab].to_vec()).unwrap();
        let sha = meta.split_whitespace().nth(2).unwrap().to_owned();
        (row[tab + 1..].to_vec(), sha)
    })
    .collect()
}

fn journal_commit(env: &Env) -> String {
    let blob = |data: &str| {
        let hashed = env.git(["hash-object", "-w", "--stdin"]).input(data);
        hashed.string().unwrap()
    };
    let mktree = |entries: String| env.git(["mktree"]).input(entries).string().unwrap();
    let (a, b) = (blob("a\n"), blob("b\n"));
    let missing = "1".repeat(a.len());
    let claims = mktree(format!("100644 blob {a}\t0190-ab.json\n"));
    let replica = mktree(format!(
        "100644 blob {a}\t000001.jsonl\n100755 blob {b}\trun\n120000 blob {b}\tlink\n\
         040000 tree {claims}\tclaims\n160000 commit {missing}\tmodule\n"
    ));
    let events = mktree(format!(
        "040000 tree {replica}\tm1\n040000 tree {replica}\tm\u{e9}2\n"
    ));
    let top = mktree(format!(
        "040000 tree {events}\tevents\n100644 blob {a}\tmanifest.json\n"
    ));
    let identity = crate::testing::IDENTITY;
    let args = identity.into_iter().chain(["commit-tree", &top, "-m", "m"]);
    env.git(args).string().unwrap()
}

#[test]
fn listings_trees_and_names_are_the_ones_git_gives() {
    for format in ["sha1", "sha256"] {
        let (_dir, env) = crate::testing::bare(format);
        let commit = journal_commit(&env);
        let mut objects = Objects::new(&env);
        let tip = objects.get(&commit).unwrap();
        assert_eq!(
            list_tree(&mut objects, &tip).unwrap(),
            ls_tree(&env, &commit)
        );
        let listed = list_tree_with_subtrees(&mut objects, &tip).unwrap();
        assert!(listed.files.iter().any(|entry| {
            entry.path == b"events/m1/000001.jsonl" && entry.mode == REGULAR_BLOB
        }));
        assert!(
            listed
                .files
                .iter()
                .any(|entry| { entry.path == b"events/m1/run" && entry.mode == 0o100755 })
        );
        assert!(
            listed
                .files
                .iter()
                .any(|entry| { entry.path == b"events/m1/link" && entry.mode == 0o120000 })
        );
        assert!(
            listed
                .files
                .iter()
                .any(|entry| { entry.path == b"events/m1/module" && entry.mode == 0o160000 })
        );
        for (path, oid) in listed.subtrees {
            let path = String::from_utf8(path).unwrap();
            assert_eq!(
                env.git(["rev-parse", &format!("{commit}:{path}")])
                    .string()
                    .unwrap(),
                oid
            );
        }
        let tree = env.git(["rev-parse", &format!("{commit}^{{tree}}")]);
        assert_eq!(
            root_tree(&mut objects, &tip).unwrap().oid,
            tree.string().unwrap()
        );
        env.git(["update-ref", "refs/beads/x", &commit])
            .check()
            .unwrap();
        assert_eq!(objects.name("refs/beads/x"), Ok(commit.clone()));
        let manifest = objects.get(&format!("{commit}:manifest.json")).unwrap();
        assert_eq!(
            (manifest.kind.as_str(), &manifest.data[..]),
            ("blob", &b"a\n"[..])
        );
        assert_eq!(objects.get(&"2".repeat(commit.len())), Err(NoAnswer));
        assert_eq!(objects.name("refs/beads/none"), Err(NoAnswer));
        assert_eq!(objects.get(&commit).unwrap().oid, commit);
    }
}

#[test]
fn an_object_that_is_not_what_its_name_says_is_left_to_git() {
    let (dir, env) = crate::testing::bare("sha1");
    let commit = journal_commit(&env);
    let identity = crate::testing::IDENTITY;
    let other = env
        .git(
            identity
                .into_iter()
                .chain(["commit-tree", &format!("{commit}^{{tree}}"), "-m", "x"]),
        )
        .string()
        .unwrap();
    let loose = |name: &str| {
        dir.path()
            .join("r.git/objects")
            .join(&name[..2])
            .join(&name[2..])
    };
    std::fs::remove_file(loose(&commit)).unwrap();
    std::fs::copy(loose(&other), loose(&commit)).unwrap();
    let mut objects = Objects::new(&env);
    let tip = objects.get(&commit).unwrap();
    assert_eq!(list_tree(&mut objects, &tip), Err(TreeListError::NoAnswer));
    assert_eq!(root_tree(&mut objects, &tip), Err(NoAnswer));
    assert!(
        !env.git(["ls-tree", "-r", "-z", &commit])
            .run()
            .unwrap()
            .success()
    );
    let peeled = env.git(["rev-parse", &format!("{commit}^{{tree}}")]);
    assert!(!peeled.run().unwrap().success());
}

#[test]
fn a_subtree_with_another_trees_content_is_never_listed() {
    for format in ["sha1", "sha256"] {
        for path in ["events", "events/m1", "events/m1/claims"] {
            for empty in [true, false] {
                let (dir, env) = crate::testing::bare(format);
                let commit = journal_commit(&env);
                let before = ls_tree(&env, &commit);
                let tree = env
                    .git(["rev-parse", &format!("{commit}:{path}")])
                    .string()
                    .unwrap();
                let blob = env
                    .git(["rev-parse", &format!("{commit}:manifest.json")])
                    .string()
                    .unwrap();
                let entries = if empty {
                    String::new()
                } else {
                    format!("100644 blob {blob}\tother\n")
                };
                let other = env.git(["mktree"]).input(entries).string().unwrap();
                let loose = |name: &str| {
                    dir.path()
                        .join("r.git/objects")
                        .join(&name[..2])
                        .join(&name[2..])
                };
                std::fs::remove_file(loose(&tree)).unwrap();
                std::fs::copy(loose(&other), loose(&tree)).unwrap();
                assert_ne!(ls_tree(&env, &commit), before);
                let mut objects = Objects::new(&env);
                assert!(!objects.get(&tree).unwrap().matches_name());
                let tip = objects.get(&commit).unwrap();
                assert!(tip.matches_name());
                assert_eq!(list_tree(&mut objects, &tip), Err(TreeListError::NoAnswer));
            }
        }
    }
}

#[test]
fn batch_answers_are_objects_or_missing_in_order() {
    let blob = "a".repeat(40);
    let tree = "b".repeat(64);
    let out = format!("{blob} blob 3\nabc\nHEAD:x missing\n{tree} tree 0\n\n");
    let answers = batch_answers(out.as_bytes(), 3);
    let object = |oid: &str, kind: &str, data: &[u8]| Object {
        oid: oid.to_owned(),
        kind: kind.to_owned(),
        data: data.to_vec(),
    };
    assert_eq!(
        answers,
        [
            Some(object(&blob, "blob", b"abc")),
            None,
            Some(object(&tree, "tree", b""))
        ]
    );
}

#[test]
fn an_unreadable_batch_answer_ends_the_reading() {
    let blob = "c".repeat(40);
    for out in [
        format!("{blob} blob 9\nabc\n{blob} blob 1\nx\n"),
        format!("{blob}  blob 3\nabc\n{blob} blob 1\nx\n"),
        format!("{blob} widget 3\nabc\n{blob} blob 1\nx\n"),
        format!("{blob} blob 3\nabcd{blob} blob 1\nx\n"),
    ] {
        assert_eq!(batch_answers(out.as_bytes(), 2), [None, None], "{out:?}");
    }
    assert_eq!(batch_answers(b"", 2), [None, None]);
}

#[test]
fn trees_with_dot_parent_or_slash_entry_names_are_refused() {
    for format in ["sha1", "sha256"] {
        let (_dir, env) = crate::testing::bare(format);
        let blob = env
            .git(["hash-object", "-w", "--stdin"])
            .input(b"a\n".to_vec())
            .string()
            .unwrap();
        let make_tree = |body: Vec<u8>| {
            env.git(["hash-object", "-t", "tree", "--literally", "-w", "--stdin"])
                .input(body)
                .string()
                .unwrap()
        };
        let sub = make_tree(entry("100644", "000001.jsonl", &blob));
        let cases = [
            make_tree(entry(
                "40000",
                "events",
                &make_tree(entry("100644", "", &blob)),
            )),
            make_tree(entry(
                "40000",
                "events",
                &make_tree(entry("40000", ".", &sub)),
            )),
            make_tree(entry(
                "40000",
                "events",
                &make_tree(entry("40000", "..", &sub)),
            )),
            make_tree(entry(
                "40000",
                "events",
                &make_tree(entry("100644", "../000001.jsonl", &blob)),
            )),
            make_tree(entry("100644", "events/0000ab01/000001.jsonl", &blob)),
        ];
        let mut objects = Objects::new(&env);
        for root in cases {
            let args = crate::testing::IDENTITY.into_iter().chain([
                "commit-tree",
                &root,
                "-m",
                "bad tree",
            ]);
            let commit = env.git(args).string().unwrap();
            let tip = objects.get(&commit).unwrap();
            assert_eq!(
                list_tree(&mut objects, &tip),
                Err(TreeListError::UnsafeEntry)
            );
            assert_eq!(
                list_tree_with_subtrees(&mut objects, &tip).unwrap_err(),
                TreeListError::UnsafeEntry
            );
            let root_obj = root_tree(&mut objects, &tip).unwrap();
            assert_eq!(
                walk_tree_with_subtrees(&root_obj, |oid| objects.get(oid)).unwrap_err(),
                WalkError::UnsafeEntry
            );
        }
    }
}

#[test]
fn deep_valid_trees_walk_iteratively_and_depth_limit_is_distinct_from_unsafe_entry() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = env
        .git(["hash-object", "-w", "--stdin"])
        .input(b"leaf\n".to_vec())
        .string()
        .unwrap();
    let mut tree = env
        .git(["mktree"])
        .input(format!("100644 blob {blob}\tleaf.txt\n"))
        .string()
        .unwrap();
    for _ in 0..300 {
        tree = env
            .git(["mktree"])
            .input(format!("040000 tree {tree}\td\n"))
            .string()
            .unwrap();
    }
    let args = crate::testing::IDENTITY
        .into_iter()
        .chain(["commit-tree", &tree, "-m", "deep"]);
    let commit = env.git(args).string().unwrap();
    let mut objects = Objects::new(&env);
    let tip = objects.get(&commit).unwrap();
    let listed = list_tree_with_subtrees(&mut objects, &tip).unwrap();
    assert_eq!(listed.files.len(), 1);
    assert_eq!(listed.files[0].mode, REGULAR_BLOB);
    assert_eq!(listed.files[0].oid, blob);
    assert!(listed.files[0].path.ends_with(b"/leaf.txt"));

    let root_obj = root_tree(&mut objects, &tip).unwrap();
    assert_eq!(
        walk_tree_with_limit(&root_obj, 299, |oid| objects.get(oid)).unwrap_err(),
        WalkError::TooDeep
    );
    assert!(walk_tree_with_limit(&root_obj, 300, |oid| objects.get(oid)).is_ok());
}

#[test]
fn duplicate_directory_entries_are_flagged_by_tree_listing() {
    let (_dir, env) = crate::testing::bare("sha1");
    let make_blob = |data: &[u8]| {
        env.git(["hash-object", "-w", "--stdin"])
            .input(data.to_vec())
            .string()
            .unwrap()
    };
    let make_tree = |body: Vec<u8>| {
        env.git(["hash-object", "-t", "tree", "--literally", "-w", "--stdin"])
            .input(body)
            .string()
            .unwrap()
    };
    let first = make_tree(entry("100644", "000001.jsonl", &make_blob(b"one\n")));
    let second = make_tree(entry("100644", "000002.jsonl", &make_blob(b"two\n")));
    let events = make_tree(
        [
            entry("40000", "0000aa01", &first),
            entry("40000", "0000aa01", &second),
        ]
        .concat(),
    );
    let root = make_tree(entry("40000", "events", &events));
    let commit = env
        .git(
            crate::testing::IDENTITY
                .into_iter()
                .chain(["commit-tree", &root, "-m", "dup"]),
        )
        .string()
        .unwrap();
    let mut objects = Objects::new(&env);
    let tip = objects.get(&commit).unwrap();
    let kept = list_tree_with_subtrees(&mut objects, &tip).unwrap();
    assert!(kept.non_canonical);
    let root_obj = root_tree(&mut objects, &tip).unwrap();
    let walked = walk_tree_with_subtrees(&root_obj, |oid| objects.get(oid)).unwrap();
    assert!(walked.non_canonical);
}

#[test]
fn unsorted_tree_entries_are_flagged_as_non_canonical_using_git_ordering() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = env
        .git(["hash-object", "-w", "--stdin"])
        .input(b"x\n".to_vec())
        .string()
        .unwrap();
    let make_tree = |body: Vec<u8>| {
        env.git(["hash-object", "-t", "tree", "--literally", "-w", "--stdin"])
            .input(body)
            .string()
            .unwrap()
    };
    let sub = make_tree(entry("100644", "leaf", &blob));
    // Valid Git order: blob "foo-bar" sorts before tree "foo" (treated as "foo/").
    let sorted = make_tree(
        [
            entry("100644", "foo-bar", &blob),
            entry("40000", "foo", &sub),
        ]
        .concat(),
    );
    let commit = env
        .git(
            crate::testing::IDENTITY
                .into_iter()
                .chain(["commit-tree", &sorted, "-m", "sorted"]),
        )
        .string()
        .unwrap();
    let mut objects = Objects::new(&env);
    let tip = objects.get(&commit).unwrap();
    assert!(
        !list_tree_with_subtrees(&mut objects, &tip)
            .unwrap()
            .non_canonical
    );

    for (label, raw) in [
        (
            "reversed-blobs",
            [
                entry("100644", "000002.jsonl", &blob),
                entry("100644", "000001.jsonl", &blob),
            ]
            .concat(),
        ),
        (
            "tree-before-hyphen-blob",
            [
                entry("40000", "foo", &sub),
                entry("100644", "foo-bar", &blob),
            ]
            .concat(),
        ),
    ] {
        let bad = make_tree(raw);
        let commit = env
            .git(
                crate::testing::IDENTITY
                    .into_iter()
                    .chain(["commit-tree", &bad, "-m", label]),
            )
            .string()
            .unwrap();
        let tip = objects.get(&commit).unwrap();
        assert!(
            list_tree_with_subtrees(&mut objects, &tip)
                .unwrap()
                .non_canonical,
            "{label} (kept)"
        );
        let root_obj = root_tree(&mut objects, &tip).unwrap();
        assert!(
            walk_tree_with_subtrees(&root_obj, |oid| objects.get(oid))
                .unwrap()
                .non_canonical,
            "{label} (walked)"
        );
    }
}

#[test]
fn non_canonical_directory_mode_is_flagged_as_non_canonical() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = env
        .git(["hash-object", "-w", "--stdin"])
        .input(b"x\n".to_vec())
        .string()
        .unwrap();
    let make_tree = |body: Vec<u8>| {
        env.git(["hash-object", "-t", "tree", "--literally", "-w", "--stdin"])
            .input(body)
            .string()
            .unwrap()
    };
    let leaf = make_tree(entry("100644", "000001.jsonl", &blob));
    let zero_padded_leaf = make_tree(entry("0100644", "000001.jsonl", &blob));
    let mut objects = Objects::new(&env);
    for (label, events) in [
        (
            "dir-mode-40755",
            make_tree(entry("40755", "0000aa01", &leaf)),
        ),
        (
            "zero-padded-dir-040000",
            make_tree(entry("040000", "0000aa01", &leaf)),
        ),
        (
            "zero-padded-file-0100644",
            make_tree(entry("40000", "0000aa01", &zero_padded_leaf)),
        ),
    ] {
        let root = make_tree(entry("40000", "events", &events));
        let commit = env
            .git(
                crate::testing::IDENTITY
                    .into_iter()
                    .chain(["commit-tree", &root, "-m", label]),
            )
            .string()
            .unwrap();
        let tip = objects.get(&commit).unwrap();
        assert!(
            list_tree_with_subtrees(&mut objects, &tip)
                .unwrap()
                .non_canonical,
            "{label} (kept)"
        );
        let root_obj = root_tree(&mut objects, &tip).unwrap();
        assert!(
            walk_tree_with_subtrees(&root_obj, |oid| objects.get(oid))
                .unwrap()
                .non_canonical,
            "{label} (walked)"
        );
    }
}
