use beadroll_core::text::is_ascii_digits;

pub(super) fn merge_branch_leaf(subject: &str) -> Option<&str> {
    let branch = if let Some(rest) = subject.strip_prefix("Merge pull request #") {
        let (number, source) = rest.split_once(" from ")?;
        let (owner, branch) = source.split_once('/')?;
        if !is_ascii_digits(number)
            || owner.is_empty()
            || owner.contains(char::is_whitespace)
            || owner.contains("..")
        {
            return None;
        }
        branch
    } else {
        let rest = subject
            .strip_prefix("Merge branch '")
            .or_else(|| subject.strip_prefix("Merge remote-tracking branch '"))?;
        split_quoted_branch(rest)?
    };
    if !is_valid_git_ref_name(branch) {
        return None;
    }
    branch.rsplit('/').next().filter(|leaf| !leaf.is_empty())
}

fn split_quoted_branch(rest: &str) -> Option<&str> {
    for (at, _) in rest.match_indices('\'') {
        let branch = &rest[..at];
        let tail = &rest[at + 1..];
        if is_valid_git_ref_name(branch) && is_valid_merge_tail(tail) {
            return Some(branch);
        }
    }
    None
}

fn is_valid_merge_tail(mut tail: &str) -> bool {
    if let Some(after_of) = tail.strip_prefix(" of ") {
        let (remote, rest) = match after_of.find(" into ") {
            Some(at) => (&after_of[..at], &after_of[at..]),
            None => (after_of, ""),
        };
        if remote.trim().is_empty() {
            return false;
        }
        tail = rest;
    }
    if tail.is_empty() {
        return true;
    }
    let Some(target) = tail.strip_prefix(" into ") else {
        return false;
    };
    let target = target
        .strip_prefix('\'')
        .and_then(|inner| inner.strip_suffix('\''))
        .unwrap_or(target);
    is_valid_git_ref_name(target)
}

pub(super) fn short_id_from_leaf(leaf: &str) -> Option<&str> {
    let (short, slug) = leaf.split_once('-')?;
    let mut parts = short.split('.');
    let root = parts.next()?;
    (root.len() >= 4
        && root.bytes().all(|b| b.is_ascii_alphanumeric())
        && root.bytes().any(|b| b.is_ascii_alphabetic())
        && parts.all(is_ascii_digits)
        && slug.bytes().any(|b| b.is_ascii_alphanumeric()))
    .then_some(short)
}

fn is_valid_git_ref_name(name: &str) -> bool {
    if name.is_empty()
        || name == "@"
        || name.starts_with('-')
        || name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("//")
        || name.contains("..")
        || name.contains("@{")
    {
        return false;
    }
    if name.chars().any(|c| {
        c.is_whitespace() || c.is_control() || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return false;
    }
    name.split('/')
        .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_ids_require_structured_merge_subject_letter_and_slug() {
        let short = |subject| merge_branch_leaf(subject).and_then(short_id_from_leaf);
        assert_eq!(
            short("Merge branch 'fix/ab12.1-task' into main"),
            Some("ab12.1")
        );
        assert_eq!(
            short("Merge branch 'fix./ab12-task' of /some path/repo into 'main'"),
            Some("ab12")
        );
        assert_eq!(
            short("Merge branch 'fix/ab12-task' of github.com:org/repo into 'main'"),
            Some("ab12")
        );
        assert_eq!(
            short("Merge remote-tracking branch 'origin/feat/ab12-task' into main"),
            Some("ab12")
        );
        assert_eq!(
            short("Merge pull request #15 from org/feat/AB12-task"),
            Some("AB12")
        );
        assert_eq!(
            short("Merge branch 'fix/ab12-don't-break' into main"),
            Some("ab12")
        );
        assert_eq!(short("Merge branch 'fix/ab12-don't-break'"), Some("ab12"));
        for subject in [
            "ab12-task",
            "Merge branch 'fix/ab12'",
            "Merge branch 'ab12-'",
            "Merge branch 'ab1-task'",
            "Merge branch '-fix/ab12-task'",
            "Merge branch '1234-github-issue'",
            "Merge pull request #9 from org/1234-fix-login",
            "Merge pull request #17 from org//ab12-retry",
            "Merge branch 'fix/ab12-...'",
            "Merge branch 'fix/ab12---'",
            "Merge branch 'fix/ab12-retry.lock'",
            "Merge branch 'fix/ab12-retry.'",
            "Merge branch 'fix/ab12-bad:ref'",
            "Merge branch 'ab12-task/other'",
            "Merge branch 'ab12-task' and more",
            "Merge branch 'ab12-task' into ",
            "Merge branch 'ab12-task' into main and more",
            "Merge branch 'nope' into ab12-task",
            "Merge pull request #abc from org/ab12-task",
            "Merge pull request #1 from org/ab12-task extra",
        ] {
            assert_eq!(short(subject), None, "{subject}");
        }
    }
}
