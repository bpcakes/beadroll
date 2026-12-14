use super::*;
use crate::testing::{assert_reaped, bare};

#[test]
fn negative_answers_and_invalid_names_leave_the_reader_in_sync() {
    let (_dir, env) = bare("sha1");
    let mut objects = Objects::new(&env);
    assert_eq!(objects.get("bad\nname"), Err(ReadError::Rejected));
    assert!(objects.session.pid().is_none());
    objects.start().unwrap();
    let pid = objects.session.pid().unwrap();
    objects.start().unwrap();
    assert_eq!(objects.name("refs/beads/none"), Err(ReadError::Missing));
    assert_eq!(
        objects.get_bounded(&oid(&"b".repeat(40)), 0),
        Err(WalkError::Read(ReadError::Missing))
    );
    for name in ["", "bad\rname", "bad\0name"] {
        assert_eq!(objects.get(name), Err(ReadError::Rejected));
    }
    let oid = make_blob(&env, "content");
    assert_eq!(objects.get(&oid).unwrap().data, b"content");
    assert_eq!(objects.session.pid(), Some(pid));
    objects.stop();
    assert_reaped(pid);
    let oid = Oid::parse(&oid).unwrap();
    assert_eq!(objects.name(oid.as_str()), Ok(oid.clone()));
    let pid = objects.session.pid().unwrap();
    assert_eq!(objects.get_bounded(&oid, 6), Err(WalkError::TooLarge));
    assert_reaped(pid);
    assert_eq!(objects.get_bounded(&oid, 7).unwrap().data, b"content");
}

fn assert_restarted(objects: &mut Objects, name: &str, expected: &[u8]) {
    let pid = objects.session.pid().unwrap();
    assert_eq!(objects.get(name), Err(ReadError::BrokenSession));
    assert_reaped(pid);
    assert_eq!(objects.get(name).unwrap().data, expected);
}

#[test]
fn a_malformed_batch_header_or_body_discards_the_process_and_its_unread_bytes() {
    let (_dir, env) = bare("sha1");
    let mut objects = Objects::new(&env);
    let oid = make_blob(&env, "abc");
    for reply in [
        "wrong-name missing\n".to_owned(),
        "invalid header\n".to_owned(),
        format!("{oid} blob 3\nabc!"),
        format!("{oid} nonsense 3\nabc\n"),
    ] {
        let mut process =
            Process::start(&env, ["-c", "alias.echo-lines=!cat", "echo-lines"]).unwrap();
        process
            .send(format!("{reply}{oid} blob 3\nbad\n").as_bytes())
            .unwrap();
        objects.session.use_process(process);
        assert_restarted(&mut objects, &oid, b"abc");
    }
}

#[test]
fn an_ambiguous_abbreviation_is_rejected_without_restarting_the_reader() {
    let (_dir, env) = bare("sha1");
    let [first, second] = ["payload 6", "payload 195"].map(|text| make_blob(&env, text));
    let prefix = &first[..4];
    assert!(second.starts_with(prefix));
    let mut objects = Objects::new(&env);
    objects.start().unwrap();
    let pid = objects.session.pid().unwrap();
    assert_eq!(objects.get(prefix), Err(ReadError::Rejected));
    assert_eq!(objects.get(&first).unwrap().data, b"payload 6");
    assert_eq!(objects.session.pid(), Some(pid));
}

#[test]
fn a_truncated_body_is_reaped_before_the_next_request() {
    let (_dir, env) = bare("sha1");
    let oid = make_blob(&env, "content");
    let short = format!("alias.short=!read line && printf '{oid} blob 7\\ncon'");
    let mut objects = Objects::new(&env);
    objects
        .session
        .use_process(Process::start(&env, ["-c", &short, "short"]).unwrap());
    assert_restarted(&mut objects, &oid, b"content");
}
