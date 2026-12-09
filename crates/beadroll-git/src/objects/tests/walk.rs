use super::*;

fn make_blob(env: &Env, body: &[u8]) -> String {
    env.git(["hash-object", "-w", "--stdin"])
        .input(body.to_vec())
        .string()
        .unwrap()
}

fn make_tree(env: &Env, body: Vec<u8>) -> String {
    env.git(["hash-object", "-t", "tree", "--literally", "-w", "--stdin"])
        .input(body)
        .string()
        .unwrap()
}

fn commit_tree(env: &Env, tree: &str, message: &str) -> String {
    env.git(
        crate::testing::IDENTITY
            .into_iter()
            .chain(["commit-tree", tree, "-m", message]),
    )
    .string()
    .unwrap()
}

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
        entry("200000", "a", BLOB),
        entry("4000000000040000", "a", BLOB),
        entry("", "a", BLOB),
        entry("100644", "a", BLOB)[..20].to_vec(),
        [entry("100644", "a", BLOB), b"1".to_vec()].concat(),
        [entry("40000", "..", BLOB), b"1".to_vec()].concat(),
    ] {
        assert_eq!(
            parse_tree_entries(&malformed, 20),
            Err(WalkError::Malformed),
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
            Err(WalkError::UnsafeEntry),
            "{unsafe_entry:?}"
        );
    }
}

#[test]
fn trees_with_dot_parent_or_slash_entry_names_are_refused() {
    for format in ["sha1", "sha256"] {
        let (_dir, env) = crate::testing::bare(format);
        let blob = make_blob(&env, b"a\n");
        let sub = make_tree(&env, entry("100644", "000001.jsonl", &blob));
        let cases = [
            make_tree(
                &env,
                entry(
                    "40000",
                    "events",
                    &make_tree(&env, entry("100644", "", &blob)),
                ),
            ),
            make_tree(
                &env,
                entry(
                    "40000",
                    "events",
                    &make_tree(&env, entry("40000", ".", &sub)),
                ),
            ),
            make_tree(
                &env,
                entry(
                    "40000",
                    "events",
                    &make_tree(&env, entry("40000", "..", &sub)),
                ),
            ),
            make_tree(
                &env,
                entry(
                    "40000",
                    "events",
                    &make_tree(&env, entry("100644", "../000001.jsonl", &blob)),
                ),
            ),
            make_tree(&env, entry("100644", "events/0000ab01/000001.jsonl", &blob)),
        ];
        let mut objects = Objects::new(&env);
        for root in cases {
            let commit = commit_tree(&env, &root, "bad tree");
            assert_eq!(
                list_tree(&mut objects, &commit),
                Err(WalkError::UnsafeEntry)
            );
            assert_eq!(
                list_tree_with_subtrees(&mut objects, &commit).unwrap_err(),
                WalkError::UnsafeEntry
            );
            let root_obj = root_tree(&mut objects, &commit).unwrap();
            assert_eq!(
                walk_tree_with_subtrees(root_obj, |oid, max| objects.get_bounded(oid, max))
                    .unwrap_err(),
                WalkError::UnsafeEntry
            );
        }
    }
}

#[test]
fn deep_valid_trees_walk_iteratively_and_depth_limit_is_distinct_from_unsafe_entry() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, b"leaf\n");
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
    let listed = list_tree_with_subtrees(&mut objects, &commit).unwrap();
    assert_eq!(listed.files.len(), 1);
    assert_eq!(listed.files[0].mode, REGULAR_BLOB);
    assert_eq!(listed.files[0].oid, blob);
    assert!(listed.files[0].path.ends_with(b"/leaf.txt"));

    let root_obj = root_tree(&mut objects, &commit).unwrap();
    let depth_limit = |max_depth| TreeWalkLimits {
        max_depth,
        ..TreeWalkLimits::DEFAULT
    };
    assert_eq!(
        walk_tree_with_limits(root_obj.clone(), depth_limit(299), |oid, max| {
            objects.get_bounded(oid, max)
        })
        .unwrap_err(),
        WalkError::TooDeep
    );
    assert!(
        walk_tree_with_limits(root_obj, depth_limit(300), |oid, max| {
            objects.get_bounded(oid, max)
        })
        .is_ok()
    );
}

