use std::path::Path;
use std::time::SystemTime;

use crate::failpoint::{CrashHooks, Failpoints};
use crate::{Configuration, Error, Settings, Workspace};

pub(crate) fn points(spec: &str) -> Result<Failpoints, Error> {
    Failpoints::from_env(Some(std::ffi::OsStr::new(spec)), CrashHooks::default())
}

pub(crate) fn failpoints(spec: &str) -> Failpoints {
    points(spec).expect("a test failpoint")
}

pub(crate) fn workspace(settings: Settings, id: &str) -> Workspace {
    Workspace::new(settings.into(), id, None, None, Configuration::default())
        .expect("a test workspace")
}

pub(crate) fn set_modified(path: &Path, time: SystemTime) {
    let opened =
        std::fs::File::open(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    opened
        .set_times(std::fs::FileTimes::new().set_modified(time))
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
}
