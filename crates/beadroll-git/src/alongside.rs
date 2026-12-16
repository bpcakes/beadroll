use crate::{Error, Git, Output};

impl<'a> Git<'a> {
    pub(crate) fn run_alongside<const N: usize>(
        mut self,
        mut others: [Git<'a>; N],
    ) -> (Result<Output, Error>, [Result<Output, Error>; N]) {
        let mut shared = self.limits.clone();
        for other in &others {
            shared.tighten(&other.limits);
        }
        if let Err(error) = shared.check() {
            return (Err(error.clone()), others.map(|_| Err(error.clone())));
        }
        self.limits = shared.clone();
        for other in &mut others {
            other.limits = shared.clone();
        }
        if self.has_timeout() || others.iter().any(Git::has_timeout) {
            let first = self.run();
            let rest = others.map(|other| match shared.check() {
                Ok(()) => other.run(),
                Err(error) => Err(error),
            });
            return (first, rest);
        }
        let started = others.each_ref().map(|other| match shared.check() {
            Ok(()) => other.start(),
            Err(error) => Err(error),
        });
        let first = self.run();
        if let Err(error) = shared.check() {
            drop(started);
            let primary = match first {
                Err(err @ (Error::Cancelled | Error::DeadlineExceeded)) => Err(err),
                _ => Err(error.clone()),
            };
            return (primary, [(); N].map(|()| Err(error.clone())));
        }
        (
            first,
            started.map(|other| other.and_then(|running| running.finish())),
        )
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::time::Duration;

    use beadroll_test_support::{alongside, wait_until};

    use crate::{Cancel, Deadline, Env, Error};

    #[test]
    fn cancellation_reaps_every_parallel_probe_and_prevents_another_start() {
        let home = tempfile::tempdir().unwrap();
        let base = crate::testing::git_script(
            home.path(),
            r#"
            echo $$ > "$1"
            kill -STOP $$
        "#,
        );
        let cancel = Arc::new(Cancel::new().unwrap());
        let env = base.with_deadline(
            Deadline::after(Duration::from_secs(20)),
            Arc::clone(&cancel),
        );
        let commands = ["primary", "other", "third"];
        let pid = |name: &str| {
            std::fs::read_to_string(home.path().join(name))
                .ok()
                .and_then(|text| text.trim().parse().ok())
                .and_then(rustix::process::Pid::from_raw)
        };
        let ((first, others), ()) = alongside(
            || {
                env.git(["primary"])
                    .run_alongside([base.git(["other"]), env.git(["third"])])
            },
            |finished| {
                wait_until("all parallel probes", Duration::from_secs(10), || {
                    finished() || commands.iter().all(|name| pid(name).is_some())
                });
                cancel.cancel();
            },
        );
        for (result, name) in std::iter::once(first).chain(others).zip(commands) {
            assert_eq!(result, Err(Error::Cancelled));
            crate::testing::assert_reaped(pid(name).unwrap());
        }
        let fresh = base.with_deadline(
            Deadline::after(Duration::from_secs(5)),
            Arc::new(Cancel::new().unwrap()),
        );
        let answer = env.git(["later"]).run_alongside([fresh.git(["also"])]);
        assert_eq!(answer, (Err(Error::Cancelled), [Err(Error::Cancelled)]));
        assert!(!home.path().join("later").exists());
        assert!(!home.path().join("also").exists());
    }

    #[test]
    fn tighter_primary_deadline_and_distinct_tokens_reap_secondary_probes() {
        let home = tempfile::tempdir().unwrap();
        let base = crate::testing::git_script(
            home.path(),
            r#"
            echo $$ > "$1"
            kill -STOP $$
        "#,
        );
        let shared = Arc::new(Cancel::new().unwrap());
        let primary = base.with_deadline(
            Deadline::after(Duration::from_millis(300)),
            Arc::clone(&shared),
        );
        let secondary = base.with_deadline(Deadline::Never, shared);
        let (first, [second]) = primary
            .git(["short"])
            .run_alongside([secondary.git(["forever"])]);
        assert_eq!(first, Err(Error::DeadlineExceeded));
        assert_eq!(second, Err(Error::DeadlineExceeded));
        if let Ok(text) = std::fs::read_to_string(home.path().join("forever"))
            && let Some(pid) = text
                .trim()
                .parse()
                .ok()
                .and_then(rustix::process::Pid::from_raw)
        {
            crate::testing::assert_reaped(pid);
        }

        // Distinct cancel tokens and the serial timeout branch also abort secondary spawns.
        let c1 = Arc::new(Cancel::new().unwrap());
        let c2 = Arc::new(Cancel::new().unwrap());
        let env1 = base.with_deadline(Deadline::after(Duration::from_secs(30)), Arc::clone(&c1));
        let env2 = base.with_deadline(Deadline::Never, c2);
        let ((first, [second]), ()) = alongside(
            || {
                env1.git(["serial_first"])
                    .timeout(Duration::from_secs(30))
                    .run_alongside([env2.git(["serial_second"])])
            },
            |finished| {
                wait_until("serial_first", Duration::from_secs(10), || {
                    finished() || home.path().join("serial_first").exists()
                });
                c1.cancel();
            },
        );
        assert_eq!(first, Err(Error::Cancelled));
        assert_eq!(second, Err(Error::Cancelled));
        assert!(!home.path().join("serial_second").exists());
    }

    #[test]
    fn gits_run_alongside_answer_as_each_run_alone() {
        let (_dir, env) = crate::testing::scratch();
        let first = ["hash-object", "--stdin"];
        let second = ["rev-parse", "--verify", "refs/nothing/here"];
        let third = ["hash-object", "--stdin", "-t", "blob"];
        let (a, [b, c]) = env
            .git(first)
            .input(b"hello\n".to_vec())
            .run_alongside([env.git(second), env.git(third).input(b"other\n".to_vec())]);
        let alone = env.git(first).input(b"hello\n".to_vec()).run();
        assert_eq!(a.unwrap(), alone.unwrap());
        assert_eq!(b.unwrap(), env.git(second).run().unwrap());
        let alone = env.git(third).input(b"other\n".to_vec()).run();
        assert_eq!(c.unwrap(), alone.unwrap());
        let empty = Env::new(
            [(OsString::from("PATH"), OsString::from("/nonexistent"))],
            None,
            std::env::temp_dir(),
        )
        .unwrap();
        let (a, [b]) = empty
            .git(["--version"])
            .run_alongside([empty.git(["--version"])]);
        assert_eq!(a.unwrap_err().to_string(), "No such file or directory: git");
        assert_eq!(b.unwrap_err().to_string(), "No such file or directory: git");

        let gone = _dir.path().join("deleted-worktree");
        let missing_dir = env.with_dir(gone);
        let (a, [b]) = missing_dir
            .git(["--version"])
            .run_alongside([missing_dir.git(["--version"])]);
        assert!(a.unwrap_err().to_string().contains("deleted-worktree"));
        assert!(b.unwrap_err().to_string().contains("deleted-worktree"));
    }
}
