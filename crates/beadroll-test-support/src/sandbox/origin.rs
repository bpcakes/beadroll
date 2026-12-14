use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;

use super::{Machine, Sandbox, git, git_command, plumbing, printed};
use crate::path_text;

impl Sandbox {
    pub(super) fn seed_origin(&self) {
        let seed = b"commit refs/heads/main
committer t <t@example.invalid> now
data <<END
init
END
M 100644 inline README.md
data <<END
example project
END

done
";
        self.origin_plumbing(
            &["fast-import", "--quiet", "--date-format=now", "--done"],
            Some(seed),
        );
    }

    pub fn origin_git<I, S>(&self, args: I) -> String
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let at = [OsStr::new("--git-dir"), self.origin.as_os_str()];
        git(
            at.into_iter()
                .map(OsStr::to_owned)
                .chain(args.into_iter().map(|a| a.as_ref().to_owned())),
            None,
        )
    }

    pub fn origin_plumbing(&self, args: &[&str], input: Option<&[u8]>) -> String {
        printed(plumbing(
            &self.origin,
            args,
            input,
            "t",
            "t@example.invalid",
        ))
    }

    pub fn origin_bytes(&self, args: &[&str]) -> Vec<u8> {
        plumbing(&self.origin, args, None, "t", "t@example.invalid")
    }

    /// Returns the published bytes corresponding to a local store file.
    pub fn published_bytes(&self, machine: &Machine, file: &Path) -> Vec<u8> {
        let path = file
            .strip_prefix(machine.store())
            .expect("a file in the store");
        self.origin_bytes(&["show", &format!("refs/beads/journal:{}", path_text(path))])
    }

    pub fn journal_tip(&self) -> String {
        self.remote_journal().expect("a remote journal")
    }

    pub fn remote_journal(&self) -> Option<String> {
        let output = git_command()
            .arg("--git-dir")
            .arg(&self.origin)
            .args(["rev-parse", "--verify", "--quiet", "refs/beads/journal"])
            .stdin(Stdio::null())
            .output()
            .expect("git starts");
        match output.status.code() {
            Some(0) => Some(
                String::from_utf8(output.stdout)
                    .expect("a commit id")
                    .trim()
                    .to_owned(),
            ),
            Some(1) if output.stdout.is_empty() => None,
            _ => panic!(
                "git rev-parse refs/beads/journal on the remote failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            ),
        }
    }

    pub fn origin_blob(&self, bytes: &[u8]) -> String {
        self.origin_plumbing(&["hash-object", "-w", "--stdin"], Some(bytes))
    }

    pub fn origin_tree(&self, listing: &str) -> String {
        self.origin_plumbing(&["mktree"], Some(listing.as_bytes()))
    }

    pub fn literal_tree(&self, bytes: &[u8]) -> String {
        self.origin_plumbing(
            &["hash-object", "-t", "tree", "--literally", "-w", "--stdin"],
            Some(bytes),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_clone_starts_on_main_with_the_example_project() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let checkout = sandbox.clone("work", None);
        assert_eq!(git(["branch", "--show-current"], Some(&checkout)), "main\n");
        assert_eq!(
            git(["log", "--format=%an <%ae> %s"], Some(&checkout)),
            "t <t@example.invalid> init\n"
        );
        assert_eq!(
            std::fs::read(checkout.join("README.md")).unwrap(),
            b"example project\n"
        );
        assert_eq!(git(["status", "--porcelain"], Some(&checkout)), "");
        assert_eq!(sandbox.remote_journal(), None);
    }
}
