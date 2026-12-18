mod workspace_isolation {
    use beadroll_core::replay::replay;
    use beadroll_store::{Configuration, Workspace, append_events, load_journal};
    use beadroll_test_support::events::Event;
    use beadroll_test_support::events::writer_id;
    use beadroll_test_support::{Json, json};

    fn init_and_create_events() -> (Vec<Json>, String) {
        use beadroll_test_support::events::ordered_id as id;
        let actor = json!({"agent": "codex", "thread": "seed-thread"});
        let init = Event::new(&id(1), "init")
            .replica("00005eed")
            .actor(actor.clone())
            .data(json!({"prefix": "au", "name": "audit"}))
            .json();
        let create = Event::new(&id(2), "create")
            .replica("00005eed")
            .actor(actor)
            .deps(&[&id(1)])
            .data(json!({"key": "au-one", "fields": {"title": "au-one"}}))
            .json();
        (vec![init, create], id(2))
    }

    #[test]
    fn reused_event_ids_are_isolated_across_workspaces() {
        let (events, issue) = init_and_create_events();
        let mut other = events.clone();
        if let Some(Json::Object(last)) = other.last_mut()
            && let Some(Json::Object(data)) = last.get_mut("data")
            && let Some(Json::Object(fields)) = data.get_mut("fields")
        {
            fields.insert("title".into(), Json::from("separate workspace"));
        }
        let home = tempfile::Builder::new()
            .prefix("bead-audit-workspaces-")
            .tempdir()
            .unwrap();
        let settings = crate::settings(home.path(), &[("BEAD_WORKSPACE", "audit-explicit")]);
        let one = Workspace::new(
            settings.clone(),
            "one",
            None,
            None,
            Configuration::default(),
        )
        .unwrap();
        let two = Workspace::new(settings, "two", None, None, Configuration::default()).unwrap();
        append_events(&one, writer_id("00005eed"), &events).unwrap();
        append_events(&two, writer_id("00005eed"), &other).unwrap();
        let states: Vec<_> = [&one, &two]
            .iter()
            .map(|ws| replay(load_journal(ws).unwrap()).unwrap())
            .collect();
        let titles: Vec<&str> = states
            .iter()
            .map(|st| st.issue_named(&issue).unwrap().title())
            .collect();
        assert_eq!(titles, ["au-one", "separate workspace"]);
        assert!(states.iter().all(|st| st.integrity().is_empty()));
    }
}
