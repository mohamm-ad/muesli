use meeting_domain::{
    CapturePlan, ProviderProfile, ProviderSelection, SessionPreset, SessionPresetsDocument,
    SessionSetup, SummaryTemplate,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use thiserror::Error;

const OUTPUT_ROOT_ENV: &str = "MUESLI_OUTPUT_ROOT";
const LEGACY_OUTPUT_ROOT_ENV: &str = "OSS_MEETING_TUI_OUTPUT_ROOT";
const DEFAULT_CONFIG_FILE_NAME: &str = "config.toml";
const MANAGED_PRESETS_FILE_NAME: &str = "session-presets.toml";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppConfig {
    pub output_root: PathBuf,
    pub database_path: PathBuf,
    pub socket_path: PathBuf,
    pub transcription_profiles: BTreeMap<String, ProviderSelection>,
    pub summarization_profiles: BTreeMap<String, ProviderSelection>,
    pub diarization_profiles: BTreeMap<String, ProviderSelection>,
    pub templates: BTreeMap<String, SummaryTemplate>,
    pub session_presets: BTreeMap<String, SessionPreset>,
    pub default_transcription_profile: String,
    pub default_summarization_profile: Option<String>,
    pub default_diarization_profile: Option<String>,
    pub default_template: String,
    pub default_session_preset: Option<String>,
}

impl AppConfig {
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        let contents = std::fs::read_to_string(path).map_err(ConfigError::Io)?;
        let mut config = Self::parse_runtime_document(&contents)?;
        let presets_path = managed_presets_path(path);
        if presets_path.exists() {
            config.merge_presets_document(&load_presets_document(&presets_path)?);
        }
        config.validate()?;
        Ok(config)
    }

    pub fn load_from_str(input: &str) -> Result<Self, ConfigError> {
        let config = Self::parse_runtime_document(input)?;
        config.validate()?;
        Ok(config)
    }

    fn parse_runtime_document(input: &str) -> Result<Self, ConfigError> {
        let file: AppConfigFile = toml::from_str(input).map_err(ConfigError::Parse)?;
        file.into_runtime()
    }

    pub fn apply_env_overrides(mut self) -> Self {
        if let Ok(output_root) =
            std::env::var(OUTPUT_ROOT_ENV).or_else(|_| std::env::var(LEGACY_OUTPUT_ROOT_ENV))
        {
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
        if self.transcription_profiles.is_empty() {
            return Err(ConfigError::MissingTranscriptionProfiles);
        }
        if self.templates.is_empty() {
            return Err(ConfigError::MissingTemplates);
        }
        if !self
            .transcription_profiles
            .contains_key(&self.default_transcription_profile)
        {
            return Err(ConfigError::UnknownDefaultSelection(
                "default_transcription_profile".into(),
                self.default_transcription_profile.clone(),
            ));
        }
        if let Some(default) = self.default_summarization_profile.as_ref() {
            if !self.summarization_profiles.contains_key(default) {
                return Err(ConfigError::UnknownDefaultSelection(
                    "default_summarization_profile".into(),
                    default.clone(),
                ));
            }
        }
        if let Some(default) = self.default_diarization_profile.as_ref() {
            if !self.diarization_profiles.contains_key(default) {
                return Err(ConfigError::UnknownDefaultSelection(
                    "default_diarization_profile".into(),
                    default.clone(),
                ));
            }
        }
        if !self.templates.contains_key(&self.default_template) {
            return Err(ConfigError::UnknownDefaultSelection(
                "default_template".into(),
                self.default_template.clone(),
            ));
        }
        if let Some(default_preset) = self.default_session_preset.as_ref() {
            if !self.session_presets.contains_key(default_preset) {
                return Err(ConfigError::UnknownDefaultSelection(
                    "default_session_preset".into(),
                    default_preset.clone(),
                ));
            }
        }
        for preset in self.session_presets.values() {
            self.validate_setup(&preset.setup)?;
        }
        if self.database_path.as_os_str().is_empty() {
            return Err(ConfigError::MissingDatabasePath);
        }
        if self.socket_path.as_os_str().is_empty() {
            return Err(ConfigError::MissingSocketPath);
        }
        Ok(())
    }

    pub fn validate_setup(&self, setup: &SessionSetup) -> Result<(), ConfigError> {
        if !self
            .transcription_profiles
            .contains_key(&setup.transcription_profile_id)
        {
            return Err(ConfigError::UnknownSelectionReference(
                "transcription_profile_id".into(),
                setup.transcription_profile_id.clone(),
            ));
        }
        if let Some(summarization_profile_id) = setup.summarization_profile_id.as_ref() {
            if !self
                .summarization_profiles
                .contains_key(summarization_profile_id)
            {
                return Err(ConfigError::UnknownSelectionReference(
                    "summarization_profile_id".into(),
                    summarization_profile_id.clone(),
                ));
            }
        }
        if let Some(diarization_profile_id) = setup.diarization_profile_id.as_ref() {
            if !self
                .diarization_profiles
                .contains_key(diarization_profile_id)
            {
                return Err(ConfigError::UnknownSelectionReference(
                    "diarization_profile_id".into(),
                    diarization_profile_id.clone(),
                ));
            }
        }
        if !self.templates.contains_key(&setup.template_id) {
            return Err(ConfigError::UnknownSelectionReference(
                "template_id".into(),
                setup.template_id.clone(),
            ));
        }
        Ok(())
    }

    pub fn resolved_database_path(&self) -> PathBuf {
        resolve_path(&self.output_root, &self.database_path)
    }

    pub fn resolved_socket_path(&self) -> PathBuf {
        resolve_path(&self.output_root, &self.socket_path)
    }

    pub fn default_setup(&self) -> Result<SessionSetup, ConfigError> {
        if let Some(default_preset) = self.default_session_preset.as_ref() {
            return self
                .session_presets
                .get(default_preset)
                .map(|preset| preset.setup.clone())
                .ok_or_else(|| {
                    ConfigError::UnknownDefaultSelection(
                        "default_session_preset".into(),
                        default_preset.clone(),
                    )
                });
        }

        Ok(SessionSetup {
            transcription_profile_id: self.default_transcription_profile.clone(),
            summarization_profile_id: self.default_summarization_profile.clone(),
            diarization_profile_id: self.default_diarization_profile.clone(),
            template_id: self.default_template.clone(),
            capture: CapturePlan::default(),
        })
    }

    pub fn preset(&self, preset_id: &str) -> Option<&SessionPreset> {
        self.session_presets.get(preset_id)
    }

    pub fn merge_presets_document(&mut self, document: &SessionPresetsDocument) {
        self.default_session_preset = document.default_session_preset.clone();
        self.session_presets = document.session_presets.clone();
    }

    pub fn default_output_root() -> PathBuf {
        dirs::document_dir()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
            .join("Meetings")
    }

    pub fn default_config_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
            .join("muesli")
            .join(DEFAULT_CONFIG_FILE_NAME)
    }
}

