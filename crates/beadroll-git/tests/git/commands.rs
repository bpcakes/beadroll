mod sync_repo_damage {
    use beadroll_git::local_damage;

    #[test]
    fn local_damage_is_gits_own_read_errors_never_a_relayed_line() {
        assert!(local_damage(
            "error: object file objects/7d/04c9 is empty\nfatal: fetch-pack: invalid index-pack output"
        ));
        assert!(local_damage(
            "fatal: missing object 7d04c9b4c3031216fa66cefa4cf7e3b79212bb32 for refs/beads/remote"
        ));
        assert!(!local_damage(
            "remote: error: object file objects/7d/04c9 is empty\nremote: fatal: bad object"
        ));
        assert!(!local_damage("ssh: Could not resolve hostname github.com"));
    }
}
