use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Instant;

use super::history::{Files, Shape, history};
use super::memory::{self, Peaks};
use crate::workspace::Failure;
pub(super) use crate::workspace::bead;

pub(super) const RUNS: usize = 5;

pub(super) fn profile() -> &'static str {
    if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    }
}

const WORKSPACE: &str = "timing";

pub(super) fn write_store(
    store: &Path,
    files: &[Files],
    rotate: usize,
) -> Result<memory::Layout, Failure> {
    memory::write_journal(&store.join("events"), files, rotate)
}

pub(super) fn offline_comment(text: &str) -> [&str; 5] {
    ["comments", "add", "ex-1", text, "--offline"]
}

pub(super) struct World {
    bead: PathBuf,
    checkout: PathBuf,
    home: PathBuf,
    rotate: usize,
}

impl World {
    fn prepare(dir: &Path, bead: PathBuf, rotate: usize) -> Result<Self, Failure> {
        let home = dir.join("home");
        std::fs::create_dir_all(&home)
            .map_err(|error| Failure::io("cannot create", &home, &error))?;
        Ok(Self {
            bead,
            checkout: dir.join("work"),
            home,
            rotate,
        })
    }

    pub(super) fn new(dir: &Path, bead: PathBuf, rotate: usize) -> Result<World, Failure> {
        let world = Self::prepare(dir, bead, rotate)?;
        let origin = dir.join("origin.git");
        git(dir, &["init", "--quiet", "--bare", "origin.git"])?;
        git(dir, &["init", "--quiet", "work"])?;
        let origin = origin.to_string_lossy().into_owned();
        git(&world.checkout, &["remote", "add", "origin", &origin])?;
        let identity = [
            "-c",
            "user.name=timing",
            "-c",
            "user.email=timing@example.invalid",
        ];
        let commit = ["commit", "--quiet", "--allow-empty", "-m", "timing"];
        git(&world.checkout, &[&identity[..], &commit[..]].concat())?;
        Ok(world)
    }

    pub(super) fn populated(
        scenario: &str,
        count: usize,
        shape: Shape,
        rotate: usize,
    ) -> Result<(PathBuf, Self, memory::Layout), Failure> {
        let bead = bead()?;
        let dir = super::scratch(&format!("{scenario}-{}-{count}", shape.name()))?;
        let files = history(count, shape);
        let world = Self::new(&dir, bead, rotate)?;
        let layout = write_store(&world.store(), &files, rotate)?;
        Ok((dir, world, layout))
    }

    pub(super) fn store(&self) -> PathBuf {
        self.home.join(WORKSPACE)
    }

    pub(super) fn stored_bytes(&self, name: &str) -> Result<u64, Failure> {
        let path = self.store().join(name);
        let metadata =
            std::fs::metadata(&path).map_err(|error| Failure::io("cannot read", &path, &error))?;
        Ok(metadata.len())
    }

    pub(super) fn bead(&self, args: &[&str]) -> Result<(), Failure> {
        self.output(args, None).map(drop)
    }

    fn configure_bead(&self, command: &mut Command, args: &[&str]) {
        isolate(command);
        command
            .args(args)
            .current_dir(&self.checkout)
            .env("BEAD_HOME", &self.home)
            .env("BEAD_WORKSPACE", WORKSPACE)
            .env("BEAD_ROTATE_BYTES", self.rotate.to_string());
    }

    pub(super) fn output(
        &self,
        args: &[&str],
        failpoints: Option<&str>,
    ) -> Result<String, Failure> {
        let mut command = Command::new(&self.bead);
        self.configure_bead(&mut command, args);
        if let Some(failpoints) = failpoints {
            command.env("BEAD_FAILPOINTS", failpoints);
        }
        let output = command
            .stdin(Stdio::null())
            .output()
            .map_err(|error| Failure::Failed(format!("cannot run bead: {error}")))?;
        check_output("bead", args, &output)?;
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    pub(super) fn peaks(
        &self,
        args: &[&str],
        counted: Option<&Path>,
    ) -> Result<(f64, Peaks), Failure> {
        let program = counted.unwrap_or(&self.bead);
        let timed = memory::timed(program, |command| {
            if counted.is_some() {
                command.arg("bead");
            }
            self.configure_bead(command, args);
        })
        .map_err(|error| Failure::Failed(format!("cannot run bead: {error}")))?;
        check_output("bead", args, &timed.output)?;
        let peaks = Peaks {
            resident: timed.resident,
            heap: counted
                .and_then(|_| memory::heap_of(&String::from_utf8_lossy(&timed.output.stderr))),
        };
        Ok((timed.seconds, peaks))
    }

    pub(super) fn write(&self, text: &str) -> Result<(), Failure> {
        self.bead(&offline_comment(text))
    }

    pub(super) fn without_remote(&self) -> Result<(), Failure> {
        git(&self.checkout, &["remote", "remove", "origin"])
    }

    pub(super) fn timed(&self, args: &[&str]) -> Result<f64, Failure> {
        let clock = Instant::now();
        self.bead(args)?;
        Ok(clock.elapsed().as_secs_f64())
    }

    pub(super) fn forget(&self, name: &str) -> Result<(), Failure> {
        let path = self.store().join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(Failure::io("cannot remove", &path, &error)),
        }
    }

