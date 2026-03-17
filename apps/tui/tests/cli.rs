use assert_cmd::Command;

#[test]
fn help_lists_doctor_flag() {
    let output = Command::cargo_bin("meeting-tui")
        .expect("binary")
        .arg("--help")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("utf8");

    assert!(stdout.contains("meeting-tui"));
    assert!(stdout.contains("--doctor"));
}

#[test]
fn doctor_flag_prints_foundation_details() {
    let output = Command::cargo_bin("meeting-tui")
        .expect("binary")
        .arg("--doctor")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("utf8");

    assert!(stdout.contains("meeting-tui foundation is wired."));
    assert!(stdout.contains("default output root:"));
    assert!(stdout.contains("default socket path:"));
}