pub fn render_config_document(config: &AppConfig) -> Result<String, ConfigError> {
    toml::to_string_pretty(&AppConfigFile::from_runtime(config)).map_err(ConfigError::Serialize)
}

pub fn write_config_document(
    path: impl AsRef<Path>,
    config: &AppConfig,
) -> Result<(), ConfigError> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(ConfigError::Io)?;
    }
    std::fs::write(path, render_config_document(config)?).map_err(ConfigError::Io)
}

pub fn managed_presets_path(config_path: impl AsRef<Path>) -> PathBuf {
    config_path
        .as_ref()
        .with_file_name(MANAGED_PRESETS_FILE_NAME)
}

pub fn load_presets_document(
    path: impl AsRef<Path>,
) -> Result<SessionPresetsDocument, ConfigError> {
    let path = path.as_ref();
    let contents = std::fs::read_to_string(path).map_err(ConfigError::Io)?;
    toml::from_str(&contents).map_err(ConfigError::Parse)
}

pub fn write_presets_document(
    path: impl AsRef<Path>,
    document: &SessionPresetsDocument,
) -> Result<(), ConfigError> {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(ConfigError::Io)?;
    }
    let contents = toml::to_string_pretty(document).map_err(ConfigError::Serialize)?;
    std::fs::write(path, contents).map_err(ConfigError::Io)
}

