use super::{read, uncommented};

fn writes_global_config(text: &str) -> bool {
    let code = uncommented(text);
    code.lines()
        .any(|line| line.contains("git config") && line.contains("--global"))
}

#[test]
fn the_tests_need_no_git_config_of_the_runner() {
    let workflows = crate::hygiene::tracked(&[".github"], ".github/workflows/rust.yml");
    let found: Vec<&String> = (workflows.iter())
        .filter(|name| writes_global_config(&read(name)))
        .collect();
    assert!(
        found.is_empty(),
        "fixtures bring their own identity (GIT_IDENTITY) and hide the global config: {found:?}"
    );
}

#[test]
fn a_global_git_setting_is_found_and_a_comment_about_one_is_not() {
    assert!(writes_global_config(
        "        run: git config --global user.name check\n"
    ));
    assert!(!writes_global_config(
        "      # no git config --global here\n      run: git config user.name x\n"
    ));
}
