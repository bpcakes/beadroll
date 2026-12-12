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
    assert_eq!(strip_text_bytes(b""), b"");
    assert_eq!(strip_text_bytes("\u{1c}\u{3000}".as_bytes()), b"");
    assert_eq!(strip_text_bytes(b" \xff \xe2\x82"), b"\xff \xe2\x82");
    assert_eq!(strip_text_bytes(b"\xc2\xa0\xff\xc2\xa0"), b"\xff");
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
    assert_eq!(
        show("git@host.example:team/@scope/project.git"),
        Some((
            "git@host.example:team/@scope/project.git".into(),
            Redaction::Clean
        ))
    );
    assert_eq!(
        show("git@host.example:@scope/project.git"),
        Some((
            "git@host.example:@scope/project.git".into(),
            Redaction::Clean
        ))
    );
    assert_eq!(
        show("host.example:/team/@scope/project.git"),
        Some((
            "host.example:/team/@scope/project.git".into(),
            Redaction::Clean
        ))
    );
    assert_eq!(
        show("host.example:/@scope/project.git"),
        Some(("host.example:/@scope/project.git".into(), Redaction::Clean))
    );
    for unsafe_url in [
        " https://user:secret@example.invalid/org/repo.git",
        "https://user:secret@example.invalid/org/repo.git ",
        "https:/demo:secret@example.invalid/org/repo.git",
        "http:/token@example.invalid/project.git",
        "ssh:/user:pass@example.invalid/project.git",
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
fn redact_urls_in_text_strips_credentials_and_preserves_clean_text() {
    assert_eq!(
        display_remote_text(OsStr::new(
            "https://example.invalid/org/repo.git?access_token=SECRET"
        )),
        "https://example.invalid/org/repo.git"
    );
    assert_eq!(
        display_remote_text(OsStr::new("https:/token@example.invalid/org/repo.git")),
        "<remote>"
    );

    let git_err = "fatal: unable to access \
                   'https://example.invalid/repo.git?access_token=SECRET/': Could not resolve host";
    let redacted = redact_urls_in_text(git_err);
    assert!(!redacted.contains("SECRET"), "{redacted}");
    assert_eq!(
        redacted,
        "fatal: unable to access 'https://example.invalid/repo.git': Could not resolve host"
    );

    let userinfo = "failed fetching https://user:PASS@example.invalid/repo.git?token=TOK: denied";
    let redacted = redact_urls_in_text(userinfo);
    assert!(
        !redacted.contains("PASS") && !redacted.contains("TOK"),
        "{redacted}"
    );
    assert_eq!(
        redacted,
        "failed fetching https://example.invalid/repo.git: denied"
    );

    let malformed = "failed https:/token@example.invalid/repo.git and user:pw@host:org/repo.git";
    let redacted = redact_urls_in_text(malformed);
    assert!(
        !redacted.contains("token") && !redacted.contains("pw"),
        "{redacted}"
    );
    assert_eq!(redacted, "failed <remote> and <remote>");

    let clean =
        "actor codex:thr-1@aa000001 synced https://example.invalid/repo.git as bead@localhost";
    assert_eq!(redact_urls_in_text(clean), clean);

    let ipv6_query = "fatal: unable to access \
                      'https://[::1]:8443/repo.git?access_token=IPV6SECRET/': Connection refused";
    let redacted = redact_urls_in_text(ipv6_query);
    assert!(!redacted.contains("IPV6SECRET"), "{redacted}");
    assert_eq!(
        redacted,
        "fatal: unable to access 'https://[::1]:8443/repo.git': Connection refused"
    );

    let ipv6_userinfo = "failed https://user:PASS@[2001:db8::1]:8443/repo.git?token=TOK and \
         [https://[::1]:8443/repo.git?token=WRAPPED]:";
    let redacted = redact_urls_in_text(ipv6_userinfo);
    assert!(
        !redacted.contains("PASS") && !redacted.contains("TOK") && !redacted.contains("WRAPPED"),
        "{redacted}"
    );
    assert_eq!(
        redacted,
        "failed https://[2001:db8::1]:8443/repo.git and [https://[::1]:8443/repo.git]:"
    );

    let rejected = "! [remote rejected] refs/beads/journal -> refs/beads/journal";
    assert_eq!(redact_urls_in_text(rejected), rejected);
}