fn resolve_path(base: &Path, value: &Path) -> PathBuf {
    if value.is_absolute() {
        value.to_path_buf()
    } else {
        base.join(value)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct AppConfigFile {
    output_root: PathBuf,
    database_path: PathBuf,
    socket_path: PathBuf,
    #[serde(default)]
    transcription_profiles: BTreeMap<String, ProviderSelection>,
    #[serde(default)]
    summarization_profiles: BTreeMap<String, ProviderSelection>,
    #[serde(default)]
    diarization_profiles: BTreeMap<String, ProviderSelection>,
    #[serde(default)]
    templates: BTreeMap<String, SummaryTemplate>,
    default_transcription_profile: Option<String>,
    default_summarization_profile: Option<String>,
    default_diarization_profile: Option<String>,
    default_template: Option<String>,
    default_session_preset: Option<String>,
    #[serde(default)]
    profiles: BTreeMap<String, ProviderProfile>,
    active_profile: Option<String>,
}

impl AppConfigFile {
    fn into_runtime(mut self) -> Result<AppConfig, ConfigError> {
        if self.transcription_profiles.is_empty() && !self.profiles.is_empty() {
            for (profile_id, profile) in &self.profiles {
                self.transcription_profiles
                    .entry(profile_id.clone())
                    .or_insert_with(|| profile.transcription.clone());
                if let Some(summarization) = profile.summarization.as_ref() {
                    self.summarization_profiles
                        .entry(profile_id.clone())
                        .or_insert_with(|| summarization.clone());
                }
                if let Some(diarization) = profile.diarization.as_ref() {
                    self.diarization_profiles
                        .entry(profile_id.clone())
                        .or_insert_with(|| diarization.clone());
                }
                self.templates
                    .entry(profile.template.id.clone())
                    .or_insert_with(|| profile.template.clone());
            }
        }

        let active_profile = self.active_profile.clone();
        let default_transcription_profile = self.default_transcription_profile.or_else(|| {
            active_profile
                .as_ref()
                .filter(|profile_id| self.transcription_profiles.contains_key(*profile_id))
                .cloned()
        });
        let default_summarization_profile = self.default_summarization_profile.or_else(|| {
            active_profile
                .as_ref()
                .filter(|profile_id| self.summarization_profiles.contains_key(*profile_id))
                .cloned()
        });
        let default_diarization_profile = self.default_diarization_profile.or_else(|| {
            active_profile
                .as_ref()
                .filter(|profile_id| self.diarization_profiles.contains_key(*profile_id))
                .cloned()
        });
        let default_template = self.default_template.or_else(|| {
            active_profile
                .as_ref()
                .and_then(|profile_id| self.profiles.get(profile_id))
                .map(|profile| profile.template.id.clone())
                .or_else(|| self.templates.keys().next().cloned())
        });

        Ok(AppConfig {
            output_root: self.output_root,
            database_path: self.database_path,
            socket_path: self.socket_path,
            transcription_profiles: self.transcription_profiles,
            summarization_profiles: self.summarization_profiles,
            diarization_profiles: self.diarization_profiles,
            templates: self.templates,
            session_presets: BTreeMap::new(),
            default_transcription_profile: default_transcription_profile.ok_or_else(|| {
                ConfigError::MissingDefaultSelection("default_transcription_profile".into())
            })?,
            default_summarization_profile,
            default_diarization_profile,
            default_template: default_template
                .ok_or_else(|| ConfigError::MissingDefaultSelection("default_template".into()))?,
            default_session_preset: self.default_session_preset,
        })
    }

    fn from_runtime(config: &AppConfig) -> Self {
        Self {
            output_root: config.output_root.clone(),
            database_path: config.database_path.clone(),
            socket_path: config.socket_path.clone(),
            transcription_profiles: config.transcription_profiles.clone(),
            summarization_profiles: config.summarization_profiles.clone(),
            diarization_profiles: config.diarization_profiles.clone(),
            templates: config.templates.clone(),
            default_transcription_profile: Some(config.default_transcription_profile.clone()),
            default_summarization_profile: config.default_summarization_profile.clone(),
            default_diarization_profile: config.default_diarization_profile.clone(),
            default_template: Some(config.default_template.clone()),
            default_session_preset: config.default_session_preset.clone(),
            profiles: BTreeMap::new(),
            active_profile: None,
        }
    }
}

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("config io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config parse error: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("config serialization error: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("output root must be absolute: {0:?}")]
    OutputRootMustBeAbsolute(PathBuf),
    #[error("missing required default selection: {0}")]
    MissingDefaultSelection(String),
    #[error("unknown default selection {0}: {1}")]
    UnknownDefaultSelection(String, String),
    #[error("unknown selection reference {0}: {1}")]
    UnknownSelectionReference(String, String),
    #[error("at least one transcription profile must be configured")]
    MissingTranscriptionProfiles,
    #[error("at least one summarization profile must be configured")]
    MissingSummarizationProfiles,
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
    use meeting_domain::{CredentialReference, LocalRuntimeConfig, ProviderKind};
    use meeting_test_support::read_fixture;
    use std::fs;

    fn example_config_path() -> PathBuf {
        let manifest_candidate = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("examples")
            .join("config.example.toml");
        if manifest_candidate.exists() {
            return manifest_candidate;
        }

        if let Ok(current_dir) = std::env::current_dir() {
            for ancestor in current_dir.ancestors() {
                let candidate = ancestor.join("examples").join("config.example.toml");
                if candidate.exists() {
                    return candidate;
                }
            }
        }

        if let Ok(current_exe) = std::env::current_exe() {
            for ancestor in current_exe.ancestors() {
                let candidate = ancestor.join("examples").join("config.example.toml");
                if candidate.exists() {
                    return candidate;
                }
            }
        }

        manifest_candidate
    }

    fn sample_toml() -> &'static str {
        r#"
output_root = "/tmp/meetings"
database_path = ".muesli/index.db"
socket_path = ".muesli/daemon.sock"
default_transcription_profile = "local-whisper-hq"
default_summarization_profile = "anthropic-default"
default_diarization_profile = "deepgram-default"
default_template = "default"

[transcription_profiles.local-whisper]
provider = "whisper-cpp"
model = "whisper-large-v3-turbo"
credential = "not-required"

[transcription_profiles.local-whisper.runtime]
command = "/usr/local/bin/whisper-cli"
args = ["--threads", "6"]
model_path = "/models/ggml-large-v3-turbo.bin"
device = "metal"

[transcription_profiles.local-whisper-hq]
provider = "whisper-cpp"
model = "whisper-large-v3"
credential = "not-required"

[transcription_profiles.local-whisper-hq.runtime]
command = "/usr/local/bin/whisper-cli"
args = ["--threads", "6"]
model_path = "/models/ggml-large-v3.bin"
device = "metal"

[summarization_profiles.anthropic-default]
provider = "anthropic"
model = "claude-3-7-sonnet-latest"

[summarization_profiles.anthropic-default.credential.environment]
variable = "ANTHROPIC_API_KEY"

[diarization_profiles.deepgram-default]
provider = "deepgram"
model = "nova-3"

[diarization_profiles.deepgram-default.credential.environment]
variable = "DEEPGRAM_API_KEY"

[templates.default]
id = "default"
name = "Default"
system_prompt = "Summarize faithfully."
output_instructions = "Return summary, decisions, and action items."
"#
    }

    fn legacy_toml() -> &'static str {
        r#"
output_root = "/tmp/meetings"
database_path = ".muesli/index.db"
socket_path = ".muesli/daemon.sock"
active_profile = "default"

[profiles.default]
name = "default"
verification = "unchecked"

[profiles.default.transcription]
provider = "open-ai"
model = "gpt-4o-transcribe"

[profiles.default.transcription.credential.environment]
variable = "OPENAI_API_KEY"

[profiles.default.summarization]
provider = "anthropic"
model = "claude-3-7-sonnet-latest"

[profiles.default.summarization.credential.environment]
variable = "ANTHROPIC_API_KEY"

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
            PathBuf::from("/tmp/meetings/.muesli/index.db")
        );
        assert_eq!(
            config.resolved_socket_path(),
            PathBuf::from("/tmp/meetings/.muesli/daemon.sock")
        );
    }

    #[test]
    fn env_override_replaces_output_root() {
        let original = std::env::var(OUTPUT_ROOT_ENV).ok();
        let legacy_original = std::env::var(LEGACY_OUTPUT_ROOT_ENV).ok();
        std::env::set_var(OUTPUT_ROOT_ENV, "/tmp/override-root");
        std::env::remove_var(LEGACY_OUTPUT_ROOT_ENV);

        let config = AppConfig::load_from_str(sample_toml())
            .expect("config should parse")
            .apply_env_overrides();

        assert_eq!(config.output_root, PathBuf::from("/tmp/override-root"));

        if let Some(value) = original {
            std::env::set_var(OUTPUT_ROOT_ENV, value);
        } else {
            std::env::remove_var(OUTPUT_ROOT_ENV);
        }
        if let Some(value) = legacy_original {
            std::env::set_var(LEGACY_OUTPUT_ROOT_ENV, value);
        } else {
            std::env::remove_var(LEGACY_OUTPUT_ROOT_ENV);
        }
    }

    #[test]
    fn rejects_relative_output_root() {
        let invalid = sample_toml().replace(r#"/tmp/meetings"#, r#"meetings"#);
        let error = AppConfig::load_from_str(&invalid).expect_err("must reject relative paths");
        assert!(matches!(error, ConfigError::OutputRootMustBeAbsolute(_)));
    }

    #[test]
    fn loads_legacy_profiles_into_split_registries() {
        let config = AppConfig::load_from_str(legacy_toml()).expect("legacy config loads");
        assert!(config.transcription_profiles.contains_key("default"));
        assert!(config.summarization_profiles.contains_key("default"));
        assert_eq!(config.default_transcription_profile, "default");
        assert_eq!(
            config.default_summarization_profile.as_deref(),
            Some("default")
        );
        assert_eq!(config.default_template, "default");
    }

    #[test]
    fn rejects_invalid_default_session_preset() {
        let invalid = sample_toml().replacen(
            "default_template = \"default\"\n",
            "default_template = \"default\"\ndefault_session_preset = \"missing\"\n",
            1,
        );
        let error = AppConfig::load_from_str(&invalid).expect_err("must reject missing preset");
        assert!(matches!(
            error,
            ConfigError::UnknownDefaultSelection(name, value)
                if name == "default_session_preset" && value == "missing"
        ));
    }

    #[test]
    fn merges_managed_presets_file() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config_path = temp_dir.path().join("config.toml");
        fs::write(&config_path, sample_toml()).expect("config");
        write_presets_document(
            managed_presets_path(&config_path),
            &SessionPresetsDocument {
                default_session_preset: Some("daily-default".into()),
                session_presets: BTreeMap::from([(
                    "daily-default".into(),
                    SessionPreset {
                        id: "daily-default".into(),
                        name: "Daily Default".into(),
                        setup: SessionSetup {
                            transcription_profile_id: "local-whisper".into(),
                            summarization_profile_id: Some("anthropic-default".into()),
                            diarization_profile_id: Some("deepgram-default".into()),
                            template_id: "default".into(),
                            capture: CapturePlan::default(),
                        },
                    },
                )]),
            },
        )
        .expect("presets");

        let config = AppConfig::load_from_path(&config_path).expect("config should parse");
        assert_eq!(
            config.default_session_preset.as_deref(),
            Some("daily-default")
        );
        assert!(config.session_presets.contains_key("daily-default"));
    }

    #[test]
    fn load_from_path_validates_default_preset_after_merging_managed_presets() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let config_path = temp_dir.path().join("config.toml");
        let config_with_managed_default = sample_toml().replacen(
            "default_template = \"default\"\n",
            "default_template = \"default\"\ndefault_session_preset = \"daily-default\"\n",
            1,
        );
        fs::write(&config_path, config_with_managed_default).expect("config");
        write_presets_document(
            managed_presets_path(&config_path),
            &SessionPresetsDocument {
                default_session_preset: Some("daily-default".into()),
                session_presets: BTreeMap::from([(
                    "daily-default".into(),
                    SessionPreset {
                        id: "daily-default".into(),
                        name: "Daily Default".into(),
                        setup: SessionSetup {
                            transcription_profile_id: "local-whisper".into(),
                            summarization_profile_id: Some("anthropic-default".into()),
                            diarization_profile_id: Some("deepgram-default".into()),
                            template_id: "default".into(),
                            capture: CapturePlan::default(),
                        },
                    },
                )]),
            },
        )
        .expect("presets");

        let config = AppConfig::load_from_path(&config_path).expect("config should parse");
        assert_eq!(
            config.default_session_preset.as_deref(),
            Some("daily-default")
        );
        assert!(config.session_presets.contains_key("daily-default"));
    }

    #[test]
    fn validates_setup_references() {
        let config = AppConfig::load_from_str(sample_toml()).expect("config should parse");
        let error = config
            .validate_setup(&SessionSetup {
                transcription_profile_id: "missing".into(),
                summarization_profile_id: Some("anthropic-default".into()),
                diarization_profile_id: Some("deepgram-default".into()),
                template_id: "default".into(),
                capture: CapturePlan::default(),
            })
            .expect_err("must reject missing selection");

        assert!(matches!(
            error,
            ConfigError::UnknownSelectionReference(name, value)
                if name == "transcription_profile_id" && value == "missing"
        ));
    }

    #[test]
    fn example_config_parses_and_validates() {
        let example =
            fs::read_to_string(example_config_path()).expect("example config should exist");

        let config = AppConfig::load_from_str(&example).expect("example config should parse");
        assert_eq!(config.default_transcription_profile, "local-whisper-hq");
        assert_eq!(config.default_summarization_profile, None);
        assert_eq!(config.default_diarization_profile, None);
        assert!(config.output_root.is_absolute());
        assert_eq!(
            config.transcription_profiles["local-whisper-hq"].provider,
            ProviderKind::WhisperCpp
        );
        assert_eq!(
            config.transcription_profiles["local-whisper-hq"]
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.device.as_deref()),
            Some("cpu")
        );
        assert_eq!(
            config.transcription_profiles["local-whisper-hq"].model,
            "whisper-large-v3"
        );
        assert_eq!(
            config.summarization_profiles["ollama-summary"].credential,
            CredentialReference::NotRequired
        );
        assert_eq!(
            config.summarization_profiles["openai-summary"].credential,
            CredentialReference::Environment {
                variable: "OPENAI_API_KEY".into()
            }
        );
        assert_eq!(
            config.summarization_profiles["google-summary"].credential,
            CredentialReference::Environment {
                variable: "GEMINI_API_KEY".into()
            }
        );
    }

    #[test]
    fn example_config_matches_canonical_fixture() {
        let example =
            fs::read_to_string(example_config_path()).expect("example config should exist");

        assert_eq!(example, read_fixture("contracts/config.example.toml"));
    }

    #[test]
    fn rendered_config_round_trips_runtime_document() {
        let config = AppConfig {
            output_root: PathBuf::from("/tmp/muesli"),
            database_path: PathBuf::from(".muesli/index.db"),
            socket_path: PathBuf::from(".muesli/daemon.sock"),
            transcription_profiles: BTreeMap::from([(
                "local-whisper".into(),
                ProviderSelection {
                    provider: ProviderKind::WhisperCpp,
                    model: "whisper-large-v3-turbo".into(),
                    credential: CredentialReference::NotRequired,
                    language: Some("en".into()),
                    runtime: Some(LocalRuntimeConfig {
                        command: Some(PathBuf::from("/usr/local/bin/whisper-cli")),
                        args: vec!["--threads".into(), "6".into()],
                        model_path: Some(PathBuf::from("/models/ggml.bin")),
                        device: Some("auto".into()),
                    }),
                },
            )]),
            summarization_profiles: BTreeMap::from([(
                "openai-summary".into(),
                ProviderSelection {
                    provider: ProviderKind::OpenAi,
                    model: "gpt-5-mini".into(),
                    credential: CredentialReference::Environment {
                        variable: "OPENAI_API_KEY".into(),
                    },
                    language: None,
                    runtime: None,
                },
            )]),
            diarization_profiles: BTreeMap::new(),
            templates: BTreeMap::from([(
                "default".into(),
                SummaryTemplate {
                    id: "default".into(),
                    name: "Default".into(),
                    system_prompt: "Summarize faithfully.".into(),
                    output_instructions: "Return summary.".into(),
                },
            )]),
            session_presets: BTreeMap::new(),
            default_transcription_profile: "local-whisper".into(),
            default_summarization_profile: Some("openai-summary".into()),
            default_diarization_profile: None,
            default_template: "default".into(),
            default_session_preset: None,
        };

        let rendered = render_config_document(&config).expect("config should serialize");
        let reparsed = AppConfig::load_from_str(&rendered).expect("config should parse");

        assert_eq!(reparsed, config);
        assert!(!rendered.contains("session_presets"));
    }

    #[test]
    fn existing_turbo_default_config_loads_unchanged() {
        let legacy_whisper_toml = r#"
output_root = "/tmp/meetings"
database_path = ".muesli/index.db"
socket_path = ".muesli/daemon.sock"
default_transcription_profile = "local-whisper"
default_template = "default"

[transcription_profiles.local-whisper]
provider = "whisper-cpp"
model = "whisper-large-v3-turbo"
credential = "not-required"

[transcription_profiles.local-whisper.runtime]
command = "/usr/local/bin/whisper-cli"
args = ["--threads", "6"]
model_path = "/models/ggml-large-v3-turbo.bin"
device = "cpu"

[templates.default]
id = "default"
name = "Default"
system_prompt = "Summarize faithfully."
output_instructions = "Return summary."
"#;

        let config =
            AppConfig::load_from_str(legacy_whisper_toml).expect("legacy whisper config parses");

        assert_eq!(config.default_transcription_profile, "local-whisper");
        assert_eq!(
            config.transcription_profiles["local-whisper"].model,
            "whisper-large-v3-turbo"
        );
        assert_eq!(
            config.transcription_profiles["local-whisper"].language,
            None
        );
    }

    #[test]
    fn default_config_path_uses_workspace_name() {
        let path = AppConfig::default_config_path();
        assert!(path.ends_with("muesli/config.toml"));
    }

    #[test]
    fn managed_presets_path_lives_beside_config() {
        let config_path = PathBuf::from("/tmp/muesli/config.toml");
        assert_eq!(
            managed_presets_path(config_path),
            PathBuf::from("/tmp/muesli/session-presets.toml")
        );
    }

    #[test]
    fn config_without_summarization_profiles_is_valid_when_summary_is_disabled() {
        let config = AppConfig {
            output_root: PathBuf::from("/tmp/muesli"),
            database_path: PathBuf::from(".muesli/index.db"),
            socket_path: PathBuf::from(".muesli/daemon.sock"),
            transcription_profiles: BTreeMap::from([(
                "local-whisper".into(),
                ProviderSelection {
                    provider: ProviderKind::WhisperCpp,
                    model: "whisper-large-v3-turbo".into(),
                    credential: CredentialReference::NotRequired,
                    language: None,
                    runtime: Some(LocalRuntimeConfig {
                        command: Some(PathBuf::from("/usr/local/bin/whisper-cli")),
                        args: vec!["--threads".into(), "6".into()],
                        model_path: Some(PathBuf::from("/models/ggml.bin")),
                        device: Some("auto".into()),
                    }),
                },
            )]),
            summarization_profiles: BTreeMap::new(),
            diarization_profiles: BTreeMap::new(),
            templates: BTreeMap::from([(
                "default".into(),
                SummaryTemplate {
                    id: "default".into(),
                    name: "Default".into(),
                    system_prompt: "Summarize faithfully.".into(),
                    output_instructions: "Return summary.".into(),
                },
            )]),
            session_presets: BTreeMap::new(),
            default_transcription_profile: "local-whisper".into(),
            default_summarization_profile: None,
            default_diarization_profile: None,
            default_template: "default".into(),
            default_session_preset: None,
        };

        config
            .validate()
            .expect("summary-off config should validate");
        assert_eq!(
            config
                .default_setup()
                .expect("default setup")
                .summarization_profile_id,
            None
        );
    }

    #[test]
    fn sample_config_preserves_runtime_metadata() {
        let config = AppConfig::load_from_str(sample_toml()).expect("config should parse");
        assert_eq!(
            config.transcription_profiles["local-whisper"].runtime,
            Some(LocalRuntimeConfig {
                command: Some(PathBuf::from("/usr/local/bin/whisper-cli")),
                args: vec!["--threads".into(), "6".into()],
                model_path: Some(PathBuf::from("/models/ggml-large-v3-turbo.bin")),
                device: Some("metal".into()),
            })
        );
    }
}
