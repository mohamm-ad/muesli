use assert_cmd::Command;
use tempfile::tempdir;

fn write_config(temp_dir: &std::path::Path) -> std::path::PathBuf {
    let config_path = temp_dir.join("config.toml");
    let model_path = temp_dir.join("model.bin");
    std::fs::write(&model_path, "stub").expect("model");
    std::fs::write(
        &config_path,
        format!(
            "output_root = \"{}\"\ndatabase_path = \"index.db\"\nsocket_path = \"daemon.sock\"\ndefault_transcription_profile = \"local-whisper\"\ndefault_summarization_profile = \"anthropic-summary\"\ndefault_template = \"default\"\n\n[transcription_profiles.local-whisper]\nprovider = \"whisper-cpp\"\nmodel = \"whisper-large-v3-turbo\"\ncredential = \"not-required\"\n\n[transcription_profiles.local-whisper.runtime]\ncommand = \"whisper-cli\"\nmodel_path = \"{}\"\n\n[summarization_profiles.anthropic-summary]\nprovider = \"anthropic\"\nmodel = \"claude-3-7-sonnet-latest\"\n\n[summarization_profiles.anthropic-summary.credential.environment]\nvariable = \"ANTHROPIC_API_KEY\"\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
            temp_dir.join("output").display(),
            model_path.display()
        ),
    )
    .expect("config");
    config_path
}

#[test]
fn help_lists_phase_three_commands() {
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

    assert!(stdout.contains("meeting-tui phase 4 dashboard is wired."));
    assert!(stdout.contains("config path:"));
    assert!(stdout.contains("resolved output root:"));
    assert!(stdout.contains("resolved socket path:"));
    assert!(stdout.contains("managed presets path:"));
}
