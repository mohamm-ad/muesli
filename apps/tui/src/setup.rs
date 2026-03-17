use anyhow::{Context, Result};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use meeting_capture_core::CapturePermissionState;
use meeting_config::{
    managed_presets_path, write_config_document, write_presets_document, AppConfig,
};
use meeting_domain::{
    CapturePlan, CredentialReference, LocalRuntimeConfig, ProviderKind, ProviderSelection,
    SessionPreset, SessionPresetsDocument, SessionSetup, SummaryTemplate,
};
use meeting_ipc::{SelectionKind, SelectionVerificationResult, SetupOptions};
use museli_daemon::DaemonService;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
    Frame,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadinessLevel {
    Ready,
    Warning,
    Blocked,
}

impl ReadinessLevel {
    fn label(self) -> &'static str {
        match self {
            Self::Ready => "READY",
            Self::Warning => "WARN",
            Self::Blocked => "BLOCKED",
        }
    }

    fn color(self) -> Color {
        match self {
            Self::Ready => Color::Green,
            Self::Warning => Color::Yellow,
            Self::Blocked => Color::LightRed,
        }
    }

    fn max(self, other: Self) -> Self {
        match (self, other) {
            (Self::Blocked, _) | (_, Self::Blocked) => Self::Blocked,
            (Self::Warning, _) | (_, Self::Warning) => Self::Warning,
            _ => Self::Ready,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadinessCheck {
    pub level: ReadinessLevel,
    pub label: String,
    pub detail: String,
    pub next_action: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupReadinessReport {
    pub overall: ReadinessLevel,
    pub headline: String,
    pub config_path: PathBuf,
    pub managed_presets_path: PathBuf,
    pub output_root: Option<PathBuf>,
    pub checks: Vec<ReadinessCheck>,
}

#[derive(Debug, Clone)]
pub enum SetupEntryReason {
    Explicit,
    MissingConfig,
    Blocked(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetupOutcome {
    pub launch_dashboard: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum WizardStep {
    Paths,
    Transcription,
    Providers,
    Capture,
    Review,
}

#[derive(Debug, Clone)]
struct StepValidation {
    level: ReadinessLevel,
    headline: String,
    checks: Vec<ReadinessCheck>,
}

impl WizardStep {
    const ALL: [Self; 5] = [
        Self::Paths,
        Self::Transcription,
        Self::Providers,
        Self::Capture,
        Self::Review,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Paths => "Paths",
            Self::Transcription => "Transcription",
            Self::Providers => "Providers",
            Self::Capture => "Capture",
            Self::Review => "Review",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldId {
    ConfigPath,
    OutputRoot,
    ManagedPresets,
    TranscriptionPreset,
    TranscriptionCommand,
    TranscriptionModelPath,
    TranscriptionDevice,
    SummarizationPreset,
    DiarizationPreset,
    DiarizationCommand,
    DiarizationModelPath,
    DiarizationDevice,
    IncludeSystemAudio,
    IncludeMicrophone,
    CreateDefaultPreset,
    PresetName,
    LaunchDashboard,
}

#[derive(Debug, Clone)]
struct FormField {
    id: FieldId,
    label: String,
    value: String,
    help: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptionPreset {
    WhisperTurbo,
    WhisperHq,
    Parakeet,
}

impl TranscriptionPreset {
    fn label(self) -> &'static str {
        match self {
            Self::WhisperTurbo => "Whisper Turbo",
            Self::WhisperHq => "Whisper HQ",
            Self::Parakeet => "Parakeet NeMo",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::WhisperTurbo => "local-whisper",
            Self::WhisperHq => "local-whisper-hq",
            Self::Parakeet => "parakeet-nemo",
        }
    }

    fn provider(self) -> ProviderKind {
        match self {
            Self::Parakeet => ProviderKind::Nemo,
            Self::WhisperTurbo | Self::WhisperHq => ProviderKind::WhisperCpp,
        }
    }

    fn model(self) -> &'static str {
        match self {
            Self::WhisperTurbo => "whisper-large-v3-turbo",
            Self::WhisperHq => "whisper-large-v3",
            Self::Parakeet => "nvidia/parakeet-tdt-0.6b-v3",
        }
    }

    fn default_command(self) -> &'static str {
        match self {
            Self::Parakeet => "/usr/local/bin/nemo-asr",
            Self::WhisperTurbo | Self::WhisperHq => "/usr/local/bin/whisper-cli",
        }
    }

    fn default_model_path(self) -> &'static str {
        match self {
            Self::WhisperTurbo => "/opt/museli/models/ggml-large-v3-turbo.bin",
            Self::WhisperHq => "/opt/museli/models/ggml-large-v3.bin",
            Self::Parakeet => "/opt/museli/models/parakeet-tdt-0.6b-v3.nemo",
        }
    }

    fn default_device(self) -> &'static str {
        match self {
            Self::Parakeet => "cuda",
            Self::WhisperTurbo | Self::WhisperHq => "auto",
        }
    }

    fn args(self) -> Vec<String> {
        match self {
            Self::Parakeet => vec!["--batch-size".into(), "1".into()],
            Self::WhisperTurbo | Self::WhisperHq => vec!["--threads".into(), "6".into()],
        }
    }

    fn next(self) -> Self {
        match self {
            Self::WhisperTurbo => Self::WhisperHq,
            Self::WhisperHq => Self::Parakeet,
            Self::Parakeet => Self::WhisperTurbo,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::WhisperTurbo => Self::Parakeet,
            Self::WhisperHq => Self::WhisperTurbo,
            Self::Parakeet => Self::WhisperHq,
        }
    }
}

const OPENAI_SUMMARY_MODEL: &str = "gpt-5-mini";
const GOOGLE_SUMMARY_MODEL: &str = "gemini-2.5-flash";
const ANTHROPIC_SUMMARY_MODEL: &str = "claude-3-7-sonnet-latest";
const DEFAULT_DIARIZATION_COMMAND: &str = "/usr/local/bin/pyannote-sidecar";
const DEFAULT_DIARIZATION_MODEL_PATH: &str = "/opt/museli/models/pyannote-community-1";
const DEFAULT_DIARIZATION_DEVICE: &str = "cpu";
const DEFAULT_PRESET_NAME: &str = "Default setup";

#[derive(Debug, Clone, PartialEq, Eq)]
struct SummarizationOption {
    selection_id: String,
    selection: ProviderSelection,
    label: String,
    credential_hint: String,
}

impl SummarizationOption {
    fn openai_env() -> Self {
        Self {
            selection_id: "openai-summary".into(),
            selection: ProviderSelection {
                provider: ProviderKind::OpenAi,
                model: OPENAI_SUMMARY_MODEL.into(),
                credential: CredentialReference::Environment {
                    variable: "OPENAI_API_KEY".into(),
                },
                runtime: None,
            },
            label: "OpenAI (env)".into(),
            credential_hint: "expects OPENAI_API_KEY".into(),
        }
    }

    fn openai_keychain() -> Self {
        Self {
            selection_id: "openai-summary-keychain".into(),
            selection: ProviderSelection {
                provider: ProviderKind::OpenAi,
                model: OPENAI_SUMMARY_MODEL.into(),
                credential: CredentialReference::Keychain {
                    service: "museli".into(),
                    account: "openai".into(),
                },
                runtime: None,
            },
            label: "OpenAI (keychain)".into(),
            credential_hint: "expects macOS/Linux keychain entry museli/openai".into(),
        }
    }

    fn google_env() -> Self {
        Self {
            selection_id: "google-summary".into(),
            selection: ProviderSelection {
                provider: ProviderKind::Google,
                model: GOOGLE_SUMMARY_MODEL.into(),
                credential: CredentialReference::Environment {
                    variable: "GEMINI_API_KEY".into(),
                },
                runtime: None,
            },
            label: "Google / Gemini (env)".into(),
            credential_hint: "expects GEMINI_API_KEY".into(),
        }
    }

    fn anthropic_env() -> Self {
        Self {
            selection_id: "anthropic-summary".into(),
            selection: ProviderSelection {
                provider: ProviderKind::Anthropic,
                model: ANTHROPIC_SUMMARY_MODEL.into(),
                credential: CredentialReference::Environment {
                    variable: "ANTHROPIC_API_KEY".into(),
                },
                runtime: None,
            },
            label: "Anthropic (env)".into(),
            credential_hint: "expects ANTHROPIC_API_KEY".into(),
        }
    }

    fn custom_existing(selection_id: String, selection: ProviderSelection) -> Self {
        let label = format!(
            "Existing custom: {}/{}",
            provider_kind_label(selection.provider),
            selection.model
        );
        let credential_hint = credential_hint(&selection.credential);
        Self {
            selection_id,
            selection,
            label,
            credential_hint,
        }
    }
}

fn curated_summarization_options() -> Vec<SummarizationOption> {
    vec![
        SummarizationOption::openai_env(),
        SummarizationOption::openai_keychain(),
        SummarizationOption::google_env(),
        SummarizationOption::anthropic_env(),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiarizationPreset {
    Disabled,
    DeepgramEnv,
    LocalSidecar,
}

impl DiarizationPreset {
    fn label(self) -> &'static str {
        match self {
            Self::Disabled => "Disabled",
            Self::DeepgramEnv => "Deepgram (env)",
            Self::LocalSidecar => "Local sidecar",
        }
    }

    fn id(self) -> Option<&'static str> {
        match self {
            Self::Disabled => None,
            Self::DeepgramEnv => Some("deepgram-default"),
            Self::LocalSidecar => Some("local-sidecar"),
        }
    }

    fn provider(self) -> Option<ProviderKind> {
        match self {
            Self::Disabled => None,
            Self::DeepgramEnv => Some(ProviderKind::Deepgram),
            Self::LocalSidecar => Some(ProviderKind::LocalSidecar),
        }
    }

    fn model(self) -> Option<&'static str> {
        match self {
            Self::Disabled => None,
            Self::DeepgramEnv => Some("nova-3"),
            Self::LocalSidecar => Some("pyannote-community-1"),
        }
    }

    fn credential(self) -> CredentialReference {
        match self {
            Self::Disabled | Self::LocalSidecar => CredentialReference::NotRequired,
            Self::DeepgramEnv => CredentialReference::Environment {
                variable: "DEEPGRAM_API_KEY".into(),
            },
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Disabled => Self::DeepgramEnv,
            Self::DeepgramEnv => Self::LocalSidecar,
            Self::LocalSidecar => Self::Disabled,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::Disabled => Self::LocalSidecar,
            Self::DeepgramEnv => Self::Disabled,
            Self::LocalSidecar => Self::DeepgramEnv,
        }
    }
}

#[derive(Debug, Clone)]
struct SetupDraft {
    config_path: String,
    output_root: String,
    default_config_path: String,
    default_output_root: String,
    transcription_preset: TranscriptionPreset,
    transcription_command: String,
    transcription_model_path: String,
    transcription_device: String,
    summarization_options: Vec<SummarizationOption>,
    summarization_index: usize,
    diarization_preset: DiarizationPreset,
    diarization_command: String,
    diarization_model_path: String,
    diarization_device: String,
    include_system_audio: bool,
    include_microphone: bool,
    create_default_preset: bool,
    preset_name: String,
    launch_dashboard: bool,
}

impl SetupDraft {
    fn new(config_path: &Path, entry_reason: &SetupEntryReason) -> Self {
        let recommended_tx =
            if command_available(Path::new("nvidia-smi")) && cfg!(target_os = "linux") {
                TranscriptionPreset::Parakeet
            } else {
                TranscriptionPreset::WhisperTurbo
            };
        let default_config_path = config_path.display().to_string();
        let default_output_root = AppConfig::default_output_root().display().to_string();

        let mut draft = Self {
            config_path: default_config_path.clone(),
            output_root: default_output_root.clone(),
            default_config_path,
            default_output_root,
            transcription_preset: recommended_tx,
            transcription_command: recommended_tx.default_command().into(),
            transcription_model_path: recommended_tx.default_model_path().into(),
            transcription_device: recommended_tx.default_device().into(),
            summarization_options: curated_summarization_options(),
            summarization_index: 0,
            diarization_preset: DiarizationPreset::DeepgramEnv,
            diarization_command: DEFAULT_DIARIZATION_COMMAND.into(),
            diarization_model_path: DEFAULT_DIARIZATION_MODEL_PATH.into(),
            diarization_device: DEFAULT_DIARIZATION_DEVICE.into(),
            include_system_audio: true,
            include_microphone: true,
            create_default_preset: true,
            preset_name: DEFAULT_PRESET_NAME.into(),
            launch_dashboard: !matches!(entry_reason, SetupEntryReason::Explicit),
        };

        if let Ok(config) = AppConfig::load_from_path(config_path) {
            draft.apply_existing_config(&config);
        }

        draft
    }

    fn apply_existing_config(&mut self, config: &AppConfig) {
        self.output_root = config.output_root.display().to_string();
        if let Some(selection) = config
            .transcription_profiles
            .get(&config.default_transcription_profile)
        {
            self.transcription_preset = transcription_preset_for(selection);
            if let Some(runtime) = selection.runtime.as_ref() {
                if let Some(command) = runtime.command.as_ref() {
                    self.transcription_command = command.display().to_string();
                }
                if let Some(model_path) = runtime.model_path.as_ref() {
                    self.transcription_model_path = model_path.display().to_string();
                }
                if let Some(device) = runtime.device.as_ref() {
                    self.transcription_device = device.clone();
                }
            }
        }
        if let Some(selection) = config
            .summarization_profiles
            .get(&config.default_summarization_profile)
        {
            self.select_summarization_option(&config.default_summarization_profile, selection);
        }
        if let Some(profile_id) = config.default_diarization_profile.as_ref() {
            if let Some(selection) = config.diarization_profiles.get(profile_id) {
                self.diarization_preset = diarization_preset_for(Some(selection));
                if let Some(runtime) = selection.runtime.as_ref() {
                    if let Some(command) = runtime.command.as_ref() {
                        self.diarization_command = command.display().to_string();
                    }
                    if let Some(model_path) = runtime.model_path.as_ref() {
                        self.diarization_model_path = model_path.display().to_string();
                    }
                    if let Some(device) = runtime.device.as_ref() {
                        self.diarization_device = device.clone();
                    }
                }
            }
        } else {
            self.diarization_preset = DiarizationPreset::Disabled;
        }
        if let Ok(default_setup) = config.default_setup() {
            self.include_system_audio = default_setup.capture.include_system_audio;
            self.include_microphone = default_setup.capture.include_microphone;
        }
        if let Some(default_preset) = config.default_session_preset.as_ref() {
            self.create_default_preset = true;
            self.preset_name = config
                .session_presets
                .get(default_preset)
                .map(|preset| preset.name.clone())
                .unwrap_or_else(|| DEFAULT_PRESET_NAME.into());
        }
    }

    fn setup(&self) -> SessionSetup {
        SessionSetup {
            transcription_profile_id: self.transcription_preset.id().into(),
            summarization_profile_id: self.summarization_option().selection_id.clone(),
            diarization_profile_id: self.diarization_preset.id().map(ToString::to_string),
            template_id: "default".into(),
            capture: CapturePlan {
                include_system_audio: self.include_system_audio,
                include_microphone: self.include_microphone,
            },
        }
    }

    fn managed_presets_path(&self) -> PathBuf {
        managed_presets_path(self.config_path())
    }

    fn config_path(&self) -> PathBuf {
        PathBuf::from(self.config_path.trim())
    }

    fn output_root(&self) -> PathBuf {
        PathBuf::from(self.output_root.trim())
    }

    fn summarization_option(&self) -> &SummarizationOption {
        &self.summarization_options[self.summarization_index]
    }

    fn cycle_summarization_option(&mut self, direction: isize) {
        let len = self.summarization_options.len();
        if len == 0 {
            return;
        }
        self.summarization_index = if direction >= 0 {
            (self.summarization_index + 1) % len
        } else if self.summarization_index == 0 {
            len - 1
        } else {
            self.summarization_index - 1
        };
    }

    fn select_summarization_option(&mut self, selection_id: &str, selection: &ProviderSelection) {
        if let Some(index) = self.summarization_options.iter().position(|option| {
            option.selection_id == selection_id && option.selection == *selection
        }) {
            self.summarization_index = index;
            return;
        }

        self.summarization_options
            .push(SummarizationOption::custom_existing(
                selection_id.into(),
                selection.clone(),
            ));
        self.summarization_index = self.summarization_options.len() - 1;
    }

    fn preset_id(&self) -> String {
        let slug = crate::slugify(self.preset_name.trim());
        if slug == "session" {
            "default-setup".into()
        } else {
            slug
        }
    }

    fn build_app_config(
        &self,
        output_root: PathBuf,
        database_path: PathBuf,
        socket_path: PathBuf,
    ) -> AppConfig {
        let transcription = ProviderSelection {
            provider: self.transcription_preset.provider(),
            model: self.transcription_preset.model().into(),
            credential: CredentialReference::NotRequired,
            runtime: Some(LocalRuntimeConfig {
                command: Some(PathBuf::from(self.transcription_command.trim())),
                args: self.transcription_preset.args(),
                model_path: Some(PathBuf::from(self.transcription_model_path.trim())),
                device: non_empty(&self.transcription_device),
            }),
        };
        let summarization = ProviderSelection {
            provider: self.summarization_option().selection.provider,
            model: self.summarization_option().selection.model.clone(),
            credential: self.summarization_option().selection.credential.clone(),
            runtime: self.summarization_option().selection.runtime.clone(),
        };

        let mut diarization_profiles = BTreeMap::new();
        let default_diarization_profile = if let (Some(id), Some(provider), Some(model)) = (
            self.diarization_preset.id(),
            self.diarization_preset.provider(),
            self.diarization_preset.model(),
        ) {
            diarization_profiles.insert(
                id.into(),
                ProviderSelection {
                    provider,
                    model: model.into(),
                    credential: self.diarization_preset.credential(),
                    runtime: if provider == ProviderKind::LocalSidecar {
                        Some(LocalRuntimeConfig {
                            command: Some(PathBuf::from(self.diarization_command.trim())),
                            args: vec!["--mode".into(), "diarize".into()],
                            model_path: Some(PathBuf::from(self.diarization_model_path.trim())),
                            device: non_empty(&self.diarization_device),
                        })
                    } else {
                        None
                    },
                },
            );
            Some(id.into())
        } else {
            None
        };

        AppConfig {
            output_root,
            database_path,
            socket_path,
            transcription_profiles: BTreeMap::from([(
                self.transcription_preset.id().into(),
                transcription,
            )]),
            summarization_profiles: BTreeMap::from([(
                self.summarization_option().selection_id.clone(),
                summarization,
            )]),
            diarization_profiles,
            templates: BTreeMap::from([("default".into(), starter_template())]),
            session_presets: BTreeMap::new(),
            default_transcription_profile: self.transcription_preset.id().into(),
            default_summarization_profile: self.summarization_option().selection_id.clone(),
            default_diarization_profile,
            default_template: "default".into(),
            default_session_preset: None,
        }
    }

    fn build_presets_document(&self) -> Option<SessionPresetsDocument> {
        if !self.create_default_preset {
            return None;
        }
        let preset_id = self.preset_id();
        Some(SessionPresetsDocument {
            default_session_preset: Some(preset_id.clone()),
            session_presets: BTreeMap::from([(
                preset_id.clone(),
                SessionPreset {
                    id: preset_id,
                    name: non_empty(&self.preset_name)
                        .unwrap_or_else(|| DEFAULT_PRESET_NAME.into()),
                    setup: self.setup(),
                },
            )]),
        })
    }

    fn write_final_files(&self) -> Result<()> {
        let config = self.build_app_config(
            self.output_root(),
            PathBuf::from(".museli/index.db"),
            PathBuf::from(".museli/daemon.sock"),
        );
        if let Some(document) = self.build_presets_document() {
            write_presets_document(self.managed_presets_path(), &document)?;
        } else if self.managed_presets_path().exists() {
            fs::remove_file(self.managed_presets_path()).ok();
        }
        write_config_document(self.config_path(), &config)?;
        AppConfig::load_from_path(self.config_path()).context("failed to reload written config")?;
        Ok(())
    }

    fn choice_summary(&self) -> Vec<String> {
        vec![
            format!("Config file: {}", self.config_path().display()),
            format!("Output root: {}", self.output_root().display()),
            format!(
                "Transcription: {} ({})",
                self.transcription_preset.label(),
                self.transcription_preset.model()
            ),
            format!(
                "Summary: {} [{}]",
                self.summarization_option().label,
                self.summarization_option().credential_hint
            ),
            format!("Speaker labels: {}", self.diarization_preset.label()),
            format!(
                "Capture: system audio={} microphone={}",
                on_off(self.include_system_audio),
                on_off(self.include_microphone)
            ),
            format!(
                "Default preset: {}",
                if self.create_default_preset {
                    self.preset_name.trim()
                } else {
                    "disabled"
                }
            ),
        ]
    }
}

pub async fn collect_readiness_report(config_path: &Path) -> Result<SetupReadinessReport> {
    let managed_path = managed_presets_path(config_path);
    if !config_path.exists() {
        return Ok(SetupReadinessReport {
            overall: ReadinessLevel::Blocked,
            headline: "No config file is present yet.".into(),
            config_path: config_path.to_path_buf(),
            managed_presets_path: managed_path,
            output_root: None,
            checks: vec![ReadinessCheck {
                level: ReadinessLevel::Blocked,
                label: "Config".into(),
                detail: format!("config file {} does not exist", config_path.display()),
                next_action: Some(
                    "run `museli setup` to generate a machine-local starter config".into(),
                ),
            }],
        });
    }

    let config = match AppConfig::load_from_path(config_path) {
        Ok(config) => config,
        Err(error) => {
            return Ok(SetupReadinessReport {
                overall: ReadinessLevel::Blocked,
                headline: "The current config is invalid.".into(),
                config_path: config_path.to_path_buf(),
                managed_presets_path: managed_path,
                output_root: None,
                checks: vec![ReadinessCheck {
                    level: ReadinessLevel::Blocked,
                    label: "Config".into(),
                    detail: error.to_string(),
                    next_action: Some("fix the config file or rerun `museli setup`".into()),
                }],
            });
        }
    };

    match DaemonService::from_config_path(config_path) {
        Ok(service) => {
            let options = service.setup_options_snapshot().await?;
            let setup = config.default_setup().unwrap_or_else(|_| SessionSetup {
                transcription_profile_id: config.default_transcription_profile.clone(),
                summarization_profile_id: config.default_summarization_profile.clone(),
                diarization_profile_id: config.default_diarization_profile.clone(),
                template_id: config.default_template.clone(),
                capture: CapturePlan::default(),
            });
            Ok(build_readiness_report(
                config_path.to_path_buf(),
                config.output_root.clone(),
                setup,
                config.default_session_preset.clone(),
                &options,
            ))
        }
        Err(error) => Ok(SetupReadinessReport {
            overall: ReadinessLevel::Blocked,
            headline: "Museli could not evaluate the current config.".into(),
            config_path: config_path.to_path_buf(),
            managed_presets_path: managed_path,
            output_root: Some(config.output_root.clone()),
            checks: vec![ReadinessCheck {
                level: ReadinessLevel::Blocked,
                label: "Readiness".into(),
                detail: error.to_string(),
                next_action: Some("fix the config file or rerun `museli setup`".into()),
            }],
        }),
    }
}

pub fn print_readiness_report(report: &SetupReadinessReport) {
    println!("Museli readiness report");
    println!("config path: {}", report.config_path.display());
    println!(
        "managed presets path: {}",
        report.managed_presets_path.display()
    );
    if let Some(output_root) = report.output_root.as_ref() {
        println!("output root: {}", output_root.display());
    }
    println!("overall: {}", report.overall.label().to_ascii_lowercase());
    println!("summary: {}", report.headline);

    for check in &report.checks {
        println!(
            "[{}] {}: {}",
            check.level.label(),
            check.label,
            check.detail
        );
        if let Some(next_action) = check.next_action.as_ref() {
            println!("next: {}", next_action);
        }
    }
}

pub async fn run_setup_wizard(
    terminal: &mut crate::AppTerminal,
    config_path: &Path,
    entry_reason: SetupEntryReason,
) -> Result<Option<SetupOutcome>> {
    let mut app = SetupWizardApp::new(config_path, entry_reason);

    loop {
        terminal.draw(|frame| app.render(frame))?;

        if event::poll(std::time::Duration::from_millis(180))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    match app.handle_key(key).await? {
                        SetupLoop::Continue => {}
                        SetupLoop::Cancelled => return Ok(None),
                        SetupLoop::Completed(outcome) => return Ok(Some(outcome)),
                    }
                }
            }
        }
    }
}

