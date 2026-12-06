use super::*;

fn wp(url: &str) -> (String, bool) {
    let (out, dropped) = without_password(OsStr::new(url));
    (out.into_string().unwrap(), dropped)
}

fn norm(url: &str) -> String {
    normalize_remote(OsStr::new(url), Path::new("/nonexistent-cwd"))
        .into_string()
        .unwrap()
}

#[test]
fn a_file_url_normalises_as_its_path() {
    assert_eq!(
        norm("file:///nonexistent-root/w/Origin.git"),
        norm("/nonexistent-root/w/Origin.git")
    );
    assert_eq!(norm("file:///nonexistent-root/x/"), "/nonexistent-root/x");
}

#[test]
fn a_missing_absolute_path_resolves_as_an_existing_one() {
    assert_eq!(
        norm("/nonexistent-root/w/../Origin.git"),
        "/nonexistent-root/origin"
    );
    assert_eq!(norm("/nonexistent-root/./x.git/"), "/nonexistent-root/x");
}

#[test]
fn passwords_go_and_users_stay_as_git_reads_them() {
    assert_eq!(
        wp("ext::ssh://git:secret@host/x"),
        ("ext::ssh://git@host/x".into(), true)
    );
    assert_eq!(wp("a::b::c://u:p@h/x"), ("a::b::c://u:p@h/x".into(), false));
    assert_eq!(
        wp("ssh://user:pass/word@host/x"),
        ("ssh://user@host/x".into(), true)
    );
    assert_eq!(wp("ssh://u@h/a@b"), ("ssh://u@h/a@b".into(), false));
    assert_eq!(wp("https://h/a@b"), ("https://h/a@b".into(), false));
    assert_eq!(wp("https://[::1]x/a@b"), ("https://b".into(), true));
}

#[test]
fn normalising_strips_lowers_and_reads_scp() {
    assert_eq!(norm("  Host:Org/Repo.git/ \n"), "host/org/repo");
    assert_eq!(norm("host:2222/x"), "host:2222/x");
    assert_eq!(norm("x.git\n"), "x");
    assert_eq!(norm("ΑΣ"), "ας");
}

#[test]
fn local_paths_are_told_apart_from_urls() {
    for local in ["/srv/x", "x", "./a:b", "a/b:c"] {
        assert!(is_local_path(OsStr::new(local)), "{local}");
    }
    for url in ["ssh://h/x", "ext::x", "host:path", "u@host:path", "a:"] {
        assert!(!is_local_path(OsStr::new(url)), "{url}");
    }
}

#[test]
fn bytes_that_are_not_text_survive_strip_and_lower() {
    assert_eq!(strip_text_bytes(b" \xff A \xfe "), b"\xff A \xfe");
    assert_eq!(lowercase_text_bytes(b"A\xffB\xce\xa3"), b"a\xffb\xcf\x82");
}

#[test]
fn safe_display_remote_redacts_urls_and_withholds_unparsed_credentials() {
    let show = |url: &str| {
        safe_display_remote(OsStr::new(url))
            .map(|safe| (String::from_utf8(safe.bytes).unwrap(), safe.redaction))
    };
    assert_eq!(
        show("https://example.invalid/org/repo.git?token=base64/secret"),
        Some((
            "https://example.invalid/org/repo.git".into(),
            Redaction::Omitted
        ))
    );
    assert_eq!(
        show("https://user:pass@example.invalid/org/repo.git"),
        Some((
            "https://example.invalid/org/repo.git".into(),
            Redaction::Omitted
        ))
    );
    assert_eq!(
        show("ssh://git:pass@example.invalid/org/repo.git"),
        Some((
            "ssh://git@example.invalid/org/repo.git".into(),
            Redaction::Omitted
        ))
    );
    assert_eq!(
        show("file:///tmp/repo#7"),
        Some(("file:///tmp/repo#7".into(), Redaction::Clean))
    );
    assert_eq!(
        show("/tmp/repo#7"),
        Some(("/tmp/repo#7".into(), Redaction::Clean))
    );
    assert_eq!(
        show("git@host.example:org/repo.git"),
        Some(("git@host.example:org/repo.git".into(), Redaction::Clean))
    );
    for unsafe_url in [
        " https://user:secret@example.invalid/org/repo.git",
        "https://user:secret@example.invalid/org/repo.git ",
        "https:/demo:secret@example.invalid/org/repo.git",
        "bad https://user:pass/word@example.invalid/org/repo.git",
        "a::b::https://token@example.invalid/org/repo.git",
        "user:secret@host.example:org/repo.git",
        "example.invalid/org/repo.git?access_token=secret",
        "https:/example.invalid/org/repo.git?bare_secret",
    ] {
        assert_eq!(show(unsafe_url), None, "{unsafe_url}");
    }
}

#[test]
fn file_url_paths_follow_git_percent_decoding_and_round_trip_percent() {
    assert_eq!(
        file_url_path(OsStr::new("file:///tmp/a%20b.git")),
        Some(OsString::from("/tmp/a b.git"))
    );
    assert_eq!(
        file_url_path(OsStr::new("file://localhost/tmp/a%2520b.git")),
        Some(OsString::from("/tmp/a%20b.git"))
    );
    assert_eq!(
        as_file_url(OsStr::new("/tmp/a%20b.git")),
        OsString::from("file:///tmp/a%2520b.git")
    );
    assert_eq!(file_url_path(OsStr::new("FILE:///tmp/a.git")), None);
    assert_eq!(file_url_path(OsStr::new("file:///tmp/a%00b.git")), None);
    assert_eq!(file_url_path(OsStr::new("https://example.com/a.git")), None);
}
