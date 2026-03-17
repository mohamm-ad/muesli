use assert_cmd::Command;
use tempfile::tempdir;

fn write_config(temp_dir: &std::path::Path) -> std::path::PathBuf {
    let config_path = temp_dir.join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            "output_root = \"{}\"\ndatabase_path = \".oss-meeting-tui/index.db\"\nsocket_path = \".oss-meeting-tui/daemon.sock\"\nactive_profile = \"default\"\n\n[profiles.default]\nname = \"default\"\nverification = \"unchecked\"\n\n[profiles.default.transcription]\nprovider = \"open-ai\"\nmodel = \"gpt-4o-transcribe\"\n\n[profiles.default.transcription.credential]\nenvironment = {{ variable = \"OPENAI_API_KEY\" }}\n\n[profiles.default.summarization]\nprovider = \"anthropic\"\nmodel = \"claude-3-7-sonnet-latest\"\n\n[profiles.default.summarization.credential]\nenvironment = {{ variable = \"ANTHROPIC_API_KEY\" }}\n\n[profiles.default.template]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
            temp_dir.join("output").display()
        ),
    )
    .expect("config");
    config_path
}

#[test]
fn help_lists_phase_two_commands() {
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
    assert!(stdout.contains("dashboard"));
    assert!(stdout.contains("import-session"));
    assert!(stdout.contains("--config"));
}

#[test]
fn doctor_command_prints_config_details() {
    let temp_dir = tempdir().expect("tempdir");
    let config_path = write_config(temp_dir.path());
    let output = Command::cargo_bin("meeting-tui")
        .expect("binary")
        .arg("--config")
        .arg(&config_path)
        .arg("doctor")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stdout = String::from_utf8(output).expect("utf8");

    assert!(stdout.contains("meeting-tui phase 2 foundation is wired."));
    assert!(stdout.contains("config path:"));
    assert!(stdout.contains("resolved output root:"));
    assert!(stdout.contains("resolved socket path:"));
}