#[test]
fn shared_subtree_dag_is_bounded_by_entry_and_path_byte_limits() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, b"leaf\n");
    let mut tree = env
        .git(["mktree"])
        .input(format!("100644 blob {blob}\tleaf.txt\n"))
        .string()
        .unwrap();
    let mut small_root = String::new();
    for level in 0..22 {
        tree = env
            .git(["mktree"])
            .input(format!("040000 tree {tree}\ta\n040000 tree {tree}\tb\n"))
            .string()
            .unwrap();
        if level == 2 {
            small_root = tree.clone();
        }
    }
    let commit = env
        .git(
            crate::testing::IDENTITY
                .into_iter()
                .chain(["commit-tree", &tree, "-m", "dag"]),
        )
        .string()
        .unwrap();
    let mut objects = Objects::new(&env);
    assert_eq!(
        list_tree_with_subtrees(&mut objects, &commit).unwrap_err(),
        WalkError::TooLarge
    );
    let root_obj = root_tree(&mut objects, &commit).unwrap();
    assert_eq!(
        walk_tree_with_subtrees(root_obj, |oid, max| objects.get_bounded(oid, max)).unwrap_err(),
        WalkError::TooLarge
    );

    // Three binary levels over one leaf: 2 + 4 + 8 directories + 8 leaves = 22 entries.
    // Path lengths including trailing '/' on directories: 2*2 + 4*4 + 8*6 + 8*14 = 180 bytes.
    let small_obj = objects.get(&small_root).unwrap();
    let exact_entries = TreeWalkLimits {
        max_entries: 22,
        ..TreeWalkLimits::DEFAULT
    };
    let listed = walk_tree_with_limits(small_obj.clone(), exact_entries, |oid, max| {
        objects.get_bounded(oid, max)
    })
    .unwrap();
    assert_eq!(listed.files.len(), 8);
    assert_eq!(
        walk_tree_with_limits(
            small_obj.clone(),
            TreeWalkLimits {
                max_entries: 21,
                ..TreeWalkLimits::DEFAULT
            },
            |oid, max| objects.get_bounded(oid, max),
        )
        .unwrap_err(),
        WalkError::TooLarge
    );
    assert!(
        walk_tree_with_limits(
            small_obj.clone(),
            TreeWalkLimits {
                max_path_bytes: 180,
                ..TreeWalkLimits::DEFAULT
            },
            |oid, max| objects.get_bounded(oid, max),
        )
        .is_ok()
    );
    assert_eq!(
        walk_tree_with_limits(
            small_obj,
            TreeWalkLimits {
                max_path_bytes: 179,
                ..TreeWalkLimits::DEFAULT
            },
            |oid, max| objects.get_bounded(oid, max),
        )
        .unwrap_err(),
        WalkError::TooLarge
    );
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
    let first = make_tree(&env, entry("100644", "000001.jsonl", &make_blob(b"one\n")));
    let second = make_tree(&env, entry("100644", "000002.jsonl", &make_blob(b"two\n")));
    let events = make_tree(
        &env,
        [
            entry("40000", "0000aa01", &first),
            entry("40000", "0000aa01", &second),
        ]
        .concat(),
    );
    let root = make_tree(&env, entry("40000", "events", &events));
    let commit = commit_tree(&env, &root, "dup");
    let mut objects = Objects::new(&env);
    let kept = list_tree_with_subtrees(&mut objects, &commit).unwrap();
    assert!(kept.non_canonical);
    let root_obj = root_tree(&mut objects, &commit).unwrap();
    let walked =
        walk_tree_with_subtrees(root_obj, |oid, max| objects.get_bounded(oid, max)).unwrap();
    assert!(walked.non_canonical);
}

#[test]
fn unsorted_tree_entries_are_flagged_as_non_canonical_using_git_ordering() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, b"x\n");
    let sub = make_tree(&env, entry("100644", "leaf", &blob));
    // Valid Git order: blob "foo-bar" sorts before tree "foo" (treated as "foo/").
    let sorted = make_tree(
        &env,
        [
            entry("100644", "foo-bar", &blob),
            entry("40000", "foo", &sub),
        ]
        .concat(),
    );
    let commit = commit_tree(&env, &sorted, "sorted");
    let mut objects = Objects::new(&env);
    assert!(
        !list_tree_with_subtrees(&mut objects, &commit)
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
        let bad = make_tree(&env, raw);
        let commit = commit_tree(&env, &bad, label);
        assert!(
            list_tree_with_subtrees(&mut objects, &commit)
                .unwrap()
                .non_canonical,
            "{label} (kept)"
        );
        let root_obj = root_tree(&mut objects, &commit).unwrap();
        assert!(
            walk_tree_with_subtrees(root_obj, |oid, max| objects.get_bounded(oid, max))
                .unwrap()
                .non_canonical,
            "{label} (walked)"
        );
    }
}

