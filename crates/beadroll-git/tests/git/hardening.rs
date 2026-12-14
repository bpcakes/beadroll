use std::ffi::OsStr;

use beadroll_git::without_password;

mod normalize_remote;
mod password_shapes_follow_git;
mod run_git_timeout_hygiene;
mod url_schemes_are_ascii;

fn stripped_url(url: &str) -> (String, bool) {
    let (out, dropped) = without_password(OsStr::new(url));
    (out.into_string().unwrap(), dropped)
}
