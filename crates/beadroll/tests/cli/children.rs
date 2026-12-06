use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

use beadroll_test_support::{
    Gate, Invocation, Json, Machine, Run, Sandbox, beside, executable, git, git_on_path,
    parse_json, shell_quoted,
};

#[test]
fn git_inherits_no_descriptor_beyond_the_standard_three() {
    let sandbox = crate::sandbox();
    let m = Machine::new(&sandbox, "fds");
    m.bead(["init", "--prefix", "ex"]);
    let shims = sandbox.root().join("shims");
    std::fs::create_dir(&shims).unwrap();
    let log = sandbox.root().join("descriptor-7.log");
    let script = format!(
        "#!/bin/sh\nif ( : >&7 ) 2>/dev/null; then echo inherited >> {log}; else echo closed >> \
         {log}; fi\nexec {git} \"$@\"\n",
        log = shell_quoted(&log),
        git = shell_quoted(git_on_path()),
    );
    executable(shims.join("git"), script);
    let mut env = m.env(None, "codex");
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs = std::iter::once(shims).chain(std::env::split_paths(&path));
    env.insert("PATH".into(), std::env::join_paths(dirs).unwrap());
    let bead = shell_quoted(m.executable());
    let out = Command::new("/bin/sh")
        .args([
            "-c",
            &format!("exec 7</dev/null; exec {bead} create probe --json"),
        ])
        .current_dir(m.checkout())
        .env_clear()
        .envs(env)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = std::fs::read_to_string(&log).unwrap_or_default();
    let seen: Vec<&str> = seen.lines().collect();
    assert!(!seen.is_empty(), "bead started no git through the shim");
    assert!(seen.iter().all(|s| *s == "closed"), "{seen:?}");
}

struct Counted {
    path: OsString,
    log: PathBuf,
}

impl Counted {
    fn new(sandbox: &Sandbox) -> Counted {
        let shims = sandbox.root().join("counting-shims");
        std::fs::create_dir(&shims).unwrap();
        let log = sandbox.root().join("gits.log");
        let script = format!(
            "#!/bin/sh\necho \"$1\" >> {log}\nexec {git} \"$@\"\n",
            log = shell_quoted(&log),
            git = shell_quoted(git_on_path()),
        );
        executable(shims.join("git"), script);
        let path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::iter::once(shims).chain(std::env::split_paths(&path));
        let path = std::env::join_paths(dirs).unwrap();
        Counted { path, log }
    }

    fn run(&self, bead: Invocation<'_>) -> (Run, Vec<String>) {
        std::fs::write(&self.log, "").unwrap();
        let run = bead.env("PATH", &self.path).run();
        let log = std::fs::read_to_string(&self.log).unwrap();
        let mut seen: Vec<String> = log.lines().map(str::to_owned).collect();
        seen.sort();
        (run, seen)
    }
}

#[test]
fn a_command_starts_the_consolidated_gits_and_no_others() {
    let sandbox = crate::sandbox();
    let m = crate::rust_only(&sandbox, "counted");
    m.bead(["init", "--prefix", "ex"]);
    let created = m.bead(["create", "x"]).unwrap();
    let key = created["id"].as_str().unwrap().to_owned();
    m.bead(["sync"]);
    let counted = Counted::new(&sandbox);
    let started = |args: &[&str]| -> Vec<String> {
        let (run, seen) = counted.run(m.cmd(args));
        assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
        seen
    };
    let read = ["cat-file", "config", "rev-parse"];
    let sync = [
        "cat-file",
        "cat-file",
        "config",
        "config",
        "fetch",
        "hash-object",
        "mktree",
        "rev-parse",
        "update-ref",
    ];
    let write = [
        "cat-file",
        "cat-file",
        "commit-tree",
        "config",
        "config",
        "fetch",
        "hash-object",
        "mktree",
        "push",
        "rev-parse",
        "rev-parse",
        "update-ref",
    ];
    assert_eq!(started(&["show", &key, "--json"]), read);
    assert_eq!(started(&["info", "--json"]), read);
    assert_eq!(started(&["sync", "--json"]), sync);
    assert_eq!(started(&["create", "y", "--json"]), write);
    assert_eq!(started(&["claim", &key, "--json"]), write);
}

