use super::*;
use crate::Env;

fn repository() -> (tempfile::TempDir, Env) {
    crate::testing::bare("sha1")
}

fn echo_lines(env: &Env) -> Process {
    Process::start(env, ["-c", "alias.echo-lines=!cat", "echo-lines"]).unwrap()
}

#[test]
fn blobs_trees_and_refs_are_written_as_the_one_shot_commands_write_them() {
    let (dir, env) = repository();
    let file = dir.path().join("hello");
    std::fs::write(&file, b"hello\n").unwrap();
    let mut hasher = Hasher::new(&env);
    let paths: Vec<&Path> = std::iter::repeat_n(file.as_path(), 70).collect();
    let names = hasher.hash(&paths).unwrap();
    assert_eq!(names.len(), 70);
    assert!(
        names
            .iter()
            .all(|n| n.as_str() == "ce013625030ba8dba906f756967f9e9ca394464a")
    );
    let blob = hasher.hash_data(b"hello\n").unwrap();
    assert_eq!(blob, names[0]);
    let mut trees = Trees::new(&env);
    let entry = format!("100644 blob {blob}\thello\n");
    let tree = trees.make(entry.as_bytes()).unwrap();
    let once = env.git(["mktree"]).input(entry).string().unwrap();
    assert_eq!(tree.as_str(), once);
    assert_eq!(
        trees.make(b"").unwrap().as_str(),
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    );
    assert_eq!(trees.make(b"x\n\ny\n"), Err(WriteError::Rejected));
    let commit = env
        .git((crate::testing::IDENTITY.into_iter()).chain([
            "commit-tree",
            tree.as_str(),
            "-m",
            "m",
        ]))
        .string()
        .unwrap();
    let mut refs = Refs::new(&env);
    refs.apply(&[format!("update refs/beads/remote {commit}")])
        .unwrap();
    refs.apply(&["delete refs/beads/nothing-here".to_owned()])
        .unwrap();
    let tip = env
        .git(["rev-parse", "refs/beads/remote"])
        .string()
        .unwrap();
    assert_eq!(tip, commit);
    let pid = refs.session.pid().unwrap();
    assert_eq!(
        refs.apply(&[format!("update refs/beads/remote {blob} {blob}")]),
        Err(WriteError::BrokenSession)
    );
    crate::testing::assert_reaped(pid);
    refs.apply(&["delete refs/beads/x".to_owned()]).unwrap();
}

#[test]
fn raw_trees_preserve_special_and_non_utf8_names_across_batch_and_one_shot() {
    let (_dir, env) = repository();
    let mut hasher = Hasher::new(&env);
    let blob = hasher.hash_data(b"hello\n").unwrap();
    let mut raw_trees = RawTrees::new(&env);
    assert_eq!(
        raw_trees.make(b"").unwrap().as_str(),
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    );
    assert_eq!(
        mktree_z(&env, b"").unwrap().as_str(),
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    );
    let mut entries = Vec::new();
    let weird_names: [&[u8]; 3] = [
        b"quote\"back\\slash",
        b"tab\tand\nnewline",
        b"raw-\xff-bytes",
    ];
    for name in weird_names {
        entries
            .extend_from_slice(&mktree_z_entry("100644", ObjectKind::Blob, &blob, name).unwrap());
    }
    let batch_oid = raw_trees.make(&entries).unwrap();
    let one_shot_oid = mktree_z(&env, &entries).unwrap();
    assert_eq!(batch_oid, one_shot_oid);

    let listed = env
        .git(["ls-tree", "-z", batch_oid.as_str()])
        .check()
        .unwrap();
    let found: Vec<&[u8]> = listed
        .stdout
        .split(|b| *b == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let tab = entry.iter().position(|b| *b == b'\t').unwrap();
            &entry[tab + 1..]
        })
        .collect();
    for expected in weird_names {
        assert!(
            found.contains(&expected),
            "missing {expected:?} in {found:?}"
        );
    }

    assert_eq!(raw_trees.make(b"\0"), Err(WriteError::Rejected));
    assert_eq!(raw_trees.make(b"x\0\0y\0"), Err(WriteError::Rejected));
    assert_eq!(raw_trees.make(b"missing-nul"), Err(WriteError::Rejected));
    assert!(matches!(mktree_z(&env, b"\0"), Err(Error::Failed { .. })));

    // Cancelled env fails fast in mktree_z even with invalid input.
    let cancel = std::sync::Arc::new(crate::Cancel::new().unwrap());
    cancel.cancel();
    let cancelled = env.with_deadline(crate::Deadline::Never, cancel);
    assert_eq!(mktree_z(&cancelled, b"\0"), Err(Error::Cancelled));
}