#[test]
fn non_canonical_directory_mode_is_flagged_as_non_canonical() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, b"x\n");
    let leaf = make_tree(&env, entry("100644", "000001.jsonl", &blob));
    let zero_padded_leaf = make_tree(&env, entry("0100644", "000001.jsonl", &blob));
    let mut objects = Objects::new(&env);
    for (label, events) in [
        (
            "dir-mode-40755",
            make_tree(&env, entry("40755", "0000aa01", &leaf)),
        ),
        (
            "zero-padded-dir-040000",
            make_tree(&env, entry("040000", "0000aa01", &leaf)),
        ),
        (
            "zero-padded-file-0100644",
            make_tree(&env, entry("40000", "0000aa01", &zero_padded_leaf)),
        ),
    ] {
        let root = make_tree(&env, entry("40000", "events", &events));
        let commit = commit_tree(&env, &root, label);
        assert!(
            list_tree_with_subtrees(&mut objects, &commit)
                .unwrap()
                .non_canonical,
            "{label} (kept)"
        );
        let root_obj = root_tree(&mut objects, &commit).unwrap();
        assert!(
            walk_tree_with_subtrees(root_obj, |oid, max| objects.get_bounded(oid, max))
                .unwrap()
                .non_canonical,
            "{label} (walked)"
        );
    }
}

#[test]
fn wide_single_tree_is_bounded_and_wrong_type_subtree_is_not_mismatched() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, b"x\n");
    let mut wide_raw = Vec::new();
    let mut total_bytes = 0usize;
    for i in 0..64usize {
        let name = format!("f{i:04}.jsonl");
        total_bytes += name.len();
        wide_raw.extend_from_slice(&entry("100644", &name, &blob));
    }
    let wide = make_tree(&env, wide_raw);
    let mut objects = Objects::new(&env);
    let wide_obj = objects.get(&wide).unwrap();
    assert!(
        walk_tree_with_limits(
            wide_obj.clone(),
            TreeWalkLimits {
                max_entries: 64,
                max_path_bytes: total_bytes,
                ..TreeWalkLimits::DEFAULT
            },
            |oid, max| objects.get_bounded(oid, max),
        )
        .is_ok()
    );
    assert_eq!(
        walk_tree_with_limits(
            wide_obj.clone(),
            TreeWalkLimits {
                max_entries: 63,
                ..TreeWalkLimits::DEFAULT
            },
            |oid, max| objects.get_bounded(oid, max),
        )
        .unwrap_err(),
        WalkError::TooLarge
    );
    assert_eq!(
        walk_tree_with_limits(
            wide_obj,
            TreeWalkLimits {
                max_path_bytes: total_bytes - 1,
                ..TreeWalkLimits::DEFAULT
            },
            |oid, max| objects.get_bounded(oid, max),
        )
        .unwrap_err(),
        WalkError::TooLarge
    );

    let bad_dir = make_tree(&env, entry("40000", "0000aa01", &blob));
    let commit = commit_tree(&env, &bad_dir, "wrong-type");
    let expected = WalkError::NotTree {
        kind: "blob".to_owned(),
        oid: blob.clone(),
    };
    assert_eq!(
        list_tree_with_subtrees(&mut objects, &commit).unwrap_err(),
        expected
    );
    let blob_obj = objects.get(&blob).unwrap();
    assert_eq!(
        walk_tree_with_subtrees(blob_obj, |oid, max| objects.get_bounded(oid, max)).unwrap_err(),
        expected
    );
}

#[test]
fn nested_first_entry_directories_account_for_unvisited_siblings_in_budget() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, b"x\n");
    let mut subtree = make_tree(&env, entry("100644", "leaf.jsonl", &blob));
    for _ in 0..8 {
        let mut raw = entry("40000", "a", &subtree);
        for i in 0..20usize {
            raw.extend_from_slice(&entry("100644", &format!("b{i:02}.jsonl"), &blob));
        }
        subtree = make_tree(&env, raw);
    }
    let mut objects = Objects::new(&env);
    let root_obj = objects.get(&subtree).unwrap();
    let mut reads = 0usize;
    let err = walk_tree_with_limits(
        root_obj,
        TreeWalkLimits {
            max_entries: 45,
            ..TreeWalkLimits::DEFAULT
        },
        |oid, max| {
            reads += 1;
            objects.get_bounded(oid, max)
        },
    )
    .unwrap_err();
    assert_eq!(err, WalkError::TooLarge);
    assert!(
        reads <= 2,
        "budget must stop before descending across all 8 levels; read {reads} subtrees"
    );
}
