use meeting_domain::{ProviderProfile, SummaryTemplate};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use thiserror::Error;

const OUTPUT_ROOT_ENV: &str = "OSS_MEETING_TUI_OUTPUT_ROOT";
const DEFAULT_CONFIG_FILE_NAME: &str = "config.toml";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    pub output_root: PathBuf,
    pub database_path: PathBuf,
    pub socket_path: PathBuf,
    pub active_profile: String,
    pub profiles: BTreeMap<String, ProviderProfile>,
    pub templates: BTreeMap<String, SummaryTemplate>,
}

impl AppConfig {
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(ConfigError::Io)?;
        Self::load_from_str(&contents)
    }

    pub fn load_from_str(input: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(input).map_err(ConfigError::Parse)?;
        config.validate()?;
        Ok(config)
    }

    pub fn apply_env_overrides(mut self) -> Self {
        if let Ok(output_root) = std::env::var(OUTPUT_ROOT_ENV) {
            self.output_root = PathBuf::from(output_root);
        }
        self
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.output_root.is_absolute() {
            return Err(ConfigError::OutputRootMustBeAbsolute(
                self.output_root.clone(),
            ));
        }

        if self.active_profile.is_empty() || !self.profiles.contains_key(&self.active_profile) {
            return Err(ConfigError::MissingActiveProfile(
                self.active_profile.clone(),
            ));
        }

        if self.templates.is_empty() {
            return Err(ConfigError::MissingTemplates);
        }

        if self.database_path.as_os_str().is_empty() {
            return Err(ConfigError::MissingDatabasePath);
        }

        if self.socket_path.as_os_str().is_empty() {
            return Err(ConfigError::MissingSocketPath);
        }

        Ok(())
    }

    pub fn resolved_database_path(&self) -> PathBuf {
        resolve_path(&self.output_root, &self.database_path)
    }

    pub fn resolved_socket_path(&self) -> PathBuf {
        resolve_path(&self.output_root, &self.socket_path)
    }

    pub fn default_output_root() -> PathBuf {
        dirs::document_dir()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
            .join("Meetings")
    }

    pub fn default_config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
            .join("oss-meeting-tui")
            .join(DEFAULT_CONFIG_FILE_NAME)
    }
}

fn resolve_path(base: &Path, value: &Path) -> PathBuf {
    if value.is_absolute() {
        value.to_path_buf()
    } else {
        base.join(value)
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("output root must be absolute: {0:?}")]
    OutputRootMustBeAbsolute(PathBuf),
    #[error("active profile is missing or unknown: {0}")]
    MissingActiveProfile(String),
    #[error("at least one template must be configured")]
    MissingTemplates,
    #[error("database path must not be empty")]
    MissingDatabasePath,
    #[error("socket path must not be empty")]
    MissingSocketPath,
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_test_support::read_fixture;
    use std::fs;
    use std::path::Path;

    fn sample_toml() -> &'static str {
        r#"
output_root = "/tmp/meetings"
database_path = ".oss-meeting-tui/index.db"
socket_path = ".oss-meeting-tui/daemon.sock"
active_profile = "default"

[profiles.default]
name = "default"
verification = "unchecked"

[profiles.default.transcription]
provider = "open-ai"
model = "gpt-4o-transcribe"

[profiles.default.transcription.credential]
environment = { variable = "OPENAI_API_KEY" }

[profiles.default.diarization]
provider = "deepgram"
model = "nova-3"

[profiles.default.diarization.credential]
environment = { variable = "DEEPGRAM_API_KEY" }

[profiles.default.summarization]
provider = "anthropic"
model = "claude-3-7-sonnet-latest"

[profiles.default.summarization.credential]
environment = { variable = "ANTHROPIC_API_KEY" }

[profiles.default.template]
id = "default"
name = "Default"
system_prompt = "Summarize faithfully."
output_instructions = "Return summary, decisions, and action items."

[templates.default]
id = "default"
name = "Default"
system_prompt = "Summarize faithfully."
output_instructions = "Return summary, decisions, and action items."
"#
    }

    #[test]
    fn loads_and_resolves_paths() {
        let config = AppConfig::load_from_str(sample_toml()).expect("config should parse");

        assert_eq!(
            config.resolved_database_path(),
            PathBuf::from("/tmp/meetings/.oss-meeting-tui/index.db")
        );
        assert_eq!(
            config.resolved_socket_path(),
            PathBuf::from("/tmp/meetings/.oss-meeting-tui/daemon.sock")
        );
    }

    #[test]
    fn env_override_replaces_output_root() {
        let original = std::env::var(OUTPUT_ROOT_ENV).ok();
        std::env::set_var(OUTPUT_ROOT_ENV, "/tmp/override-root");

        let config = AppConfig::load_from_str(sample_toml())
            .expect("config should parse")
            .apply_env_overrides();

        assert_eq!(config.output_root, PathBuf::from("/tmp/override-root"));

        if let Some(value) = original {
            std::env::set_var(OUTPUT_ROOT_ENV, value);
        } else {
            std::env::remove_var(OUTPUT_ROOT_ENV);
        }
    }

    #[test]
    fn rejects_relative_output_root() {
        let invalid = sample_toml().replace(r#"/tmp/meetings"#, r#"meetings"#);
        let error = AppConfig::load_from_str(&invalid).expect_err("must reject relative paths");
        assert!(matches!(error, ConfigError::OutputRootMustBeAbsolute(_)));
    }

    #[test]
    fn rejects_missing_active_profile() {
        let invalid = sample_toml().replace(
            r#"active_profile = "default""#,
            r#"active_profile = "missing""#,
        );
        let error = AppConfig::load_from_str(&invalid).expect_err("must reject missing profiles");
        assert!(matches!(error, ConfigError::MissingActiveProfile(_)));
    }

    #[test]
    fn rejects_missing_templates() {
        let prefix = sample_toml()
            .lines()
            .take_while(|line| !line.starts_with("[templates.default]"))
            .collect::<Vec<_>>()
            .join("\n");
        let invalid = format!("{prefix}\n[templates]\n");
        let error = AppConfig::load_from_str(&invalid).expect_err("must reject missing templates");
        assert!(matches!(error, ConfigError::MissingTemplates));
    }

    #[test]
    fn example_config_parses_and_validates() {
        let example = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/config.example.toml"),
        )
        .expect("example config should exist");

        let config = AppConfig::load_from_str(&example).expect("example config should parse");
        assert_eq!(config.active_profile, "default");
        assert!(config.output_root.is_absolute());
        assert!(config.profiles.contains_key("google"));
        assert_eq!(
            config.profiles["google"].summarization.provider,
            meeting_domain::ProviderKind::Google
        );
    }

    #[test]
    fn example_config_matches_canonical_fixture() {
        let example = fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/config.example.toml"),
        )
        .expect("example config should exist");

        assert_eq!(example, read_fixture("contracts/config.example.toml"));
    }

    #[test]
    fn default_config_path_uses_workspace_name() {
        let path = AppConfig::default_config_path();
        assert!(path.ends_with("oss-meeting-tui/config.toml"));
    }

    #[test]
    fn load_from_path_parses_example_config() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/config.example.toml");
        let config = AppConfig::load_from_path(&path).expect("config should parse from path");
        assert_eq!(config.active_profile, "default");
    }
}
