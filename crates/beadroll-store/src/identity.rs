use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

use crate::layout;
use beadroll_core::json::{self, Fields, Format, Value};
use beadroll_git::IoError;

use crate::error::Error;
use crate::fs::{FileMode, flush_parent, fsync, json_text, private_dir};
use crate::settings::{Clock, Settings};

pub fn uuid7(clock: &Clock) -> String {
    let millis = (clock.now_ns().div_euclid(1_000_000) as u128) & ((1 << 48) - 1);
    let random = uuid::Uuid::new_v4().as_u128();
    let value = millis << 80
        | 0x7 << 76
        | ((random >> 64) & 0xfff) << 64
        | 0b10 << 62
        | (random & ((1 << 62) - 1));
    uuid::Uuid::from_u128(value).hyphenated().to_string()
}

pub fn hex_token(n: usize) -> String {
    let mut out = String::new();
    while out.len() < n {
        out.push_str(&uuid::Uuid::new_v4().simple().to_string());
    }
    out.truncate(n);
    out
}

pub fn is_replica_id(id: &str) -> bool {
    id.len() == 8 && beadroll_core::text::is_lower_hex(id.as_bytes())
}

pub fn replica_id(settings: &Settings) -> Result<Option<String>, Error> {
    let path = settings.home()?.join(layout::REPLICA);
    if !path.exists() {
        return Ok(None);
    }
    read_replica_id(&path).map(Some)
}

pub fn ensure_replica_id(settings: &Settings) -> Result<String, Error> {
    let home = settings.home()?;
    let path = home.join(layout::REPLICA);
    if !path.exists() {
        private_dir(&home, &settings.failpoints)?;
        mint(&path, settings)?;
    }
    read_replica_id(&path)
}

fn read_replica_id(path: &Path) -> Result<String, Error> {
    let raw = std::fs::read(path).map_err(|error| {
        Error::io_message(format!(
            "{}: {} (fix its access; do not replace it: the claims this machine holds belong to \
             that identity)",
            beadroll_git::strerror(&error),
            path.display()
        ))
    })?;
    let ident = json_text(&raw)
        .ok()
        .and_then(|value| match value.get("id") {
            Some(Value::Str(id)) if is_replica_id(id) => Some(id.clone()),
            _ => None,
        });
    ident.ok_or_else(|| {
        Error::Identity(format!(
            "{} is not a valid machine identity; restore it, or move it aside to mint a new one \
             (claims held under the old identity then need `bead takeover`)",
            path.display()
        ))
    })
}

fn mint(path: &Path, settings: &Settings) -> Result<(), Error> {
    let tmp = path.with_file_name(format!(".replica.{}.tmp", std::process::id()));
    let body = Fields::new()
        .with("id", hex_token(8))
        .with("alias", short_hostname())
        .into_value();
    let text = json::write(&body, Format::ASCII)?;
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(FileMode::Private.bits())
        .open(&tmp)
        .map_err(|e| IoError::at(&e, &tmp))
        .and_then(|mut file| {
            file.write_all(text.as_bytes())
                .map_err(|e| IoError::at(&e, path))?;
            fsync(&file, path)
        });
    if let Err(error) = written {
        let _ = std::fs::remove_file(&tmp);
        return Err(Error::Io(error));
    }
    settings.failpoints.hit("identity.before-link");
    let linked = match std::fs::hard_link(&tmp, path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(IoError::at(&error, path)),
    };
    crate::journal::remove(&tmp)?;
    linked.map_err(Error::Io)?;
    flush_parent(path, &settings.failpoints)
}

fn short_hostname() -> String {
    let uname = rustix::system::uname();
    let name = uname.nodename().to_string_lossy();
    name.split('.').next().unwrap_or_default().to_owned()
}

pub fn machine_aliases(settings: &Settings) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(home) = settings.home() else {
        return out;
    };
    let read = |name: &str| crate::fs::read_json_text(&home.join(name));
    if let Ok(Value::Object(own)) = read(layout::REPLICA)
        && let Some(Value::Str(id)) = own.get("id")
    {
        let alias = match own.get("alias") {
            Some(Value::Str(alias)) => alias.clone(),
            _ => id.clone(),
        };
        out.insert(id.clone(), alias);
    }
    if let Ok(Value::Object(aliases)) = read(layout::ALIASES) {
        for (id, alias) in *aliases {
            if let Value::Str(alias) = alias {
                out.insert(id, alias);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replica_ids_are_eight_lowercase_hex_digits() {
        for good in ["00000000", "0123abcd", "deadbeef", "ffffffff"] {
            assert!(is_replica_id(good), "{good:?}");
        }
        for bad in [
            "",
            ".",
            "..",
            "0000ab0",
            "0000ab012",
            "0000AB01",
            "0000ab0g",
            "0000ab0\n",
            "0000ab0\t",
            "\"0000ab\"",
            "0000ab0 ",
            "0000/b01",
            "0000ab0\0",
            "0000ab0\x01",
            "café0001",
        ] {
            assert!(!is_replica_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn event_ids_are_uuid7_with_the_clock_in_front() {
        let id = uuid7(&Clock::shifted(0));
        let parsed = beadroll_core::id::EventId::parse(&id).unwrap();
        assert_eq!(&id[14..15], "7");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
        let now = Clock::system().now_ns() / 1_000_000;
        assert!((now - i128::from(parsed.millis())).abs() < 5_000);
        assert_eq!(hex_token(8).len(), 8);
        assert_eq!(hex_token(40).len(), 40);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_failed_identity_write_leaves_no_temporary_file() {
        use std::ffi::OsString;

        let home = tempfile::tempdir().unwrap();
        let settings = Settings::at_home(home.path(), None);
        let path = home.path().join(layout::REPLICA);
        let tmp = home
            .path()
            .join(format!(".replica.{}.tmp", std::process::id()));
        std::os::unix::fs::symlink("/dev/full", &tmp).unwrap();
        let failed = mint(&path, &settings).unwrap_err();
        assert_eq!(failed.code(), beadroll_core::code::Code::Io, "{failed}");
        let left: Vec<_> = std::fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, Vec::<OsString>::new());
    }
}
