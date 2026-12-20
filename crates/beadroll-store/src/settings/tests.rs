use beadroll_git::REPO_LOCATION_ENV;

use super::*;

fn settings(vars: &[(&str, &str)]) -> Result<Settings, Error> {
    Settings::from_process(
        vars.iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect(),
        Some(PathBuf::from("/w")),
        OsString::from("/srv/u/"),
        PathBuf::from("/tmp"),
        &|name| (name == "alice").then(|| OsString::from("/srv/alice//")),
    )
}

#[test]
fn the_store_root_follows_bead_home_rules() {
    let home = |vars: &[(&str, &str)]| settings(vars).unwrap().home();
    assert_eq!(
        home(&[]).unwrap(),
        Path::new("/srv/u/.local/state/beadroll")
    );
    assert_eq!(
        home(&[("BEAD_HOME", "")]).unwrap(),
        Path::new("/srv/u/.local/state/beadroll")
    );
    assert_eq!(
        home(&[("BEAD_HOME", "~/s//x/./")]).unwrap(),
        Path::new("/srv/u/s/x")
    );
    let refused = home(&[("BEAD_HOME", "rel")]).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "BEAD_HOME must be an absolute path, not 'rel': the store never lives in a checkout"
    );
    assert_eq!(
        home(&[("BEAD_HOME", "~x/y")]).unwrap_err().code().as_str(),
        "CONFIG"
    );
}

#[test]
fn a_clock_shifted_past_its_range_saturates() {
    assert_eq!(Clock::shifted(i128::MAX).now_ns(), i128::MAX);
}

#[test]
fn wall_clock_reads_leave_the_event_clock_untouched() {
    let s = settings(&[("BEAD_FAILPOINTS", "clock=at(123)")]).unwrap();
    s.clock.real_ms();
    let stamp = s.clock.real_utc_stamp();
    assert!(beadroll_core::time::parse_timestamp_nanos(&stamp).is_some());
    assert_eq!(s.failpoints.hits("clock"), 0);
    assert_eq!(s.clock.now_ns(), 123);
}

#[test]
fn numeric_settings_default_as_documented() {
    let s = settings(&[]).unwrap();
    assert_eq!(
        (
            s.rotate_bytes,
            s.net_timeout,
            s.repack_loose,
            s.repack_packs
        ),
        (262_144, Some(Duration::from_secs(45)), 1000, 40)
    );
}

#[test]
fn numeric_settings_accept_supported_syntax_and_refuse_the_rest() {
    let s = settings(&[
        ("BEAD_ROTATE_BYTES", " 10 "),
        ("BEAD_NET_TIMEOUT", "0.25"),
        ("BEAD_REPACK_LOOSE", ""),
    ])
    .unwrap();
    assert_eq!(
        (s.rotate_bytes, s.net_timeout, s.repack_loose),
        (10, Some(Duration::from_millis(250)), 1000)
    );
    let unlimited = settings(&[("BEAD_NET_TIMEOUT", "inf")]).unwrap();
    assert_eq!(unlimited.net_timeout, None);
    let none = settings(&[("BEAD_NET_TIMEOUT", "-1")]).unwrap();
    assert_eq!(none.net_timeout, Some(Duration::ZERO));
    let bad = settings(&[("BEAD_NET_TIMEOUT", "soon")]).unwrap_err();
    assert_eq!(bad.code().as_str(), "CONFIG");
    assert!(settings(&[("BEAD_REPACK_PACKS", "1.5")]).is_err());
    let wide = "9".repeat(60);
    let refused = settings(&[("BEAD_ROTATE_BYTES", wide.as_str())]).unwrap_err();
    assert_eq!(refused.code().as_str(), "CONFIG");
    let most = i128::MAX.to_string();
    let read = settings(&[("BEAD_ROTATE_BYTES", most.as_str())]).unwrap();
    assert_eq!(read.rotate_bytes, i128::MAX);
    assert!(settings(&[("BEAD_ROTATE_BYTES", " 1_0 ")]).is_err());
    assert_eq!(
        settings(&[("BEAD_ROTATE_BYTES", " +10 ")])
            .unwrap()
            .rotate_bytes,
        10
    );
}

