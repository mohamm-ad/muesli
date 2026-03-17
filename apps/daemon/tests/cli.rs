use assert_cmd::Command;

#[test]
fn doctor_command_prints_foundation_details() {
    let output = Command::cargo_bin("meeting-daemon")
        .expect("binary")
        .arg("doctor")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("utf8");

    assert!(stdout.contains("meeting-daemon phase 4 orchestration is wired."));
    assert!(stdout.contains("config path:"));
    assert!(stdout.contains("default socket path:"));
    assert!(stdout.contains("default output root:"));
}

#[test]
fn help_lists_phase_two_commands() {
    let output = Command::cargo_bin("meeting-daemon")
        .expect("binary")
        .arg("--help")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("utf8");

    assert!(stdout.contains("meeting-daemon"));
    assert!(stdout.contains("doctor"));
    assert!(stdout.contains("serve"));
    assert!(stdout.contains("--config"));
}
