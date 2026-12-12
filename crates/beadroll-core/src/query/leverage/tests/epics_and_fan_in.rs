use super::*;
use crate::query::{EpicProgress, Readiness};

fn check_progress(st: &State, readiness: &Readiness<'_>, epic: &EpicProgress) {
    let direct = st.epic_progress_for(&[epic.uid], readiness);
    assert_eq!(direct.as_slice(), std::slice::from_ref(epic), "{}", epic.id);
    assert_eq!(
        direct[0].ready_to_close(),
        epic.ready_to_close(),
        "{}",
        epic.id
    );
}

#[test]
fn striped_reach_handles_source_only_fan_in_roots_accurately() {
    let mut b = Builder::new("ex");
    let [target_a, target_b] = b.tasks(["ex-ta", "ex-tb"], 1);
    let downstream = b.create("ex-down", "task", 0);
    b.blocks(&downstream, &target_a);
    b.blocks(&downstream, &target_b);

    let mut first_root = None;
    for idx in 0..40 {
        let root = b.create(&format!("ex-src-{idx:02}"), "task", 2);
        b.blocks(&target_a, &root);
        b.blocks(&target_b, &root);
        if idx == 0 {
            first_root = Some(root);
        }
    }
    let first_root = first_root.expect("first source created");
    let upstream = b.create("ex-up", "task", 1);
    b.blocks(&first_root, &upstream);

    let st = b.build();
    let r = st.readiness();
    let lev = st.leverage_with(&r);

    let upstream_issue = st.resolve("ex-up").unwrap();
    let first_issue = st.resolve("ex-src-00").unwrap();
    assert_eq!(
        lev.of(upstream_issue).unblocks_transitive,
        lev.of(first_issue).unblocks_transitive + 1,
        "upstream must reach ex-src-00 and its downstream targets"
    );

    check_transitive_counts(&st, &lev);
}

#[test]
fn cyclic_open_epics_share_scc_progress_and_batched_closed_epics_match_direct() {
    let mut b = Builder::new("ex");
    let e0 = b.create("ex-ce0", "epic", 1);
    let e1 = b.create("ex-ce1", "epic", 1);
    let e2 = b.create("ex-ce2", "epic", 1);
    let [leaf_done, leaf_open] = b.tasks(["ex-ld", "ex-lo"], 2);
    b.parent(&e1, &e0);
    b.parent(&e2, &e1);
    b.parent(&e0, &e2);
    b.parent(&leaf_done, &e1);
    b.parent(&leaf_open, &e2);
    b.close(&leaf_done);

    let c0 = b.create("ex-cl0", "epic", 1);
    let c1 = b.create("ex-cl1", "epic", 1);
    let c2 = b.create("ex-cl2", "epic", 1);
    let [open_leaf, done_leaf] = b.tasks(["ex-col", "ex-cdl"], 2);
    b.parent(&c1, &c0);
    b.parent(&c2, &c1);
    b.parent(&open_leaf, &c2);
    b.parent(&done_leaf, &c2);
    b.close(&done_leaf);
    b.close(&c0);
    b.close(&c1);
    b.close(&c2);

    let st = b.build();
    let readiness = st.readiness();
    let lev = st.leverage_with(&readiness);
    for key in ["ex-ce0", "ex-ce1", "ex-ce2"] {
        let uid = st.resolve(key).unwrap().uid();
        let batched = lev
            .epics()
            .iter()
            .find(|epic| epic.uid == uid)
            .expect("cyclic open epic present");
        check_progress(&st, &readiness, batched);
    }

    let closed_uids: Vec<EventId> = ["ex-cl0", "ex-cl1", "ex-cl2"]
        .into_iter()
        .map(|key| st.resolve(key).unwrap().uid())
        .collect();
    let batched_closed = st.epic_progress_for(&closed_uids, &readiness);
    assert_eq!(batched_closed.len(), 3);
    for prog in batched_closed {
        check_progress(&st, &readiness, &prog);
    }
}

#[test]
fn diamond_chain_epics_with_chords_match_direct_epic_progress() {
    let mut b = Builder::new("ex");
    let mut nodes = Vec::new();
    for idx in 0..=8 {
        nodes.push(b.create(&format!("ex-d{idx:02}"), "epic", 1));
    }
    for idx in 0..8 {
        let left = b.create(&format!("ex-l{idx:02}"), "task", 2);
        let right = b.create(&format!("ex-r{idx:02}"), "task", 2);
        let side = b.create(&format!("ex-s{idx:02}"), "task", 2);
        b.parent(&left, &nodes[idx]);
        b.parent(&right, &nodes[idx]);
        b.parent(&side, &left);
        b.parent(&nodes[idx + 1], &left);
        b.parent(&nodes[idx + 1], &right);
        if idx % 2 == 0 {
            b.close(&side);
        }
        if idx % 3 == 0 {
            b.close(&right);
        }
    }
    b.parent(&nodes[1], &nodes[0]);
    let leaf = b.create("ex-dleaf", "task", 2);
    b.parent(&leaf, &nodes[8]);
    b.close(&leaf);

    let st = b.build();
    let readiness = st.readiness();
    let lev = st.leverage_with(&readiness);
    assert_eq!(lev.epics().len(), 9);
    for epic in lev.epics() {
        check_progress(&st, &readiness, epic);
    }
}

#[test]
fn two_wide_diamond_ladder_epics_match_direct_epic_progress() {
    let mut b = Builder::new("ex");
    let layers = 20usize;
    let [left, right] = b.diamond_ladder("ex-w", "epic", layers);
    let leaf = b.create("ex-wleaf", "task", 2);
    b.parent(&leaf, &left);
    b.parent(&leaf, &right);
    b.close(&leaf);

    let st = b.build();
    let readiness = st.readiness();
    let epics = st.epic_progress(&readiness, None);
    assert_eq!(epics.len(), layers * 2);
    for epic in &epics {
        check_progress(&st, &readiness, epic);
    }
}