enum SetupLoop {
    Continue,
    Cancelled,
    Completed(SetupOutcome),
}

struct SetupWizardApp {
    entry_reason: SetupEntryReason,
    draft: SetupDraft,
    step: WizardStep,
    field_index: usize,
    status_message: String,
    report: Option<SetupReadinessReport>,
    report_stale: bool,
    step_validations: BTreeMap<WizardStep, StepValidation>,
    apply_error: Option<String>,
}

impl SetupWizardApp {
    fn new(config_path: &Path, entry_reason: SetupEntryReason) -> Self {
        let status_message = match &entry_reason {
            SetupEntryReason::Explicit => {
                "Choose the paths, providers, and capture defaults. Nothing is written until Review."
                    .into()
            }
            SetupEntryReason::MissingConfig => {
                "Museli did not find a usable config, so setup is walking you through the required choices."
                    .into()
            }
            SetupEntryReason::Blocked(reason) => {
                format!("Setup is helping recover from a blocked launch: {reason}")
            }
        };

        Self {
            entry_reason: entry_reason.clone(),
            draft: SetupDraft::new(config_path, &entry_reason),
            step: WizardStep::Paths,
            field_index: 0,
            status_message,
            report: None,
            report_stale: true,
            step_validations: BTreeMap::new(),
            apply_error: None,
        }
    }

    fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let footer_lines = self.footer_lines();
        let footer_height = footer_lines.len() as u16 + 2;
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(14),
                Constraint::Length(footer_height),
            ])
            .split(area);

        let title = match &self.entry_reason {
            SetupEntryReason::Explicit => "Museli Setup Wizard",
            SetupEntryReason::MissingConfig => "Museli Setup Wizard  [dashboard bootstrap]",
            SetupEntryReason::Blocked(_) => "Museli Setup Wizard  [dashboard recovery]",
        };
        let progress = WizardStep::ALL
            .iter()
            .enumerate()
            .map(|(index, step)| {
                let active = *step == self.step;
                let validation = self.step_validations.get(step);
                let status_suffix = validation
                    .map(|validation| format!(" [{}]", validation.level.label()))
                    .unwrap_or_default();
                Span::styled(
                    format!(
                        "{}. {}{}{}",
                        index + 1,
                        step.title(),
                        if active { " *" } else { "" },
                        status_suffix
                    ),
                    if active {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else if let Some(validation) = validation {
                        Style::default().fg(validation.level.color())
                    } else {
                        Style::default().fg(Color::DarkGray)
                    },
                )
            })
            .collect::<Vec<_>>();
        let header = Paragraph::new(vec![
            Line::from(Span::styled(
                title,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(progress),
            Line::from(self.status_message.clone()),
        ])
        .block(Block::default().borders(Borders::ALL).title("Setup"));
        frame.render_widget(header, root[0]);

        match self.step {
            WizardStep::Review => self.render_review(frame, root[1]),
            _ => self.render_form(frame, root[1]),
        }

        let footer = Paragraph::new(footer_lines)
            .block(Block::default().borders(Borders::ALL).title("Keys"));
        frame.render_widget(footer, root[2]);
    }

    fn render_form(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(54), Constraint::Percentage(46)])
            .split(area);
        let fields = self.fields_for_step();
        let items = fields
            .iter()
            .enumerate()
            .map(|(index, field)| {
                let active = index == self.field_index;
                let mut label_style = Style::default().fg(Color::White);
                let mut value_style = Style::default().fg(Color::Yellow);
                if active {
                    label_style = label_style.fg(Color::Cyan).add_modifier(Modifier::BOLD);
                    if self.is_text_editable(field.id) {
                        value_style = Style::default()
                            .fg(Color::Black)
                            .bg(Color::Yellow)
                            .add_modifier(Modifier::BOLD);
                    } else {
                        value_style = value_style.add_modifier(Modifier::BOLD);
                    }
                } else if field.id == FieldId::ManagedPresets {
                    value_style = Style::default().fg(Color::DarkGray);
                }
                let prefix = if active { ">" } else { " " };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{prefix} {}", field.label), label_style),
                    Span::raw("  "),
                    Span::styled(field.value.clone(), value_style),
                ]))
            })
            .collect::<Vec<_>>();
        let field_list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!("{} Fields", self.step.title())),
        );
        frame.render_widget(field_list, columns[0]);
        if let Some((x, y)) = self.active_field_cursor(columns[0], &fields) {
            frame.set_cursor_position((x, y));
        }

        let current = &fields[self.field_index];
        let side = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(11),
                Constraint::Length(9),
                Constraint::Min(7),
            ])
            .split(columns[1]);

        let detail_lines = self
            .selected_field_lines(current)
            .into_iter()
            .map(Line::from)
            .collect::<Vec<_>>();
        let detail = Paragraph::new(detail_lines)
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Selected Field"),
            );
        frame.render_widget(detail, side[0]);

        let completed_steps = Paragraph::new(self.completed_step_lines())
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Completed Steps"),
            );
        frame.render_widget(completed_steps, side[1]);

        let step_checks = Paragraph::new(self.current_step_check_lines())
            .wrap(Wrap { trim: false })
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title("Current Step Checks"),
            );
        frame.render_widget(step_checks, side[2]);
    }

    fn render_review(&self, frame: &mut Frame, area: ratatui::layout::Rect) {
        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(56), Constraint::Percentage(44)])
            .split(area);

        let checks = self
            .report
            .as_ref()
            .map(|report| {
                report
                    .checks
                    .iter()
                    .map(|check| {
                        ListItem::new(Line::from(vec![
                            Span::styled(
                                format!("[{}]", check.level.label()),
                                Style::default().fg(check.level.color()),
                            ),
                            Span::raw(" "),
                            Span::styled(
                                format!("{}: {}", check.label, check.detail),
                                Style::default().fg(Color::White),
                            ),
                        ]))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| vec![ListItem::new("Press Enter to evaluate readiness.")]);
        let checks_widget =
            List::new(checks).block(Block::default().borders(Borders::ALL).title("Full Review"));
        frame.render_widget(checks_widget, columns[0]);

        let summary_lines = self
            .draft
            .choice_summary()
            .into_iter()
            .map(Line::from)
            .collect::<Vec<_>>();
        let report_lines = self
            .report
            .as_ref()
            .map(|report| {
                vec![
                    Line::from(vec![
                        Span::styled(
                            "Overall: ",
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            report.overall.label(),
                            Style::default().fg(report.overall.color()),
                        ),
                    ]),
                    Line::from(report.headline.clone()),
                    Line::from(""),
                ]
            })
            .unwrap_or_else(|| vec![Line::from(""), Line::from(""), Line::from("")]);
        let apply_state_lines = if let Some(error) = self.apply_error.as_ref() {
            vec![
                Line::from(Span::styled(
                    "Apply failed after writing files. Review the error below before trying again.",
                    Style::default().fg(Color::LightRed),
                )),
                Line::from(Span::styled(
                    error.clone(),
                    Style::default().fg(Color::LightRed),
                )),
                Line::from(""),
            ]
        } else if self.report.is_none() || self.report_stale {
            vec![
                Line::from(Span::styled(
                    "Press Enter to run a fresh full review. When nothing is blocked, press Enter again to apply.",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
            ]
        } else {
            vec![
                Line::from(Span::styled(
                    "Press Enter again to write the config and managed preset files.",
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
            ]
        };
        let review = Paragraph::new(
            apply_state_lines
                .into_iter()
                .chain(report_lines)
                .into_iter()
                .chain(std::iter::once(Line::from(Span::styled(
                    "Draft summary",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ))))
                .chain(summary_lines)
                .collect::<Vec<_>>(),
        )
        .wrap(Wrap { trim: false })
        .block(Block::default().borders(Borders::ALL).title("Apply"));
        frame.render_widget(review, columns[1]);
    }

    fn is_text_editable(&self, field_id: FieldId) -> bool {
        matches!(
            field_id,
            FieldId::ConfigPath
                | FieldId::OutputRoot
                | FieldId::TranscriptionCommand
                | FieldId::TranscriptionModelPath
                | FieldId::TranscriptionDevice
                | FieldId::DiarizationCommand
                | FieldId::DiarizationModelPath
                | FieldId::DiarizationDevice
                | FieldId::PresetName
        )
    }

    fn active_field_cursor(&self, list_area: Rect, fields: &[FormField]) -> Option<(u16, u16)> {
        let field = fields.get(self.field_index)?;
        if !self.is_text_editable(field.id) {
            return None;
        }

        let inner_x = list_area.x.saturating_add(1);
        let inner_y = list_area.y.saturating_add(1);
        let value_offset = display_width(&format!("> {}", field.label)).saturating_add(2);
        let cursor_x = inner_x
            .saturating_add(value_offset)
            .saturating_add(display_width(&field.value));
        let max_x = list_area.x + list_area.width.saturating_sub(2);

        Some((cursor_x.min(max_x), inner_y + self.field_index as u16))
    }

    fn footer_lines(&self) -> Vec<Line<'static>> {
        match self.step {
            WizardStep::Review => vec![
                Line::from("Enter run checks or apply when ready  Esc/Shift+Tab back  q cancel"),
                Line::from("First Enter refreshes Review. Second Enter applies when nothing is blocked."),
            ],
            _ => vec![
                Line::from("Up/Down select  Type edit  Backspace delete  Ctrl+u clear  Ctrl+r reset"),
                Line::from("Left/Right/Space adjust  Enter validate + continue  Esc/Shift+Tab back  q cancel"),
            ],
        }
    }

    fn completed_step_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for step in WizardStep::ALL
            .iter()
            .copied()
            .filter(|step| *step != WizardStep::Review)
        {
            let Some(validation) = self.step_validations.get(&step) else {
                continue;
            };
            if validation.level == ReadinessLevel::Blocked {
                continue;
            }
            lines.push(Line::from(vec![
                Span::styled(
                    format!("[{}]", validation.level.label()),
                    Style::default().fg(validation.level.color()),
                ),
                Span::raw(" "),
                Span::styled(
                    format!("{} confirmed", step.title()),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            lines.extend(
                self.step_summary_lines(step)
                    .into_iter()
                    .map(|line| Line::from(format!("  {line}"))),
            );
            lines.push(Line::from(""));
        }

        if lines.is_empty() {
            vec![Line::from(Span::styled(
                "Nothing is confirmed yet. Press Enter to validate this step before moving on.",
                Style::default().fg(Color::DarkGray),
            ))]
        } else {
            lines.pop();
            lines
        }
    }

    fn current_step_check_lines(&self) -> Vec<Line<'static>> {
        if let Some(validation) = self.step_validations.get(&self.step) {
            let mut lines = vec![
                Line::from(vec![
                    Span::styled(
                        "Status: ",
                        Style::default()
                            .fg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        validation.level.label(),
                        Style::default().fg(validation.level.color()),
                    ),
                ]),
                Line::from(validation.headline.clone()),
                Line::from(""),
            ];
            for check in &validation.checks {
                lines.push(Line::from(vec![
                    Span::styled(
                        format!("[{}]", check.level.label()),
                        Style::default().fg(check.level.color()),
                    ),
                    Span::raw(" "),
                    Span::styled(
                        format!("{}: {}", check.label, check.detail),
                        Style::default().fg(Color::White),
                    ),
                ]));
                if let Some(next_action) = check.next_action.as_ref() {
                    lines.push(Line::from(Span::styled(
                        format!("Next: {next_action}"),
                        Style::default().fg(Color::Yellow),
                    )));
                }
            }
            return lines;
        }

        vec![
            Line::from(Span::styled(
                format!(
                    "Press Enter to validate {} before continuing.",
                    self.step.title()
                ),
                Style::default().fg(Color::DarkGray),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "Warnings let you continue. Blocked checks keep you on this step until they are fixed.",
                Style::default().fg(Color::DarkGray),
            )),
        ]
    }

    fn step_summary_lines(&self, step: WizardStep) -> Vec<String> {
        match step {
            WizardStep::Paths => vec![
                format!("Config file: {}", self.draft.config_path().display()),
                format!("Output root: {}", self.draft.output_root().display()),
            ],
            WizardStep::Transcription => vec![format!(
                "Transcription: {} ({})",
                self.draft.transcription_preset.label(),
                self.draft.transcription_preset.model()
            )],
            WizardStep::Providers => vec![
                format!(
                    "Summary: {} [{}]",
                    self.draft.summarization_option().label,
                    self.draft.summarization_option().credential_hint
                ),
                format!("Speaker labels: {}", self.draft.diarization_preset.label()),
            ],
            WizardStep::Capture => vec![
                format!(
                    "Capture: system audio={} microphone={}",
                    on_off(self.draft.include_system_audio),
                    on_off(self.draft.include_microphone)
                ),
                format!(
                    "Default preset: {}",
                    if self.draft.create_default_preset {
                        self.draft.preset_name.trim()
                    } else {
                        "disabled"
                    }
                ),
            ],
            WizardStep::Review => Vec::new(),
        }
    }

    fn step_validation(&self, step: WizardStep, report: &SetupReadinessReport) -> StepValidation {
        let mut checks = report
            .checks
            .iter()
            .filter(|check| check_applies_to_step(step, &check.label))
            .cloned()
            .collect::<Vec<_>>();

        if let Some(generic) = report
            .checks
            .iter()
            .find(|check| check.label == "Setup draft")
            .cloned()
        {
            checks.insert(0, generic);
        }

        if checks.is_empty() {
            checks.push(ReadinessCheck {
                level: ReadinessLevel::Ready,
                label: format!("{} checks", step.title()),
                detail: "no issues detected for this step".into(),
                next_action: None,
            });
        }

        let level = checks
            .iter()
            .fold(ReadinessLevel::Ready, |level, check| level.max(check.level));
        let headline = match level {
            ReadinessLevel::Ready => format!("{} is confirmed and ready.", step.title()),
            ReadinessLevel::Warning => {
                format!("{} can continue with warnings.", step.title())
            }
            ReadinessLevel::Blocked => {
                format!(
                    "{} is blocked until the issues below are fixed.",
                    step.title()
                )
            }
        };

        StepValidation {
            level,
            headline,
            checks,
        }
    }

    fn invalidate_from(&mut self, step: WizardStep) {
        self.step_validations
            .retain(|validated_step, _| *validated_step < step);
        self.report_stale = true;
        self.apply_error = None;
    }

    async fn validate_current_step(&mut self) -> Result<()> {
        if self.report.is_none() || self.report_stale {
            self.refresh_report().await;
        }
        let Some(report) = self.report.as_ref() else {
            return Ok(());
        };

        let validation = self.step_validation(self.step, report);
        let level = validation.level;
        self.step_validations.insert(self.step, validation);

        match level {
            ReadinessLevel::Blocked => {
                self.status_message = format!(
                    "{} is blocked. Fix the issues in Current Step Checks before continuing.",
                    self.step.title()
                );
            }
            ReadinessLevel::Warning => {
                self.status_message = format!(
                    "{} can continue with warnings. Review them before Apply.",
                    self.step.title()
                );
            }
            ReadinessLevel::Ready => {
                self.status_message = format!(
                    "{} is confirmed. Continuing to the next step.",
                    self.step.title()
                );
            }
        }

        if level != ReadinessLevel::Blocked {
            self.move_step(1);
        }
        Ok(())
    }

    fn selected_field_lines(&self, field: &FormField) -> Vec<String> {
        let mut lines = vec![format!("Field: {}", field.label)];
        match field.id {
            FieldId::ManagedPresets => {
                lines.push("Interaction: automatic value".into());
                lines.push(
                    "This path follows Config path automatically. It is shown for clarity only."
                        .into(),
                );
            }
            field_id if self.is_text_editable(field_id) => {
                lines.push("Interaction: text field".into());
                lines.push(
                    "Type into the highlighted value on the left. The terminal cursor shows the insert point. Backspace deletes, Ctrl+u clears, Ctrl+r resets, and Enter validates this step."
                        .into(),
                );
            }
            FieldId::TranscriptionPreset
            | FieldId::SummarizationPreset
            | FieldId::DiarizationPreset => {
                lines.push("Interaction: choice".into());
                lines.push(
                    "Use Left or Right to move through the available options. Space also advances to the next option. Press Enter to validate this step."
                        .into(),
                );
            }
            _ => {
                lines.push("Interaction: toggle".into());
                lines.push(
                    "Press Space to switch this setting on or off, then press Enter to validate this step."
                        .into(),
                );
            }
        }
        lines.push(String::new());
        lines.push("What this controls:".into());
        lines.push(field.help.clone());
        match field.id {
            FieldId::TranscriptionPreset => {
                lines.push(String::new());
                lines.push("Which profile fits best:".into());
                lines.extend(self.transcription_choice_guidance());
            }
            FieldId::TranscriptionCommand => {
                lines.push(String::new());
                lines.extend(self.transcription_command_guidance());
            }
            FieldId::TranscriptionModelPath => {
                lines.push(String::new());
                lines.extend(self.transcription_model_guidance());
            }
            _ => {}
        }
        lines
    }

    fn transcription_choice_guidance(&self) -> Vec<String> {
        vec![
            "Whisper Turbo: best default when you want faster local transcription with a small quality tradeoff.".into(),
            "Whisper HQ: slower full `large-v3` model for tougher audio, mixed accents, or when accuracy matters more than speed.".into(),
            "Parakeet NeMo: best throughput on Linux with an NVIDIA GPU; this `parakeet-tdt-0.6b-v3` profile supports 25 European languages, not just English.".into(),
        ]
    }

    fn transcription_command_guidance(&self) -> Vec<String> {
        match self.draft.transcription_preset {
            TranscriptionPreset::WhisperTurbo | TranscriptionPreset::WhisperHq => vec![
                "Setup hint: Whisper profiles expect a local `whisper-cli` binary from `whisper.cpp`.".into(),
                "If validation says the command is missing, install/build `whisper.cpp` and point Runtime command at the resulting `whisper-cli` path.".into(),
            ],
            TranscriptionPreset::Parakeet => vec![
                "Setup hint: Parakeet expects a local NeMo-compatible runner such as `nemo-asr`.".into(),
                "Use this profile on a Linux host with NVIDIA GPU support, then point Runtime command at that runner.".into(),
            ],
        }
    }

    fn transcription_model_guidance(&self) -> Vec<String> {
        match self.draft.transcription_preset {
            TranscriptionPreset::WhisperTurbo => vec![
                "Setup hint: Whisper Turbo expects a local GGML model file such as `ggml-large-v3-turbo.bin`.".into(),
                "If validation says the model path is missing, download the file and point Model path at it.".into(),
            ],
            TranscriptionPreset::WhisperHq => vec![
                "Setup hint: Whisper HQ expects a local GGML model file such as `ggml-large-v3.bin`.".into(),
                "Use this when you want the full `large-v3` checkpoint instead of the faster turbo variant.".into(),
            ],
            TranscriptionPreset::Parakeet => vec![
                "Setup hint: Parakeet expects a local `.nemo` model artifact or another file your NeMo runner knows how to load.".into(),
                "If validation says the model path is missing, install the model locally and point this field at it.".into(),
            ],
        }
    }

    fn fields_for_step(&self) -> Vec<FormField> {
        match self.step {
            WizardStep::Paths => vec![
                FormField {
                    id: FieldId::ConfigPath,
                    label: "Config path".into(),
                    value: self.draft.config_path.clone(),
                    help: "This is the main Museli config file for this machine. Setup writes the starter config here.".into(),
                },
                FormField {
                    id: FieldId::OutputRoot,
                    label: "Output root".into(),
                    value: self.draft.output_root.clone(),
                    help: "Museli stores meeting folders, notes, transcripts, and artifacts beneath this absolute folder.".into(),
                },
                FormField {
                    id: FieldId::ManagedPresets,
                    label: "Presets file (auto)".into(),
                    value: self.draft.managed_presets_path().display().to_string(),
                    help: "This is the saved preset file beside your config. Setup keeps it in sync automatically when Config path changes.".into(),
                },
            ],
            WizardStep::Transcription => vec![
                FormField {
                    id: FieldId::TranscriptionPreset,
                    label: "Profile".into(),
                    value: self.draft.transcription_preset.label().into(),
                    help: "Choose the default speech-to-text engine. Whisper Turbo favors speed, Whisper HQ favors accuracy, and Parakeet favors Linux + NVIDIA throughput.".into(),
                },
                FormField {
                    id: FieldId::TranscriptionCommand,
                    label: "Runtime command".into(),
                    value: self.draft.transcription_command.clone(),
                    help: "This command is launched for transcription, for example whisper-cli or a NeMo wrapper script.".into(),
                },
                FormField {
                    id: FieldId::TranscriptionModelPath,
                    label: "Model path".into(),
                    value: self.draft.transcription_model_path.clone(),
                    help: "If this runtime needs a local model file, point to it here. Review checks that the path exists.".into(),
                },
                FormField {
                    id: FieldId::TranscriptionDevice,
                    label: "Device hint".into(),
                    value: self.draft.transcription_device.clone(),
                    help: "Optional runtime hint such as auto, metal, cuda, or cpu.".into(),
                },
            ],
            WizardStep::Providers => {
                let mut fields = vec![
                    FormField {
                        id: FieldId::SummarizationPreset,
                        label: "Summary provider".into(),
                        value: self.draft.summarization_option().label.clone(),
                        help: "Pick the default note-generation provider. Existing custom selections stay intact until you explicitly change them.".into(),
                    },
                    FormField {
                        id: FieldId::DiarizationPreset,
                        label: "Speaker labels".into(),
                        value: self.draft.diarization_preset.label().into(),
                        help: "Speaker labeling is optional. The Local sidecar option expects an external executable that Museli does not install for you.".into(),
                    },
                ];
                if self.draft.diarization_preset == DiarizationPreset::LocalSidecar {
                    fields.push(FormField {
                        id: FieldId::DiarizationCommand,
                        label: "Sidecar command".into(),
                        value: self.draft.diarization_command.clone(),
                        help: "Point this at an already-installed external diarization executable. Museli does not bundle the sidecar.".into(),
                    });
                    fields.push(FormField {
                        id: FieldId::DiarizationModelPath,
                        label: "Sidecar model path".into(),
                        value: self.draft.diarization_model_path.clone(),
                        help: "Optional local model folder or file for the sidecar. If you set it, Review checks that it exists.".into(),
                    });
                    fields.push(FormField {
                        id: FieldId::DiarizationDevice,
                        label: "Sidecar device".into(),
                        value: self.draft.diarization_device.clone(),
                        help: "Optional device hint forwarded to the external sidecar, such as cpu or cuda.".into(),
                    });
                }
                fields
            }
            WizardStep::Capture => vec![
                FormField {
                    id: FieldId::IncludeSystemAudio,
                    label: "System audio".into(),
                    value: on_off(self.draft.include_system_audio).into(),
                    help: "Capture speaker audio coming from the computer itself.".into(),
                },
                FormField {
                    id: FieldId::IncludeMicrophone,
                    label: "Microphone".into(),
                    value: on_off(self.draft.include_microphone).into(),
                    help: "Capture your microphone alongside system audio.".into(),
                },
                FormField {
                    id: FieldId::CreateDefaultPreset,
                    label: "Create default preset".into(),
                    value: on_off(self.draft.create_default_preset).into(),
                    help: "Save this mix as the default preset so Museli opens in a ready-to-run state.".into(),
                },
                FormField {
                    id: FieldId::PresetName,
                    label: "Preset name".into(),
                    value: self.draft.preset_name.clone(),
                    help: "Name shown in the dashboard if setup writes a default preset.".into(),
                },
                FormField {
                    id: FieldId::LaunchDashboard,
                    label: "Open dashboard after apply".into(),
                    value: on_off(self.draft.launch_dashboard).into(),
                    help: "If enabled, setup continues into the dashboard after it writes the config files.".into(),
                },
            ],
            WizardStep::Review => Vec::new(),
        }
    }

    async fn handle_key(&mut self, key: KeyEvent) -> Result<SetupLoop> {
        if key.code == KeyCode::Char('q') {
            return Ok(SetupLoop::Cancelled);
        }

        match key.code {
            KeyCode::Esc | KeyCode::BackTab => {
                if self.step == WizardStep::Paths {
                    return Ok(SetupLoop::Cancelled);
                }
                self.move_step(-1);
            }
            KeyCode::Up => {
                let len = self.fields_for_step().len();
                if len > 0 {
                    self.field_index = self.field_index.saturating_sub(1);
                }
            }
            KeyCode::Down => {
                let len = self.fields_for_step().len();
                if len > 0 {
                    self.field_index = (self.field_index + 1).min(len - 1);
                }
            }
            KeyCode::Left => self.adjust_current_field(-1),
            KeyCode::Right => self.adjust_current_field(1),
            KeyCode::Char(' ') => self.adjust_current_field(1),
            KeyCode::Enter => {
                if self.step == WizardStep::Review {
                    if self.report.is_none() || self.report_stale {
                        self.refresh_report().await;
                    } else if self
                        .report
                        .as_ref()
                        .is_some_and(|report| report.overall != ReadinessLevel::Blocked)
                    {
                        match self.draft.write_final_files() {
                            Ok(()) => {
                                self.apply_error = None;
                                self.status_message = format!(
                                    "Wrote starter config to {}",
                                    self.draft.config_path().display()
                                );
                                return Ok(SetupLoop::Completed(SetupOutcome {
                                    launch_dashboard: self.draft.launch_dashboard,
                                }));
                            }
                            Err(error) => {
                                self.apply_error = Some(error.to_string());
                                self.status_message =
                                    "Apply failed. Review the inline error before trying again."
                                        .into();
                            }
                        }
                    } else {
                        self.status_message =
                            "Readiness is still blocked. Fix the flagged issues before applying."
                                .into();
                    }
                } else {
                    self.validate_current_step().await?;
                }
            }
            KeyCode::Backspace => {
                let mut changed = false;
                if let Some(text) = self.current_text_mut() {
                    text.pop();
                    changed = true;
                }
                if changed {
                    self.invalidate_from(self.step);
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                let mut changed = false;
                if let Some(text) = self.current_text_mut() {
                    text.clear();
                    changed = true;
                }
                if changed {
                    self.invalidate_from(self.step);
                }
            }
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.reset_current_field_to_default();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                let mut changed = false;
                if let Some(text) = self.current_text_mut() {
                    text.push(c);
                    changed = true;
                }
                if changed {
                    self.invalidate_from(self.step);
                }
            }
            _ => {}
        }

        Ok(SetupLoop::Continue)
    }

    fn move_step(&mut self, delta: isize) {
        let current_index = WizardStep::ALL
            .iter()
            .position(|step| *step == self.step)
            .expect("step index");
        let next_index =
            (current_index as isize + delta).clamp(0, WizardStep::ALL.len() as isize - 1) as usize;
        self.step = WizardStep::ALL[next_index];
        self.field_index = 0;
    }

    fn adjust_current_field(&mut self, direction: isize) {
        let fields = self.fields_for_step();
        if fields.is_empty() {
            return;
        }
        match fields[self.field_index].id {
            FieldId::TranscriptionPreset => {
                self.draft.transcription_preset = if direction >= 0 {
                    self.draft.transcription_preset.next()
                } else {
                    self.draft.transcription_preset.previous()
                };
                self.draft.transcription_command =
                    self.draft.transcription_preset.default_command().into();
                self.draft.transcription_model_path =
                    self.draft.transcription_preset.default_model_path().into();
                self.draft.transcription_device =
                    self.draft.transcription_preset.default_device().into();
            }
            FieldId::SummarizationPreset => {
                self.draft.cycle_summarization_option(direction);
            }
            FieldId::DiarizationPreset => {
                self.draft.diarization_preset = if direction >= 0 {
                    self.draft.diarization_preset.next()
                } else {
                    self.draft.diarization_preset.previous()
                };
            }
            FieldId::IncludeSystemAudio => {
                self.draft.include_system_audio = !self.draft.include_system_audio;
            }
            FieldId::IncludeMicrophone => {
                self.draft.include_microphone = !self.draft.include_microphone;
            }
            FieldId::CreateDefaultPreset => {
                self.draft.create_default_preset = !self.draft.create_default_preset;
            }
            FieldId::LaunchDashboard => {
                self.draft.launch_dashboard = !self.draft.launch_dashboard;
            }
            _ => return,
        }
        self.invalidate_from(self.step);
    }

    fn current_text_mut(&mut self) -> Option<&mut String> {
        match self.current_field_id()? {
            FieldId::ConfigPath => Some(&mut self.draft.config_path),
            FieldId::OutputRoot => Some(&mut self.draft.output_root),
            FieldId::TranscriptionCommand => Some(&mut self.draft.transcription_command),
            FieldId::TranscriptionModelPath => Some(&mut self.draft.transcription_model_path),
            FieldId::TranscriptionDevice => Some(&mut self.draft.transcription_device),
            FieldId::DiarizationCommand => Some(&mut self.draft.diarization_command),
            FieldId::DiarizationModelPath => Some(&mut self.draft.diarization_model_path),
            FieldId::DiarizationDevice => Some(&mut self.draft.diarization_device),
            FieldId::PresetName => Some(&mut self.draft.preset_name),
            _ => None,
        }
    }

    fn current_field_id(&self) -> Option<FieldId> {
        let fields = self.fields_for_step();
        fields.get(self.field_index).map(|field| field.id)
    }

    fn reset_current_field_to_default(&mut self) {
        let Some(field_id) = self.current_field_id() else {
            return;
        };

        match field_id {
            FieldId::ConfigPath => self.draft.config_path = self.draft.default_config_path.clone(),
            FieldId::OutputRoot => self.draft.output_root = self.draft.default_output_root.clone(),
            FieldId::TranscriptionCommand => {
                self.draft.transcription_command =
                    self.draft.transcription_preset.default_command().into();
            }
            FieldId::TranscriptionModelPath => {
                self.draft.transcription_model_path =
                    self.draft.transcription_preset.default_model_path().into();
            }
            FieldId::TranscriptionDevice => {
                self.draft.transcription_device =
                    self.draft.transcription_preset.default_device().into();
            }
            FieldId::DiarizationCommand => {
                self.draft.diarization_command = DEFAULT_DIARIZATION_COMMAND.into();
            }
            FieldId::DiarizationModelPath => {
                self.draft.diarization_model_path = DEFAULT_DIARIZATION_MODEL_PATH.into();
            }
            FieldId::DiarizationDevice => {
                self.draft.diarization_device = DEFAULT_DIARIZATION_DEVICE.into();
            }
            FieldId::PresetName => {
                self.draft.preset_name = DEFAULT_PRESET_NAME.into();
            }
            _ => return,
        }
        self.invalidate_from(self.step);
    }

    async fn refresh_report(&mut self) {
        self.status_message = "Running readiness checks against the draft setup...".into();
        self.apply_error = None;
        self.report = Some(match collect_draft_readiness(&self.draft).await {
            Ok(report) => report,
            Err(error) => report_from_checks(
                self.draft.config_path(),
                self.draft.managed_presets_path(),
                Some(self.draft.output_root()),
                vec![ReadinessCheck {
                    level: ReadinessLevel::Blocked,
                    label: "Setup draft".into(),
                    detail: error.to_string(),
                    next_action: Some("fix the current step, then run validation again".into()),
                }],
            ),
        });
        self.report_stale = false;
        if let Some(report) = self.report.as_ref() {
            self.status_message = match report.overall {
                ReadinessLevel::Ready => {
                    if self.step == WizardStep::Review {
                        "Review is ready. Press Enter again to write the config.".into()
                    } else {
                        "This step validated successfully.".into()
                    }
                }
                ReadinessLevel::Warning => {
                    if self.step == WizardStep::Review {
                        "Review is usable with warnings. Press Enter again to write the config."
                            .into()
                    } else {
                        "This step is usable with warnings.".into()
                    }
                }
                ReadinessLevel::Blocked => {
                    if self.step == WizardStep::Review {
                        "Review is blocked. Fix the highlighted issues before applying.".into()
                    } else {
                        "This step is blocked. Fix the highlighted issues before continuing.".into()
                    }
                }
            };
        }
    }
}

async fn collect_draft_readiness(draft: &SetupDraft) -> Result<SetupReadinessReport> {
    let config_path = draft.config_path();
    let output_root = draft.output_root();
    let mut checks = vec![
        path_check(
            "Config path",
            &config_path,
            "Museli will write the starter config here.",
        ),
        path_check(
            "Managed presets path",
            &draft.managed_presets_path(),
            "The optional default preset is stored here.",
        ),
    ];

    if !output_root.is_absolute() {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Blocked,
            label: "Output root".into(),
            detail: format!("{} is not absolute", output_root.display()),
            next_action: Some("use an absolute path for the meeting output root".into()),
        });
        return Ok(report_from_checks(
            config_path,
            draft.managed_presets_path(),
            Some(output_root),
            checks,
        ));
    }

    checks.push(path_check(
        "Output root",
        &output_root,
        "Museli stores meeting folders and artifacts beneath this directory.",
    ));

    let temp_dir = std::env::temp_dir().join(format!("museli-setup-review-{}", Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).context("failed to create setup review tempdir")?;
    let temp_output_root = temp_dir.join("output");
    let temp_config_path = temp_dir.join("config.toml");
    let temp_config = draft.build_app_config(
        temp_output_root,
        PathBuf::from(".museli/index.db"),
        PathBuf::from(".museli/daemon.sock"),
    );
    if let Some(document) = draft.build_presets_document() {
        write_presets_document(managed_presets_path(&temp_config_path), &document)?;
    }
    write_config_document(&temp_config_path, &temp_config)?;

    let service = DaemonService::from_config_path(&temp_config_path)?;
    let options = service.setup_options_snapshot().await?;

    checks.extend(readiness_checks_for_setup(
        draft.setup(),
        draft.create_default_preset.then(|| draft.preset_id()),
        &options,
    ));

    Ok(report_from_checks(
        config_path,
        draft.managed_presets_path(),
        Some(output_root),
        checks,
    ))
}

fn build_readiness_report(
    config_path: PathBuf,
    output_root: PathBuf,
    setup: SessionSetup,
    default_preset_id: Option<String>,
    options: &SetupOptions,
) -> SetupReadinessReport {
    let checks = vec![
        ReadinessCheck {
            level: ReadinessLevel::Ready,
            label: "Config".into(),
            detail: format!("loaded {}", config_path.display()),
            next_action: None,
        },
        path_check(
            "Output root",
            &output_root,
            "Museli stores meeting folders and artifacts beneath this directory.",
        ),
    ]
    .into_iter()
    .chain(readiness_checks_for_setup(
        setup,
        default_preset_id,
        options,
    ))
    .collect::<Vec<_>>();

    report_from_checks(
        config_path.clone(),
        managed_presets_path(config_path),
        Some(output_root),
        checks,
    )
}

fn readiness_checks_for_setup(
    setup: SessionSetup,
    default_preset_id: Option<String>,
    options: &SetupOptions,
) -> Vec<ReadinessCheck> {
    let mut checks = Vec::new();
    if !setup.capture.include_system_audio && !setup.capture.include_microphone {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Blocked,
            label: "Capture sources".into(),
            detail: "both system audio and microphone are disabled".into(),
            next_action: Some("enable at least one capture source in setup".into()),
        });
    } else {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Ready,
            label: "Capture sources".into(),
            detail: format!(
                "system={} microphone={}",
                on_off(setup.capture.include_system_audio),
                on_off(setup.capture.include_microphone)
            ),
            next_action: None,
        });
    }

    let probe = &options.capture_probe;
    let capture_level = if !probe.supported || !probe.helper_available {
        ReadinessLevel::Blocked
    } else {
        ReadinessLevel::Ready
    };
    checks.push(ReadinessCheck {
        level: capture_level,
        label: "Capture helper".into(),
        detail: format!(
            "{} helper={} ({})",
            probe.platform,
            if probe.helper_available {
                "ready"
            } else {
                "missing"
            },
            probe.detail
        ),
        next_action: (capture_level == ReadinessLevel::Blocked).then(|| {
            "install or package the platform capture helper before testing live capture".into()
        }),
    });

    if setup.capture.include_system_audio {
        checks.push(permission_check(
            "Screen / system audio permission",
            probe.screen_capture_access,
            probe.platform.as_str(),
        ));
    }
    if setup.capture.include_microphone {
        checks.push(permission_check(
            "Microphone permission",
            probe.microphone_access,
            probe.platform.as_str(),
        ));
    }

    checks.push(verification_check_for_selection(
        "Transcription profile",
        options
            .transcription_profiles
            .get(&setup.transcription_profile_id),
        verification_for(
            options,
            SelectionKind::TranscriptionProfile,
            &setup.transcription_profile_id,
        ),
        false,
    ));
    checks.push(verification_check_for_selection(
        "Summarization profile",
        options
            .summarization_profiles
            .get(&setup.summarization_profile_id),
        verification_for(
            options,
            SelectionKind::SummarizationProfile,
            &setup.summarization_profile_id,
        ),
        false,
    ));
    if let Some(profile_id) = setup.diarization_profile_id.as_ref() {
        checks.push(verification_check_for_selection(
            "Diarization profile",
            options.diarization_profiles.get(profile_id),
            verification_for(options, SelectionKind::DiarizationProfile, profile_id),
            true,
        ));
    } else {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Ready,
            label: "Diarization profile".into(),
            detail: "disabled by default".into(),
            next_action: None,
        });
    }
    checks.push(verification_check(
        "Template",
        verification_for(options, SelectionKind::Template, &setup.template_id),
        false,
    ));
    if let Some(preset_id) = default_preset_id.as_ref() {
        checks.push(verification_check(
            "Default preset",
            verification_for(options, SelectionKind::SessionPreset, preset_id),
            false,
        ));
    }

    checks
}

