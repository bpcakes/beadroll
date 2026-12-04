//! Actor detection tests.

mod actor_detection {
    use beadroll_store::detect_actor;
    use beadroll_test_support::{Json, json};

    fn actor_with(
        vars: &[(&str, &str)],
        name: Option<&str>,
        nearest: Option<&'static str>,
    ) -> Json {
        let home = tempfile::tempdir().unwrap();
        let settings = crate::settings(home.path(), vars);
        let actor = detect_actor(&settings, name.map(std::ffi::OsStr::new), &|| nearest);
        assert!(actor.writable);
        actor.value
    }

    fn actor(vars: &[(&str, &str)], name: Option<&str>) -> Json {
        actor_with(vars, name, None)
    }

    #[test]
    fn detect_actor_environment_and_explicit_overrides() {
        assert_eq!(actor(&[], None), json!({"agent": "human"}));
        assert_eq!(
            actor(&[("CLAUDE_CODE_SESSION_ID", "claude-id")], None),
            json!({"agent": "claude", "thread": "claude-id"})
        );
        assert_eq!(
            actor(
                &[
                    ("CODEX_THREAD_ID", "thread"),
                    ("CODEX_SESSION_ID", "session")
                ],
                None
            ),
            json!({"agent": "codex", "thread": "thread"})
        );
        assert_eq!(
            actor(&[("CODEX_SESSION_ID", "session")], None),
            json!({"agent": "codex", "thread": "session"})
        );
        assert_eq!(
            actor(
                &[
                    ("CURSOR_AGENT", "1"),
                    ("CURSOR_CONVERSATION_ID", "cursor-id")
                ],
                None
            ),
            json!({"agent": "cursor", "thread": "cursor-id"})
        );
        assert_eq!(
            actor(&[("CURSOR_CONVERSATION_ID", "cursor-id")], None),
            json!({"agent": "cursor", "thread": "cursor-id"})
        );
        // `CURSOR_AGENT` alone is Cursor with no conversation id to name a thread by
        assert_eq!(
            actor(&[("CURSOR_AGENT", "1")], None),
            json!({"agent": "cursor"})
        );
        assert_eq!(
            actor(
                &[
                    ("BEAD_AGENT", "other"),
                    ("BEAD_THREAD", "stable"),
                    ("CODEX_THREAD_ID", "thread")
                ],
                Some("name")
            ),
            json!({"agent": "other", "thread": "stable", "name": "name"})
        );
        // `CLAUDECODE` alone is Claude Code with no session to name a thread by
        assert_eq!(
            actor(&[("CLAUDECODE", "1")], None),
            json!({"agent": "claude"})
        );
        // `--actor` takes precedence over `BEAD_ACTOR`
        let named =
            |given: Option<&str>| actor(&[("BEAD_ACTOR", "from-env")], given)["name"].clone();
        assert_eq!(named(None), json!("from-env"));
        assert_eq!(named(Some("from-flag")), json!("from-flag"));
    }

    #[test]
    fn bead_thread_overrides_detected_thread_without_bead_agent() {
        assert_eq!(
            actor(
                &[("BEAD_THREAD", "override"), ("CODEX_THREAD_ID", "detected")],
                None
            ),
            json!({"agent": "codex", "thread": "override"})
        );
        assert_eq!(
            actor(
                &[
                    ("BEAD_THREAD", "override"),
                    ("CURSOR_CONVERSATION_ID", "detected")
                ],
                None
            ),
            json!({"agent": "cursor", "thread": "override"})
        );
    }

