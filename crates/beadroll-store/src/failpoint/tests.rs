use beadroll_test_support::{Gate, alongside};

use super::*;

use crate::testing::points;

fn refused(spec: &str) -> String {
    match points(spec) {
        Err(Error::Config(message)) => message,
        other => panic!("{spec:?} was not refused: {other:?}"),
    }
}

#[test]
fn a_spec_fires_at_its_first_hit_unless_told_otherwise() {
    let fp = points("backoff=skip").unwrap();
    assert_eq!(fp.hit("backoff"), Some(Fired::Skip));
    assert_eq!(fp.hit("backoff"), None);
    assert_eq!(fp.hit("push.before"), None);
    let fp = points("backoff@nth(3)=skip").unwrap();
    let hits: Vec<_> = (0..5).map(|_| fp.hit("backoff")).collect();
    assert_eq!(hits, [None, None, Some(Fired::Skip), None, None]);
    let fp = points("backoff@always=skip").unwrap();
    assert!((0..12).all(|_| fp.hit("backoff") == Some(Fired::Skip)));
    assert_eq!(fp.hits("backoff"), 12);
    assert_eq!(
        fp.hits("push.before"),
        0,
        "a point no spec names is not counted"
    );
}

#[test]
fn every_action_reads_as_its_point_takes_it() {
    let fp = points(
        " push.reply@always=fail-reply ; publish.result=error(REMOTE_UNREACHABLE);\
         atomic-write:pending/=errno(ENOSPC);append.mid=torn-sigkill;clock@always=offset(-48h);\
         push.before=sleep(1);ownership.after-confirm=error(IO);\
         atomic-flush:pending/=errno(ENOSPC);atomic-flushed:pending/=count;\
         dir-flush:claims/=errno(EIO)",
    )
    .unwrap();
    assert_eq!(
        fp.hit("ownership.after-confirm"),
        Some(Fired::Error(Code::Io))
    );
    assert_eq!(fp.hit("push.reply"), Some(Fired::FailReply));
    assert_eq!(
        fp.hit("publish.result"),
        Some(Fired::Error(Code::RemoteUnreachable))
    );
    assert_eq!(fp.hit("append.mid"), Some(Fired::TornSigkill));
    assert_eq!(
        fp.hit("clock"),
        Some(Fired::Offset(-48 * 3_600_000_000_000))
    );
    assert_eq!(fp.hit("push.before"), None);
    let written = Path::new("/s/ws/pending/x.json");
    assert_eq!(fp.hit_path("atomic-written", written), None);
    assert!(matches!(
        fp.hit_path("atomic-flush", written),
        Some(Fired::Errno(_))
    ));
    assert_eq!(fp.hit_path("atomic-flushed", written), None);
    assert_eq!(fp.hits("atomic-flushed:pending/"), 1);
    assert_eq!(
        fp.hit_path("atomic-write", Path::new("/s/ws/meta.json")),
        None
    );
    assert!(matches!(
        fp.hit_path("atomic-write", written),
        Some(Fired::Errno(_))
    ));
    assert_eq!(fp.hit_path("dir-flush", written), None);
    assert_eq!(
        fp.hit_path(
            "dir-flush",
            Path::new("/s/ws/events/0000ab01/claims/x.json")
        ),
        Some(Fired::Errno(rustix::io::Errno::IO.raw_os_error()))
    );
    assert_eq!(
        points("clock=at(4429000000000000000)")
            .unwrap()
            .hit("clock"),
        Some(Fired::At(4_429_000_000_000_000_000))
    );
}

#[test]
fn what_cannot_fire_as_written_is_refused() {
    for spec in [
        "backoff",
        "nonsense=skip",
        "backoff=explode",
        "backoff=count(2)",
        "backoff@nth(0)=skip",
        "backoff@sometimes=skip",
        "backoff=skip;backoff@always=skip",
        "push.before=skip",
        "clock=exit(1)",
        "atomic-write:=sigkill",
        "atomic-written:x=errno(ENOSPC)",
        "atomic-flush:=sigkill",
        "atomic-flushed:x=errno(ENOSPC)",
        "dir-flush:=count",
        "dir-flush:x=skip",
        "publish.result=error(NO_SUCH_CODE)",
        "push.before=error(IO)",
        "backoff=exit(nine)",
        "backoff=sleep(1",
        "clock=offset(5)",
    ] {
        assert!(refused(spec).starts_with("BEAD_FAILPOINTS: "), "{spec}");
    }
    assert!(points("").unwrap().hit("backoff").is_none());
}

#[test]
fn count_records_every_matching_hit_without_firing() {
    let fp = points("push.before=count;atomic-write:pending/@always=count").unwrap();
    let pending = Path::new("/s/ws/pending/x.json");
    for _ in 0..3 {
        assert_eq!(fp.hit("push.before"), None);
        assert_eq!(fp.hit_path("atomic-write", pending), None);
    }
    assert_eq!(fp.hit_path("atomic-written", pending), None);
    assert_eq!(
        fp.hit_path("atomic-write", Path::new("/s/ws/meta.json")),
        None
    );
    assert_eq!(fp.hits("push.before"), 3);
    assert_eq!(fp.hits("atomic-write:pending/"), 3);
    assert_eq!(fp.hits("push.after-ok"), 0);
}

#[test]
fn a_pause_waits_for_its_go_file() {
    let dir = tempfile::tempdir().unwrap();
    let gate = Gate::from_path(dir.path().join("gate"));
    let fp = points(&gate.at("push.before")).unwrap();
    let (result, met) = alongside(
        || fp.hit("push.before"),
        |finished| gate.meet(finished, || ()),
    );
    assert_eq!(result, None);
    assert_eq!(met, Some(()), "push did not reach the gate");
}

#[test]
fn the_real_clock_is_not_moved_by_offsets_or_the_clock_failpoint() {
    let day = 86_400 * 1_000_000_000_i128;
    let shifted = crate::Clock::shifted(-2 * day);
    let pointed = crate::Clock::with_failpoints(std::sync::Arc::new(
        points("clock@always=offset(-48h)").unwrap(),
    ));
    for clock in [&shifted, &pointed] {
        let real = clock.real_ns();
        assert!(clock.now_ns() < real - day, "{clock:?}");
        assert!(
            (crate::Clock::system().now_ns() - real).abs() < day,
            "{clock:?}"
        );
    }
}
