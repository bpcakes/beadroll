use beadroll_test_support::{Json, Machine, git_command, json_member, path_text, shell_quoted};

use super::{config_env, scratch_git_config, write_git_config};
use crate::fixtures::info_in as info;

#[test]
fn origin_shapes_git_reads_as_remotes_are_one_workspace() {
    let urls = [
        "myhost:org/repo.git",
        "host.example:org/repo.git",
        "gh:org/repo",
        "[::1]:org/repo.git",
        "HTTPS://host.example/org/repo.git",
        "codecommit::us-east-1://my-repo",
    ];
    for (url, ids) in urls.into_iter().zip(super::origin_workspaces(urls)) {
        assert!(
            ids.iter().all(|id| id == &ids[0]),
            "{url:?} yielded different workspaces across checkouts: {ids:?}"
        );
    }
}

#[test]
fn upper_case_scheme_is_the_same_remote() {
    let (_sandbox, machine) = crate::fresh_machine("case");
    let mut ids = Vec::new();
    for url in [
        "https://host.example/org/repo.git",
        "HTTPS://host.example/org/repo.git",
    ] {
        machine.set_origin(url);
        ids.push(json_member(&info(&machine, None), "workspace").clone());
    }
    assert_eq!(
        ids[0], ids[1],
        "an upper-case scheme gave the same remote a different workspace"
    );
}

#[test]
fn scp_and_shorthand_origins_sync() {
    let sandbox = crate::sandbox();
    let ssh = sandbox.fake_ssh();
    let mut alias = scratch_git_config(&sandbox, &[]);
    alias.insert("GIT_SSH_COMMAND".into(), shell_quoted(&ssh).into());
    alias.insert(
        "FAKE_SSH_ROOT".into(),
        sandbox.root().as_os_str().to_owned(),
    );
    let rewrite = sandbox.root().join("rewrite.gitconfig");
    let key = format!("url.{}/.insteadOf", path_text(sandbox.root()));
    write_git_config(&rewrite, &[(&key, "gh:")]);
    let shapes = [
        ("ssh-alias", "myhost:{name}.git", alias),
        ("insteadof", "gh:{name}.git", config_env(&rewrite)),
    ];
    for (shape, template, env) in shapes {
        let name = format!("tracker-{shape}");
        let url = template.replace("{name}", &name);
        sandbox.bare(format!("{name}.git"));
        let mut a = Machine::new(&sandbox, &format!("{shape}-a"));
        let mut b = Machine::new(&sandbox, &format!("{shape}-b"));
        for machine in [&mut a, &mut b] {
            machine.set_origin(&url);
            machine.extra.extend(env.clone());
        }
        let reached = git_command()
            .args(["ls-remote", "origin"])
            .current_dir(a.checkout())
            .envs(&env)
            .output()
            .expect("git starts");
        assert_eq!(
            reached.status.code(),
            Some(0),
            "shape={shape}: git itself cannot reach {url}: {}",
            String::from_utf8_lossy(&reached.stderr)
        );
        let made = a.run(["init", "--prefix", "ex"]);
        assert_eq!(made.returncode(), 0, "shape={shape}: {}", made.stderr);
        let created = a.bead(["create", "shared through the remote"]);
        let created = created.expect("bead printed the issue it made");
        let key = created["id"].as_str().expect("an id");
        let synced = a.run(["sync", "--json"]);
        assert_eq!(
            synced.returncode(),
            0,
            "shape={shape}: bead could not sync through {url}: {}",
            synced.stderr
        );
        let pulled = b.run(["sync", "--json"]);
        assert_eq!(pulled.returncode(), 0, "shape={shape}: {}", pulled.stderr);
        assert_eq!(
            json_member(&b.show(key), "title"),
            &Json::from("shared through the remote"),
            "shape={shape}"
        );
    }
}
