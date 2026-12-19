use std::ffi::OsStr;
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use rustix::fs::{AtFlags, FileType};
use rustix::io::Errno;
use rustix::process::{Pid, test_kill_process};

use super::directory::parent_of;

pub(crate) fn remove(paths: &[&Path]) {
    for (dir, targets) in targets_by_dir(paths) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let abandoned = (targets.iter())
                .any(|target| writer_of(&name, target).is_some_and(|pid| !running(pid)));
            if abandoned {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

fn targets_by_dir<'a>(paths: &[&'a Path]) -> Vec<(&'a Path, Vec<&'a OsStr>)> {
    let mut groups: Vec<(&'a Path, Vec<&'a OsStr>)> = Vec::new();
    for path in paths {
        let Some(target) = path.file_name() else {
            continue;
        };
        let dir = parent_of(path);
        if let Some((_, targets)) = groups.iter_mut().find(|(listed, _)| *listed == dir) {
            targets.push(target);
        } else {
            groups.push((dir, vec![target]));
        }
    }
    groups
}

fn writer_of(name: &OsStr, target: &OsStr) -> Option<Pid> {
    let (stem, pid, sequence) = temporary_writer(name)?;
    (stem == target && sequence.is_none()).then_some(pid)
}

pub(crate) fn sequence(text: &str) -> Option<u64> {
    let n: u64 = text.parse().ok()?;
    (n > 0 && n.to_string() == text).then_some(n)
}

fn temporary_writer(name: &OsStr) -> Option<(&OsStr, Pid, Option<u64>)> {
    let mut parts = name
        .as_bytes()
        .strip_prefix(b".")?
        .strip_suffix(b".tmp")?
        .rsplitn(2, |&b| b == b'.');
    let writer = std::str::from_utf8(parts.next()?).ok()?;
    let target = OsStr::from_bytes(parts.next()?);
    let (digits, sequence) = match writer.split_once('-') {
        Some((digits, seq)) => (digits, Some(sequence(seq)?)),
        None => (writer, None),
    };
    let pid: u32 = digits.parse().ok()?;
    if pid.to_string() != digits {
        return None;
    }
    Some((target, Pid::from_raw(i32::try_from(pid).ok()?)?, sequence))
}

pub(crate) fn remove_at(
    dir: &OwnedFd,
    name: &str,
    known_target: impl FnOnce(&str) -> bool,
) -> bool {
    let Some((target, pid, _)) = temporary_writer(OsStr::new(name)) else {
        return false;
    };
    target.to_str().is_some_and(known_target)
        && !running(pid)
        && rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile)
        && rustix::fs::unlinkat(dir, name, AtFlags::empty()).is_ok()
}

fn running(pid: Pid) -> bool {
    test_kill_process(pid) != Err(Errno::SRCH)
}

#[cfg(test)]
pub(crate) mod testing {
    use std::process::{Child, Command, Stdio};

    pub(crate) fn process() -> Child {
        Command::new("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    pub(crate) fn ended(mut child: Child) -> u32 {
        drop(child.stdin.take());
        child.wait().unwrap();
        child.id()
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{ended, process};
    use super::*;
    use crate::fs::dir_entries;

    fn names(dir: &Path) -> Vec<String> {
        (dir_entries(dir).unwrap().iter())
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn a_sweep_removes_what_writers_that_died_left_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let caches = [
            dir.path().join("projection"),
            dir.path().join("projection-texts"),
        ];
        let running = process();
        let dead = ended(process());
        let live = running.id();
        let kept = [
            format!(".projection-texts.{live}.tmp"),
            format!(".projection.{live}.tmp"),
            format!(".projection-texts.0{dead}.tmp"),
            format!(".projection-texts.+{dead}.tmp"),
            format!(".projection-texts.{dead}.tmp.old"),
            format!(".meta.json.{dead}.tmp"),
            format!("projection-texts.{dead}.tmp"),
            ".projection-texts.x.tmp".to_owned(),
            ".projection-texts.0.tmp".to_owned(),
            ".projection-texts..tmp".to_owned(),
            "projection".to_owned(),
            "projection-texts".to_owned(),
        ];
        let removed = [
            format!(".projection-texts.{dead}.tmp"),
            format!(".projection.{dead}.tmp"),
        ];
        for name in kept.iter().chain(&removed) {
            std::fs::write(dir.path().join(name), "left behind").unwrap();
        }
        remove(&[&caches[0], &caches[1]]);
        let mut expected: Vec<String> = kept.to_vec();
        expected.sort();
        assert_eq!(names(dir.path()), expected);
        let live = ended(running);
        remove(&[&caches[0], &caches[1]]);
        expected.retain(|name| !name.contains(&format!(".{live}.tmp")));
        assert_eq!(names(dir.path()), expected);
        remove(&[&dir.path().join("gone/projection"), Path::new("/")]);
        assert_eq!(names(dir.path()), expected);
    }

    #[test]
    fn a_writer_is_read_from_the_name_bead_gives_its_temporary_file() {
        let of = |name: &[u8], target: &[u8]| {
            writer_of(OsStr::from_bytes(name), OsStr::from_bytes(target)).map(Pid::as_raw_nonzero)
        };
        let own = i32::try_from(std::process::id()).unwrap();
        let name = format!(".projection.{own}.tmp");
        assert_eq!(of(name.as_bytes(), b"projection").map(i32::from), Some(own));
        assert_eq!(of(name.as_bytes(), b"projection-texts"), None);
        assert_eq!(
            of(b".projection.1.tmp", b"projection").map(i32::from),
            Some(1)
        );
        for name in [
            &b".projection.01.tmp"[..],
            b".projection.+1.tmp",
            b".projection.-1.tmp",
            b".projection.0.tmp",
            b".projection.1.tmp.old",
            b".projection.2147483648.tmp",
            b".projection.tmp",
            b".projection..tmp",
            b".projection.1\xff.tmp",
            b"projection.1.tmp",
        ] {
            assert_eq!(of(name, b"projection"), None, "{name:?}");
        }
        assert_eq!(of(b".a\xffb.3.tmp", b"a\xffb").map(i32::from), Some(3));
    }

    #[test]
    fn bare_relative_targets_group_under_the_current_directory() {
        let groups = targets_by_dir(&[
            Path::new("projection"),
            Path::new("./projection-texts"),
            Path::new("/"),
            Path::new("sub/history"),
        ]);
        assert_eq!(
            groups,
            vec![
                (
                    Path::new("."),
                    vec![OsStr::new("projection"), OsStr::new("projection-texts")],
                ),
                (Path::new("sub"), vec![OsStr::new("history")]),
            ]
        );
    }
}