#[test]
fn paths_normalize_separators_and_current_directory_components() {
    assert_eq!(normalize_path(OsStr::new("//a/./b//")), Path::new("//a/b"));
    assert_eq!(normalize_path(OsStr::new("///a")), Path::new("/a"));
    assert_eq!(
        join_path(Path::new("/r"), OsStr::new("./x/")),
        Path::new("/r/x")
    );
    assert_eq!(
        join_path(Path::new("/r"), OsStr::new("/abs")),
        Path::new("/abs")
    );
    assert_eq!(expand_user(OsStr::new("~"), OsStr::new(""), &|_| None), "/");
}

#[test]
fn detached_settings_strip_repo_env_keep_git_config_and_isolate_sha256_checkouts() {
    let dir = tempfile::tempdir().unwrap();
    let sha256_repo = dir.path().join("sha256");
    std::fs::create_dir_all(&sha256_repo).unwrap();
    let mut base_vars: BTreeMap<OsString, OsString> = [
        ("GIT_DIR", "/bad/git"),
        ("GIT_WORK_TREE", "/bad/wt"),
        ("GIT_CONFIG", "/legacy/config"),
        ("HOME", "rel-home"),
        ("GIT_CONFIG_GLOBAL", "configs/global.gitconfig"),
        ("GIT_CONFIG_SYSTEM", "./system.gitconfig"),
        ("XDG_CONFIG_HOME", "xdg/config"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_PARAMETERS", "'user.name=alice'"),
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "x.y"),
        ("GIT_CONFIG_VALUE_0", "z"),
    ]
    .into_iter()
    .map(|(k, v)| (OsString::from(k), OsString::from(v)))
    .collect();
    base_vars.insert(
        OsString::from("PATH"),
        std::env::var_os("PATH").unwrap_or_default(),
    );
    base_vars.insert(
        OsString::from("BEAD_HOME"),
        dir.path().join("home").into_os_string(),
    );
    let mut orig = Settings::from_process(
        base_vars,
        Some(sha256_repo.clone()),
        dir.path().as_os_str().to_owned(),
        dir.path().to_path_buf(),
        &|_| None,
    )
    .unwrap();
    orig.os_login = Some("georg".to_owned());

    let init_env = Env::new(
        [
            (
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            ),
            (OsString::from("HOME"), dir.path().as_os_str().to_owned()),
        ],
        Some(sha256_repo.clone()),
        dir.path().to_path_buf(),
    )
    .unwrap();
    init_env
        .git(["init", "-q", "-b", "main", "--object-format=sha256"])
        .check()
        .unwrap();

    let detached = orig.detached().unwrap();
    assert_eq!(detached.cwd, Path::new("/"));
    assert_eq!(detached.git.dir(), Some(Path::new("/")));
    assert_eq!(detached.os_login.as_deref(), Some("georg"));
    for stripped in REPO_LOCATION_ENV {
        assert_eq!(detached.git.var(stripped), None, "{stripped}");
    }
    assert_eq!(detached.git.var("GIT_CONFIG"), None);
    for (key, expected) in [
        ("HOME", sha256_repo.join("rel-home").into_os_string()),
        (
            "GIT_CONFIG_GLOBAL",
            sha256_repo
                .join("configs/global.gitconfig")
                .into_os_string(),
        ),
        (
            "GIT_CONFIG_SYSTEM",
            sha256_repo.join("system.gitconfig").into_os_string(),
        ),
        (
            "XDG_CONFIG_HOME",
            sha256_repo.join("xdg/config").into_os_string(),
        ),
        ("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
        ("GIT_CONFIG_PARAMETERS", OsString::from("'user.name=alice'")),
        ("GIT_CONFIG_COUNT", OsString::from("1")),
    ] {
        assert_eq!(detached.git.var(key), Some(expected.as_os_str()), "{key}");
    }
    assert_eq!(detached.toplevel().unwrap(), None);
    assert_eq!(crate::place::object_format(&detached).unwrap(), None);
}

#[test]
fn detached_board_sync_env_uses_sha1_bare_repo_from_inside_sha256_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let sha256_repo = dir.path().join("sha256");
    std::fs::create_dir_all(&sha256_repo).unwrap();
    let vars = BTreeMap::from([
        (
            OsString::from("PATH"),
            std::env::var_os("PATH").unwrap_or_default(),
        ),
        (OsString::from("HOME"), dir.path().as_os_str().to_owned()),
    ]);
    let orig = Settings::from_process(
        vars,
        Some(sha256_repo),
        dir.path().as_os_str().to_owned(),
        dir.path().to_path_buf(),
        &|_| None,
    )
    .unwrap();
    orig.git
        .git(["init", "-q", "-b", "main", "--object-format=sha256"])
        .check()
        .unwrap();
    let sha1_bare = dir.path().join("board-sha1.git");
    orig.git
        .git(["init", "-q", "--bare", sha1_bare.to_str().unwrap()])
        .check()
        .unwrap();
    let detached = orig.detached().unwrap();
    let sync_env = beadroll_git::board_sync_env(
        &detached.git,
        &sha1_bare,
        None,
        beadroll_git::SshDefault::PreserveConfig,
        &[],
    )
    .unwrap();
    assert_eq!(
        sync_env
            .git(["rev-parse", "--show-object-format"])
            .check()
            .unwrap()
            .stdout_text(),
        "sha1"
    );
}