fn report_from_checks(
    config_path: PathBuf,
    managed_presets_path: PathBuf,
    output_root: Option<PathBuf>,
    checks: Vec<ReadinessCheck>,
) -> SetupReadinessReport {
    let overall = checks
        .iter()
        .fold(ReadinessLevel::Ready, |level, check| level.max(check.level));
    let headline = match overall {
        ReadinessLevel::Ready => "Setup is ready for local testing.".into(),
        ReadinessLevel::Warning => {
            "Setup is usable, but there are warnings worth fixing before deeper testing.".into()
        }
        ReadinessLevel::Blocked => {
            "Setup is blocked until the required runtime or permission issues are fixed.".into()
        }
    };
    SetupReadinessReport {
        overall,
        headline,
        config_path,
        managed_presets_path,
        output_root,
        checks,
    }
}

fn verification_check(
    label: &str,
    result: Option<&SelectionVerificationResult>,
    warning_only: bool,
) -> ReadinessCheck {
    match result {
        Some(result) if result.ok => ReadinessCheck {
            level: ReadinessLevel::Ready,
            label: label.into(),
            detail: result.detail.clone(),
            next_action: None,
        },
        Some(result) => ReadinessCheck {
            level: if warning_only {
                ReadinessLevel::Warning
            } else {
                ReadinessLevel::Blocked
            },
            label: label.into(),
            detail: result.detail.clone(),
            next_action: Some(if warning_only {
                "fix or disable this optional backend before relying on diarization".into()
            } else {
                "fix this default selection before starting live testing".into()
            }),
        },
        None => ReadinessCheck {
            level: if warning_only {
                ReadinessLevel::Warning
            } else {
                ReadinessLevel::Blocked
            },
            label: label.into(),
            detail: "verification result is unavailable".into(),
            next_action: Some("rerun setup or inspect the daemon/provider configuration".into()),
        },
    }
}

