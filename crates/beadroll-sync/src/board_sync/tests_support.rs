use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use beadroll_core::board::{
    BOARD_KIND_CURRENT, BoardOp, DEFAULT_BOARD_PREFIX, DEFAULT_BOARD_REF, DEFAULT_THREAD_KIND,
    MessageAwaitDelta,
};
use beadroll_core::id::EventId;
use beadroll_git::{Deadline, Env, ObjectFormat, Oid};
use beadroll_store::{
    BoardBinding, BoardStore, ForceMode, PublishedState, SetDefault, Settings, UncertainPush,
    hex_token,
};
use beadroll_test_support::git_command;

use super::{
    BoardInitOutcome, BoardInitRequest, BoardJoinOutcome, BoardJoinRequest, init_board, join_board,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

pub(crate) struct TestDir(PathBuf);

pub(crate) struct BoardSetup {
    pub(crate) remote: PathBuf,
    pub(crate) checkout: PathBuf,
    pub(crate) home: PathBuf,
    pub(super) settings: Arc<Settings>,
}

impl BoardSetup {
    fn new(remote: PathBuf, checkout: PathBuf, home: PathBuf) -> Self {
        let settings = detached_settings(&home, &checkout, None);
        Self {
            remote,
            checkout,
            home,
            settings,
        }
    }

    pub(crate) fn init(&self) -> BoardInitOutcome {
        init_board(
            Arc::clone(&self.settings),
            default_init_req(&self.remote, &self.checkout),
        )
        .unwrap()
    }

    pub(crate) fn join(&self, settings: Arc<Settings>) -> BoardJoinOutcome {
        join_board(settings, default_join_req(&self.remote, &self.checkout)).unwrap()
    }

    pub(crate) fn join_home(&self, home: &Path) -> BoardJoinOutcome {
        self.join(detached_settings(home, &self.checkout, None))
    }

    pub(crate) fn with_failpoints(&self, failpoints: &str) -> Arc<Settings> {
        detached_settings(&self.home, &self.checkout, Some(failpoints))
    }
}

impl TestDir {
    pub(crate) fn new() -> Self {
        let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "beadroll-board-sync-{}-{seq}-{}",
            std::process::id(),
            hex_token(8)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    fn board_setup(&self, home_name: &str) -> BoardSetup {
        let checkout = init_sha1_checkout(self.path());
        let remote = init_remote(self.path(), "origin", ObjectFormat::Sha1);
        BoardSetup::new(remote, checkout, self.path().join(home_name))
    }

    pub(super) fn init_board(&self) -> (BoardInitOutcome, BoardSetup) {
        let setup = self.board_setup("home");
        (setup.init(), setup)
    }

    pub(crate) fn peer_home(&self) -> PathBuf {
        self.path().join("home-b")
    }

    pub(super) fn init_board_pair(&self) -> (BoardInitOutcome, BoardJoinOutcome, BoardSetup) {
        let setup = self.board_setup("home-a");
        let peer = detached_settings(&self.peer_home(), &setup.checkout, None);
        let init = setup.init();
        let joined = setup.join(peer);
        (init, joined, setup)
    }

    pub(crate) fn tx_board_setup(&self, home_name: &str) -> BoardSetup {
        let remote = init_remote(self.path(), "origin", ObjectFormat::Sha1);
        let checkout = init_sha1_checkout(self.path());
        BoardSetup::new(remote, checkout, self.path().join(home_name))
    }

    pub(crate) fn init_tx_board(&self) -> (BoardInitOutcome, BoardSetup) {
        let setup = self.tx_board_setup("home");
        (setup.init(), setup)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub(crate) fn detached_settings(
    home: &Path,
    checkout: &Path,
    failpoints: Option<&str>,
) -> Arc<Settings> {
    let mut vars: BTreeMap<OsString, OsString> = std::env::vars_os()
        .filter(|(k, _)| {
            !k.to_str()
                .is_some_and(|name| name.starts_with("GIT_") || name.starts_with("BEAD_"))
        })
        .collect();
    vars.insert(OsString::from("BEAD_HOME"), home.as_os_str().to_owned());
    vars.insert(
        OsString::from("GIT_CONFIG_GLOBAL"),
        OsString::from("/dev/null"),
    );
    vars.insert(OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1"));
    if let Some(fp) = failpoints {
        vars.insert(OsString::from("BEAD_FAILPOINTS"), OsString::from(fp));
    }
    let base = Settings::from_process(
        vars,
        Some(checkout.to_path_buf()),
        home.as_os_str().to_owned(),
        std::env::temp_dir(),
        &|_| None,
    )
    .unwrap();
    Arc::new(base.detached().unwrap())
}

pub(crate) fn init_remote(dir: &Path, name: &str, format: ObjectFormat) -> PathBuf {
    let remote = dir.join(format!("{name}-{}.git", format.as_str()));
    let env = Env::new(
        [
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (
                OsString::from("GIT_CONFIG_GLOBAL"),
                OsString::from("/dev/null"),
            ),
            (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
        ],
        Some(PathBuf::from("/")),
        std::env::temp_dir(),
    )
    .unwrap();
    let out = env
        .git([
            "init",
            "--quiet",
            "--bare",
            "--template=",
            &format!("--object-format={format}"),
            remote.to_str().unwrap(),
        ])
        .run()
        .unwrap();
    assert!(
        out.success(),
        "git init failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    remote
}

pub(crate) fn init_sha1_checkout(dir: &Path) -> PathBuf {
    let checkout = dir.join("sha1-checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    let env = Env::new(
        [
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (
                OsString::from("GIT_CONFIG_GLOBAL"),
                OsString::from("/dev/null"),
            ),
            (OsString::from("GIT_CONFIG_NOSYSTEM"), OsString::from("1")),
        ],
        Some(checkout.clone()),
        std::env::temp_dir(),
    )
    .unwrap();
    let out = env
        .git([
            "init",
            "--quiet",
            "--object-format=sha1",
            checkout.to_str().unwrap(),
        ])
        .run()
        .unwrap();
    assert!(out.success());
    checkout
}

pub(super) fn make_fifo(path: &Path) {
    let status = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(status.success(), "mkfifo failed for {}", path.display());
}

pub(super) fn append_line(store: &BoardStore, line: &str) -> PathBuf {
    let replica = store.initial_binding().replica;
    let seg = store
        .dir()
        .join("events")
        .join(replica.as_str())
        .join("000001.jsonl");
    std::fs::create_dir_all(seg.parent().unwrap()).unwrap();
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&seg)
        .unwrap();
    file.write_all(line.as_bytes()).unwrap();
    file.write_all(b"\n").unwrap();
    seg
}

pub(crate) fn default_init_req(remote: &Path, cwd: &Path) -> BoardInitRequest {
    BoardInitRequest {
        remote: remote.to_str().unwrap().to_owned(),
        caller_cwd: cwd.to_path_buf(),
        alias: Some("company".to_owned()),
        alias_handle: Some("georg".to_owned()),
        prefix: DEFAULT_BOARD_PREFIX.to_owned(),
        ref_name: DEFAULT_BOARD_REF.to_owned(),
        kind: BOARD_KIND_CURRENT.to_owned(),
        object_format: None,
        ssh_command: None,
        set_default: SetDefault::MakeDefaultIfFirst,
        lock_deadline: Deadline::Never,
    }
}

pub(crate) fn default_join_req(remote: &Path, cwd: &Path) -> BoardJoinRequest {
    BoardJoinRequest {
        remote: remote.to_str().unwrap().to_owned(),
        caller_cwd: cwd.to_path_buf(),
        alias: Some("company".to_owned()),
        alias_handle: None,
        ref_name: DEFAULT_BOARD_REF.to_owned(),
        expected_kind: BOARD_KIND_CURRENT.to_owned(),
        ssh_command: None,
        set_default: SetDefault::MakeDefaultIfFirst,
        force: ForceMode::Safe,
        lock_deadline: Deadline::Never,
    }
}

pub(crate) fn remote_tip(remote: &Path, ref_name: &str) -> Option<Oid> {
    let out = git_command()
        .arg("--git-dir")
        .arg(remote)
        .args(["rev-parse", "--verify", "--quiet", ref_name])
        .output()
        .unwrap();
    if !out.status.success() {
        return None;
    }
    Oid::parse(String::from_utf8_lossy(&out.stdout).trim())
}

pub(crate) fn open_op(channel: &str, body: &str) -> BoardOp {
    BoardOp::ThreadOpen {
        channel: channel.to_owned(),
        body: body.to_owned(),
        kind: DEFAULT_THREAD_KIND.to_owned(),
        awaiting: Vec::new(),
    }
}

pub(crate) fn reply_op(thread_uid: EventId, body: &str, reply_to: Option<EventId>) -> BoardOp {
    BoardOp::MessageAdd {
        thread_uid,
        body: body.to_owned(),
        reply_to,
        await_delta: MessageAwaitDelta::default(),
    }
}

pub(super) fn write_synthetic_uncertain(
    store: &BoardStore,
    binding: &BoardBinding,
    fetched_tip: Oid,
    commit_oid: Oid,
) {
    let ws_lock = store.lock_ws(Deadline::Never, None).unwrap();
    ws_lock
        .write_uncertain_push(&UncertainPush {
            binding_epoch: binding.binding_epoch,
            endpoint: binding.endpoint.clone(),
            fetched_tip: Some(fetched_tip),
            commit_oid,
            commit_published: PublishedState::empty_for(binding),
        })
        .unwrap();
}
