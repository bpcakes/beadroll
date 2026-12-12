use beadroll_store::{encode_events, validated_attempt_path};
use beadroll_sync::PublishMode;

use super::*;

fn rebuilt_tree(ws: &Workspace, origin: &Path) -> String {
    let mut link = Link::new(ws, &Endpoint::at(origin).unwrap()).unwrap();
    let tip = link.fetch().unwrap();
    locked(ws, || {
        link.publish(tip.as_deref(), "sync", None, PublishMode::IfChanged)
    })
    .unwrap();
    assert!(link.reused_trees.is_empty());
    link.env
        .git([
            "rev-parse",
            &format!("{}^{{tree}}", link.last_commit.unwrap()),
        ])
        .string()
        .unwrap()
}

#[test]
fn unchanged_claims_reuse_the_merged_tree_and_changed_claims_are_rebuilt() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, b } = set_up(&sandbox);
    claim_command(&ws, &actor(&a), &key).unwrap();
    let path = format!("events/{}/claims", own_machine(&ws));
    let quiet = round(&ws, origin);
    assert_eq!(quiet.reused_trees, [path.as_str()]);
    assert_eq!(quiet.tree, rebuilt_tree(&ws, origin));

    comment(&ws, &a, &key, "next");
    let written = round(&ws, origin);
    assert_eq!(written.reused_trees, [path.as_str()]);
    assert_eq!(written.tree, rebuilt_tree(&ws, origin));

    let other = b.bead(["create", "b's claim"]).unwrap();
    b.bead(["claim", other["id"].as_str().unwrap()]);
    let merged = round(&ws, origin);
    assert_eq!(merged.reused_trees.len(), 2);
    assert_eq!(merged.tree, rebuilt_tree(&ws, origin));

    a.bead(["release", &key, "--offline"]);
    let changed = round(&ws, origin);
    assert_eq!(changed.reused_trees.len(), 1);
    assert_ne!(changed.reused_trees[0], path);
    assert_eq!(changed.tree, rebuilt_tree(&ws, origin));
}

#[test]
fn a_pending_attempt_changes_the_tree_even_when_all_accepted_files_are_unchanged() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, .. } = set_up(&sandbox);
    claim_command(&ws, &actor(&a), &key).unwrap();
    let before = round(&ws, origin);
    let accepted = claim_files(&ws).unwrap();
    let mut pending = beadroll_store::read_attempt(&accepted[0], None);
    let Value::Object(event) = &mut pending[0] else {
        panic!("an event")
    };
    event.insert(
        "id".into(),
        Value::from("01999999-9999-7999-8999-999999999999"),
    );
    let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap()).unwrap();
    let tip = link.fetch().unwrap();
    locked(&ws, || -> Result<(), Error> {
        link.merge(tip.as_deref())?;
        assert_eq!(
            link.publish(
                tip.as_deref(),
                "claim",
                Some(beadroll_store::AttemptPayload::parse(&pending)?),
                beadroll_sync::PublishMode::IfChanged
            )?,
            PushOutcome::Ok
        );
        Ok(())
    })
    .unwrap();
    assert!(link.reused_trees.is_empty());
    let commit = link.last_commit.unwrap();
    let tree = link
        .env
        .git(["rev-parse", &format!("{commit}^{{tree}}")])
        .string()
        .unwrap();
    assert_ne!(tree, before.tree);
    let path = relative(&ws, validated_attempt_path(&ws, &pending).unwrap().path());
    let bytes = link
        .env
        .git(["show", &format!("{commit}:{path}")])
        .run()
        .unwrap()
        .stdout;
    assert_eq!(bytes, encode_events(&pending).unwrap());
}

