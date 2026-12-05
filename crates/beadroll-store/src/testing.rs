use std::path::Path;
use std::time::SystemTime;

pub(crate) fn set_modified(path: &Path, time: SystemTime) {
    let opened =
        std::fs::File::open(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    opened
        .set_times(std::fs::FileTimes::new().set_modified(time))
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
}