#[test]
fn mktree_z_entry_validates_modes_names_and_round_trips_sha1_and_sha256() {
    let (_dir, env) = repository();
    let blob = Hasher::new(&env).hash_data(b"x\n").unwrap();
    for bad_name in [
        b"".as_slice(),
        b"a/b",
        b"a\0b",
        b".",
        b"..",
        b".git",
        b".GIT",
    ] {
        assert_eq!(
            mktree_z_entry("100644", ObjectKind::Blob, &blob, bad_name),
            Err(WriteError::Rejected)
        );
    }
    for (mode, kind) in [
        ("bad", ObjectKind::Blob),
        ("100644", ObjectKind::Tree),
        ("040000", ObjectKind::Blob),
        ("100644", ObjectKind::Tag),
    ] {
        assert_eq!(
            mktree_z_entry(mode, kind, &blob, b"ok"),
            Err(WriteError::Rejected)
        );
    }

    for format in ["sha1", "sha256"] {
        let (_dir, env) = crate::testing::bare(format);
        let mut hasher = Hasher::new(&env);
        let file_oid = hasher.hash_data(b"exec\n").unwrap();
        let link_oid = hasher.hash_data(b"target").unwrap();
        let mut raw = RawTrees::new(&env);
        let sub_oid = raw.make(b"").unwrap();
        let commit_oid = env
            .git(crate::testing::IDENTITY.into_iter().chain([
                "commit-tree",
                sub_oid.as_str(),
                "-m",
                "sub",
            ]))
            .string()
            .unwrap();
        let commit_oid = Oid::parse(&commit_oid).unwrap();
        let mut mixed = Vec::new();
        for (mode, kind, oid, name) in [
            ("040000", ObjectKind::Tree, &sub_oid, b"a-dir" as &[u8]),
            ("100644", ObjectKind::Blob, &file_oid, b"b-file"),
            ("100755", ObjectKind::Blob, &file_oid, b"c-exec"),
            ("120000", ObjectKind::Blob, &link_oid, b"d-link"),
            ("160000", ObjectKind::Commit, &commit_oid, b"e-sub"),
        ] {
            mixed.extend_from_slice(&mktree_z_entry(mode, kind, oid, name).unwrap());
        }
        let oid = raw.make(&mixed).unwrap();
        assert_eq!(oid, mktree_z(&env, &mixed).unwrap());
        let listed = env.git(["ls-tree", "-z", oid.as_str()]).check().unwrap();
        assert_eq!(
            listed.stdout, mixed,
            "exact mode/oid/name round-trip ({format})"
        );
    }
}

#[test]
fn hash_input_keeps_raw_names_in_request_order() {
    let name = std::ffi::OsStr::from_bytes(b"subdir/\xff ");
    let paths = [Path::new(name), Path::new("a b"), Path::new(name)];
    assert_eq!(
        Hasher::path_lines(&paths),
        b"subdir/\xff \na b\nsubdir/\xff \n"
    );
}

#[test]
fn an_invalid_path_after_a_full_chunk_leaves_its_blob_unwritten() {
    let (dir, env) = repository();
    let file = dir.path().join("blob");
    let content = "first chunk\n";
    std::fs::write(&file, content).unwrap();
    let oid = env
        .git(["hash-object", "--stdin"])
        .input(content)
        .string()
        .unwrap();
    let mut paths = vec![file.as_path(); PATHS_AT_A_TIME];
    paths.push(Path::new("bad\npath"));

    let mut hasher = Hasher::new(&env);
    assert_eq!(hasher.hash(&paths), Err(WriteError::Rejected));
    let found = env
        .git(["cat-file", "--batch-check"])
        .input(format!("{oid}\n"))
        .string()
        .unwrap();
    assert_eq!(found, format!("{oid} missing"));
    assert_eq!(hasher.hash(&[&file]).unwrap(), [Oid::parse(&oid).unwrap()]);
}

