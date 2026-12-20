use beadroll_core::id::EventId;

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

pub(crate) fn id_at(ms: u64, seq: u16) -> EventId {
    let raw = (u128::from(ms) << 80)
        | (0x7u128 << 76)
        | (u128::from(seq & 0x0fff) << 64)
        | (0b10u128 << 62)
        | u128::from(seq.wrapping_add(1));
    EventId::from_u128(raw)
}