fn verification_check_for_selection(
    label: &str,
    selection: Option<&ProviderSelection>,
    result: Option<&SelectionVerificationResult>,
    warning_only: bool,
) -> ReadinessCheck {
    let mut check = verification_check(label, result, warning_only);
    if check.level != ReadinessLevel::Ready {
        check.next_action = Some(provider_resolution_hint(
            label,
            selection,
            result.map(|result| result.detail.as_str()),
            warning_only,
        ));
    }
    check
}

fn provider_resolution_hint(
    _label: &str,
    selection: Option<&ProviderSelection>,
    detail: Option<&str>,
    warning_only: bool,
) -> String {
    let mentions_runtime_command = detail.is_some_and(|detail| detail.contains("runtime command"));
    let mentions_model_path =
        detail.is_some_and(|detail| detail.contains("model path") || detail.contains("model_path"));
    let mentions_nvidia = detail.is_some_and(|detail| detail.contains("nvidia-smi"));
    let Some(selection) = selection else {
        return if warning_only {
            "fix or disable this optional backend before relying on it".into()
        } else {
            "fix this default selection before starting live testing".into()
        };
    };

    match selection.provider {
        ProviderKind::WhisperCpp => {
            if mentions_runtime_command {
                "Install/build `whisper.cpp`, make sure the `whisper-cli` binary exists locally, and point Runtime command at that path.".into()
            } else if mentions_model_path {
                "Download a local GGML Whisper model file such as `ggml-large-v3-turbo.bin` or `ggml-large-v3.bin`, then point Model path at it.".into()
            } else {
                "Point Runtime command at `whisper-cli` and Model path at a local GGML Whisper model, then re-run validation.".into()
            }
        }
        ProviderKind::Nemo => {
            if mentions_runtime_command {
                "Install or script a NeMo/Parakeet runner such as `nemo-asr`, use a Linux host with NVIDIA GPU support, and point Runtime command at it.".into()
            } else if mentions_model_path {
                "Install the local `.nemo` model artifact for Parakeet and point Model path at it.".into()
            } else if mentions_nvidia {
                "Use this profile on a Linux host with working NVIDIA GPU tooling, or switch to a Whisper profile for CPU or macOS use.".into()
            } else {
                "Configure the NeMo/Parakeet runtime command, local model path, and NVIDIA GPU environment, then re-run validation.".into()
            }
        }
        ProviderKind::LocalSidecar => {
            if mentions_runtime_command || detail.is_some_and(|detail| detail.contains("command"))
            {
                "Install a compatible diarization sidecar executable and point Sidecar command at it, or disable speaker labels.".into()
            } else if mentions_model_path {
                "Point Sidecar model path at an existing model folder or clear the field if your sidecar does not need one.".into()
            } else {
                "Install/configure the external sidecar executable or disable speaker labels, then re-run validation.".into()
            }
        }
        ProviderKind::OpenAi | ProviderKind::Anthropic | ProviderKind::Google => {
            if let CredentialReference::Environment { variable } = &selection.credential {
                format!(
                    "Export {variable} in the shell that launches `museli`, or switch to a provider option with different credentials."
                )
            } else {
                "Fix the configured API credential for this provider, then re-run validation."
                    .into()
            }
        }
        ProviderKind::Deepgram => {
            if let CredentialReference::Environment { variable } = &selection.credential {
                format!(
                    "Export {variable} in the shell that launches `museli`, or disable this optional backend."
                )
            } else if warning_only {
                "Fix the Deepgram credential or disable speaker labels, then re-run validation."
                    .into()
            } else {
                "Fix the Deepgram credential, then re-run validation.".into()
            }
        }
        ProviderKind::Ollama => {
            "Start Ollama locally and ensure the selected model is available, then re-run validation.".into()
        }
    }
}

