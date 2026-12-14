use std::process::{Command, Stdio};

use super::Sandbox;

impl Drop for Sandbox {
    fn drop(&mut self) {
        if std::fs::remove_dir_all(&self.root).is_ok() {
            self.dir.disable_cleanup(true);
            return;
        }
        // Some tests leave read-only directories. TempDir retries after chmod.
        let _ = Command::new("chmod")
            .args(["-R", "u+w"])
            .arg(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn ordinary_cleanup_does_not_change_permissions_through_a_hard_link() {
        let outside = tempfile::tempdir().unwrap();
        let file = outside.path().join("object");
        fs::write(&file, "shared").unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o444)).unwrap();
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let root = sandbox.root().to_owned();
        fs::hard_link(&file, root.join("linked")).unwrap();
        drop(sandbox);
        assert!(!root.exists());
        assert!(fs::metadata(file).unwrap().permissions().readonly());
    }

    #[test]
    fn cleanup_removes_a_tree_left_read_only() {
        let sandbox = Sandbox::selecting("/bin/sh", None);
        let root = sandbox.root().to_owned();
        let store = root.join("store");
        fs::create_dir(&store).unwrap();
        fs::write(store.join("lock"), "").unwrap();
        fs::set_permissions(store, Permissions::from_mode(0o500)).unwrap();
        drop(sandbox);
        assert!(!root.exists());
    }
}
