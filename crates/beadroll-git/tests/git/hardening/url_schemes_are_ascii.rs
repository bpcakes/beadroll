use std::ffi::OsStr;
use std::path::Path;

use beadroll_git::normalize_remote;

use super::stripped_url;

#[test]
fn a_scheme_is_ascii_whatever_case_folding_would_allow() {
    let norm = |u: &str| normalize_remote(OsStr::new(u), Path::new("/"));
    assert_eq!(norm("HTTPS://Host/X.git"), "host/x");
    assert_eq!(
        stripped_url("HTTPS://user:secret@host/x"),
        ("HTTPS://host/x".into(), true)
    );
    assert_eq!(norm("http\u{17f}://host/x"), "http\u{17f}://host/x");
    for url in ["http\u{17f}://user@host/x", "\u{212a}eep://user@host/x"] {
        assert_eq!(stripped_url(url), (url.into(), false), "{url}");
    }
}
