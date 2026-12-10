use beadroll_store::{Configuration, Workspace};

#[test]
fn an_empty_origin_is_none() {
    let home = tempfile::tempdir().unwrap();
    let make = |origin: &str| {
        let settings = crate::settings(home.path(), &[]);
        Workspace::new(
            settings,
            "origins",
            None,
            Some(origin.into()),
            Configuration::default(),
        )
        .unwrap()
    };
    assert_eq!(make("").origin, None);
    assert_eq!(make("../remote.git").origin, Some("../remote.git".into()));
}
