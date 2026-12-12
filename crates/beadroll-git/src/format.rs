use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ObjectFormat {
    Sha1,
    Sha256,
}

impl ObjectFormat {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "sha1" => Some(Self::Sha1),
            "sha256" => Some(Self::Sha256),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    pub const fn hex_len(self) -> usize {
        match self {
            Self::Sha1 => 40,
            Self::Sha256 => 64,
        }
    }

    pub const fn raw_len(self) -> usize {
        self.hex_len() / 2
    }

    pub const fn from_hex_len(len: usize) -> Option<Self> {
        match len {
            40 => Some(Self::Sha1),
            64 => Some(Self::Sha256),
            _ => None,
        }
    }
}

impl std::fmt::Display for ObjectFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredFormat {
    Absent,
    Named(ObjectFormat),
    Unsure,
}

pub fn stored_format(git_dir: &Path) -> StoredFormat {
    match std::fs::symlink_metadata(git_dir) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return StoredFormat::Absent;
        }
        Err(_) => return StoredFormat::Unsure,
    }
    match std::fs::read(git_dir.join("config")) {
        Ok(text) => named_format(&text).map_or(StoredFormat::Unsure, StoredFormat::Named),
        Err(_) => StoredFormat::Unsure,
    }
}

fn named_format(text: &[u8]) -> Option<ObjectFormat> {
    #[derive(PartialEq)]
    enum Section {
        None,
        Core,
        Extensions,
        Other,
    }
    let mut section = Section::None;
    let mut format: Option<&[u8]> = None;
    let mut version: Option<&[u8]> = None;
    for line in text.split(|b| *b == b'\n') {
        let line = trim(line);
        if line.is_empty() || line.starts_with(b"#") || line.starts_with(b";") {
            continue;
        }
        if let Some(header) = line.strip_prefix(b"[") {
            let name = header.strip_suffix(b"]")?;
            section = match name.iter().position(|b| *b == b' ') {
                None if plain_name(name) => {
                    if name.eq_ignore_ascii_case(b"extensions") {
                        Section::Extensions
                    } else if name.eq_ignore_ascii_case(b"core") {
                        Section::Core
                    } else {
                        Section::Other
                    }
                }
                Some(at) if plain_name(&name[..at]) && plain_subsection(&name[at + 1..]) => {
                    Section::Other
                }
                _ => return None,
            };
            continue;
        }
        let key_end = line
            .iter()
            .position(|b| !(b.is_ascii_alphanumeric() || *b == b'-'))
            .unwrap_or(line.len());
        let (key, rest) = line.split_at(key_end);
        if !key.first().is_some_and(u8::is_ascii_alphabetic) || section == Section::None {
            return None;
        }
        let rest = trim(rest);
        let value = match rest.strip_prefix(b"=") {
            Some(value) => trim(value),
            None if rest.is_empty() => &b""[..],
            None => return None,
        };
        if value
            .iter()
            .any(|b| matches!(b, b'"' | b'\\' | b'#' | b';'))
        {
            return None;
        }
        if section == Section::Extensions && key.eq_ignore_ascii_case(b"objectformat") {
            format = Some(value);
        }
        if section == Section::Core && key.eq_ignore_ascii_case(b"repositoryformatversion") {
            version = Some(value);
        }
    }
    let named = match (version, format) {
        (Some(b"1"), format) => format.unwrap_or(b"sha1"),
        (Some(b"0"), None) => b"sha1",
        _ => return None,
    };
    ObjectFormat::parse(std::str::from_utf8(named).ok()?)
}

