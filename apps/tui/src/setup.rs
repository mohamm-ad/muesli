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
    layout::{Constraint, Direction, Layout},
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WizardStep {
    Paths,
    Transcription,
    Providers,
    Capture,
    Review,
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
            default_session_preset: self.create_default_preset.then(|| self.preset_id()),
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
        Ok(())
    }

    fn choice_summary(&self) -> Vec<String> {
        vec![
            format!("Config: {}", self.config_path().display()),
            format!("Output root: {}", self.output_root().display()),
            format!(
                "Transcription: {} ({})",
                self.transcription_preset.label(),
                self.transcription_preset.model()
            ),
            format!(
                "Summarization: {} [{}]",
                self.summarization_option().label,
                self.summarization_option().credential_hint
            ),
            format!("Diarization: {}", self.diarization_preset.label()),
            format!(
                "Capture: system={} microphone={}",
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
}

impl SetupWizardApp {
    fn new(config_path: &Path, entry_reason: SetupEntryReason) -> Self {
        let status_message = match &entry_reason {
            SetupEntryReason::Explicit => {
                "Phase 5 setup wizard. Fill in the defaults, then review readiness.".into()
            }
            SetupEntryReason::MissingConfig => {
                "Dashboard startup found no usable config, so setup is taking over.".into()
            }
            SetupEntryReason::Blocked(reason) => {
                format!("Dashboard startup was blocked: {reason}")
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
        }
    }

    fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(4),
                Constraint::Min(14),
                Constraint::Length(3),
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
                Span::styled(
                    format!(
                        "{}. {}{}",
                        index + 1,
                        step.title(),
                        if active { " *" } else { "" }
                    ),
                    if active {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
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

        let footer = Paragraph::new(vec![
            Line::from("Up/Down select field  Left/Right or Space adjust choices  Enter next/apply"),
            Line::from("Type edit  Backspace delete  Ctrl+u clear  Ctrl+r reset  Esc/Shift+Tab back  q cancel"),
        ])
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
                let mut style = Style::default().fg(Color::White);
                if index == self.field_index {
                    style = style.fg(Color::Cyan).add_modifier(Modifier::BOLD);
                }
                let prefix = if index == self.field_index { ">" } else { " " };
                ListItem::new(Line::from(vec![
                    Span::styled(format!("{prefix} {}", field.label), style),
                    Span::raw("  "),
                    Span::styled(field.value.clone(), Style::default().fg(Color::Yellow)),
                ]))
            })
            .collect::<Vec<_>>();
        let field_list = List::new(items).block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!("{} Step", self.step.title())),
        );
        frame.render_widget(field_list, columns[0]);

        let current = &fields[self.field_index];
        let summary_lines = self
            .draft
            .choice_summary()
            .into_iter()
            .map(Line::from)
            .collect::<Vec<_>>();
        let detail = Paragraph::new(
            std::iter::once(Line::from(Span::styled(
                current.help.clone(),
                Style::default().fg(Color::White),
            )))
            .chain(std::iter::once(Line::from("")))
            .chain(std::iter::once(Line::from(Span::styled(
                "Current setup",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ))))
            .chain(summary_lines)
            .collect::<Vec<_>>(),
        )
        .wrap(Wrap { trim: false })
        .block(Block::default().borders(Borders::ALL).title("Context"));
        frame.render_widget(detail, columns[1]);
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
        let checks_widget = List::new(checks).block(
            Block::default()
                .borders(Borders::ALL)
                .title("Readiness Review"),
        );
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
        let review = Paragraph::new(
            report_lines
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

    fn fields_for_step(&self) -> Vec<FormField> {
        match self.step {
            WizardStep::Paths => vec![
                FormField {
                    id: FieldId::ConfigPath,
                    label: "Config path".into(),
                    value: self.draft.config_path.clone(),
                    help: "Type directly to edit this path. Museli writes the machine-local starter config here.".into(),
                },
                FormField {
                    id: FieldId::OutputRoot,
                    label: "Output root".into(),
                    value: self.draft.output_root.clone(),
                    help: "Type directly to edit this absolute path. Museli writes canonical meeting bundles beneath this root.".into(),
                },
                FormField {
                    id: FieldId::ManagedPresets,
                    label: "Managed presets".into(),
                    value: self.draft.managed_presets_path().display().to_string(),
                    help: "Read-only. This path updates automatically when Config path changes and always points to session-presets.toml beside the config.".into(),
                },
            ],
            WizardStep::Transcription => vec![
                FormField {
                    id: FieldId::TranscriptionPreset,
                    label: "Profile".into(),
                    value: self.draft.transcription_preset.label().into(),
                    help: "Choose the default local transcription runtime that phase 5 should validate.".into(),
                },
                FormField {
                    id: FieldId::TranscriptionCommand,
                    label: "Runtime command".into(),
                    value: self.draft.transcription_command.clone(),
                    help: "Point this at whisper-cli or your NeMo wrapper command.".into(),
                },
                FormField {
                    id: FieldId::TranscriptionModelPath,
                    label: "Model path".into(),
                    value: self.draft.transcription_model_path.clone(),
                    help: "The daemon will validate that this model path exists during readiness review.".into(),
                },
                FormField {
                    id: FieldId::TranscriptionDevice,
                    label: "Device hint".into(),
                    value: self.draft.transcription_device.clone(),
                    help: "Use auto, metal, cuda, or cpu depending on the runtime you selected.".into(),
                },
            ],
            WizardStep::Providers => {
                let mut fields = vec![
                    FormField {
                        id: FieldId::SummarizationPreset,
                        label: "Summarization".into(),
                        value: self.draft.summarization_option().label.clone(),
                        help: "Pick the default summary backend. Existing custom selections are preserved until you explicitly switch away.".into(),
                    },
                    FormField {
                        id: FieldId::DiarizationPreset,
                        label: "Diarization".into(),
                        value: self.draft.diarization_preset.label().into(),
                        help: "Diarization is optional. Local sidecar uses an external executable that Museli does not install for you.".into(),
                    },
                ];
                if self.draft.diarization_preset == DiarizationPreset::LocalSidecar {
                    fields.push(FormField {
                        id: FieldId::DiarizationCommand,
                        label: "Sidecar command".into(),
                        value: self.draft.diarization_command.clone(),
                        help: "Point this at an already-installed external diarization executable. Museli does not bundle or install the local sidecar.".into(),
                    });
                    fields.push(FormField {
                        id: FieldId::DiarizationModelPath,
                        label: "Sidecar model path".into(),
                        value: self.draft.diarization_model_path.clone(),
                        help: "Optional local model location for the sidecar. If provided, readiness verifies that the path exists.".into(),
                    });
                    fields.push(FormField {
                        id: FieldId::DiarizationDevice,
                        label: "Sidecar device".into(),
                        value: self.draft.diarization_device.clone(),
                        help: "Optional runtime hint passed to the external sidecar, such as cpu or cuda.".into(),
                    });
                }
                fields
            }
            WizardStep::Capture => vec![
                FormField {
                    id: FieldId::IncludeSystemAudio,
                    label: "System audio".into(),
                    value: on_off(self.draft.include_system_audio).into(),
                    help: "Enable desktop/system audio capture in the default preset.".into(),
                },
                FormField {
                    id: FieldId::IncludeMicrophone,
                    label: "Microphone".into(),
                    value: on_off(self.draft.include_microphone).into(),
                    help: "Enable microphone capture in the default preset.".into(),
                },
                FormField {
                    id: FieldId::CreateDefaultPreset,
                    label: "Create default preset".into(),
                    value: on_off(self.draft.create_default_preset).into(),
                    help: "Seed session-presets.toml so first launch lands in a runnable setup.".into(),
                },
                FormField {
                    id: FieldId::PresetName,
                    label: "Preset name".into(),
                    value: self.draft.preset_name.clone(),
                    help: "This name is used if the wizard writes a default preset.".into(),
                },
                FormField {
                    id: FieldId::LaunchDashboard,
                    label: "Open dashboard after apply".into(),
                    value: on_off(self.draft.launch_dashboard).into(),
                    help: "If enabled, `museli setup` will continue into the dashboard after writing files.".into(),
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
                self.move_step(-1).await?;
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
                        self.refresh_report().await?;
                    } else if self
                        .report
                        .as_ref()
                        .is_some_and(|report| report.overall != ReadinessLevel::Blocked)
                    {
                        self.draft.write_final_files()?;
                        self.status_message = format!(
                            "Wrote starter config to {}",
                            self.draft.config_path().display()
                        );
                        return Ok(SetupLoop::Completed(SetupOutcome {
                            launch_dashboard: self.draft.launch_dashboard,
                        }));
                    } else {
                        self.status_message =
                            "Readiness is still blocked. Fix the flagged issues before applying."
                                .into();
                    }
                } else {
                    self.move_step(1).await?;
                }
            }
            KeyCode::Backspace => {
                if let Some(text) = self.current_text_mut() {
                    text.pop();
                    self.report_stale = true;
                }
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(text) = self.current_text_mut() {
                    text.clear();
                    self.report_stale = true;
                }
            }
            KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.reset_current_field_to_default();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(text) = self.current_text_mut() {
                    text.push(c);
                    self.report_stale = true;
                }
            }
            _ => {}
        }

        Ok(SetupLoop::Continue)
    }

    async fn move_step(&mut self, delta: isize) -> Result<()> {
        let current_index = WizardStep::ALL
            .iter()
            .position(|step| *step == self.step)
            .expect("step index");
        let next_index =
            (current_index as isize + delta).clamp(0, WizardStep::ALL.len() as isize - 1) as usize;
        self.step = WizardStep::ALL[next_index];
        self.field_index = 0;
        if self.step == WizardStep::Review && (self.report.is_none() || self.report_stale) {
            self.refresh_report().await?;
        }
        Ok(())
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
        self.report_stale = true;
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
        self.report_stale = true;
    }

    async fn refresh_report(&mut self) -> Result<()> {
        self.status_message = "Running readiness checks against the draft setup...".into();
        self.report = Some(collect_draft_readiness(&self.draft).await?);
        self.report_stale = false;
        if let Some(report) = self.report.as_ref() {
            self.status_message = match report.overall {
                ReadinessLevel::Ready => {
                    "Draft is ready. Press Enter again to write the config.".into()
                }
                ReadinessLevel::Warning => {
                    "Draft is usable with warnings. Press Enter again to write the config.".into()
                }
                ReadinessLevel::Blocked => {
                    "Draft is blocked. Fix the highlighted issues before applying.".into()
                }
            };
        }
        Ok(())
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

    checks.push(ReadinessCheck {
        level: ReadinessLevel::Ready,
        label: "Output root".into(),
        detail: format!("using {}", output_root.display()),
        next_action: None,
    });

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
        ReadinessCheck {
            level: ReadinessLevel::Ready,
            label: "Output root".into(),
            detail: format!("using {}", output_root.display()),
            next_action: None,
        },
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

    checks.push(verification_check(
        "Transcription profile",
        verification_for(
            options,
            SelectionKind::TranscriptionProfile,
            &setup.transcription_profile_id,
        ),
        false,
    ));
    checks.push(verification_check(
        "Summarization profile",
        verification_for(
            options,
            SelectionKind::SummarizationProfile,
            &setup.summarization_profile_id,
        ),
        false,
    ));
    if let Some(profile_id) = setup.diarization_profile_id.as_ref() {
        checks.push(verification_check(
            "Diarization profile",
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

fn path_check(label: &str, path: &Path, detail: &str) -> ReadinessCheck {
    let parent = path.parent();
    let (level, next_action) = if parent.is_some() {
        (ReadinessLevel::Ready, None)
    } else {
        (
            ReadinessLevel::Warning,
            Some("use a path with an existing or creatable parent directory".into()),
        )
    };
    ReadinessCheck {
        level,
        label: label.into(),
        detail: format!("{} ({detail})", path.display()),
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
