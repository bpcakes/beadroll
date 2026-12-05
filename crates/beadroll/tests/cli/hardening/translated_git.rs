use std::process::Command;

use beadroll_test_support::{Json, Machine, Sandbox, parse_json};

fn translated_locale(sandbox: &Sandbox) -> Option<&'static str> {
    ["de_DE.UTF-8", "fr_FR.UTF-8"].into_iter().find(|locale| {
        let inherited =
            std::env::vars_os().filter(|(k, _)| !k.as_encoded_bytes().starts_with(b"GIT_"));
        let probe = Command::new("git")
            .arg("--git-dir")
            .arg(sandbox.origin())
            .arg("fetch")
            .arg(sandbox.origin())
            .arg("refs/beads/none")
            .current_dir(sandbox.root())
            .env_clear()
            .envs(inherited)
            .envs([
                ("LANG", *locale),
                ("LC_ALL", *locale),
                ("LANGUAGE", ""),
                ("GIT_CONFIG_NOSYSTEM", "1"),
                ("GIT_CONFIG_GLOBAL", "/dev/null"),
            ])
            .output()
            .expect("git starts");
        let stderr = String::from_utf8_lossy(&probe.stderr);
        !probe.status.success() && !stderr.trim().is_empty() && !stderr.contains("find remote ref")
    })
}

#[test]
#[ignore = "needs locales and git's translations: nextest's locales profile runs it"]
fn first_sync_and_claim_work_under_a_translated_git() {
    let sandbox = crate::sandbox();
    let locale = translated_locale(&sandbox)
        .expect("this git has no German or French messages, or no de_DE.UTF-8 or fr_FR.UTF-8");
    let mut a = Machine::new(&sandbox, "a");
    for (name, value) in [("LANG", locale), ("LC_ALL", locale), ("LANGUAGE", "")] {
        a.extra.insert(name.into(), value.into());
    }
    a.bead(["init", "--prefix", "lo", "--offline"]);
    let created = a.bead(["create", "x", "--offline"]).expect("the new issue");
    let key = created["id"].as_str().expect("the issue's id").to_owned();
    let first = a.run(["sync", "--json"]);
    assert_eq!(
        first.returncode(),
        0,
        "first sync under {locale}: {}",
        first.stderr
    );
    let synced = parse_json(&first.stdout).expect("sync prints JSON");
    let pushed = synced.get("pushed").and_then(Json::as_i64);
    let pushed = pushed.unwrap_or_else(|| panic!("no pushed count in {}", first.stdout));
    assert!(pushed > 0, "{}", first.stdout);
    let claim = a.run(["claim", &key, "--json"]);
    assert_eq!(
        claim.returncode(),
        0,
        "claim under {locale}: {}",
        claim.stderr
    );
}