    #[test]
    fn nested_harnesses_pick_the_nearest_matching_ancestor_or_fallback() {
        let claude_and_cursor = [
            ("CLAUDE_CODE_SESSION_ID", "claude-id"),
            ("CURSOR_CONVERSATION_ID", "cursor-id"),
        ];
        assert_eq!(
            actor_with(&claude_and_cursor, None, Some("cursor")),
            json!({"agent": "cursor", "thread": "cursor-id"})
        );
        assert_eq!(
            actor_with(&claude_and_cursor, None, Some("claude")),
            json!({"agent": "claude", "thread": "claude-id"})
        );
        // A harness absent from the environment is ignored; fallback prefers claude over cursor.
        assert_eq!(
            actor_with(&claude_and_cursor, None, Some("codex")),
            json!({"agent": "claude", "thread": "claude-id"})
        );
        assert_eq!(
            actor_with(&claude_and_cursor, None, None),
            json!({"agent": "claude", "thread": "claude-id"})
        );

        let codex_and_cursor = [
            ("CODEX_THREAD_ID", "codex-id"),
            ("CURSOR_CONVERSATION_ID", "cursor-id"),
        ];
        assert_eq!(
            actor_with(&codex_and_cursor, None, Some("cursor")),
            json!({"agent": "cursor", "thread": "cursor-id"})
        );
        assert_eq!(
            actor_with(&codex_and_cursor, None, None),
            json!({"agent": "codex", "thread": "codex-id"})
        );
    }
}

mod other_threads {
    use std::ffi::OsStr;

    use beadroll_store::{Actor, detect_actor};
    use beadroll_test_support::json;

    const MACHINE: &str = "0a1b2c3d";

    fn detected(vars: &[(&str, &str)], name: Option<&str>) -> Actor {
        let home = tempfile::tempdir().unwrap();
        let settings = crate::settings(home.path(), vars);
        detect_actor(&settings, name.map(OsStr::new), &|| None)
    }

    /// An owner label is another thread of the reader's agent on its machine when it names that
    /// agent and that machine under any other thread, or under none; never the reader's own
    /// label, another agent's (one whose name the reader's begins, too), or another machine's.
    #[test]
    fn another_thread_of_the_agent_on_the_machine_is_told_from_everyone_else() {
        let reader = detected(&[("BEAD_AGENT", "claude"), ("BEAD_THREAD", "new")], None);
        let others = reader.other_threads(MACHINE).unwrap();
        assert_eq!(others.agent(), "claude");
        assert_eq!(others.thread_of("claude:old@0a1b2c3d"), Some("old"));
        assert_eq!(others.thread_of("claude:a:b@0a1b2c3d"), Some("a:b"));
        assert_eq!(others.thread_of("claude@0a1b2c3d"), Some(""));
        for owner in [
            "claude:new@0a1b2c3d",
            "claude:old@ffffffff",
            "codex:old@0a1b2c3d",
            "claude-code:old@0a1b2c3d",
            "claudette@0a1b2c3d",
            "claude:old",
            "claude",
            "",
        ] {
            assert_eq!(others.thread_of(owner), None, "{owner}");
        }
    }

    /// A reader without a thread is every threadless session of its agent on the machine, so that
    /// label is its own, and the agent's threads are other threads; `human` is an agent like any.
    #[test]
    fn a_reader_without_a_thread_sees_its_agents_threads_as_others() {
        for (vars, agent) in [(&[("BEAD_AGENT", "claude")][..], "claude"), (&[], "human")] {
            let others = detected(vars, None).other_threads(MACHINE).unwrap();
            assert_eq!(others.agent(), agent);
            assert_eq!(others.thread_of(&format!("{agent}@{MACHINE}")), None);
            let threaded = format!("{agent}:t1@{MACHINE}");
            assert_eq!(others.thread_of(&threaded), Some("t1"));
        }
    }

    /// A named reader's label is its name on every machine and thread: no label is another thread
    /// of it, whether the name came from `--actor`, `BEAD_ACTOR`, or an actor read back.
    #[test]
    fn a_named_reader_has_no_other_threads() {
        let vars = [("BEAD_AGENT", "claude"), ("BEAD_THREAD", "new")];
        assert!(
            detected(&vars, Some("ada"))
                .other_threads(MACHINE)
                .is_none()
        );
        let from_env = [("BEAD_AGENT", "claude"), ("BEAD_ACTOR", "ada")];
        assert!(detected(&from_env, None).other_threads(MACHINE).is_none());
        let read_back = Actor::writable(json!({"agent": "claude", "name": "ada"}));
        assert!(read_back.other_threads(MACHINE).is_none());
        let unnamed = Actor::writable(json!({"agent": "claude", "thread": "new"}));
        let others = unnamed.other_threads(MACHINE).unwrap();
        assert_eq!(others.thread_of("claude:old@0a1b2c3d"), Some("old"));
        assert_eq!(others.thread_of("claude:new@0a1b2c3d"), None);
    }
}