    pub(super) fn another(&self, dir: &Path) -> Result<World, Failure> {
        let origin = self.checkout.with_file_name("origin.git");
        let world = Self::prepare(dir, self.bead.clone(), self.rotate)?;
        let origin = origin.to_string_lossy().into_owned();
        git(dir, &["clone", "--quiet", &origin, "work"])?;
        Ok(world)
    }
}

fn isolate(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy();
        if name.starts_with("BEAD_") || name.starts_with("GIT_") {
            command.env_remove(&key);
        }
    }
}

pub(super) fn git(dir: &Path, args: &[&str]) -> Result<(), Failure> {
    let mut command = Command::new("git");
    isolate(&mut command);
    let output = command
        .args(args.iter().map(OsStr::new))
        .current_dir(dir)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| Failure::Failed(format!("cannot run git: {error}")))?;
    check_output("git", args, &output)
}

fn check_output(tool: &str, args: &[&str], output: &Output) -> Result<(), Failure> {
    if !output.status.success() {
        return Err(Failure::Failed(format!(
            "{tool} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_scratch_gits_and_beads_inherit_no_repository_or_store() {
        let mut command = Command::new("git");
        isolate(&mut command);
        let removed: Vec<String> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        for (key, _) in std::env::vars_os() {
            let name = key.to_string_lossy().into_owned();
            let ours = name.starts_with("BEAD_") || name.starts_with("GIT_");
            assert_eq!(removed.contains(&name), ours, "{name}");
        }
    }

    #[test]
    fn only_a_counted_command_reads_the_heap_report_from_standard_error() {
        let dir = tempfile::tempdir().unwrap();
        let tool = PathBuf::from(crate::workspace::fake_tool(
            dir.path(),
            "measure",
            r#"
[ "$#" -gt 0 ] || exit 0
[ "$BEAD_WORKSPACE" = timing ] && [ "$BEAD_ROTATE_BYTES" = 4096 ] || exit 2
[ -d "$BEAD_HOME" ] && [ -d .git ] || exit 3
case "$*" in
    "bead counted" | "plain") ;;
    *) exit 4 ;;
esac
echo 'heap peak: 100'
echo 'heap peak: 200' >&2
"#,
        ));
        let world = World::new(&dir.path().join("trial"), tool.clone(), 4096).unwrap();
        assert_eq!(world.output(&["plain"], None).unwrap(), "heap peak: 100\n");
        assert_eq!(world.peaks(&["plain"], None).unwrap().1.heap, None);
        let (_, counted) = world.peaks(&["counted"], Some(&tool)).unwrap();
        assert_eq!(counted.heap, Some(200));
        assert!(world.peaks(&["other"], Some(&tool)).is_err());
    }

    #[test]
    fn a_journal_is_cut_where_bead_would_rotate_it() {
        let dir = tempfile::tempdir().unwrap();
        let files = history(400, Shape::Ownership);
        let layout = write_store(dir.path(), &files, 4096).unwrap();
        let total: usize = files
            .iter()
            .map(|m| m.segment.len() + m.attempts.iter().map(|(_, d)| d.len()).sum::<usize>())
            .sum();
        assert_eq!(layout.bytes, total);
        assert!(
            layout.segments > files.len(),
            "{} segments",
            layout.segments
        );
        for machine in &files {
            let folder = dir.path().join("events").join(&machine.replica);
            let mut segments: Vec<PathBuf> = std::fs::read_dir(&folder)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
                .collect();
            segments.sort();
            let mut joined = Vec::new();
            for (n, path) in segments.iter().enumerate() {
                let data = std::fs::read(path).unwrap();
                assert!(data.ends_with(b"\n"), "whole lines only");
                if n + 1 < segments.len() {
                    assert!(data.len() >= 4096);
                    let before_last = data[..data.len() - 1].iter().rposition(|b| *b == b'\n');
                    assert!(before_last.map_or(0, |at| at + 1) < 4096);
                }
                joined.extend(data);
            }
            assert_eq!(joined, machine.segment);
        }
    }
}