#[test]
fn discovery_reads_the_committed_configuration_only_where_the_tree_has_none() {
    let sandbox = crate::sandbox();
    let m = crate::rust_only(&sandbox, "tracked");
    m.bead(["init", "--tracked", "--prefix", "ex"]);
    git(["add", ".beadroll.json"], Some(m.checkout()));
    let identity = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
    let commit = ["commit", "-q", "-m", "track bead"];
    git(identity.into_iter().chain(commit), Some(m.checkout()));
    m.bead(["create", "x"]);
    let below = m.checkout().join("sub").join("deeper");
    std::fs::create_dir_all(&below).unwrap();
    let counted = Counted::new(&sandbox);
    let listed = |cwd: &Path, gits: &[&str]| -> String {
        let (run, seen) = counted.run(m.cmd(["list", "--json"]).cwd(cwd));
        assert_eq!(run.returncode(), 0, "{}", run.stderr);
        assert_eq!(seen, gits, "{}", cwd.display());
        run.stdout
    };
    let tracked = listed(m.checkout(), &["config", "rev-parse"]);
    assert_eq!(listed(&below, &["config", "rev-parse"]), tracked);
    let file = m.checkout().join(".beadroll.json");
    std::fs::remove_file(&file).unwrap();
    let committed = ["cat-file", "config", "rev-parse"];
    assert_eq!(listed(m.checkout(), &committed), tracked);
    assert_eq!(listed(&below, &committed), tracked);
    let refused = |said: &str| {
        let (run, seen) = counted.run(m.cmd(["list", "--json"]));
        assert_eq!(run.returncode(), 1, "{}", run.stdout);
        assert!(run.stderr.contains(said), "{}", run.stderr);
        assert_eq!(seen, ["config", "rev-parse"]);
    };
    std::os::unix::fs::symlink("nowhere.json", &file).unwrap();
    refused("is a symbolic link that does not resolve to a file");
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, "{").unwrap();
    refused("is not valid JSON");
    std::fs::write(&file, r#"{"workspace": "0123456789abcdef"}"#).unwrap();
    let elsewhere = m.checkout().join(".git");
    let discovered = |git_dir: bool| {
        let mut bead = m.cmd(["list", "--json"]);
        if git_dir {
            bead = bead.env("GIT_DIR", &elsewhere);
        }
        let (run, seen) = counted.run(bead);
        assert_eq!(run.returncode(), 1, "{}", run.stdout);
        assert!(
            run.stderr.contains("names workspace 0123456789abcdef"),
            "{}",
            run.stderr
        );
        seen
    };
    assert_eq!(discovered(false), ["config", "rev-parse"]);
    assert_eq!(discovered(true), committed);
    std::fs::remove_file(&file).unwrap();
    let (run, seen) = counted.run(m.cmd(["list", "--json"]).env("GIT_DIR", &elsewhere));
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert_eq!(run.stdout, tracked);
    assert_eq!(seen, committed);
}

#[test]
fn the_refs_a_fetch_leaves_are_set_in_one_transaction() {
    let sandbox = crate::sandbox();
    let m = crate::rust_only(&sandbox, "refs");
    m.bead(["init", "--prefix", "ex"]);
    m.bead(["create", "x"]);
    let shims = sandbox.root().join("update-ref-shims");
    std::fs::create_dir(&shims).unwrap();
    let log = sandbox.root().join("update-refs.log");
    let input = sandbox.root().join("update-refs-input.log");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = update-ref ]; then\n  echo \"$*\" >> {log}\n  \
         tee -a {input} | {git} \"$@\"\n  exit $?\nfi\nexec {git} \"$@\"\n",
        log = shell_quoted(&log),
        input = shell_quoted(&input),
        git = shell_quoted(git_on_path()),
    );
    executable(shims.join("git"), script);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(shims).chain(std::env::split_paths(&path)));
    let run = m.cmd(["sync", "--json"]).env("PATH", path.unwrap()).run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    let logged = std::fs::read_to_string(&log).unwrap_or_default();
    assert_eq!(logged, "update-ref --stdin\n");
    let input = std::fs::read_to_string(&input).unwrap();
    let lines: Vec<&str> = input.lines().collect();
    let ["start", remote, fetched, "commit"] = lines.as_slice() else {
        panic!("not one update-ref transaction: {input}");
    };
    let remote: Vec<&str> = remote.split(' ').collect();
    let tip = remote.get(2).copied().unwrap_or_default();
    assert_eq!(remote[..2], ["update", "refs/beads/remote"], "{input}");
    assert!(
        tip.len() == 40 && tip.bytes().all(|b| b.is_ascii_hexdigit()),
        "{input}"
    );
    assert!(fetched.starts_with("delete refs/beads/fetch/"), "{input}");
    let sync_git = m.store().join("sync.git");
    let kept = git(
        [
            "--git-dir",
            sync_git.to_str().unwrap(),
            "rev-parse",
            "refs/beads/remote",
        ],
        None,
    );
    assert_eq!(kept.trim(), tip);
    let temporary = git(
        [
            "--git-dir",
            sync_git.to_str().unwrap(),
            "for-each-ref",
            "refs/beads/fetch/",
        ],
        None,
    );
    assert!(temporary.is_empty(), "{temporary}");
}