#[test]
fn detached_settings_preserve_empty_config_vars_and_reject_relative_without_absolute_cwd() {
    let empty_global = settings(&[("GIT_CONFIG_GLOBAL", ""), ("XDG_CONFIG_HOME", "")]).unwrap();
    let empty_detached = empty_global.detached().unwrap();
    assert_eq!(
        empty_detached.git.var("GIT_CONFIG_GLOBAL"),
        Some(OsStr::new(""))
    );
    assert_eq!(
        empty_detached.git.var("XDG_CONFIG_HOME"),
        Some(OsStr::new(""))
    );
    for key in [
        "HOME",
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_SYSTEM",
        "XDG_CONFIG_HOME",
    ] {
        let no_cwd = Settings::from_process(
            BTreeMap::from([(OsString::from(key), OsString::from("rel/cfg"))]),
            None,
            OsString::from("/srv/u"),
            PathBuf::from("/tmp"),
            &|_| None,
        )
        .unwrap();
        let err = no_cwd.detached().unwrap_err();
        assert_eq!(err.code().as_str(), "CONFIG", "{key}: {err}");
    }

    // Relative user_home without BEAD_HOME is also anchored so detached.home() stays absolute.
    let rel_home = Settings::from_process(
        BTreeMap::from([(OsString::from("HOME"), OsString::from("rel-home"))]),
        Some(PathBuf::from("/w")),
        OsString::from("rel-home"),
        PathBuf::from("/tmp"),
        &|_| None,
    )
    .unwrap();
    let detached_rel_home = rel_home.detached().unwrap();
    assert_eq!(
        detached_rel_home.home().unwrap(),
        Path::new("/w/rel-home/.local/state/beadroll")
    );
}

#[test]
fn resolve_os_login_is_lazy_and_follows_explicit_logname_user_lookup_order() {
    fn fail_if_called() -> Option<String> {
        panic!("lazy os_login lookup must not run until needed")
    }
    fn from_uid() -> Option<String> {
        Some("from-uid".to_owned())
    }

    let s = settings(&[("LOGNAME", "from-logname"), ("USER", "from-user")])
        .unwrap()
        .with_os_login_lookup(fail_if_called);
    assert_eq!(s.resolve_os_login().as_deref(), Some("from-logname"));

    let mut with_explicit = s;
    with_explicit.os_login = Some("explicit".to_owned());
    assert_eq!(
        with_explicit.resolve_os_login().as_deref(),
        Some("explicit")
    );

    let user_only = settings(&[("LOGNAME", ""), ("USER", "from-user")])
        .unwrap()
        .with_os_login_lookup(fail_if_called);
    assert_eq!(user_only.resolve_os_login().as_deref(), Some("from-user"));

    let fallback = settings(&[]).unwrap().with_os_login_lookup(from_uid);
    assert_eq!(fallback.resolve_os_login().as_deref(), Some("from-uid"));
    assert_eq!(
        fallback.detached().unwrap().resolve_os_login().as_deref(),
        Some("from-uid")
    );
}
