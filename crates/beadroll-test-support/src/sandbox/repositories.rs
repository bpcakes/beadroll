use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

use super::{Sandbox, git};

impl Sandbox {
    pub fn bare(&self, name: impl AsRef<Path>) -> PathBuf {
        let path = self.root.join(name);
        let template = tempfile::tempdir_in(&self.root).expect("a Git template");
        fs::create_dir(template.path().join("hooks")).expect("the remote hooks directory");
        fs::write(
            template.path().join("config"),
            "[receive]\n\tautogc = false\n",
        )
        .expect("disable auto GC on receive");
        let init = ["init", "-q", "--bare", "-b", "main", "--template"].map(OsStr::new);
        git(
            init.into_iter()
                .chain([template.path().as_os_str(), path.as_os_str()]),
            None,
        );
        path
    }

    pub fn clone(&self, name: &str, origin: Option<&Path>) -> PathBuf {
        let path = self.root.join(name);
        let from = origin.unwrap_or(&self.origin);
        let args = ["clone", "-q", "--template="].map(OsStr::new);
        git(
            args.into_iter().chain([from.as_os_str(), path.as_os_str()]),
            None,
        );
        fs::create_dir_all(path.join(".git/hooks")).expect("the checkout hooks directory");
        path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_repositories_have_empty_hook_directories_and_no_auto_gc_on_receive() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let checkout = sandbox.clone("checkout", None);
        for repo in [sandbox.origin().to_owned(), checkout.join(".git")] {
            assert_eq!(fs::read_dir(repo.join("hooks")).unwrap().count(), 0);
        }
        assert_eq!(
            sandbox.origin_git(["config", "--bool", "receive.autogc"]),
            "false\n"
        );
    }
}
