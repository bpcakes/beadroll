//! What a push that gave no output comes to, by whether git started it.

use std::io;

use beadroll_core::code::Code;
use beadroll_git::{IoError, Stopped};

use super::{PublishError, PublishOutcome, unanswered};

/// Only a push git never started is unsent, the one failure that lets a claim drop its attempt.
/// One that ran out of time is uncertain; any other failure once git started, its output lost or
/// git itself failing, is a failure while pushing that keeps its code.
#[test]
fn a_push_without_output_is_unsent_only_when_git_never_started() {
    let lost = || {
        let error = io::Error::from(io::ErrorKind::InvalidData);
        beadroll_git::Error::Io(IoError::at(&error, "/capture"))
    };
    let unsent = unanswered(Stopped::Unstarted(lost()));
    assert!(
        matches!(&unsent, Err(PublishError::Unsent(error)) if error.code() == Code::Io),
        "{:?}",
        unsent.err().map(crate::Error::from)
    );

    let timeout = beadroll_git::Error::Timeout {
        command: "push".into(),
        seconds: "0.2".into(),
    };
    let detail = timeout.to_string();
    let uncertain = unanswered(Stopped::Started(timeout)).ok();
    assert_eq!(uncertain, Some(PublishOutcome::Uncertain { detail }));

    let failed = beadroll_git::Error::Failed {
        command: "push --porcelain".into(),
        said: "fatal: the remote hung up".into(),
    };
    for (started, code) in [(lost(), Code::Io), (failed, Code::GitError)] {
        let pushing = unanswered(Stopped::Started(started));
        assert!(
            matches!(&pushing, Err(PublishError::Pushing(error)) if error.code() == code),
            "{code:?}: {:?}",
            pushing.err().map(crate::Error::from)
        );
    }
}