#[test]
fn a_publish_goes_by_the_transport_settings_of_when_its_link_is_made() {
    let sandbox = crate::sandbox();
    let a = Machine::new(&sandbox, "a");
    let b = Machine::new(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    b.bead(["sync"]);
    let origin = sandbox.origin();
    let real = origin.parent().unwrap().display().to_string();
    let elsewhere = sandbox.root().join("not-a-directory");
    let remote = elsewhere.join(origin.file_name().unwrap());
    let added = sandbox.root().join("setting-added");
    let config = a.checkout().join(".git").join("config");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = rev-parse ] && [ \"$2\" = HEAD ] && mkdir {added} 2>/dev/null; \
         then\n  {git} config --file {config} {key} {prefix}\nfi\nexec {git} \"$@\"\n",
        added = shell_quoted(&added),
        git = shell_quoted(git_on_path()),
        config = shell_quoted(&config),
        key = shell_quoted(format!("url.{real}/.insteadOf")),
        prefix = shell_quoted(format!("{}/", elsewhere.display())),
    );
    let shims = sandbox.root().join("setting-shims");
    std::fs::create_dir(&shims).unwrap();
    executable(shims.join("git"), script);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(shims).chain(std::env::split_paths(&path)));
    let run = a
        .cmd(["create", "published where the setting says", "--json"])
        .env("PATH", path.unwrap())
        .env("BEAD_REMOTE", &remote)
        .run();
    assert_eq!(run.returncode(), 0, "{}", run.stderr);
    assert!(added.is_dir(), "the transaction never asked for HEAD");
    b.bead(["sync"]);
    assert_eq!(
        a.export(),
        b.export(),
        "the publish went by the settings bead found with its workspace: {}",
        run.stdout
    );
}

#[test]
fn with_no_kept_git_every_question_uses_a_separate_git_call() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    let b = crate::rust_only(&sandbox, "b");
    a.bead(["init", "--prefix", "ex"]);
    b.bead(["sync"]);
    let shims = sandbox.root().join("refusing-shims");
    std::fs::create_dir(&shims).unwrap();
    let log = sandbox.root().join("gits.log");
    let script = format!(
        "#!/bin/sh\nif [ -p /dev/stdin ]; then echo \"refused $1\" >> {log}; exit 1; fi\n\
         if [ \"$1\" = cat-file ]; then echo \"$1 $2\" >> {log}; else echo \"$1\" >> {log}; fi\n\
         exec {git} \"$@\"\n",
        log = shell_quoted(&log),
        git = shell_quoted(git_on_path()),
    );
    executable(shims.join("git"), script);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(std::iter::once(shims).chain(std::env::split_paths(&path)));
    let path = path.unwrap();
    let refusing = |args: &[&str]| {
        let run = a.cmd(args).env("PATH", &path).run();
        assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
        beadroll_test_support::parse_json(&run.stdout).unwrap()
    };
    b.bead(["create", "from b"]);
    b.bead(["sync"]);
    let created = refusing(&["create", "x", "--json"]);
    let key = created["id"].as_str().unwrap().to_owned();
    refusing(&["claim", &key, "--json"]);
    refusing(&["comments", "add", &key, "noted", "--json"]);
    let synced = refusing(&["sync", "--json"]);
    assert_eq!(synced["pulled"].as_i64(), Some(0), "{synced:?}");
    refusing(&["close", &key, "-r", "done", "--json"]);
    b.bead(["sync"]);
    assert_eq!(a.export(), b.export());
    let gits = std::fs::read_to_string(&log).unwrap();
    for asked in [
        "refused cat-file",
        "refused hash-object",
        "refused mktree",
        "refused update-ref",
        "cat-file tree",
    ] {
        assert!(gits.lines().any(|line| line == asked), "{asked}: {gits}");
    }
}

