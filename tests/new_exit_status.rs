use std::process::Command;

#[test]
fn existing_destination_reports_an_error_to_the_caller() {
    let output = Command::new(env!("CARGO_BIN_EXE_salvo"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("SALVO_SKIP_UPDATE_CHECK", "1")
        .args(["new", "templates", "--lang", "en"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("already exists"));
    assert!(!String::from_utf8_lossy(&output.stdout).contains("already exists"));
}
