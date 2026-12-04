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

    use beadroll_store::{Actor, Holder, detect_actor};
    use beadroll_test_support::json;

    const MACHINE: &str = "0a1b2c3d";

    fn detected(vars: &[(&str, &str)], name: Option<&str>) -> Actor {
        let home = tempfile::tempdir().unwrap();
        let settings = crate::settings(home.path(), vars);
        detect_actor(&settings, name.map(OsStr::new), &|| None)
    }

    /// A claim made on `machine` by `agent` under `thread`, held under the label they make.
    fn made(
        machine: &'static str,
        agent: &'static str,
        thread: Option<&'static str>,
    ) -> Holder<'static> {
        let owner = match thread {
            Some(thread) => format!("{agent}:{thread}@{machine}"),
            None => format!("{agent}@{machine}"),
        };
        Holder {
            owner: Box::leak(owner.into_boxed_str()),
            machine,
            agent: Some(agent),
            thread,
        }
    }

    /// A claim is another thread of the reader's agent on its machine when that agent made it on
    /// that machine under any other thread, or under none; never the reader's own, another
    /// agent's (one whose name the reader's begins, too), or another machine's.
    #[test]
    fn another_thread_of_the_agent_on_the_machine_is_told_from_everyone_else() {
        let reader = detected(&[("BEAD_AGENT", "claude"), ("BEAD_THREAD", "new")], None);
        let others = reader.other_threads(MACHINE).unwrap();
        assert_eq!(others.agent(), "claude");
        assert_eq!(
            others.thread_of(&made(MACHINE, "claude", Some("old"))),
            Some("old")
        );
        assert_eq!(
            others.thread_of(&made(MACHINE, "claude", Some("a:b"))),
            Some("a:b")
        );
        assert_eq!(others.thread_of(&made(MACHINE, "claude", None)), Some(""));
        for holder in [
            made(MACHINE, "claude", Some("new")),
            made("ffffffff", "claude", Some("old")),
            made(MACHINE, "codex", Some("old")),
            made(MACHINE, "claude-code", Some("old")),
            made(MACHINE, "claudette", None),
        ] {
            assert_eq!(others.thread_of(&holder), None, "{holder:?}");
        }
    }

    /// What a claim recorded decides, not how its label reads: an agent whose name holds a `:`
    /// is another agent, and a name another actor gave itself, shaped like one of the reader's
    /// threads' labels, is that actor's whatever machine or agent it names.
    #[test]
    fn a_label_shaped_like_another_threads_is_not_one() {
        let reader = detected(&[("BEAD_AGENT", "claude"), ("BEAD_THREAD", "new")], None);
        let others = reader.other_threads(MACHINE).unwrap();
        assert_eq!(
            others.thread_of(&made(MACHINE, "claude:b", Some("c"))),
            None
        );
        let label = "claude:old@0a1b2c3d";
        for (machine, agent, thread) in [
            ("ffffffff", Some("claude"), Some("old")),
            (MACHINE, Some("codex"), Some("old")),
            (MACHINE, Some("claude"), None),
            (MACHINE, None, Some("old")),
        ] {
            let named = Holder {
                owner: label,
                machine,
                agent,
                thread,
            };
            assert_eq!(others.thread_of(&named), None, "{named:?}");
        }
    }

    /// A reader without a thread is every threadless session of its agent on the machine, so that
    /// label is its own, and the agent's threads are other threads; `human` is an agent like any,
    /// and an actor naming no agent is `human`'s.
    #[test]
    fn a_reader_without_a_thread_sees_its_agents_threads_as_others() {
        for (vars, agent) in [(&[("BEAD_AGENT", "claude")][..], "claude"), (&[], "human")] {
            let others = detected(vars, None).other_threads(MACHINE).unwrap();
            assert_eq!(others.agent(), agent);
            assert_eq!(others.thread_of(&made(MACHINE, agent, None)), None);
            assert_eq!(
                others.thread_of(&made(MACHINE, agent, Some("t1"))),
                Some("t1")
            );
        }
        let others = detected(&[], None).other_threads(MACHINE).unwrap();
        let unnamed = Holder {
            owner: "human:t1@0a1b2c3d",
            machine: MACHINE,
            agent: None,
            thread: Some("t1"),
        };
        assert_eq!(others.thread_of(&unnamed), Some("t1"));
    }

    /// A named reader's label is its name on every machine and thread: no claim is another thread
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
        assert_eq!(
            others.thread_of(&made(MACHINE, "claude", Some("old"))),
            Some("old")
        );
        assert_eq!(
            others.thread_of(&made(MACHINE, "claude", Some("new"))),
            None
        );
    }
}
