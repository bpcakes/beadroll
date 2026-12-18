use super::*;
use crate::{Settings, testing::workspace};

fn settings(home: &std::path::Path, spare: usize, spec: Option<&str>) -> Workspace {
    let mut settings = Settings::at_home(home, spec);
    settings.prepare_workers = spare;
    workspace(settings, "store")
}

#[test]
fn the_budget_keeps_small_lists_and_single_cpu_reads_serial() {
    assert_eq!(helpers(MIN_FILES - 1, usize::MAX), 0);
    assert_eq!(helpers(usize::MAX, 0), 0);
    assert_eq!(helpers(MIN_FILES, 1), 1);
    assert_eq!(helpers(MANY_FILES - 1, usize::MAX), 3);
    assert_eq!(helpers(MANY_FILES, 2), 2);
    assert_eq!(helpers(MANY_FILES, usize::MAX), MAX_READERS);
    assert_eq!(helpers(usize::MAX, usize::MAX), MAX_READERS);
}

#[test]
fn orders_bytes_and_errors_by_input_and_restarts_at_the_first_oversized_file() {
    let home = tempfile::tempdir().unwrap();
    let mut names = Vec::new();
    for i in 0..13u8 {
        let path = home.path().join(i.to_string());
        std::fs::write(&path, [i]).unwrap();
        names.push(path);
    }
    let mut files: Vec<_> = names
        .iter()
        .cycle()
        .take(MIN_FILES + CHUNK * 19 + 3)
        .cloned()
        .collect();
    let big = home.path().join("big");
    std::fs::write(&big, vec![42; LIMIT as usize + 1]).unwrap();
    let link = home.path().join("link");
    std::os::unix::fs::symlink(&names[4], &link).unwrap();
    let absent = home.path().join("absent");
    let at = MIN_FILES + 3;
    let snapshot = |files: &[PathBuf], spare| {
        let ws = settings(home.path(), spare, None);
        let mut out = Vec::new();
        visit(&ws, files, |path, bytes| {
            out.push((path.to_owned(), bytes.map_err(|e| e.kind())));
            Ok(())
        })
        .unwrap();
        out
    };
    for target in [&names[4], &big, &link, &absent] {
        assert_eq!(read_ahead(target, LIMIT).is_some(), target == &names[4]);
        files[at] = target.clone();
        let expected = snapshot(&files, 0);
        assert_eq!(expected.len(), files.len());
        if target == &big {
            assert_eq!(expected[at].1.as_ref().unwrap().0.len(), LIMIT as usize + 1);
        } else if target == &absent {
            assert_eq!(expected[at].1, Err(io::ErrorKind::NotFound));
        } else {
            assert_eq!(expected[at].1.as_ref().unwrap().0, [4]);
        }
        for n in 1..=3 {
            assert_eq!(snapshot(&files, n), expected);
        }
    }
}

#[test]
fn stops_consuming_on_the_first_error_and_preserves_injected_read_order() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("claim");
    std::fs::write(&file, b"ok").unwrap();
    let files = vec![file; MANY_FILES + CHUNK * 21];
    for spec in [None, Some("journal.read-attempt@nth(34)=errno(EIO)")] {
        let ws = settings(home.path(), MAX_READERS, spec);
        let mut seen = 0;
        let result = visit(&ws, &files, |_, bytes| {
            seen += 1;
            if seen == 34 {
                assert_eq!(bytes.is_err(), spec.is_some());
                Err(Error::Validation("stopped".into()))
            } else {
                assert_eq!(bytes.unwrap().0, b"ok");
                Ok(())
            }
        });
        assert_eq!(seen, 34);
        assert!(matches!(result, Err(Error::Validation(_))));
        if spec.is_some() {
            assert_eq!(ws.settings.failpoints.hits("journal.read-attempt"), 34);
        }
    }
}