#[test]
fn a_new_merge_forgets_subtrees_no_longer_reachable_from_its_tip() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, .. } = set_up(&sandbox);
    let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap()).unwrap();
    let earlier = link.fetch().unwrap();
    claim_command(&ws, &actor(&a), &key).unwrap();
    let tip = link.fetch().unwrap();
    locked(&ws, || link.merge(tip.as_deref())).unwrap();
    let spec = format!(
        "{}:events/{}/claims",
        tip.as_deref().unwrap(),
        own_machine(&ws)
    );
    let forgotten = link.env.git(["rev-parse", &spec]).string().unwrap();
    git(
        [
            "--git-dir",
            origin.to_str().unwrap(),
            "update-ref",
            &link.ref_name,
            earlier.as_deref().unwrap(),
        ],
        None,
    );
    let tip = link.fetch().unwrap();
    locked(&ws, || -> Result<(), Error> {
        link.merge(tip.as_deref())?;
        link.env
            .git(["gc", "--prune=now", "--quiet"])
            .check()
            .unwrap();
        assert!(
            !link
                .env
                .git(["cat-file", "-e", &forgotten])
                .run()
                .unwrap()
                .success()
        );
        assert_eq!(
            link.publish(
                tip.as_deref(),
                "sync",
                None,
                beadroll_sync::PublishMode::IfChanged
            )?,
            PushOutcome::Ok
        );
        Ok(())
    })
    .unwrap();
    assert!(link.reused_trees.is_empty());
    assert_eq!(round(&ws, origin).tree, rebuilt_tree(&ws, origin));
}

#[test]
fn a_missing_reused_tree_is_rebuilt_from_local_files() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, .. } = set_up(&sandbox);
    claim_command(&ws, &actor(&a), &key).unwrap();
    let quiet = round(&ws, origin);
    let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap()).unwrap();
    let tip = link.fetch().unwrap();
    locked(&ws, || -> Result<(), Error> {
        link.merge(tip.as_deref())?;
        let spec = format!(
            "{}:events/{}/claims",
            tip.as_deref().unwrap(),
            own_machine(&ws)
        );
        let tree = link.env.git(["rev-parse", &spec]).string().unwrap();
        for file in journal_files(&ws) {
            let file = ws.dir.join(file);
            let bytes = std::fs::read(&file).unwrap();
            std::fs::write(file, bytes).unwrap();
        }
        let loose = link
            .git_dir
            .join("objects")
            .join(&tree[..2])
            .join(&tree[2..]);
        std::fs::remove_file(&loose).unwrap();
        assert_eq!(
            link.publish(
                tip.as_deref(),
                "sync",
                None,
                beadroll_sync::PublishMode::IfChanged
            )?,
            PushOutcome::Ok
        );
        assert!(loose.exists(), "the claims tree was made again");
        Ok(())
    })
    .unwrap();
    assert_eq!(quiet.tree, rebuilt_tree(&ws, origin));
}

#[test]
fn a_rebuild_forgets_created_blobs_and_merged_subtrees() {
    let sandbox = sandbox();
    let origin = sandbox.origin();
    let Setup { a, ws, key, .. } = set_up(&sandbox);
    claim_command(&ws, &actor(&a), &key).unwrap();
    comment(&ws, &a, &key, "only in the old cache");
    let mut link = Link::new(&ws, &Endpoint::at(origin).unwrap()).unwrap();
    let tip = link.fetch().unwrap();
    locked(&ws, || link.merge(tip.as_deref())).unwrap();
    assert!(!link.hashed.is_empty(), "the old cache made local blobs");
    memo_time(&ws, Duration::from_secs(60), TimeDirection::Later);
    let already_hashed = link.hashed.len();
    locked(&ws, || link.rebuild()).unwrap();
    git(
        [
            "--git-dir",
            origin.to_str().unwrap(),
            "update-ref",
            "-d",
            &link.ref_name,
        ],
        None,
    );
    assert_eq!(link.fetch().unwrap(), None);
    let result = locked(&ws, || {
        link.publish(None, "sync", None, PublishMode::IfChanged)
    })
    .unwrap();
    assert_eq!(result, PushOutcome::Ok);
    assert_eq!(&link.hashed[already_hashed..], journal_files(&ws));
    assert!(link.reused_trees.is_empty());
    let commit = link.last_commit.as_ref().unwrap();
    let tree = link
        .env
        .git(["rev-parse", &format!("{commit}^{{tree}}")])
        .string()
        .unwrap();
    assert_eq!(tree, rebuilt_tree(&ws, origin));
}