#[test]
fn a_malformed_acknowledgement_reaps_the_ref_writer_before_retry() {
    let (_dir, env) = repository();
    let commands = [String::from("delete refs/beads/test")];
    let ok = "start: ok\ncommit: ok\n";
    for malformed in ["unexpected\n", "start: ok\nunexpected\n"] {
        let mut process = echo_lines(&env);
        process
            .send(format!("{ok}{malformed}{ok}").as_bytes())
            .unwrap();
        let mut refs = Refs::new(&env);
        refs.session.use_process(process);
        let pid = refs.session.pid().unwrap();
        assert_eq!(refs.apply(&commands), Ok(()));
        assert_eq!(refs.apply(&commands), Err(WriteError::BrokenSession));
        crate::testing::assert_reaped(pid);
        assert_eq!(refs.apply(&commands), Ok(()));
        refs.stop();
    }
}

#[test]
fn a_malformed_batch_reply_cannot_answer_a_later_hash() {
    let (dir, env) = repository();
    let mut hasher = Hasher::new(&env);
    hasher.session.use_process(echo_lines(&env));
    let pid = hasher.session.pid().unwrap();
    let oid = "ce013625030ba8dba906f756967f9e9ca394464a";
    let valid = Path::new(oid);
    assert_eq!(hasher.hash(&[valid]).unwrap(), [Oid::parse(oid).unwrap()]);
    assert_eq!(
        hasher.hash(&[Path::new("malformed"), valid]),
        Err(WriteError::BrokenSession)
    );
    crate::testing::assert_reaped(pid);
    let file = dir.path().join("later");
    std::fs::write(&file, b"").unwrap();
    assert_eq!(
        hasher.hash(&[&file]).unwrap(),
        [Oid::parse("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391").unwrap()]
    );
}

#[test]
fn a_broken_tree_writer_discards_unread_replies_before_starting_again() {
    let (_dir, env) = repository();
    let mut trees = Trees::new(&env);
    trees.session.use_process(echo_lines(&env));
    let pid = trees.session.pid().unwrap();
    assert_eq!(trees.make(b"bad\n"), Err(WriteError::BrokenSession));
    crate::testing::assert_reaped(pid);
    assert_eq!(
        trees.make(b"").unwrap().as_str(),
        "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    );
}

#[test]
fn preflight_rejections_keep_each_writer_and_stop_reaps_it() {
    let (_dir, env) = repository();
    let mut hasher = Hasher::new(&env);
    assert_eq!(hasher.hash(&[Path::new("")]), Err(WriteError::Rejected));
    assert!(hasher.session.pid().is_none());
    hasher.start().unwrap();
    let pid = hasher.session.pid().unwrap();
    assert_eq!(
        hasher.hash(&[Path::new("bad\npath")]),
        Err(WriteError::Rejected)
    );
    hasher.hash_data(b"").unwrap();
    assert_eq!(hasher.session.pid(), Some(pid));
    hasher.stop();
    crate::testing::assert_reaped(pid);
    hasher.hash_data(b"again").unwrap();

    let mut trees = Trees::new(&env);
    trees.start().unwrap();
    let pid = trees.session.pid().unwrap();
    assert_eq!(trees.make(b"\n"), Err(WriteError::Rejected));
    trees.make(b"").unwrap();
    assert_eq!(trees.session.pid(), Some(pid));
    trees.stop();
    crate::testing::assert_reaped(pid);
    trees.make(b"").unwrap();

    let mut refs = Refs::new(&env);
    refs.start().unwrap();
    let pid = refs.session.pid().unwrap();
    assert_eq!(refs.apply(&["not\none".into()]), Err(WriteError::Rejected));
    refs.apply(&[]).unwrap();
    assert_eq!(refs.session.pid(), Some(pid));
    refs.stop();
    crate::testing::assert_reaped(pid);
    refs.apply(&[]).unwrap();
}
