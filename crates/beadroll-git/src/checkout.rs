use std::sync::OnceLock;

use crate::error::Error;
use crate::runner::{Ended, Env, Git, Output};

const ORIGIN_KEYS: &str = r"^remote\.origin\.(push)?url$";

const ORIGIN_ARGS: [&str; 3] = ["config", "--get-regexp", ORIGIN_KEYS];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fact {
    Toplevel,
    CommonDir,
    ObjectFormat,
}

impl Fact {
    const ALL: [Fact; 3] = [Fact::Toplevel, Fact::CommonDir, Fact::ObjectFormat];

    pub fn args(self) -> &'static [&'static str] {
        match self {
            Fact::Toplevel => &["rev-parse", "--show-toplevel"],
            Fact::CommonDir => &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            Fact::ObjectFormat => &["rev-parse", "--show-object-format"],
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

#[derive(Clone, Debug, Default)]
pub struct Checkout {
    combined: OnceLock<Option<Vec<Vec<u8>>>>,
    single: [OnceLock<Result<Output, Error>>; 3],
}

impl Checkout {
    pub fn origin_urls(
        &self,
        env: &Env,
        also: Option<Git<'_>>,
    ) -> (Result<Output, Error>, Option<Result<Output, Error>>) {
        let origin = env.git(ORIGIN_ARGS);
        if self.combined.get().is_some() {
            return match also {
                None => (origin.run(), None),
                Some(also) => {
                    let (origin, [also]) = origin.run_alongside([also]);
                    (origin, Some(also))
                }
            };
        }
        let rev_parse = env.git(rev_parse_args());
        let (rev_parse, origin, also) = match also {
            None => {
                let (rev_parse, [origin]) = rev_parse.run_alongside([origin]);
                (rev_parse, origin, None)
            }
            Some(also) => {
                let (rev_parse, [origin, also]) = rev_parse.run_alongside([origin, also]);
                (rev_parse, origin, Some(also))
            }
        };
        let _ = self.combined.set(combined_rev_parse(rev_parse));
        (origin, also)
    }

    pub fn fact(&self, env: &Env, fact: Fact) -> Result<Output, Error> {
        let combined = self
            .combined
            .get_or_init(|| combined_rev_parse(env.git(rev_parse_args()).run()));
        if let Some(line) = combined.as_ref().and_then(|lines| lines.get(fact.index())) {
            let mut stdout = line.clone();
            stdout.push(b'\n');
            return Ok(success(stdout));
        }
        self.single[fact.index()]
            .get_or_init(|| env.git(fact.args()).run())
            .clone()
    }
}

fn rev_parse_args() -> Vec<&'static str> {
    let mut args = vec!["rev-parse"];
    for fact in Fact::ALL {
        args.extend(fact.args().iter().skip(1));
    }
    args
}

fn success(stdout: Vec<u8>) -> Output {
    Output {
        ended: Ended::Exit(0),
        stdout,
        stderr: Vec::new(),
    }
}

fn combined_rev_parse(answer: Result<Output, Error>) -> Option<Vec<Vec<u8>>> {
    let lines = answer_lines(&answer.ok()?)?;
    let [top, common, format] = lines.as_slice() else {
        return None;
    };
    let absolute = top.starts_with(b"/") && common.starts_with(b"/");
    let known = std::str::from_utf8(format)
        .ok()
        .and_then(crate::ObjectFormat::parse)
        .is_some();
    (absolute && known).then_some(lines)
}

fn answer_lines(output: &Output) -> Option<Vec<Vec<u8>>> {
    if !output.success() {
        return None;
    }
    let text = output.stdout.strip_suffix(b"\n")?;
    Some(text.split(|b| *b == b'\n').map(<[u8]>::to_vec).collect())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadAnswers {
    pub head: Output,
    pub branch: Option<Output>,
}

const HEAD_ARGS: [&str; 4] = ["rev-parse", "HEAD", "--abbrev-ref", "HEAD"];

fn combined_head(output: Output) -> Option<HeadAnswers> {
    // On an unborn branch rev-parse echoes the first HEAD and stops before --abbrev-ref.
    if output.ended == Ended::Exit(128) && output.stdout == b"HEAD\n" {
        return Some(HeadAnswers {
            head: output,
            branch: None,
        });
    }
    if let Some([head, branch]) = answer_lines(&output).as_deref()
        && crate::Oid::is_hex(head)
        && !branch.is_empty()
    {
        let printed = |line: &[u8]| success([line, b"\n"].concat());
        return Some(HeadAnswers {
            head: printed(head),
            branch: Some(printed(branch)),
        });
    }
    None
}

pub fn head_and_branch(env: &Env) -> Result<HeadAnswers, Error> {
    if let Some(answers) = env.git(HEAD_ARGS).run().ok().and_then(combined_head) {
        return Ok(answers);
    }
    let head = env.git(["rev-parse", "HEAD"]).run()?;
    let branch = if head.success() {
        Some(env.git(["rev-parse", "--abbrev-ref", "HEAD"]).run()?)
    } else {
        None
    };
    Ok(HeadAnswers { head, branch })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(env: &Env, args: &[&str]) {
        env.git(args).check().unwrap();
    }

    fn checkouts(home: &std::path::Path) -> Vec<(&'static str, Env)> {
        let make = |name: &str| {
            let dir = home.join(name);
            std::fs::create_dir(&dir).unwrap();
            crate::testing::clean_env(Some(&dir), home, &[])
        };
        let identity = crate::testing::IDENTITY;
        let commit = |env: &Env| {
            let args = identity
                .into_iter()
                .chain(["commit", "-q", "--allow-empty", "-m", "m"]);
            env.git(args).check().unwrap();
        };
        let committed = make("committed");
        git(&committed, &["init", "-q", "-b", "main"]);
        commit(&committed);
        let detached = make("detached");
        git(&detached, &["init", "-q", "-b", "main"]);
        commit(&detached);
        git(&detached, &["checkout", "-q", "--detach"]);
        let unborn = make("unborn");
        git(&unborn, &["init", "-q", "-b", "main"]);
        let ambiguous = make("ambiguous");
        git(&ambiguous, &["init", "-q", "-b", "main"]);
        commit(&ambiguous);
        git(&ambiguous, &["update-ref", "refs/heads/HEAD", "main"]);
        let bare = make("bare");
        git(&bare, &["init", "-q", "--bare"]);
        let nowhere = make("nowhere");
        let sha256 = make("sha256");
        git(
            &sha256,
            &["init", "-q", "-b", "main", "--object-format=sha256"],
        );
        commit(&sha256);
        vec![
            ("committed", committed),
            ("detached", detached),
            ("unborn", unborn),
            ("ambiguous", ambiguous),
            ("bare", bare),
            ("nowhere", nowhere),
            ("sha256", sha256),
        ]
    }

    #[test]
    fn every_fact_answers_as_its_own_call_in_every_kind_of_checkout() {
        let root = tempfile::tempdir().unwrap();
        for (name, env) in checkouts(root.path()) {
            let checkout = Checkout::default();
            for fact in Fact::ALL {
                let single = env.git(fact.args()).run().unwrap();
                let found = checkout.fact(&env, fact).unwrap();
                assert_eq!(found, single, "{fact:?} in {name}");
            }
            let answered = matches!(checkout.combined.get(), Some(Some(_)));
            assert_eq!(answered, !matches!(name, "bare" | "nowhere"), "{name}");
        }
    }

    #[test]
    fn head_and_branch_match_separate_git_calls_and_refresh_each_time() {
        let root = tempfile::tempdir().unwrap();
        for (name, env) in checkouts(root.path()) {
            let head = env.git(["rev-parse", "HEAD"]).run().unwrap();
            let branch = head.success().then(|| {
                env.git(["rev-parse", "--abbrev-ref", "HEAD"])
                    .run()
                    .unwrap()
            });
            let expected = HeadAnswers { head, branch };
            assert_eq!(head_and_branch(&env).unwrap(), expected, "{name}");
            let combined = combined_head(env.git(HEAD_ARGS).run().unwrap()).is_some();
            let certain = matches!(name, "committed" | "detached" | "sha256" | "unborn");
            assert_eq!(combined, certain, "{name}");
        }
        let moved = root.path().join("committed");
        let env = crate::testing::clean_env(Some(&moved), root.path(), &[]);
        git(&env, &["checkout", "-q", "-b", "moved"]);
        let branch = head_and_branch(&env).unwrap().branch.unwrap();
        assert_eq!(branch.stdout, b"moved\n");
        let identity = crate::testing::IDENTITY;
        git(
            &env,
            &identity
                .into_iter()
                .chain(["commit", "-q", "--allow-empty", "-m", "n"])
                .collect::<Vec<_>>(),
        );
        let committed = env.git(["rev-parse", "HEAD"]).run().unwrap();
        assert_eq!(head_and_branch(&env).unwrap().head, committed);
    }

    #[test]
    fn a_signal_or_partial_branch_answer_still_needs_separate_queries() {
        for (ended, stdout) in [
            (Ended::Signal(9), "HEAD\n"),
            (Ended::Exit(128), ""),
            (Ended::Exit(128), "HEAD\n--abbrev-ref\n"),
            (
                Ended::Exit(128),
                "0123456789012345678901234567890123456789\n",
            ),
        ] {
            let mut output = success(stdout.as_bytes().to_vec());
            output.ended = ended;
            assert!(combined_head(output).is_none());
        }
    }

    #[test]
    fn origin_and_transport_settings_match_git_and_refresh_each_time() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        let dir = home.join("w");
        std::fs::create_dir(&dir).unwrap();
        let env = crate::testing::clean_env(Some(&dir), home, &[]);
        git(&env, &["init", "-q"]);
        let transport = [
            "config",
            "--null",
            "--get-regexp",
            crate::env::TRANSPORT_KEYS,
        ];
        let checkout = Checkout::default();
        let committed = || {
            env.git(["cat-file", "--batch"])
                .input(&b"HEAD:.beadroll.json\n"[..])
        };
        let (found, also) = checkout.origin_urls(&env, Some(committed()));
        let found = found.unwrap();
        assert_eq!(found, env.git(ORIGIN_ARGS).run().unwrap());
        assert_eq!(also.unwrap().unwrap(), committed().run().unwrap());
        assert_eq!(found.ended, Ended::Exit(1), "nothing set");
        assert!(matches!(checkout.combined.get(), Some(Some(_))));
        let top = env.git(Fact::Toplevel.args()).run().unwrap();
        assert_eq!(checkout.fact(&env, Fact::Toplevel).unwrap(), top);
        let settings = crate::transport_settings(&env).unwrap();
        assert_eq!(settings, env.git(transport).run().unwrap());
        let local = "[remote \"origin\"]\n\turl = ../o.git\n\tpushurl = \"a b\"\n\tpushurl\n\
                     [remote \"Origin\"]\n\turl = /x\n[url \"git@h:\"]\n\tinsteadOf = h:\n";
        let config = dir.join(".git/config");
        let mut text = std::fs::read_to_string(&config).unwrap();
        text.push_str(local);
        std::fs::write(&config, text).unwrap();
        let (found, also) = checkout.origin_urls(&env, None);
        assert!(also.is_none());
        let found = found.unwrap();
        assert_eq!(found, env.git(ORIGIN_ARGS).run().unwrap());
        let (again, also) = checkout.origin_urls(&env, Some(committed()));
        assert_eq!(
            (again.unwrap(), also.unwrap().unwrap()),
            (found.clone(), committed().run().unwrap())
        );
        assert_eq!(
            found.stdout,
            b"remote.origin.url ../o.git\nremote.origin.pushurl a b\nremote.origin.pushurl\n"
        );
        let settings = crate::transport_settings(&env).unwrap();
        assert_eq!(settings, env.git(transport).run().unwrap());
        assert_eq!(settings.stdout, b"url.git@h:.insteadof\nh:\0");
    }

    #[test]
    fn each_fact_uses_its_expected_git_arguments() {
        let args: Vec<&[&str]> = Fact::ALL.iter().map(|f| f.args()).collect();
        assert_eq!(
            args,
            [
                &["rev-parse", "--show-toplevel"][..],
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
                &["rev-parse", "--show-object-format"],
            ]
        );
        assert!(Fact::ALL.iter().enumerate().all(|(at, f)| f.index() == at));
    }
}