fn permission_check(label: &str, state: CapturePermissionState, platform: &str) -> ReadinessCheck {
    let level = match state {
        CapturePermissionState::Granted | CapturePermissionState::NotRequired => {
            ReadinessLevel::Ready
        }
        CapturePermissionState::NotDetermined => ReadinessLevel::Warning,
        CapturePermissionState::Denied | CapturePermissionState::Unsupported => {
            ReadinessLevel::Blocked
        }
    };
    ReadinessCheck {
        level,
        label: label.into(),
        detail: capture_permission_detail(state).into(),
        next_action: permission_next_action(platform, state),
    }
}

fn permission_next_action(platform: &str, state: CapturePermissionState) -> Option<String> {
    match (platform, state) {
        (_, CapturePermissionState::Granted | CapturePermissionState::NotRequired) => None,
        ("macOS", CapturePermissionState::NotDetermined) => Some(
            "start a test capture or grant the requested permission in System Settings > Privacy & Security".into(),
        ),
        ("macOS", CapturePermissionState::Denied) => Some(
            "enable the permission in System Settings > Privacy & Security, then rerun doctor".into(),
        ),
        ("Linux", CapturePermissionState::Unsupported) => Some(
            "install the packaged helper and ensure Pulse/PipeWire capture is available".into(),
        ),
        (_, CapturePermissionState::NotDetermined) => {
            Some("rerun doctor after granting the requested permission".into())
        }
        (_, CapturePermissionState::Denied) => {
            Some("grant the required permission and rerun doctor".into())
        }
        (_, CapturePermissionState::Unsupported) => {
            Some("switch to a supported host or capture source configuration".into())
        }
    }
}

