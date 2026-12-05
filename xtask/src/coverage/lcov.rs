use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct File {
    pub(super) path: String,
    lines: Vec<(u32, u64)>,
}

impl File {
    pub(super) fn total(&self) -> usize {
        self.lines.len()
    }

    pub(super) fn covered(&self) -> usize {
        self.lines.iter().filter(|(_, hits)| *hits > 0).count()
    }

    pub(super) fn unreached(&self) -> Vec<(u32, u32)> {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        let mut open = false;
        for &(line, hits) in &self.lines {
            if hits > 0 {
                open = false;
                continue;
            }
            match runs.last_mut() {
                Some(run) if open => run.1 = line,
                _ => {
                    runs.push((line, line));
                    open = true;
                }
            }
        }
        runs
    }
}

pub(super) fn parse(text: &str, root: &Path) -> Result<Vec<File>, String> {
    let mut files: Vec<File> = Vec::new();
    for (index, entry) in text.lines().enumerate() {
        let at = index + 1;
        if let Some(path) = entry.strip_prefix("SF:") {
            let relative = Path::new(path)
                .strip_prefix(root)
                .unwrap_or(Path::new(path));
            files.push(File {
                path: relative.to_string_lossy().into_owned(),
                lines: Vec::new(),
            });
        } else if let Some(record) = entry.strip_prefix("DA:") {
            let mut fields = record.split(',');
            let line = fields.next().and_then(|line| line.parse().ok());
            let hits = fields.next().and_then(|hits| hits.parse().ok());
            let (Some(line), Some(hits)) = (line, hits) else {
                return Err(format!("line {at}: not a line and its count: {entry}"));
            };
            let Some(file) = files.last_mut() else {
                return Err(format!("line {at}: a DA record before any SF record"));
            };
            file.lines.push((line, hits));
        }
    }
    Ok(files)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPORT: &str = "\
TN:
SF:/repo/crates/a/src/lib.rs
FN:1,f
FNDA:3,f
FNF:1
FNH:1
DA:1,3
DA:2,0
DA:3,0
DA:5,2
DA:7,0
DA:8,0
LF:6
LH:2
end_of_record
SF:/elsewhere/b.rs
DA:1,1,abc123
end_of_record
";

    #[test]
    fn a_report_is_read_by_its_files_and_their_lines() {
        let files = parse(REPORT, Path::new("/repo")).unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "crates/a/src/lib.rs");
        assert_eq!((files[0].covered(), files[0].total()), (2, 6));
        assert_eq!(
            files[1].path, "/elsewhere/b.rs",
            "outside the root as it was"
        );
        assert_eq!(
            files[1].lines,
            [(1, 1)],
            "a checksum after the count is set aside"
        );
    }

    #[test]
    fn lines_that_never_ran_are_runs_that_a_line_that_ran_ends() {
        let files = parse(REPORT, Path::new("/repo")).unwrap();
        assert_eq!(files[0].unreached(), [(2, 3), (7, 8)]);
        assert_eq!(files[1].unreached(), []);
    }

    #[test]
    fn a_record_that_does_not_read_is_an_error_naming_its_line() {
        let root = Path::new("/repo");
        let error = |text: &str| parse(text, root).unwrap_err();
        let unread = "line 2: not a line and its count";
        assert!(error("SF:/repo/a.rs\nDA:x,1\n").starts_with(unread));
        assert!(error("SF:/repo/a.rs\nDA:3,many\n").starts_with(unread));
        assert!(error("SF:/repo/a.rs\nDA:3\n").starts_with(unread));
        assert!(error("DA:3,1\n").starts_with("line 1: a DA record before"));
    }
}