#[test]
fn the_branch_an_event_records_is_read_when_its_transaction_starts() {
    let sandbox = crate::sandbox();
    let a = crate::rust_only(&sandbox, "a");
    a.bead(["init", "--prefix", "ex"]);
    let moved_during = |args: &[&str], branch: &str| -> Json {
        let gate = Gate::new(&sandbox, &format!("gate-{branch}"));
        let point = format!("journal.after-enumerate={}", gate.action());
        let switch = ["checkout", "-q", "-b", branch];
        let (run, met) = beside(
            || a.cmd(args).env("BEAD_FAILPOINTS", &point).run(),
            |finished| gate.meet(finished, || git(switch, Some(a.checkout()))),
        );
        assert!(met.is_some(), "{args:?} passed no gate: {}", run.stderr);
        assert_eq!(run.returncode(), 0, "{args:?}: {}", run.stderr);
        parse_json(&run.stdout).unwrap()
    };
    let branches = |key: &str| -> Vec<Json> {
        let log = a.bead(["log", key]).unwrap();
        let rows = log.as_array().expect("log lists events");
        rows.iter().map(|row| row["branch"].clone()).collect()
    };
    let created = moved_during(&["create", "x", "--json"], "during-create");
    let key = created["id"].as_str().unwrap().to_owned();
    assert_eq!(branches(&key), [Json::from("during-create")]);
    moved_during(&["claim", &key, "--json"], "during-claim");
    assert_eq!(branches(&key).last(), Some(&Json::from("during-claim")));
}

#[test]
fn a_sync_git_whose_config_lost_its_format_version_is_made_again() {
    let sandbox = crate::sandbox();
    let origin = sandbox.root().join("origin256.git");
    let origin_path = origin.to_str().unwrap();
    git(
        [
            "init",
            "-q",
            "--bare",
            "--object-format=sha256",
            origin_path,
        ],
        None,
    );
    let project = sandbox.root().join("project256");
    let project_path = project.to_str().unwrap();
    git(["init", "-q", "--object-format=sha256", project_path], None);
    git(["remote", "add", "origin", origin_path], Some(&project));
    let a = Machine::new(&sandbox, "a");
    let init = a.cmd(["init", "--prefix", "of"]).cwd(&project).run();
    assert_eq!(init.returncode(), 0, "{}", init.stderr);
    let sync_git = a.store().join("sync.git");
    let sync_git_path = sync_git.to_str().unwrap().to_owned();
    let format = || {
        let args = [
            "--git-dir",
            &sync_git_path,
            "rev-parse",
            "--show-object-format",
        ];
        git(args, None).trim().to_owned()
    };
    assert_eq!(format(), "sha256");
    let config = sync_git.join("config");
    let text = std::fs::read_to_string(&config).unwrap();
    let lost: String = text
        .lines()
        .filter(|line| !line.trim().starts_with("repositoryformatversion"))
        .map(|line| format!("{line}\n"))
        .collect();
    assert_ne!(lost, text, "a config with a format version: {text}");
    std::fs::write(&config, lost).unwrap();
    assert_eq!(
        format(),
        "sha1",
        "git reads the config without its extensions"
    );
    let create = a.cmd(["create", "one", "--json"]).cwd(&project).run();
    assert_eq!(create.returncode(), 0, "{}", create.stderr);
    let sync = a.cmd(["sync", "--json"]).cwd(&project).run();
    assert_eq!(sync.returncode(), 0, "{}", sync.stderr);
    assert_eq!(
        format(),
        "sha256",
        "sync.git made again in the project's format"
    );
    let published = git(["ls-remote", origin_path, "refs/beads/journal"], None);
    assert!(!published.trim().is_empty(), "nothing published");
}
