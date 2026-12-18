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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CheckoutMode {
    #[default]
    Active,
    Detached,
}

#[derive(Clone, Debug, Default)]
pub struct Checkout {
    mode: CheckoutMode,
    combined: OnceLock<Option<Vec<Vec<u8>>>>,
    single: [OnceLock<Result<Output, Error>>; 3],
}

impl Checkout {
    pub fn detached() -> Self {
        Self {
            mode: CheckoutMode::Detached,
            combined: OnceLock::new(),
            single: Default::default(),
        }
    }

    pub fn origin_urls(
        &self,
        env: &Env,
        also: Option<Git<'_>>,
    ) -> (Result<Output, Error>, Option<Result<Output, Error>>) {
        if let Err(error) = env.check() {
            return (Err(error.clone()), also.map(|_| Err(error)));
        }
        if self.mode == CheckoutMode::Detached {
            let empty = Output {
                ended: Ended::Exit(1),
                stdout: Vec::new(),
                stderr: Vec::new(),
            };
            let also = also.map(|mut cmd| {
                cmd.limits.tighten(&env.limits);
                cmd.run()
            });
            if let Err(error) = env.check() {
                return (Err(error.clone()), also.map(|_| Err(error)));
            }
            return (Ok(empty), also);
        }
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
        if let Err(error) = env.check() {
            return (Err(error.clone()), also.map(|_| Err(error)));
        }
        let interrupted = |result: &Result<Output, Error>| {
            matches!(result, Err(Error::Cancelled | Error::DeadlineExceeded))
        };
        if !interrupted(&rev_parse)
            && !interrupted(&origin)
            && !also.as_ref().is_some_and(interrupted)
        {
            let _ = self.combined.set(combined_rev_parse(rev_parse));
        }
        (origin, also)
    }

    pub fn fact(&self, env: &Env, fact: Fact) -> Result<Output, Error> {
        env.check()?;
        if self.mode == CheckoutMode::Detached {
            return Ok(Output {
                ended: Ended::Exit(128),
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        let combined = cached(&self.combined, env, || {
            combined_rev_parse(env.git(rev_parse_args()).run())
        })?;
        if let Some(line) = combined.as_ref().and_then(|lines| lines.get(fact.index())) {
            let mut stdout = line.clone();
            stdout.push(b'\n');
            return Ok(success(stdout));
        }
        cached(&self.single[fact.index()], env, || {
            env.git(fact.args()).run()
        })?
        .clone()
    }
}

fn cached<'a, T>(
    slot: &'a OnceLock<T>,
    env: &Env,
    probe: impl FnOnce() -> T,
) -> Result<&'a T, Error> {
    env.check()?;
    if let Some(answer) = slot.get() {
        return Ok(answer);
    }
    // Probe outside OnceLock so an unlimited slow caller never blocks a limited one.
    let answer = probe();
    env.check()?;
    Ok(slot.get_or_init(|| answer))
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
    match env.git(HEAD_ARGS).run() {
        Ok(output) => {
            if let Some(answers) = combined_head(output) {
                return Ok(answers);
            }
        }
        Err(error @ (Error::Cancelled | Error::DeadlineExceeded)) => return Err(error),
        Err(_) => {}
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
mod tests;
