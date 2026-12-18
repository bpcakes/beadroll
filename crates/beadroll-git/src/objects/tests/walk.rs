use super::*;

fn make_tree(env: &Env, body: Vec<u8>) -> String {
    env.git(["hash-object", "-t", "tree", "--literally", "-w", "--stdin"])
        .input(body)
        .string()
        .unwrap()
}

fn leaf_tree(env: &Env) -> (String, String) {
    let blob = make_blob(env, "leaf\n");
    let tree = mktree(env, format!("100644 blob {blob}\tleaf.txt\n"));
    (blob, tree)
}

#[test]
fn tree_entries_are_read_as_git_reads_them() {
    let data = [
        entry("100644", "a.json", BLOB),
        entry("40000", "claims", BLOB),
    ]
    .concat();
    let entries = parse_tree_entries(&data, ObjectFormat::Sha1).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].mode, 0o100644);
    assert_eq!(entries[1].name, b"claims");
    assert_eq!(hex(entries[1].oid), BLOB);
    assert_eq!(parse_tree_entries(b"", ObjectFormat::Sha1), Ok(Vec::new()));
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
            parse_tree_entries(&malformed, ObjectFormat::Sha1),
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
            parse_tree_entries(&unsafe_entry, ObjectFormat::Sha1),
            Err(WalkError::UnsafeEntry),
            "{unsafe_entry:?}"
        );
    }
}

#[test]
fn trees_with_dot_parent_or_slash_entry_names_are_refused() {
    for format in ["sha1", "sha256"] {
        let (_dir, env) = crate::testing::bare(format);
        let blob = make_blob(&env, "a\n");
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
            let commit = write_commit(&env, &root, "bad tree");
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
    let (blob, mut tree) = leaf_tree(&env);
    for _ in 0..300 {
        tree = mktree(&env, format!("040000 tree {tree}\td\n"));
    }
    let commit = write_commit(&env, &tree, "deep");
    let mut objects = Objects::new(&env);
    let listed = list_tree_with_subtrees(&mut objects, &commit).unwrap();
    assert_eq!(listed.files.len(), 1);
    assert_eq!(listed.files[0].mode, REGULAR_BLOB);
    assert_eq!(listed.files[0].oid.as_str(), blob);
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
    let (_, mut tree) = leaf_tree(&env);
    let mut small_root = String::new();
    for level in 0..22 {
        tree = mktree(
            &env,
            format!("040000 tree {tree}\ta\n040000 tree {tree}\tb\n"),
        );
        if level == 2 {
            small_root = tree.clone();
        }
    }
    let commit = write_commit(&env, &tree, "dag");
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

fn assert_non_canonical(objects: &mut Objects, commit: &Oid, label: &str) {
    assert!(
        list_tree_with_subtrees(objects, commit)
            .unwrap()
            .non_canonical,
        "{label} (kept)"
    );
    let root_obj = root_tree(objects, commit).unwrap();
    assert!(
        walk_tree_with_subtrees(root_obj, |oid, max| objects.get_bounded(oid, max))
            .unwrap()
            .non_canonical,
        "{label} (walked)"
    );
}

#[test]
fn duplicate_directory_entries_are_flagged_by_tree_listing() {
    let (_dir, env) = crate::testing::bare("sha1");
    let first = make_tree(
        &env,
        entry("100644", "000001.jsonl", &make_blob(&env, "one\n")),
    );
    let second = make_tree(
        &env,
        entry("100644", "000002.jsonl", &make_blob(&env, "two\n")),
    );
    let events = make_tree(
        &env,
        [
            entry("40000", "0000aa01", &first),
            entry("40000", "0000aa01", &second),
        ]
        .concat(),
    );
    let root = make_tree(&env, entry("40000", "events", &events));
    let commit = write_commit(&env, &root, "dup");
    let mut objects = Objects::new(&env);
    assert_non_canonical(&mut objects, &commit, "dup");
}

#[test]
fn unsorted_tree_entries_are_flagged_as_non_canonical_using_git_ordering() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, "x\n");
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
    let commit = write_commit(&env, &sorted, "sorted");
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
        let commit = write_commit(&env, &bad, label);
        assert_non_canonical(&mut objects, &commit, label);
    }
}