fn check_applies_to_step(step: WizardStep, label: &str) -> bool {
    match step {
        WizardStep::Paths => matches!(
            label,
            "Config path" | "Managed presets path" | "Output root"
        ),
        WizardStep::Transcription => matches!(label, "Transcription profile"),
        WizardStep::Providers => matches!(label, "Summarization profile" | "Diarization profile"),
        WizardStep::Capture => matches!(
            label,
            "Capture sources"
                | "Capture helper"
                | "Screen / system audio permission"
                | "Microphone permission"
                | "Default preset"
        ),
        WizardStep::Review => true,
    }
}

fn path_check(label: &str, path: &Path, detail: &str) -> ReadinessCheck {
    let mut detail_text = detail.to_string();
    let parent = path.parent();
    let (level, next_action) = if let Some(parent) = parent {
        let anchor = if parent.exists() {
            Some(parent)
        } else {
            parent.ancestors().find(|candidate| candidate.exists())
        };

        if let Some(anchor) = anchor {
            match std::fs::metadata(anchor) {
                Ok(metadata) if !metadata.is_dir() => (
                    ReadinessLevel::Blocked,
                    Some("choose a path whose parent is a directory".into()),
                ),
                Ok(metadata) if metadata.permissions().readonly() => (
                    ReadinessLevel::Blocked,
                    Some("choose a writable directory for this path".into()),
                ),
                Ok(_) => {
                    if !parent.exists() {
                        detail_text = format!(
                            "{detail}; Museli will create missing folders beneath {}",
                            anchor.display()
                        );
                    }
                    (ReadinessLevel::Ready, None)
                }
                Err(_) => (
                    ReadinessLevel::Warning,
                    Some("confirm that Museli can read and write beneath this directory".into()),
                ),
            }
        } else {
            (
                ReadinessLevel::Blocked,
                Some("use a path with an existing or creatable parent directory".into()),
            )
        }
    } else {
        (
            ReadinessLevel::Blocked,
            Some("use a path with an existing or creatable parent directory".into()),
        )
    };
    ReadinessCheck {
        level,
        label: label.into(),
        detail: format!("{} ({detail_text})", path.display()),
        next_action,
    }
}

fn verification_for<'a>(
    options: &'a SetupOptions,
    kind: SelectionKind,
    selection_id: &str,
) -> Option<&'a SelectionVerificationResult> {
    options
        .verification_results
        .iter()
        .find(|result| result.kind == kind && result.selection_id == selection_id)
}

fn starter_template() -> SummaryTemplate {
    SummaryTemplate {
        id: "default".into(),
        name: "Default".into(),
        system_prompt: "Summarize faithfully.".into(),
        output_instructions: "Return summary, decisions, and action items.".into(),
    }
}

fn display_width(value: &str) -> u16 {
    value.chars().count().min(u16::MAX as usize) as u16
}

fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

fn non_empty(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn credential_hint(reference: &CredentialReference) -> String {
    match reference {
        CredentialReference::Environment { variable } => format!("expects {variable}"),
        CredentialReference::Keychain { service, account } => {
            format!("expects macOS/Linux keychain entry {service}/{account}")
        }
        CredentialReference::NotRequired => "no credential required".into(),
    }
}

fn transcription_preset_for(selection: &ProviderSelection) -> TranscriptionPreset {
    match selection.provider {
        ProviderKind::Nemo => TranscriptionPreset::Parakeet,
        ProviderKind::WhisperCpp if selection.model.contains("turbo") => {
            TranscriptionPreset::WhisperTurbo
        }
        _ => TranscriptionPreset::WhisperHq,
    }
}

fn provider_kind_label(kind: ProviderKind) -> &'static str {
    match kind {
        ProviderKind::OpenAi => "open-ai",
        ProviderKind::Deepgram => "deepgram",
        ProviderKind::Google => "google",
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::Ollama => "ollama",
        ProviderKind::LocalSidecar => "local-sidecar",
        ProviderKind::WhisperCpp => "whisper.cpp",
        ProviderKind::Nemo => "nemo",
    }
}

fn diarization_preset_for(selection: Option<&ProviderSelection>) -> DiarizationPreset {
    match selection.map(|selection| selection.provider) {
        Some(ProviderKind::Deepgram) => DiarizationPreset::DeepgramEnv,
        Some(ProviderKind::LocalSidecar) => DiarizationPreset::LocalSidecar,
        _ => DiarizationPreset::Disabled,
    }
}

fn command_available(command: &Path) -> bool {
    if command.is_absolute() {
        return command.exists();
    }

    command.exists()
        || std::env::var_os("PATH")
            .into_iter()
            .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
            .any(|path| path.join(command).exists())
}

