use super::*;

fn buffered(journal: &mut Journal, data: &[u8]) {
    let lines: Vec<_> = data.split(|b| *b == b'\n').collect();
    let mut records = Vec::new();
    for (number, line) in lines.iter().enumerate() {
        if strip_bytes(line).is_empty() {
            continue;
        }
        match journal.read_line(line) {
            Ok(record) => records.push(record),
            Err(_) if number + 1 == lines.len() => break,
            Err(_) => journal.report(Problem::new(
                None,
                format!("part:{}", number + 1),
                "line is not valid JSON",
            )),
        }
    }
    for (envelope, digest) in records {
        journal.add_for_replay(envelope, digest, "a", "part", JournalOrder::Sequenced);
    }
}

#[test]
fn streaming_preserves_records_and_problem_order_across_segments_and_torn_tails() {
    let valid = br#"{"v":1,"id":"01a11621-e285-7398-ab1c-b9af4864eaa2","replica":"a","deps":[],"op":"init","data":{}}"#;
    let choices: &[&[u8]] = &[valid, b" \r", b"{", b"[]", b"{}", b"\xff", b""];
    let mut start = Journal::new();
    start.add_segment(b"???\nnull\n", "a", "previous");
    for &a in choices {
        for &b in choices {
            for &c in choices {
                let data = [a, b, c].join(&b'\n');
                let mut expected = start.clone();
                let mut actual = start.clone();
                buffered(&mut expected, &data);
                actual.add_segment(&data, "a", "part");
                assert_eq!(actual.raw, expected.raw, "{data:?}");
                assert_eq!(actual.invalid, expected.invalid, "{data:?}");
                actual.settle();
                expected.settle();
                assert_eq!(actual.events, expected.events);
                assert_eq!(actual.order, expected.order);
                assert_eq!(actual.invalid, expected.invalid);
            }
        }
    }
}

#[test]
fn newline_offsets_preserve_empty_lines_and_arbitrary_bytes() {
    let mut data: Vec<u8> = (0..=255).collect();
    data.extend_from_slice(b"\n\n");
    for start in 0..=data.len() {
        for end in start..=data.len() {
            let bytes = &data[start..end];
            assert!(
                lines(bytes).eq(bytes.split(|b| *b == b'\n')),
                "{start}..{end}"
            );
        }
    }
}
