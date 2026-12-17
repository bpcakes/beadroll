use crate::failpoint::Failpoints;
use crate::{Configuration, Error, Settings, Workspace};

pub(crate) fn points(spec: &str) -> Result<Failpoints, Error> {
    Failpoints::from_env(Some(std::ffi::OsStr::new(spec)))
}

pub(crate) fn failpoints(spec: &str) -> Failpoints {
    points(spec).expect("a test failpoint")
}

pub(crate) fn workspace(settings: Settings, id: &str) -> Workspace {
    Workspace::new(settings.into(), id, None, None, Configuration::default())
        .expect("a test workspace")
}
