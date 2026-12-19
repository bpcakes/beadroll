use std::path::Path;

use beadroll_core::board::DEFAULT_BOARD_REF;

use crate::{InputMode, git_command, output_with_input};

pub fn run_remote_git(remote: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    let mut cmd = git_command();
    cmd.arg("--git-dir")
        .arg(remote)
        .env("GIT_AUTHOR_NAME", "bead")
        .env("GIT_AUTHOR_EMAIL", "bead@localhost")
        .env("GIT_COMMITTER_NAME", "bead")
        .env("GIT_COMMITTER_EMAIL", "bead@localhost")
        .args(args);
    let out = output_with_input(&mut cmd, input, InputMode::Required).unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

pub fn rewrite_board_segments(remote: &Path, message: &str, replicas: &[(&str, &[&[u8]])]) {
    let git = |args: &[&str], input: Option<&[u8]>| run_remote_git(remote, args, input);
    let old_tip = git(&["rev-parse", DEFAULT_BOARD_REF], None);
    let manifest = git(&["rev-parse", &format!("{old_tip}:manifest.json")], None);
    let mut entries = Vec::new();
    for &(replica, segments) in replicas {
        let mut files = String::new();
        for (index, bytes) in segments.iter().enumerate() {
            let blob = git(&["hash-object", "-w", "--stdin"], Some(bytes));
            files.push_str(&format!("100644 blob {blob}\t{:06}.jsonl\n", index + 1));
        }
        let tree = git(&["mktree"], Some(files.as_bytes()));
        entries.push(format!("040000 tree {tree}\t{replica}\n"));
    }
    entries.sort();
    let events = git(&["mktree"], Some(entries.concat().as_bytes()));
    let root = format!("040000 tree {events}\tevents\n100644 blob {manifest}\tmanifest.json\n");
    let tree = git(&["mktree"], Some(root.as_bytes()));
    let commit = git(&["commit-tree", &tree, "-p", &old_tip, "-m", message], None);
    git(&["update-ref", DEFAULT_BOARD_REF, &commit], None);
}