fn capture_permission_detail(state: CapturePermissionState) -> &'static str {
    match state {
        CapturePermissionState::Granted => "granted",
        CapturePermissionState::Denied => "denied",
        CapturePermissionState::NotDetermined => "not determined",
        CapturePermissionState::NotRequired => "not required",
        CapturePermissionState::Unsupported => "unsupported",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write_summary_config(
        temp_dir: &Path,
        default_summary_id: &str,
        summary_block: &str,
    ) -> PathBuf {
        let config_path = temp_dir.join("config.toml");
        fs::write(
            &config_path,
            format!(
                "output_root = \"{}\"\ndatabase_path = \".museli/index.db\"\nsocket_path = \".museli/daemon.sock\"\ndefault_transcription_profile = \"local-whisper\"\ndefault_summarization_profile = \"{}\"\ndefault_template = \"default\"\n\n[transcription_profiles.local-whisper]\nprovider = \"whisper-cpp\"\nmodel = \"whisper-large-v3-turbo\"\ncredential = \"not-required\"\n\n[transcription_profiles.local-whisper.runtime]\ncommand = \"/usr/local/bin/whisper-cli\"\nargs = [\"--threads\", \"6\"]\nmodel_path = \"/opt/museli/models/ggml-large-v3-turbo.bin\"\ndevice = \"auto\"\n\n{}\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
                temp_dir.join("output").display(),
                default_summary_id,
                summary_block
            ),
        )
        .expect("config");
        config_path
    }

    fn report_with_checks(checks: Vec<ReadinessCheck>) -> SetupReadinessReport {
        report_from_checks(
            PathBuf::from("/tmp/config.toml"),
            PathBuf::from("/tmp/session-presets.toml"),
            Some(PathBuf::from("/tmp/out")),
            checks,
        )
    }

    #[test]
    fn report_overall_prefers_blocked() {
        let report = report_from_checks(
            PathBuf::from("/tmp/config.toml"),
            PathBuf::from("/tmp/session-presets.toml"),
            Some(PathBuf::from("/tmp/out")),
            vec![
                ReadinessCheck {
                    level: ReadinessLevel::Ready,
                    label: "A".into(),
                    detail: "ready".into(),
                    next_action: None,
                },
                ReadinessCheck {
                    level: ReadinessLevel::Blocked,
                    label: "B".into(),
                    detail: "blocked".into(),
                    next_action: None,
                },
            ],
        );

        assert_eq!(report.overall, ReadinessLevel::Blocked);
    }

    #[test]
    fn draft_builds_minimal_config_with_selected_profiles_only() {
        let draft = SetupDraft::new(
            Path::new("/tmp/museli/config.toml"),
            &SetupEntryReason::Explicit,
        );
        let config = draft.build_app_config(
            PathBuf::from("/tmp/out"),
            PathBuf::from(".museli/index.db"),
            PathBuf::from(".museli/daemon.sock"),
        );

        assert_eq!(config.transcription_profiles.len(), 1);
        assert_eq!(config.summarization_profiles.len(), 1);
        assert!(config.templates.contains_key("default"));
        assert_eq!(config.default_session_preset, None);
    }

    #[test]
    fn google_summary_option_writes_expected_profile() {
        let mut draft = SetupDraft::new(
            Path::new("/tmp/museli/config.toml"),
            &SetupEntryReason::Explicit,
        );
        let google = SummarizationOption::google_env();
        draft.select_summarization_option(&google.selection_id, &google.selection);

        let config = draft.build_app_config(
            PathBuf::from("/tmp/out"),
            PathBuf::from(".museli/index.db"),
            PathBuf::from(".museli/daemon.sock"),
        );
        let google_profile = config
            .summarization_profiles
            .get("google-summary")
            .expect("google profile");

        assert_eq!(config.default_summarization_profile, "google-summary");
        assert_eq!(google_profile.provider, ProviderKind::Google);
        assert_eq!(google_profile.model, GOOGLE_SUMMARY_MODEL);
        assert_eq!(
            google_profile.credential,
            CredentialReference::Environment {
                variable: "GEMINI_API_KEY".into()
            }
        );
    }

    #[test]
    fn existing_google_config_round_trips_without_openai_fallback() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_summary_config(
            temp_dir.path(),
            "google-summary",
            r#"[summarization_profiles.google-summary]
provider = "google"
model = "gemini-2.5-flash"

[summarization_profiles.google-summary.credential.environment]
variable = "GEMINI_API_KEY""#,
        );

        let draft = SetupDraft::new(&config_path, &SetupEntryReason::Explicit);
        let config = draft.build_app_config(
            PathBuf::from("/tmp/out"),
            PathBuf::from(".museli/index.db"),
            PathBuf::from(".museli/daemon.sock"),
        );

        assert_eq!(draft.summarization_option().selection_id, "google-summary");
        assert_eq!(config.default_summarization_profile, "google-summary");
        assert_eq!(
            config.summarization_profiles["google-summary"].provider,
            ProviderKind::Google
        );
    }

    #[test]
    fn existing_custom_summary_selection_is_preserved() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_summary_config(
            temp_dir.path(),
            "team-gemini",
            r#"[summarization_profiles.team-gemini]
provider = "google"
model = "gemini-2.5-pro"

[summarization_profiles.team-gemini.credential.environment]
variable = "TEAM_GEMINI_KEY""#,
        );

        let draft = SetupDraft::new(&config_path, &SetupEntryReason::Explicit);
        let config = draft.build_app_config(
            PathBuf::from("/tmp/out"),
            PathBuf::from(".museli/index.db"),
            PathBuf::from(".museli/daemon.sock"),
        );

        assert_eq!(draft.summarization_option().selection_id, "team-gemini");
        assert!(draft
            .summarization_option()
            .label
            .starts_with("Existing custom:"));
        assert_eq!(config.default_summarization_profile, "team-gemini");
        assert_eq!(
            config.summarization_profiles["team-gemini"].model,
            "gemini-2.5-pro"
        );
        assert_eq!(
            config.summarization_profiles["team-gemini"].credential,
            CredentialReference::Environment {
                variable: "TEAM_GEMINI_KEY".into()
            }
        );
    }

    #[test]
    fn path_check_accepts_missing_but_creatable_parents() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = temp_dir.path().join("nested/museli/config.toml");

        let check = path_check(
            "Config path",
            &config_path,
            "Museli writes the starter config here.",
        );

        assert_eq!(check.level, ReadinessLevel::Ready);
        assert!(check
            .detail
            .contains("Museli will create missing folders beneath"));
        assert!(check.next_action.is_none());
    }

    #[test]
    fn whisper_runtime_failures_show_setup_hint() {
        let selection = ProviderSelection {
            provider: ProviderKind::WhisperCpp,
            model: "whisper-large-v3-turbo".into(),
            credential: CredentialReference::NotRequired,
            runtime: Some(LocalRuntimeConfig {
                command: Some(PathBuf::from("/usr/local/bin/whisper-cli")),
                args: vec![],
                model_path: Some(PathBuf::from("/opt/museli/models/ggml-large-v3-turbo.bin")),
                device: Some("auto".into()),
            }),
        };
        let check = verification_check_for_selection(
            "Transcription profile",
            Some(&selection),
            Some(&SelectionVerificationResult {
                kind: SelectionKind::TranscriptionProfile,
                selection_id: "local-whisper".into(),
                ok: false,
                detail: "runtime command /usr/local/bin/whisper-cli is not available".into(),
                checked_at: chrono::Utc::now(),
            }),
            false,
        );

        assert_eq!(check.level, ReadinessLevel::Blocked);
        assert!(check
            .next_action
            .as_deref()
            .is_some_and(|next| next.contains("whisper.cpp")));
        assert!(check
            .next_action
            .as_deref()
            .is_some_and(|next| next.contains("whisper-cli")));
    }

    #[test]
    fn transcription_profile_help_explains_tradeoffs() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/museli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.step = WizardStep::Transcription;
        let mut fields = app.fields_for_step();
        let field = fields.remove(0);
        let detail = app.selected_field_lines(&field).join(" ");

        assert!(detail.contains("Whisper Turbo"));
        assert!(detail.contains("Whisper HQ"));
        assert!(detail.contains("Parakeet NeMo"));
        assert!(detail.contains("25 European languages"));
    }

    #[test]
    fn managed_presets_path_tracks_config_path() {
        let mut draft = SetupDraft::new(
            Path::new("/tmp/museli/config.toml"),
            &SetupEntryReason::Explicit,
        );
        draft.config_path = "/tmp/custom/onboarding.toml".into();

        assert_eq!(
            draft.managed_presets_path(),
            PathBuf::from("/tmp/custom/session-presets.toml")
        );
    }

    #[test]
    fn preset_document_tracks_default_preset() {
        let draft = SetupDraft::new(
            Path::new("/tmp/museli/config.toml"),
            &SetupEntryReason::Explicit,
        );
        let document = draft.build_presets_document().expect("preset document");
        let preset_id = draft.preset_id();

        assert_eq!(
            document.default_session_preset.as_deref(),
            Some(preset_id.as_str())
        );
        assert!(document.session_presets.contains_key(&preset_id));
    }

    #[test]
    fn completed_steps_only_show_validated_steps() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/museli/config.toml"),
            SetupEntryReason::Explicit,
        );
        assert_eq!(app.completed_step_lines().len(), 1);

        app.step_validations.insert(
            WizardStep::Paths,
            StepValidation {
                level: ReadinessLevel::Ready,
                headline: "paths good".into(),
                checks: vec![],
            },
        );
        let completed = app
            .completed_step_lines()
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        assert!(completed
            .iter()
            .any(|line| line.contains("Paths confirmed")));
        assert!(completed.iter().any(|line| line.contains("Config file: ")));
        assert!(completed.iter().any(|line| line.contains("Output root: ")));
        assert!(!completed
            .iter()
            .any(|line| line.contains("Transcription: ")));
    }

    #[test]
    fn editable_fields_report_a_terminal_cursor_position() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/museli/config.toml"),
            SetupEntryReason::Explicit,
        );
        let list_area = Rect::new(0, 0, 120, 20);
        let fields = app.fields_for_step();
        let expected_x = 1 + display_width("> Config path") + 2 + display_width(&fields[0].value);

        assert_eq!(
            app.active_field_cursor(list_area, &fields),
            Some((expected_x, 1))
        );

        app.field_index = 2;
        let fields = app.fields_for_step();
        assert_eq!(app.active_field_cursor(list_area, &fields), None);
    }

    #[test]
    fn footer_copy_mentions_back_navigation_and_review_apply_flow() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/museli/config.toml"),
            SetupEntryReason::Explicit,
        );
        let form_footer = app
            .footer_lines()
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(form_footer.contains("Esc/Shift+Tab back"));
        assert!(form_footer.contains("Enter validate + continue"));

        app.step = WizardStep::Review;
        let review_footer = app
            .footer_lines()
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(review_footer.contains("Enter run checks or apply when ready"));
        assert!(review_footer.contains("Esc/Shift+Tab back"));
    }

    #[tokio::test]
    async fn blocked_step_does_not_advance() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/museli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.report = Some(report_with_checks(vec![ReadinessCheck {
            level: ReadinessLevel::Blocked,
            label: "Config path".into(),
            detail: "parent is not writable".into(),
            next_action: Some("choose a writable directory".into()),
        }]));
        app.report_stale = false;

        let result = app
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("enter");

        assert!(matches!(result, SetupLoop::Continue));
        assert_eq!(app.step, WizardStep::Paths);
        assert_eq!(
            app.step_validations
                .get(&WizardStep::Paths)
                .expect("paths validation")
                .level,
            ReadinessLevel::Blocked
        );
    }

    #[tokio::test]
    async fn warning_step_advances_and_persists() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/museli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.step = WizardStep::Capture;
        app.report = Some(report_with_checks(vec![
            ReadinessCheck {
                level: ReadinessLevel::Ready,
                label: "Capture sources".into(),
                detail: "system=on microphone=on".into(),
                next_action: None,
            },
            ReadinessCheck {
                level: ReadinessLevel::Warning,
                label: "Microphone permission".into(),
                detail: "not determined".into(),
                next_action: Some("grant the permission when prompted".into()),
            },
            ReadinessCheck {
                level: ReadinessLevel::Ready,
                label: "Default preset".into(),
                detail: "session preset is valid".into(),
                next_action: None,
            },
        ]));
        app.report_stale = false;

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("enter");

        assert_eq!(app.step, WizardStep::Review);
        assert_eq!(
            app.step_validations
                .get(&WizardStep::Capture)
                .expect("capture validation")
                .level,
            ReadinessLevel::Warning
        );
    }

    #[tokio::test]
    async fn editing_confirmed_field_invalidates_that_step_and_later_steps() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/museli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.step_validations.insert(
            WizardStep::Paths,
            StepValidation {
                level: ReadinessLevel::Ready,
                headline: "ok".into(),
                checks: vec![],
            },
        );
        app.step_validations.insert(
            WizardStep::Transcription,
            StepValidation {
                level: ReadinessLevel::Ready,
                headline: "ok".into(),
                checks: vec![],
            },
        );
        app.step_validations.insert(
            WizardStep::Providers,
            StepValidation {
                level: ReadinessLevel::Warning,
                headline: "warn".into(),
                checks: vec![],
            },
        );
        app.step = WizardStep::Transcription;
        app.field_index = 1;

        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE))
            .await
            .expect("edit");

        assert!(app.step_validations.contains_key(&WizardStep::Paths));
        assert!(!app
            .step_validations
            .contains_key(&WizardStep::Transcription));
        assert!(!app.step_validations.contains_key(&WizardStep::Providers));
        assert!(app.report_stale);
    }

    #[tokio::test]
    async fn apply_failure_stays_in_review_and_surfaces_inline_error() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = temp_dir.path().join("config.toml");
        let mut app = SetupWizardApp::new(&config_path, SetupEntryReason::Explicit);
        app.step = WizardStep::Review;
        app.report = Some(report_with_checks(vec![ReadinessCheck {
            level: ReadinessLevel::Ready,
            label: "Capture sources".into(),
            detail: "system=on microphone=on".into(),
            next_action: None,
        }]));
        app.report_stale = false;
        fs::create_dir_all(app.draft.managed_presets_path()).expect("managed preset directory");

        let result = app
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("enter");

        assert!(matches!(result, SetupLoop::Continue));
        assert_eq!(app.step, WizardStep::Review);
        assert!(app.apply_error.is_some());
    }

    #[tokio::test]
    async fn ctrl_shortcuts_only_edit_mutable_fields() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/museli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.field_index = 1;

        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
            .await
            .expect("ctrl+u");
        assert!(app.draft.output_root.is_empty());

        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
            .await
            .expect("ctrl+r");
        assert_eq!(app.draft.output_root, app.draft.default_output_root);

        app.field_index = 2;
        let before = app.draft.managed_presets_path();
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL))
            .await
            .expect("ctrl+u on derived field");
        assert_eq!(app.draft.managed_presets_path(), before);
    }
}
