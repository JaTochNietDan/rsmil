use std::process::Command;

#[test]
fn takeover_explains_why_it_cannot_exit_after_one_iteration() {
    let result = Command::new(env!("CARGO_BIN_EXE_rsmil"))
        .args(["--fullscreen", "--once"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(
        error.contains("Remove --once") && error.contains("remove --fullscreen"),
        "{error}"
    );
}
