use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use beadroll_git::normalize_remote;

fn identity(url: &str) -> OsString {
    normalize_remote(OsStr::new(url), Path::new("/"))
}

#[test]
fn spellings_of_one_remote_share_an_id_and_ports_separate() {
    for url in [
        "git@github.com:Org/Repo.git",
        "ssh://git@github.com/org/repo",
        "https://github.com/org/repo.git/",
        "https://alice@GitHub.com/org/repo",
        "git://github.com/org/repo.git",
        "git+ssh://git@github.com/org/repo",
        "https://github.com/org/repo",
        "ssh://git@github.com/org/repo.git",
    ] {
        assert_eq!(identity(url), "github.com/org/repo", "{url}");
    }
    let ports = [
        "ssh://git@host.example/org/repo",
        "ssh://git@host.example:2222/org/repo",
        "https://host.example:8443/org/repo",
    ];
    assert_eq!(
        ports
            .map(identity)
            .into_iter()
            .collect::<BTreeSet<_>>()
            .len(),
        3
    );
}
