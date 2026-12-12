mod session;
mod walk;

use super::*;
use crate::Env;

fn oid(name: &str) -> Oid {
    Oid::parse(name).unwrap()
}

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
fn a_commit_names_its_tree_as_git_reads_it() {
    let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let good = format!("tree {tree}\nparent {BLOB}\nauthor a <a> 1 +0000\n\nm\n");
    assert_eq!(
        commit_tree(good.as_bytes(), ObjectFormat::Sha1)
            .as_ref()
            .map(Oid::as_str),
        Some(tree)
    );
    assert!(commit_tree(good.as_bytes(), ObjectFormat::Sha256).is_none());
    let bare = format!("tree {tree}\nauthor a\n");
    assert_eq!(
        commit_tree(bare.as_bytes(), ObjectFormat::Sha1)
            .as_ref()
            .map(Oid::as_str),
        Some(tree)
    );
    for bad in [
        format!("tree {tree}\n"),
        format!("tree {}\nauthor a\n", tree.to_uppercase()),
        format!("tree {tree} \nauthor a\n"),
        format!("parent {BLOB}\ntree {tree}\n"),
        format!("tree {tree}\nparent {BLOB}\n"),
        format!("tree {tree}\nparent {BLOB}x\nauthor a\n"),
        format!("tree {tree}\nparent {tree}\nauthor a\n"),
    ] {
        assert_eq!(
            commit_tree(bad.as_bytes(), ObjectFormat::Sha1),
            None,
            "{bad:?}"
        );
    }
}

fn ls_tree(env: &Env, commit: &Oid) -> Vec<(Vec<u8>, Oid)> {
    let listing = env
        .git(["ls-tree", "-r", "-z", commit.as_str()])
        .check()
        .unwrap();
    let rows = listing
        .stdout
        .split(|b| *b == 0)
        .filter(|row| !row.is_empty());
    rows.map(|row| {
        let tab = row.iter().position(|b| *b == b'\t').unwrap();
        let meta = String::from_utf8(row[..tab].to_vec()).unwrap();
        let sha = oid(meta.split_whitespace().nth(2).unwrap());
        (row[tab + 1..].to_vec(), sha)
    })
    .collect()
}

fn journal_commit(env: &Env) -> Oid {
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
    oid(&env.git(args).string().unwrap())
}

#[test]
fn listings_trees_and_names_are_the_ones_git_gives() {
    for format in ["sha1", "sha256"] {
        let (_dir, env) = crate::testing::bare(format);
        let commit = journal_commit(&env);
        let mut objects = Objects::new(&env);
        assert_eq!(
            list_tree(&mut objects, &commit).unwrap(),
            ls_tree(&env, &commit)
        );
        let listed = list_tree_with_subtrees(&mut objects, &commit).unwrap();
        assert!(listed.files.iter().any(|entry| {
            entry.path == b"events/m1/000001.jsonl"
                && entry.is_regular_blob()
                && entry.is_file()
                && entry.is_blob()
        }));
        assert!(listed.files.iter().any(|entry| {
            entry.path == b"events/m1/run"
                && entry.mode == 0o100755
                && !entry.is_regular_blob()
                && entry.is_file()
                && entry.is_blob()
        }));
        assert!(listed.files.iter().any(|entry| {
            entry.path == b"events/m1/link"
                && entry.mode == 0o120000
                && !entry.is_file()
                && entry.is_blob()
        }));
        assert!(listed.files.iter().any(|entry| {
            entry.path == b"events/m1/module"
                && entry.mode == 0o160000
                && !entry.is_file()
                && !entry.is_blob()
        }));
        for (path, oid) in listed.subtrees {
            let path = String::from_utf8(path).unwrap();
            assert_eq!(
                env.git(["rev-parse", &format!("{commit}:{path}")])
                    .string()
                    .unwrap(),
                oid.as_str()
            );
        }
        let tree = env.git(["rev-parse", &format!("{commit}^{{tree}}")]);
        let tree_oid = tree.string().unwrap();
        assert_eq!(
            root_tree(&mut objects, &commit).unwrap().oid,
            oid(&tree_oid)
        );

        let tag_body =
            format!("object {commit}\ntype commit\ntag snap\ntagger a <a> 1 +0000\n\nsnapshot\n");
        let tag = env.git(["mktag"]).input(tag_body).string().unwrap();
        assert_eq!(
            root_tree(&mut objects, &oid(&tag)).unwrap().oid,
            oid(&tree_oid)
        );
        assert_eq!(
            list_tree(&mut objects, &oid(&tag)).unwrap(),
            ls_tree(&env, &commit)
        );
        assert_eq!(
            root_tree(&mut objects, &oid(&tree_oid)),
            Err(WalkError::NotCommit {
                kind: ObjectKind::Tree,
            })
        );

        env.git(["update-ref", "refs/beads/x", commit.as_str()])
            .check()
            .unwrap();
        assert_eq!(objects.name("refs/beads/x"), Ok(commit.clone()));
        let manifest = objects.get(&format!("{commit}:manifest.json")).unwrap();
        assert_eq!(
            (manifest.kind.as_str(), &manifest.data[..]),
            ("blob", &b"a\n"[..])
        );
        assert_eq!(
            objects.get(&"2".repeat(commit.format().hex_len())),
            Err(ReadError::Missing)
        );
        assert_eq!(objects.name("refs/beads/none"), Err(ReadError::Missing));
        assert_eq!(objects.get(commit.as_str()).unwrap().oid, commit);
    }
}