fn plain_name(name: &[u8]) -> bool {
    !name.is_empty() && name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

fn plain_subsection(text: &[u8]) -> bool {
    text.len() >= 2
        && text.starts_with(b"\"")
        && text.ends_with(b"\"")
        && !text[1..text.len() - 1]
            .iter()
            .any(|b| matches!(b, b'"' | b'\\'))
}

fn trim(line: &[u8]) -> &[u8] {
    let blank = |b: &u8| matches!(b, b' ' | b'\t' | b'\r');
    let start = line.iter().position(|b| !blank(b)).unwrap_or(line.len());
    let end = line
        .iter()
        .rposition(|b| !blank(b))
        .map_or(start, |at| at + 1);
    &line[start..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_config_names_its_format() {
        let sha256 = b"[core]\n\trepositoryformatversion = 1\n\tbare = true\n\
                       \tsharedrepository = 0600\n[extensions]\n\tobjectformat = sha256\n";
        assert_eq!(named_format(sha256), Some(ObjectFormat::Sha256));
        let sha1 = b"[core]\n\trepositoryformatversion = 0\n\tbare = true\n";
        assert_eq!(named_format(sha1), Some(ObjectFormat::Sha1));
        let cased = b"[Extensions]\n\tObjectFormat=sha256\n[remote \"x\"]\n\turl = /a/b\n\
                      [Core]\n\tRepositoryFormatVersion=1\n";
        assert_eq!(named_format(cased), Some(ObjectFormat::Sha256));
        let subsection =
            b"[extensions \"x\"]\n\tobjectformat = sha256\n[core]\n\trepositoryformatversion = 1\n";
        assert_eq!(named_format(subsection), Some(ObjectFormat::Sha1));
    }

    #[test]
    fn anything_else_is_left_to_git() {
        let v1 = b"[core]\n\trepositoryformatversion = 1\n";
        for text in [
            &b"[extensions] objectformat = sha256\n"[..],
            b"objectformat = sha256\n",
            b"[extensions]\n\tobjectformat = \"sha256\"\n",
            b"[extensions]\n\tobjectformat = sha256 # x\n",
            b"[extensions]\n\tobjectformat = SHA256\n",
            b"[extensions]\n\tobjectformat\n",
            b"[extensions.x]\n\tobjectformat = sha256\n",
            b"\xef\xbb\xbf[core]\n",
            b"[core\n",
        ] {
            let text = [text, v1].concat();
            assert_eq!(named_format(&text), None, "{text:?}");
        }
        let sha256 = "[extensions]\n\tobjectformat = sha256\n";
        for core in [
            "[core]\n\tbare = true\n",
            "[core]\n\trepositoryformatversion = 0\n",
            "[core]\n\trepositoryformatversion = 2\n",
            "[core]\n\trepositoryformatversion = 01\n",
            "[core]\n\trepositoryformatversion\n",
            "[core \"x\"]\n\trepositoryformatversion = 1\n",
        ] {
            let text = format!("{core}{sha256}");
            assert_eq!(named_format(text.as_bytes()), None, "{text:?}");
        }
        let unversioned = b"[core]\n\tbare = true\n";
        assert_eq!(named_format(unversioned), None);
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            stored_format(&dir.path().join("none")),
            StoredFormat::Absent
        );
        assert_eq!(stored_format(dir.path()), StoredFormat::Unsure);
    }

    #[test]
    fn a_repository_git_made_names_the_format_git_reports() {
        for format in ["sha1", "sha256"] {
            let (dir, env) = crate::testing::bare(format);
            let reported = env.git(["rev-parse", "--show-object-format"]).string();
            assert_eq!(reported.unwrap(), format);
            let stored = stored_format(&dir.path().join("r.git"));
            assert_eq!(
                stored,
                StoredFormat::Named(ObjectFormat::parse(format).unwrap())
            );
        }
    }

    #[test]
    fn a_format_is_named_only_where_git_reads_it() {
        for format in ["sha1", "sha256"] {
            for version in [None, Some("0"), Some("1"), Some("01"), Some("2")] {
                let (dir, env) = crate::testing::bare(format);
                let git_dir = dir.path().join("r.git");
                let config = git_dir.join("config");
                let text = std::fs::read_to_string(&config).unwrap();
                let mut kept: String = text
                    .lines()
                    .filter(|line| !line.trim().starts_with("repositoryformatversion"))
                    .map(|line| format!("{line}\n"))
                    .collect();
                if let Some(version) = version {
                    kept.push_str(&format!("[core]\n\trepositoryformatversion = {version}\n"));
                }
                std::fs::write(&config, kept).unwrap();
                let git = env
                    .git(["rev-parse", "--show-object-format"])
                    .run()
                    .unwrap();
                let case = format!("{format}, version {version:?}");
                let expected = match (format, version) {
                    ("sha1", Some("0" | "1")) | ("sha256", Some("1")) => {
                        let why = String::from_utf8_lossy(&git.stderr);
                        assert!(git.success(), "{case}: {why}");
                        assert_eq!(git.stdout_text(), format, "{case}");
                        StoredFormat::Named(ObjectFormat::parse(format).unwrap())
                    }
                    _ => StoredFormat::Unsure,
                };
                assert_eq!(stored_format(&git_dir), expected, "{case}");
            }
        }
        let (dir, env) = crate::testing::bare("sha256");
        let config = dir.path().join("r.git").join("config");
        let text = std::fs::read_to_string(&config).unwrap();
        let unversioned = text.replace("\trepositoryformatversion = 1\n", "");
        assert_ne!(unversioned, text);
        std::fs::write(&config, unversioned).unwrap();
        let reported = env.git(["rev-parse", "--show-object-format"]).string();
        assert_eq!(reported.unwrap(), "sha1");
    }
}