#[test]
fn non_canonical_directory_mode_is_flagged_as_non_canonical() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, "x\n");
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
        let commit = write_commit(&env, &root, label);
        assert_non_canonical(&mut objects, &commit, label);
    }
}

#[test]
fn wide_single_tree_is_bounded_and_wrong_type_subtree_is_not_mismatched() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, "x\n");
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
    let commit = write_commit(&env, &bad_dir, "wrong-type");
    let expected = WalkError::NotTree {
        kind: ObjectKind::Blob,
        oid: oid(&blob),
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
    let blob = make_blob(&env, "x\n");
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

#[test]
fn root_entries_record_exact_walked_counts_for_leaves_empty_and_shared_subtrees() {
    let (_dir, env) = crate::testing::bare("sha1");
    let blob = make_blob(&env, "v\n");
    let empty = mktree(&env, String::new());
    let shared = mktree(&env, format!("100644 blob {blob}\tx\n"));
    let extra = mktree(
        &env,
        format!("040000 tree {shared}\td1\n040000 tree {shared}\td2\n"),
    );
    let root = mktree(
        &env,
        format!(
            "040000 tree {empty}\tevents\n\
             040000 tree {extra}\textra\n\
             100644 blob {blob}\tmanifest.json\n"
        ),
    );
    let commit = write_commit(&env, &root, "root entries");
    let mut objects = Objects::new(&env);
    let listed = list_tree_with_subtrees(&mut objects, &commit).unwrap();
    assert_eq!(listed.root_entries.len(), 3);
    assert_eq!(listed.root_entries[0].name, b"events");
    assert_eq!(listed.root_entries[0].walked_entries, 1);
    assert_eq!(listed.root_entries[0].walked_path_bytes, "events/".len());
    assert_eq!(listed.root_entries[0].walked_raw_bytes, 0);
    // extra/ (6) + extra/d1/ (9) + extra/d1/x (10) + extra/d2/ (9) + extra/d2/x (10) = 44 bytes, 5 entries.
    // Raw bytes: extra tree has 2 dir entries ("40000 d1\0" + 20 = 29 each => 58), shared tree
    // has 1 blob entry ("100644 x\0" + 20 = 29) charged once despite being referenced twice => 87.
    assert_eq!(listed.root_entries[1].name, b"extra");
    assert_eq!(listed.root_entries[1].walked_entries, 5);
    assert_eq!(listed.root_entries[1].walked_path_bytes, 44);
    assert_eq!(listed.root_entries[1].walked_raw_bytes, 87);
    assert_eq!(listed.root_entries[2].name, b"manifest.json");
    assert_eq!(listed.root_entries[2].walked_entries, 1);
    assert_eq!(
        listed.root_entries[2].walked_path_bytes,
        "manifest.json".len()
    );
    assert_eq!(listed.root_entries[2].walked_raw_bytes, 0);

    // Cross-root sharing: when `events` and `extra` both point to `shared`, `extra` must still
    // charge `shared`'s raw bytes (29) so replacing `events` never under-counts `extra`.
    let cross_root = mktree(
        &env,
        format!(
            "040000 tree {shared}\tevents\n\
             040000 tree {extra}\textra\n\
             100644 blob {blob}\tmanifest.json\n"
        ),
    );
    let cross_commit = write_commit(&env, &cross_root, "cross-root shared");
    let cross_listed = list_tree_with_subtrees(&mut objects, &cross_commit).unwrap();
    assert_eq!(cross_listed.root_entries[0].walked_raw_bytes, 29);
    assert_eq!(cross_listed.root_entries[1].walked_raw_bytes, 87);
    for (mode, expected) in [
        (0o040000, Some(("040000", ObjectKind::Tree))),
        (0o100644, Some(("100644", ObjectKind::Blob))),
        (0o120000, Some(("120000", ObjectKind::Blob))),
        (0o160000, Some(("160000", ObjectKind::Commit))),
        (0o100664, None),
    ] {
        assert_eq!(tree_mode_to_mktree(mode), expected);
    }
}
