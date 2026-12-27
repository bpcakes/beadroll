use super::*;
use crate::FileMode;
use crate::fs::write_atomic;
use crate::listing::Keys;
use crate::projection::{Sourced, Sources, projection_sourced};

#[derive(Clone, Copy, Debug)]
enum How {
    Replayed,
    Stored,
    Appended,
    Uncached,
}

fn setup(how: How) -> (tempfile::TempDir, Workspace) {
    let home = tempfile::tempdir().unwrap();
    let build = (!matches!(how, How::Uncached)).then_some("this build");
    let ws = store(home.path(), build);
    begun(&ws);
    offline_claim(&ws, 5, 4, 2);
    if matches!(how, How::Stored | How::Appended) {
        assert!(replays(&ws));
    }
    if matches!(how, How::Appended) {
        append_events(&ws, writer_id(HERE), &[title(6, &[5], 2, "later")]).unwrap();
    }
    (home, ws)
}

fn replaced(ws: &Workspace, path: &Path) {
    let bytes = std::fs::read(path).unwrap();
    write_atomic(path, &bytes, FileMode::Private, &ws.settings.failpoints).unwrap();
}

type Write = fn(&Workspace);

fn writes() -> Vec<(&'static str, Write)> {
    vec![
        ("an event appended to a segment", |ws| {
            append_events(ws, writer_id(HERE), &[title(7, &[6], 2, "window")]).unwrap();
        }),
        ("a segment of another machine", |ws| {
            let folder = ws.events_dir.join("0000bb02");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("000001.jsonl"), b"").unwrap();
        }),
        ("a segment replaced by the same bytes", |ws| {
            replaced(ws, &segment(ws));
        }),
        ("a segment removed", |ws| {
            std::fs::remove_file(segment(ws)).unwrap();
        }),
        ("an attempt file written", |ws| {
            offline_claim(ws, 8, 5, 3);
        }),
        ("an attempt file replaced by the same bytes", |ws| {
            let path = claimed(ws, 5);
            replaced(ws, &path);
            ws.forget_claims(&path);
        }),
        ("an attempt file removed", |ws| {
            let path = claimed(ws, 5);
            std::fs::remove_file(&path).unwrap();
            ws.forget_claims(&path);
        }),
        ("an attempt file rewritten in place, announced", |ws| {
            let path = claimed(ws, 5);
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::write(&path, text.replace("offline", "online")).unwrap();
            ws.forget_claims(&path);
        }),
        (
            "an attempt file replaced by the same bytes, unannounced",
            |ws| {
                replaced(ws, &claimed(ws, 5));
                aged(&claims(ws));
            },
        ),
        ("an attempt file removed, unannounced", |ws| {
            std::fs::remove_file(claimed(ws, 5)).unwrap();
            aged(&claims(ws));
        }),
        (
            "an attempt file added to a claims directory, unannounced",
            |ws| {
                std::fs::write(claimed(ws, 8), b"{}\n").unwrap();
                aged(&claims(ws));
            },
        ),
        ("a claims directory of another machine, unannounced", |ws| {
            let folder = ws.events_dir.join("0000bb02").join("claims");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(format!("{}.json", id(8))), b"{}\n").unwrap();
        }),
    ]
}

fn for_each_source(check: impl Fn(&Workspace, Sourced, &str)) {
    for how in [How::Replayed, How::Stored, How::Appended, How::Uncached] {
        for locked in [false, true] {
            let (_home, ws) = setup(how);
            let _guard = locked.then(|| ws.lock().unwrap());
            let read = projection_sourced(&ws).unwrap();
            check(&ws, read, &format!("{how:?}, locked {locked}"));
        }
    }
}

#[test]
fn a_projection_is_current_while_the_journal_is_the_one_it_was_made_from() {
    for_each_source(|ws, read, message| {
        let state = answers(read.state());
        let projection = read.into_current(ws);
        assert_eq!(
            projection.map(|p| answers(p.state())),
            Some(state),
            "{message}"
        );
    });
}

#[test]
fn a_projection_is_not_current_once_a_journal_file_is_written() {
    for (what, write) in writes() {
        for_each_source(|ws, read, message| {
            write(ws);
            assert!(read.into_current(ws).is_none(), "{message}: {what}");
            assert!(replays(ws), "{message}: {what}");
        });
    }
}

#[test]
fn a_projection_read_after_the_write_is_current() {
    let (_home, ws) = setup(How::Stored);
    let _guard = ws.lock().unwrap();
    let read = projection_sourced(&ws).unwrap();
    append_events(&ws, writer_id(HERE), &[title(7, &[5], 2, "window")]).unwrap();
    assert!(read.into_current(&ws).is_none());
    let again = projection_sourced(&ws).unwrap();
    let state = answers(again.state());
    let projection = again.into_current(&ws).expect("current once read again");
    assert_eq!(answers(projection.state()), state);
    assert!(state.contains("window"), "{state}");
}

#[test]
fn a_projection_that_cannot_name_its_files_is_not_current() {
    let (_home, ws) = setup(How::Stored);
    let _guard = ws.lock().unwrap();
    let read = projection_sourced(&ws).unwrap();
    let projection = read.into_projection();
    assert!(
        Sourced::new(projection, None, None)
            .into_current(&ws)
            .is_none()
    );
    let nameless: Keys = Arc::from([None]);
    let (paths, stamp) = (Arc::from([PathBuf::from("a")]), Some(Arc::from([])));
    assert!(Sources::of(Vec::new(), paths, nameless, stamp).is_none());
    let keys: Keys = Arc::from([]);
    assert!(Sources::of(Vec::new(), Arc::from([]), keys, None).is_none());
}

#[test]
fn each_comparison_of_the_sources_is_made() {
    type Alter = fn(&mut Sources);
    let alterations: [(&str, Alter); 5] = [
        ("a segment's identity", |sources| {
            let (_, key) = &mut sources.segments[0];
            *key = key.up_to(key.len() + 1);
        }),
        ("a segment's name", |sources| {
            sources.segments[0].0.push('x');
        }),
        ("an attempt file's name", |sources| {
            let mut names = sources.attempts.to_vec();
            names[0].set_extension("other");
            sources.attempts = names.into();
        }),
        ("an attempt file's identity", |sources| {
            let mut keys = sources.keys.to_vec();
            keys[0] = keys[0].map(|key| key.up_to(key.len() + 1));
            sources.keys = keys.into();
        }),
        ("a claims directory's identity", |sources| {
            sources.stamp = Arc::from([]);
        }),
    ];
    for (what, alter) in alterations {
        for_each_source(|ws, mut read, message| {
            alter(read.sources.as_mut().expect("sources"));
            assert!(read.into_current(ws).is_none(), "{message}: {what}");
        });
    }
}