#[test]
fn an_object_that_is_not_what_its_name_says_is_reported_as_mismatched() {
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
    std::fs::remove_file(loose(commit.as_str())).unwrap();
    std::fs::copy(loose(&other), loose(commit.as_str())).unwrap();
    let mut objects = Objects::new(&env);
    let expected = WalkError::Mismatched {
        kind: ObjectKind::Commit,
        oid: commit.clone(),
    };
    assert_eq!(list_tree(&mut objects, &commit), Err(expected.clone()));
    assert_eq!(root_tree(&mut objects, &commit), Err(expected));
    assert!(
        !env.git(["ls-tree", "-r", "-z", commit.as_str()])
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
                assert!(objects.get(commit.as_str()).unwrap().matches_name());
                assert_eq!(
                    list_tree(&mut objects, &commit),
                    Err(WalkError::Mismatched {
                        kind: ObjectKind::Tree,
                        oid: oid(&tree),
                    })
                );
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
    let object = |oid: &str, kind: ObjectKind, data: &[u8]| Object {
        oid: Oid::parse(oid).unwrap(),
        kind,
        data: data.to_vec(),
    };
    assert_eq!(
        answers,
        [
            Some(object(&blob, ObjectKind::Blob, b"abc")),
            None,
            Some(object(&tree, ObjectKind::Tree, b""))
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
fn peel_commit_accepts_max_tag_depth_and_rejects_one_more() {
    let (_dir, env) = crate::testing::bare("sha1");
    let commit = journal_commit(&env);
    let tree_oid = env
        .git(["rev-parse", &format!("{commit}^{{tree}}")])
        .string()
        .unwrap();
    let expected = ls_tree(&env, &commit);

    let mut current = commit.to_string();
    let mut target_type = "commit";
    for depth in 1..=MAX_TAG_DEPTH {
        let body = format!(
            "object {current}\ntype {target_type}\ntag t{depth}\ntagger a <a> 1 +0000\n\ndepth {depth}\n"
        );
        current = env.git(["mktag"]).input(body).string().unwrap();
        target_type = "tag";
    }
    let mut objects = Objects::new(&env);
    assert_eq!(
        root_tree(&mut objects, &oid(&current)).unwrap().oid,
        oid(&tree_oid)
    );
    assert_eq!(list_tree(&mut objects, &oid(&current)).unwrap(), expected);

    let extra_body =
        format!("object {current}\ntype tag\ntag t_over\ntagger a <a> 1 +0000\n\nover limit\n");
    let one_too_many = env.git(["mktag"]).input(extra_body).string().unwrap();
    assert_eq!(
        root_tree(&mut objects, &oid(&one_too_many)),
        Err(WalkError::TooManyTags)
    );
    assert_eq!(
        list_tree(&mut objects, &oid(&one_too_many)),
        Err(WalkError::TooManyTags)
    );
}

#[test]
fn raw_tree_byte_budget_rejects_oversized_and_padded_trees_before_reading() {
    let (_dir, env) = crate::testing::bare("sha1");
    let commit = journal_commit(&env);
    let mut objects = Objects::new(&env);
    let root = root_tree(&mut objects, &commit).unwrap();
    assert_eq!(
        objects.get_bounded(&root.oid, root.data.len() - 1),
        Err(WalkError::TooLarge)
    );
    assert_eq!(
        objects.get(root.oid.as_str()).unwrap(),
        root,
        "aborting an oversized bounded read must leave Objects usable afterwards"
    );

    let padded_mode = format!("{}100644", "0".repeat(2048));
    let padded_raw = entry(&padded_mode, "a", BLOB);
    let padded_oid = object_id(ObjectKind::Tree, &padded_raw, ObjectFormat::Sha1);
    let padded_tree = Object {
        oid: padded_oid,
        kind: ObjectKind::Tree,
        data: padded_raw,
    };
    let limits = TreeWalkLimits {
        max_depth: 10,
        max_entries: 10,
        max_path_bytes: 1024,
        max_raw_bytes: 1024,
    };
    assert_eq!(
        walk_tree_with_limits(padded_tree, limits, |_, _| {
            Err::<Object, WalkError<()>>(WalkError::Read(()))
        })
        .unwrap_err(),
        WalkError::TooLarge
    );

    let child_raw = entry("100644", "leaf", BLOB);
    let child_oid = object_id(ObjectKind::Tree, &child_raw, ObjectFormat::Sha1);
    let parent_raw = entry("40000", "dir", child_oid.as_str());
    let parent_oid = object_id(ObjectKind::Tree, &parent_raw, ObjectFormat::Sha1);
    let parent = Object {
        oid: parent_oid,
        kind: ObjectKind::Tree,
        data: parent_raw.clone(),
    };
    let tight = TreeWalkLimits {
        max_depth: 10,
        max_entries: 10,
        max_path_bytes: 1024,
        max_raw_bytes: parent_raw.len() + child_raw.len() - 1,
    };
    let mut seen_limit = None;
    let err = walk_tree_with_limits(parent, tight, |_, max_bytes| {
        seen_limit = Some(max_bytes);
        Err::<Object, WalkError<()>>(WalkError::TooLarge)
    })
    .unwrap_err();
    assert_eq!(err, WalkError::TooLarge);
    assert_eq!(seen_limit, Some(child_raw.len() - 1));
}

#[test]
fn tip_peeling_enforces_object_size_limit_for_commits_and_tags() {
    let (_dir, env) = crate::testing::bare("sha1");
    let commit = journal_commit(&env);
    let tree_oid = env
        .git(["rev-parse", &format!("{commit}^{{tree}}")])
        .string()
        .unwrap();
    let mut objects = Objects::new(&env);
    let commit_len = objects.get(commit.as_str()).unwrap().data.len();

    assert_eq!(
        root_tree_with_limits(&mut objects, &commit, commit_len - 1, MAX_TREE_RAW_BYTES),
        Err(WalkError::TooLarge)
    );
    assert_eq!(
        root_tree_with_limits(&mut objects, &commit, commit_len, MAX_TREE_RAW_BYTES)
            .unwrap()
            .oid,
        oid(&tree_oid)
    );

    let big_note = "x".repeat(2048);
    let tag_body =
        format!("object {commit}\ntype commit\ntag big-tag\ntagger a <a> 1 +0000\n\n{big_note}\n");
    let tag = env.git(["mktag"]).input(tag_body).string().unwrap();
    let tag_len = objects.get(&tag).unwrap().data.len();
    assert!(tag_len > commit_len);

    assert_eq!(
        root_tree_with_limits(&mut objects, &oid(&tag), tag_len - 1, MAX_TREE_RAW_BYTES),
        Err(WalkError::TooLarge)
    );
    assert_eq!(
        root_tree_with_limits(&mut objects, &oid(&tag), tag_len, MAX_TREE_RAW_BYTES)
            .unwrap()
            .oid,
        oid(&tree_oid)
    );

    let huge_header = format!("{BLOB} tree 99999999999999999999999999");
    let overflow = ObjectHeader::parse(&huge_header).unwrap();
    assert_eq!(overflow.oid.as_str(), BLOB);
    assert_eq!(overflow.kind, ObjectKind::Tree);
    assert_eq!(overflow.size, None);
}
