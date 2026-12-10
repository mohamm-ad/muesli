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
use meeting_provider_api::CredentialVerifier;
use meeting_provider_ollama::{
    pull_model as pull_ollama_model, OllamaCredentialVerifier, DEFAULT_BASE_URL as OLLAMA_BASE_URL,
};
use muesli_daemon::DaemonService;
use ratatui::{
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap},
    Frame,
};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use tokio::{process::Command as TokioCommand, task::JoinHandle};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetupOutcome {
    pub config_path: PathBuf,
    pub launch_dashboard: bool,
    pub template_id: Option<String>,
}

#[derive(Debug, Clone)]
enum SetupFlow {
    Full,
    TemplateCreate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum WizardStep {
    Paths,
    Transcription,
    Providers,
    Notes,
    Capture,
    Review,
}

#[derive(Debug, Clone)]
struct StepValidation {
    level: ReadinessLevel,
    headline: String,
    checks: Vec<ReadinessCheck>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WhisperRepairIssue {
    RuntimeCommand,
    ModelPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NemoRepairIssue {
    RuntimeCommand,
    ModelPath,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OllamaRepairIssue {
    Service,
    Model,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepairIssue {
    Whisper(WhisperRepairIssue),
    Nemo(NemoRepairIssue),
    Ollama(OllamaRepairIssue),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WhisperRemediationOffer {
    issue: WhisperRepairIssue,
    detected_path: Option<PathBuf>,
    brew_path: Option<PathBuf>,
    curl_path: Option<PathBuf>,
    target_path: Option<PathBuf>,
    download_url: Option<&'static str>,
}

impl WhisperRemediationOffer {
    fn discover_runtime(current_command: &str) -> Self {
        let brew_path = find_executable_on_path("brew");
        let detected_path = discover_whisper_cli_candidates(current_command, brew_path.as_deref())
            .into_iter()
            .next();
        Self {
            issue: WhisperRepairIssue::RuntimeCommand,
            detected_path,
            brew_path,
            curl_path: None,
            target_path: None,
            download_url: None,
        }
    }

    fn discover_model(
        current_model_path: &str,
        config_path: &Path,
        preset: TranscriptionPreset,
    ) -> Self {
        let target_path = preferred_whisper_model_target(current_model_path, config_path, preset);
        let detected_path = discover_whisper_model_candidates(
            current_model_path,
            config_path,
            preset,
            &target_path,
        )
        .into_iter()
        .next();
        let curl_path = find_executable_on_path("curl");
        Self {
            issue: WhisperRepairIssue::ModelPath,
            detected_path,
            brew_path: None,
            curl_path,
            target_path: Some(target_path),
            download_url: whisper_model_download_url(preset),
        }
    }

    fn can_install(&self) -> bool {
        self.brew_path.is_some()
    }

    fn can_download(&self) -> bool {
        self.curl_path.is_some() && self.download_url.is_some() && self.target_path.is_some()
    }

    fn has_automatic_action(&self) -> bool {
        self.detected_path.is_some() || self.can_install() || self.can_download()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NemoRemediationOffer {
    issue: NemoRepairIssue,
    detected_path: Option<PathBuf>,
    python_path: Option<PathBuf>,
    install_target: Option<PathBuf>,
    managed_root: Option<PathBuf>,
    curl_path: Option<PathBuf>,
    target_path: Option<PathBuf>,
}

impl NemoRemediationOffer {
    fn discover_runtime(current_command: &str, config_path: &Path) -> Self {
        let install_target = preferred_nemo_launcher_target(current_command, config_path);
        let detected_path = discover_nemo_runner_candidates(current_command, config_path)
            .into_iter()
            .next();
        Self {
            issue: NemoRepairIssue::RuntimeCommand,
            detected_path,
            python_path: discover_python_interpreter(),
            install_target: Some(install_target),
            managed_root: Some(managed_nemo_runtime_root(config_path)),
            curl_path: None,
            target_path: None,
        }
    }

    fn discover_model(current_model_path: &str, config_path: &Path) -> Self {
        let target_path = preferred_transcription_model_target(
            current_model_path,
            config_path,
            TranscriptionPreset::Parakeet,
        );
        let detected_path = discover_transcription_model_candidates(
            current_model_path,
            config_path,
            TranscriptionPreset::Parakeet,
            &target_path,
        )
        .into_iter()
        .next();
        Self {
            issue: NemoRepairIssue::ModelPath,
            detected_path,
            python_path: None,
            install_target: None,
            managed_root: None,
            curl_path: find_executable_on_path("curl"),
            target_path: Some(target_path),
        }
    }

    fn can_install(&self) -> bool {
        cfg!(target_os = "linux")
            && self.python_path.is_some()
            && self.install_target.is_some()
            && self.managed_root.is_some()
    }

    fn can_download(&self) -> bool {
        cfg!(target_os = "linux") && self.curl_path.is_some() && self.target_path.is_some()
    }

    fn has_automatic_action(&self) -> bool {
        self.detected_path.is_some() || self.can_install() || self.can_download()
    }
}

#[derive(Debug)]
enum RepairTaskResult {
    SetPath {
        field: RepairPathField,
        path: PathBuf,
    },
    Refresh {
        status_message: String,
    },
    Failure {
        title: String,
        detail: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepairPathField {
    TranscriptionCommand,
    TranscriptionModelPath,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OllamaRemediationOffer {
    issue: OllamaRepairIssue,
    model: String,
    brew_path: Option<PathBuf>,
    binary_path: Option<PathBuf>,
    app_bundle_path: Option<PathBuf>,
    open_path: Option<PathBuf>,
}

impl OllamaRemediationOffer {
    fn discover_service(model: &str) -> Self {
        Self {
            issue: OllamaRepairIssue::Service,
            model: model.into(),
            brew_path: find_executable_on_path("brew"),
            binary_path: discover_ollama_binary(),
            app_bundle_path: cfg!(target_os = "macos")
                .then(discover_ollama_app_bundle)
                .flatten(),
            open_path: cfg!(target_os = "macos")
                .then(discover_open_command)
                .flatten(),
        }
    }

    fn discover_model(model: &str) -> Self {
        let mut offer = Self::discover_service(model);
        offer.issue = OllamaRepairIssue::Model;
        offer
    }

    fn can_install(&self) -> bool {
        cfg!(target_os = "macos") && self.brew_path.is_some()
    }

    fn can_start(&self) -> bool {
        self.binary_path.is_some() || (self.app_bundle_path.is_some() && self.open_path.is_some())
    }

    fn can_pull_model(&self) -> bool {
        self.issue == OllamaRepairIssue::Model
    }

    fn has_automatic_action(&self) -> bool {
        self.can_start() || self.can_install() || self.can_pull_model()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum RepairOffer {
    Whisper(WhisperRemediationOffer),
    Nemo(NemoRemediationOffer),
    Ollama(OllamaRemediationOffer),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextEditorTarget {
    TemplateInstructions,
    TemplatePrompt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TextEditorState {
    target: TextEditorTarget,
    title: String,
    help: Vec<String>,
    text: String,
    default_text: String,
}

impl TextEditorState {
    fn new(
        target: TextEditorTarget,
        title: impl Into<String>,
        help: Vec<String>,
        text: impl Into<String>,
        default_text: impl Into<String>,
    ) -> Self {
        Self {
            target,
            title: title.into(),
            help,
            text: text.into(),
            default_text: default_text.into(),
        }
    }
}

enum SetupOverlay {
    RepairPrompt(RepairOffer),
    RunningRepair {
        title: String,
        handle: JoinHandle<RepairTaskResult>,
    },
    TextEditor(TextEditorState),
    Message {
        title: String,
        lines: Vec<String>,
    },
}

impl WizardStep {
    const ALL: [Self; 6] = [
        Self::Paths,
        Self::Transcription,
        Self::Providers,
        Self::Notes,
        Self::Capture,
        Self::Review,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Paths => "Paths",
            Self::Transcription => "Transcription",
            Self::Providers => "Providers",
            Self::Notes => "Notes",
            Self::Capture => "Capture",
            Self::Review => "Review",
        }
    }
}

impl SetupFlow {
    const TEMPLATE_CREATE_STEPS: [WizardStep; 2] = [WizardStep::Notes, WizardStep::Review];

    fn visible_steps(&self) -> &'static [WizardStep] {
        match self {
            Self::Full => &WizardStep::ALL,
            Self::TemplateCreate => &Self::TEMPLATE_CREATE_STEPS,
        }
    }

    fn title(&self, entry_reason: &SetupEntryReason) -> &'static str {
        match self {
            Self::Full => match entry_reason {
                SetupEntryReason::Explicit => "Muesli Setup Wizard",
                SetupEntryReason::MissingConfig => "Muesli Setup Wizard  [dashboard bootstrap]",
                SetupEntryReason::Blocked(_) => "Muesli Setup Wizard  [dashboard recovery]",
            },
            Self::TemplateCreate => "Create Notes Template",
        }
    }

    fn review_title(&self) -> &'static str {
        match self {
            Self::Full => "Full Review",
            Self::TemplateCreate => "Template Review",
        }
    }

    fn initial_review_message(&self) -> &'static str {
        match self {
            Self::Full => {
                "Press Enter to run a fresh full review. When nothing is blocked, press Enter again to apply."
            }
            Self::TemplateCreate => {
                "Press Enter to review the new notes template. When nothing is blocked, press Enter again to save it."
            }
        }
    }

    fn ready_review_message(&self) -> &'static str {
        match self {
            Self::Full => "Press Enter again to write the config and managed preset files.",
            Self::TemplateCreate => {
                "Press Enter again to save the template, arm it, and return to the dashboard."
            }
        }
    }

    fn review_ready_status(&self) -> &'static str {
        match self {
            Self::Full => "Review is ready. Press Enter again to write the config.",
            Self::TemplateCreate => "Review is ready. Press Enter again to save the template.",
        }
    }

    fn review_warning_status(&self) -> &'static str {
        match self {
            Self::Full => "Review is usable with warnings. Press Enter again to write the config.",
            Self::TemplateCreate => {
                "Review is usable with warnings. Press Enter again to save the template."
            }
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
    OllamaModelPreset,
    OllamaCustomModel,
    DiarizationPreset,
    DiarizationCommand,
    DiarizationModelPath,
    DiarizationDevice,
    TemplateMode,
    TemplateName,
    TemplateInstructions,
    TemplatePrompt,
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
            Self::WhisperTurbo => "Whisper Large v3 Turbo",
            Self::WhisperHq => "Whisper Large v3",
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
            Self::WhisperTurbo => "/opt/muesli/models/ggml-large-v3-turbo.bin",
            Self::WhisperHq => "/opt/muesli/models/ggml-large-v3.bin",
            Self::Parakeet => "/opt/muesli/models/parakeet-tdt-0.6b-v3.nemo",
        }
    }

    fn default_device(self) -> &'static str {
        match self {
            Self::Parakeet => "cuda",
            Self::WhisperTurbo | Self::WhisperHq => {
                if cfg!(target_os = "macos") {
                    "metal"
                } else {
                    "cpu"
                }
            }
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
const OLLAMA_SUMMARY_MODEL: &str = "llama3.2";
const GOOGLE_SUMMARY_MODEL: &str = "gemini-2.5-flash";
const ANTHROPIC_SUMMARY_MODEL: &str = "claude-3-7-sonnet-latest";
const DEFAULT_DIARIZATION_COMMAND: &str = "/usr/local/bin/pyannote-sidecar";
const DEFAULT_DIARIZATION_MODEL_PATH: &str = "/opt/muesli/models/pyannote-community-1";
const DEFAULT_DIARIZATION_DEVICE: &str = "cpu";
const DEFAULT_PRESET_NAME: &str = "Default setup";
const DEFAULT_TEMPLATE_ID: &str = "default";
const DEFAULT_TEMPLATE_NAME: &str = "Default";
const DEFAULT_TEMPLATE_SYSTEM_PROMPT: &str = "Summarize faithfully.";
const DEFAULT_TEMPLATE_OUTPUT_INSTRUCTIONS: &str = "Return summary, decisions, and action items.";
const DEFAULT_CUSTOM_TEMPLATE_ID: &str = "custom-notes";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OllamaModelPreset {
    Llama32,
    Llama32OneB,
    Qwen25,
    Mistral,
    Custom,
}

impl OllamaModelPreset {
    fn label(self) -> &'static str {
        match self {
            Self::Llama32 => "Llama 3.2 (recommended)",
            Self::Llama32OneB => "Llama 3.2 1B (lighter)",
            Self::Qwen25 => "Qwen 2.5 (structured + multilingual)",
            Self::Mistral => "Mistral (general-purpose)",
            Self::Custom => "Custom...",
        }
    }

    fn model(self) -> Option<&'static str> {
        match self {
            Self::Llama32 => Some("llama3.2"),
            Self::Llama32OneB => Some("llama3.2:1b"),
            Self::Qwen25 => Some("qwen2.5"),
            Self::Mistral => Some("mistral"),
            Self::Custom => None,
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Llama32 => Self::Llama32OneB,
            Self::Llama32OneB => Self::Qwen25,
            Self::Qwen25 => Self::Mistral,
            Self::Mistral => Self::Custom,
            Self::Custom => Self::Llama32,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::Llama32 => Self::Custom,
            Self::Llama32OneB => Self::Llama32,
            Self::Qwen25 => Self::Llama32OneB,
            Self::Mistral => Self::Qwen25,
            Self::Custom => Self::Mistral,
        }
    }

    fn from_model(model: &str) -> Self {
        match model {
            "llama3.2" => Self::Llama32,
            "llama3.2:1b" => Self::Llama32OneB,
            "qwen2.5" => Self::Qwen25,
            "mistral" => Self::Mistral,
            _ => Self::Custom,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateMode {
    Default,
    Custom,
}

impl TemplateMode {
    fn next(self) -> Self {
        match self {
            Self::Default => Self::Custom,
            Self::Custom => Self::Default,
        }
    }

    fn previous(self) -> Self {
        self.next()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SummarizationOption {
    selection_id: Option<String>,
    selection: Option<ProviderSelection>,
    label: String,
    credential_hint: String,
}

impl SummarizationOption {
    fn disabled() -> Self {
        Self {
            selection_id: None,
            selection: None,
            label: "Disabled (raw transcript only)".into(),
            credential_hint: "no summary is generated; transcript stays on this machine".into(),
        }
    }

    fn ollama_local() -> Self {
        Self {
            selection_id: Some("ollama-summary".into()),
            selection: Some(ProviderSelection {
                provider: ProviderKind::Ollama,
                model: OLLAMA_SUMMARY_MODEL.into(),
                credential: CredentialReference::NotRequired,
                language: None,
                runtime: None,
            }),
            label: "Ollama (local)".into(),
            credential_hint: "keeps transcripts on-device; expects a local Ollama server and model"
                .into(),
        }
    }

    fn openai_env() -> Self {
        Self {
            selection_id: Some("openai-summary".into()),
            selection: Some(ProviderSelection {
                provider: ProviderKind::OpenAi,
                model: OPENAI_SUMMARY_MODEL.into(),
                credential: CredentialReference::Environment {
                    variable: "OPENAI_API_KEY".into(),
                },
                language: None,
                runtime: None,
            }),
            label: "OpenAI (env)".into(),
            credential_hint: "expects OPENAI_API_KEY".into(),
        }
    }

    fn openai_keychain() -> Self {
        Self {
            selection_id: Some("openai-summary-keychain".into()),
            selection: Some(ProviderSelection {
                provider: ProviderKind::OpenAi,
                model: OPENAI_SUMMARY_MODEL.into(),
                credential: CredentialReference::Keychain {
                    service: "muesli".into(),
                    account: "openai".into(),
                },
                language: None,
                runtime: None,
            }),
            label: "OpenAI (keychain)".into(),
            credential_hint: "expects macOS/Linux keychain entry muesli/openai".into(),
        }
    }

    fn google_env() -> Self {
        Self {
            selection_id: Some("google-summary".into()),
            selection: Some(ProviderSelection {
                provider: ProviderKind::Google,
                model: GOOGLE_SUMMARY_MODEL.into(),
                credential: CredentialReference::Environment {
                    variable: "GEMINI_API_KEY".into(),
                },
                language: None,
                runtime: None,
            }),
            label: "Google / Gemini (env)".into(),
            credential_hint: "expects GEMINI_API_KEY".into(),
        }
    }

    fn anthropic_env() -> Self {
        Self {
            selection_id: Some("anthropic-summary".into()),
            selection: Some(ProviderSelection {
                provider: ProviderKind::Anthropic,
                model: ANTHROPIC_SUMMARY_MODEL.into(),
                credential: CredentialReference::Environment {
                    variable: "ANTHROPIC_API_KEY".into(),
                },
                language: None,
                runtime: None,
            }),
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
            selection_id: Some(selection_id),
            selection: Some(selection),
            label,
            credential_hint,
        }
    }
}

fn curated_summarization_options() -> Vec<SummarizationOption> {
    vec![
        SummarizationOption::disabled(),
        SummarizationOption::ollama_local(),
        SummarizationOption::openai_env(),
        SummarizationOption::openai_keychain(),
        SummarizationOption::google_env(),
        SummarizationOption::anthropic_env(),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiarizationPreset {
    Disabled,
    LocalSidecar,
    DeepgramEnv,
}

impl DiarizationPreset {
    fn label(self) -> &'static str {
        match self {
            Self::Disabled => "Disabled",
            Self::LocalSidecar => "Pyannote sidecar",
            Self::DeepgramEnv => "Deepgram (env)",
        }
    }

    fn id(self) -> Option<&'static str> {
        match self {
            Self::Disabled => None,
            Self::DeepgramEnv => Some("deepgram-default"),
            Self::LocalSidecar => Some("local-sidecar"),
        }
    }

    fn next(self) -> Self {
        match self {
            Self::Disabled => Self::LocalSidecar,
            Self::LocalSidecar => Self::DeepgramEnv,
            Self::DeepgramEnv => Self::Disabled,
        }
    }

    fn previous(self) -> Self {
        match self {
            Self::Disabled => Self::DeepgramEnv,
            Self::LocalSidecar => Self::Disabled,
            Self::DeepgramEnv => Self::LocalSidecar,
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
    ollama_model_preset: OllamaModelPreset,
    ollama_custom_model: String,
    diarization_preset: DiarizationPreset,
    diarization_command: String,
    diarization_model_path: String,
    diarization_device: String,
    template_mode: TemplateMode,
    custom_template_existing: bool,
    custom_template_id: String,
    template_name: String,
    template_prompt: String,
    template_instructions: String,
    include_system_audio: bool,
    include_microphone: bool,
    create_default_preset: bool,
    preset_name: String,
    launch_dashboard: bool,
}

impl SetupDraft {
    fn new(config_path: &Path, entry_reason: &SetupEntryReason) -> Self {
        let recommended_tx = TranscriptionPreset::WhisperHq;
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
            ollama_model_preset: OllamaModelPreset::Llama32,
            ollama_custom_model: OLLAMA_SUMMARY_MODEL.into(),
            diarization_preset: DiarizationPreset::Disabled,
            diarization_command: DEFAULT_DIARIZATION_COMMAND.into(),
            diarization_model_path: DEFAULT_DIARIZATION_MODEL_PATH.into(),
            diarization_device: DEFAULT_DIARIZATION_DEVICE.into(),
            template_mode: TemplateMode::Default,
            custom_template_existing: false,
            custom_template_id: DEFAULT_CUSTOM_TEMPLATE_ID.into(),
            template_name: DEFAULT_TEMPLATE_NAME.into(),
            template_prompt: DEFAULT_TEMPLATE_SYSTEM_PROMPT.into(),
            template_instructions: DEFAULT_TEMPLATE_OUTPUT_INSTRUCTIONS.into(),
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
        if let Some(default_summarization_profile) = config.default_summarization_profile.as_ref() {
            if let Some(selection) = config
                .summarization_profiles
                .get(default_summarization_profile)
            {
                self.select_summarization_option(default_summarization_profile, selection);
            }
        } else {
            self.summarization_index = 0;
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
        if config.default_template != DEFAULT_TEMPLATE_ID {
            if let Some(template) = config.templates.get(&config.default_template) {
                self.template_mode = TemplateMode::Custom;
                self.custom_template_existing = true;
                self.custom_template_id = config.default_template.clone();
                self.template_name = template.name.clone();
                self.template_prompt = template.system_prompt.clone();
                self.template_instructions = template.output_instructions.clone();
            }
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
            summarization_profile_id: self.current_summarization_selection_id(),
            diarization_profile_id: self.diarization_preset.id().map(ToString::to_string),
            template_id: self.current_template_id(),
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

    fn notes_enabled(&self) -> bool {
        self.current_summarization_selection().is_some()
    }

    fn current_summarization_selection_id(&self) -> Option<String> {
        self.current_summarization_selection()
            .map(|_| {
                self.summarization_option()
                    .selection_id
                    .clone()
                    .unwrap_or_default()
            })
            .filter(|selection_id| !selection_id.is_empty())
    }

    fn current_summarization_selection(&self) -> Option<ProviderSelection> {
        let mut selection = self.summarization_option().selection.clone()?;
        if selection.provider == ProviderKind::Ollama {
            selection.model = self.current_ollama_model().into();
        }
        Some(selection)
    }

    fn current_summarization_label(&self) -> String {
        match self.current_summarization_selection() {
            Some(selection) if selection.provider == ProviderKind::Ollama => {
                "Ollama (local)".into()
            }
            Some(_) => self.summarization_option().label.clone(),
            None => "Disabled (raw transcript only)".into(),
        }
    }

    fn current_summarization_credential_hint(&self) -> String {
        match self.current_summarization_selection() {
            Some(selection) if selection.provider == ProviderKind::Ollama => {
                format!(
                    "keeps transcripts on-device; uses local Ollama model {}",
                    self.current_ollama_model()
                )
            }
            Some(selection) => credential_hint(&selection.credential),
            None => "no summary is generated; transcript stays on this machine".into(),
        }
    }

    fn current_ollama_model(&self) -> &str {
        self.ollama_model_preset
            .model()
            .unwrap_or_else(|| self.ollama_custom_model.trim())
    }

    fn set_ollama_model(&mut self, model: &str) {
        let preset = OllamaModelPreset::from_model(model);
        self.ollama_model_preset = preset;
        self.ollama_custom_model = if preset == OllamaModelPreset::Custom {
            model.to_string()
        } else {
            preset.model().unwrap_or(OLLAMA_SUMMARY_MODEL).to_string()
        };
    }

    fn cycle_ollama_model_preset(&mut self, direction: isize) {
        self.ollama_model_preset = if direction >= 0 {
            self.ollama_model_preset.next()
        } else {
            self.ollama_model_preset.previous()
        };
        if self.ollama_model_preset != OllamaModelPreset::Custom {
            self.ollama_custom_model = self
                .ollama_model_preset
                .model()
                .unwrap_or(OLLAMA_SUMMARY_MODEL)
                .to_string();
        }
    }

    fn current_template_id(&self) -> String {
        match self.template_mode {
            TemplateMode::Default => DEFAULT_TEMPLATE_ID.into(),
            TemplateMode::Custom => self.custom_template_id.clone(),
        }
    }

    fn current_template_label(&self) -> String {
        match self.template_mode {
            TemplateMode::Default => "Use Muesli default template".into(),
            TemplateMode::Custom if self.custom_template_existing => {
                "Existing custom template".into()
            }
            TemplateMode::Custom => "Create custom template".into(),
        }
    }

    fn current_template_name(&self) -> String {
        match self.template_mode {
            TemplateMode::Default => DEFAULT_TEMPLATE_NAME.into(),
            TemplateMode::Custom => {
                non_empty(&self.template_name).unwrap_or_else(|| "Custom notes".into())
            }
        }
    }

    fn current_template(&self) -> SummaryTemplate {
        match self.template_mode {
            TemplateMode::Default => starter_template(),
            TemplateMode::Custom => SummaryTemplate {
                id: self.custom_template_id.clone(),
                name: non_empty(&self.template_name).unwrap_or_else(|| "Custom notes".into()),
                system_prompt: self.template_prompt.clone(),
                output_instructions: self.template_instructions.clone(),
            },
        }
    }

    fn cycle_template_mode(&mut self, direction: isize) {
        self.template_mode = if direction >= 0 {
            self.template_mode.next()
        } else {
            self.template_mode.previous()
        };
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
        if selection.provider == ProviderKind::Ollama {
            if let Some(index) = self.summarization_options.iter().position(|option| {
                option.selection.as_ref().is_some_and(|option_selection| {
                    option_selection.provider == ProviderKind::Ollama
                })
            }) {
                self.summarization_index = index;
                self.set_ollama_model(&selection.model);
                return;
            }
        }

        if let Some(index) = self.summarization_options.iter().position(|option| {
            option.selection_id.as_deref() == Some(selection_id)
                && option.selection.as_ref() == Some(selection)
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
            language: None,
            runtime: Some(LocalRuntimeConfig {
                command: Some(PathBuf::from(self.transcription_command.trim())),
                args: self.transcription_preset.args(),
                model_path: Some(PathBuf::from(self.transcription_model_path.trim())),
                device: non_empty(&self.transcription_device),
            }),
        };
        let mut summarization_profiles = BTreeMap::from([(
            "ollama-summary".into(),
            ProviderSelection {
                provider: ProviderKind::Ollama,
                model: self.current_ollama_model().into(),
                credential: CredentialReference::NotRequired,
                language: None,
                runtime: None,
            },
        )]);
        if let (Some(selection_id), Some(selection)) = (
            self.current_summarization_selection_id(),
            self.current_summarization_selection(),
        ) {
            summarization_profiles.insert(selection_id, selection);
        }

        let local_sidecar_runtime = Some(LocalRuntimeConfig {
            command: Some(PathBuf::from(self.diarization_command.trim())),
            args: vec!["--mode".into(), "diarize".into()],
            model_path: Some(PathBuf::from(self.diarization_model_path.trim())),
            device: non_empty(&self.diarization_device),
        });
        let mut diarization_profiles = BTreeMap::from([(
            "local-sidecar".into(),
            ProviderSelection {
                provider: ProviderKind::LocalSidecar,
                model: "pyannote-community-1".into(),
                credential: CredentialReference::NotRequired,
                language: None,
                runtime: local_sidecar_runtime.clone(),
            },
        )]);
        let default_diarization_profile = match self.diarization_preset {
            DiarizationPreset::Disabled => None,
            DiarizationPreset::LocalSidecar => Some("local-sidecar".into()),
            DiarizationPreset::DeepgramEnv => {
                diarization_profiles.insert(
                    "deepgram-default".into(),
                    ProviderSelection {
                        provider: ProviderKind::Deepgram,
                        model: "nova-3".into(),
                        credential: CredentialReference::Environment {
                            variable: "DEEPGRAM_API_KEY".into(),
                        },
                        language: None,
                        runtime: None,
                    },
                );
                Some("deepgram-default".into())
            }
        };

        let current_template = self.current_template();
        let mut templates = BTreeMap::from([(DEFAULT_TEMPLATE_ID.into(), starter_template())]);
        if current_template.id != DEFAULT_TEMPLATE_ID {
            templates.insert(current_template.id.clone(), current_template.clone());
        }

        AppConfig {
            output_root,
            database_path,
            socket_path,
            transcription_profiles: BTreeMap::from([(
                self.transcription_preset.id().into(),
                transcription,
            )]),
            summarization_profiles,
            diarization_profiles,
            templates,
            session_presets: BTreeMap::new(),
            default_transcription_profile: self.transcription_preset.id().into(),
            default_summarization_profile: self.current_summarization_selection_id(),
            default_diarization_profile,
            default_template: current_template.id,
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
            PathBuf::from(".muesli/index.db"),
            PathBuf::from(".muesli/daemon.sock"),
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

    fn write_template_to_existing_config(&self) -> Result<String> {
        let config_path = self.config_path();
        let mut config = AppConfig::load_from_path(&config_path)
            .with_context(|| format!("failed to load existing config {}", config_path.display()))?;
        let mut template = self.current_template();
        let template_id = unique_template_id(
            crate::slugify(self.current_template_name().trim()),
            config.templates.keys().map(String::as_str),
        );
        template.id = template_id.clone();
        config.templates.insert(template_id.clone(), template);
        config.default_template = template_id.clone();
        if managed_presets_path(&config_path).exists() {
            config.default_session_preset = None;
        }
        write_config_document(&config_path, &config)?;
        AppConfig::load_from_path(&config_path).context("failed to reload written config")?;
        Ok(template_id)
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
                self.current_summarization_label(),
                self.current_summarization_credential_hint()
            ),
            if self.notes_enabled() {
                format!("Notes template: {}", self.current_template_name())
            } else {
                "Notes: transcript only (summary disabled)".into()
            },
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
                    "run `muesli setup` to generate a machine-local starter config".into(),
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
                    next_action: Some("fix the config file or rerun `muesli setup`".into()),
                }],
            });
        }
    };

    match DaemonService::from_config_path(config_path) {
        Ok(service) => {
            let options = service.setup_options_snapshot_with_smoke_tests().await?;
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
            headline: "Muesli could not evaluate the current config.".into(),
            config_path: config_path.to_path_buf(),
            managed_presets_path: managed_path,
            output_root: Some(config.output_root.clone()),
            checks: vec![ReadinessCheck {
                level: ReadinessLevel::Blocked,
                label: "Readiness".into(),
                detail: error.to_string(),
                next_action: Some("fix the config file or rerun `muesli setup`".into()),
            }],
        }),
    }
}

pub fn print_readiness_report(report: &SetupReadinessReport) {
    println!("Muesli readiness report");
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
    run_setup_app(terminal, SetupWizardApp::new(config_path, entry_reason)).await
}

pub async fn run_template_setup_wizard(
    terminal: &mut crate::AppTerminal,
    config_path: &Path,
    base_template: SummaryTemplate,
) -> Result<Option<SetupOutcome>> {
    run_setup_app(
        terminal,
        SetupWizardApp::new_template_create(config_path, base_template),
    )
    .await
}

async fn run_setup_app(
    terminal: &mut crate::AppTerminal,
    mut app: SetupWizardApp,
) -> Result<Option<SetupOutcome>> {
    loop {
        app.poll_overlay_tasks().await;
        app.advance_animation();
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
    flow: SetupFlow,
    entry_reason: SetupEntryReason,
    draft: SetupDraft,
    step: WizardStep,
    field_index: usize,
    status_message: String,
    report: Option<SetupReadinessReport>,
    report_stale: bool,
    step_validations: BTreeMap<WizardStep, StepValidation>,
    apply_error: Option<String>,
    overlay: Option<SetupOverlay>,
    animation_tick: usize,
}

impl SetupWizardApp {
    fn new(config_path: &Path, entry_reason: SetupEntryReason) -> Self {
        let status_message = match &entry_reason {
            SetupEntryReason::Explicit => {
                "Choose the paths, providers, and capture defaults. Nothing is written until Review."
                    .into()
            }
            SetupEntryReason::MissingConfig => {
                "Muesli did not find a usable config, so setup is walking you through the required choices."
                    .into()
            }
            SetupEntryReason::Blocked(reason) => {
                format!("Setup is helping recover from a blocked launch: {reason}")
            }
        };

        Self {
            flow: SetupFlow::Full,
            entry_reason: entry_reason.clone(),
            draft: SetupDraft::new(config_path, &entry_reason),
            step: WizardStep::Paths,
            field_index: 0,
            status_message,
            report: None,
            report_stale: true,
            step_validations: BTreeMap::new(),
            apply_error: None,
            overlay: None,
            animation_tick: 0,
        }
    }

    fn new_template_create(config_path: &Path, base_template: SummaryTemplate) -> Self {
        let mut draft = SetupDraft::new(config_path, &SetupEntryReason::Explicit);
        draft.template_mode = TemplateMode::Custom;
        draft.custom_template_existing = false;
        draft.template_name = if base_template.id == DEFAULT_TEMPLATE_ID {
            "Custom notes".into()
        } else {
            format!("{} copy", base_template.name.clone())
        };
        draft.template_prompt = base_template.system_prompt;
        draft.template_instructions = base_template.output_instructions;
        draft.create_default_preset = false;
        draft.launch_dashboard = true;

        Self {
            flow: SetupFlow::TemplateCreate,
            entry_reason: SetupEntryReason::Explicit,
            draft,
            step: WizardStep::Notes,
            field_index: 0,
            status_message: "Create a new notes template. Nothing is written until Review.".into(),
            report: None,
            report_stale: true,
            step_validations: BTreeMap::new(),
            apply_error: None,
            overlay: None,
            animation_tick: 0,
        }
    }

    fn advance_animation(&mut self) {
        self.animation_tick = self.animation_tick.wrapping_add(1);
    }

    fn step_enabled(&self, step: WizardStep) -> bool {
        match self.flow {
            SetupFlow::Full => step != WizardStep::Notes || self.draft.notes_enabled(),
            SetupFlow::TemplateCreate => {
                matches!(step, WizardStep::Notes | WizardStep::Review)
            }
        }
    }

    fn clamp_field_index(&mut self) {
        let len = self.fields_for_step().len();
        if len == 0 {
            self.field_index = 0;
        } else {
            self.field_index = self.field_index.min(len - 1);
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

        let title = self.flow.title(&self.entry_reason);
        let mut progress = Vec::new();
        for (index, step) in self.flow.visible_steps().iter().enumerate() {
            if index > 0 {
                progress.push(Span::raw("   "));
            }
            let active = *step == self.step;
            let enabled = self.step_enabled(*step);
            let validation = self.step_validations.get(step);
            let status_suffix = validation
                .map(|validation| format!(" [{}]", validation.level.label()))
                .or_else(|| (!enabled).then(|| " [SKIPPED]".into()))
                .unwrap_or_default();
            progress.push(Span::styled(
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
                } else if !enabled {
                    Style::default().fg(Color::DarkGray)
                } else if let Some(validation) = validation {
                    Style::default().fg(validation.level.color())
                } else {
                    Style::default().fg(Color::DarkGray)
                },
            ));
        }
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

        if self.overlay.is_some() {
            self.render_overlay(frame, area);
        }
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
        if self.overlay.is_none() {
            if let Some((x, y)) = self.active_field_cursor(columns[0], &fields) {
                frame.set_cursor_position((x, y));
            }
        }

        let Some(current) = fields.get(self.field_index) else {
            return;
        };
        let side = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(14),
                Constraint::Length(8),
                Constraint::Min(5),
            ])
            .split(columns[1]);

        let detail_lines = self.selected_field_lines(current);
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
        let checks_widget = List::new(checks).block(
            Block::default()
                .borders(Borders::ALL)
                .title(self.flow.review_title()),
        );
        frame.render_widget(checks_widget, columns[0]);

        let summary_lines = self
            .review_summary_lines()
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
                    self.flow.initial_review_message(),
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
            ]
        } else {
            vec![
                Line::from(Span::styled(
                    self.flow.ready_review_message(),
                    Style::default().fg(Color::White),
                )),
                Line::from(""),
            ]
        };
        let review = Paragraph::new(
            apply_state_lines
                .into_iter()
                .chain(report_lines)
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

    fn review_summary_lines(&self) -> Vec<String> {
        match self.flow {
            SetupFlow::Full => self.draft.choice_summary(),
            SetupFlow::TemplateCreate => vec![
                format!("Config file: {}", self.draft.config_path().display()),
                format!("New template: {}", self.draft.current_template_name()),
                "After save, the new template becomes the default notes template.".into(),
            ],
        }
    }

    fn render_overlay(&self, frame: &mut Frame, area: Rect) {
        match self.overlay.as_ref().expect("overlay") {
            SetupOverlay::TextEditor(editor) => {
                let popup = centered_rect(
                    area,
                    if area.width > 120 { 74 } else { 88 },
                    if area.height > 32 { 62 } else { 74 },
                );
                frame.render_widget(Clear, popup);
                let layout = Layout::default()
                    .direction(Direction::Vertical)
                    .constraints([
                        Constraint::Length((editor.help.len() as u16).saturating_add(2)),
                        Constraint::Min(8),
                    ])
                    .split(popup);

                let help = Paragraph::new(
                    editor
                        .help
                        .iter()
                        .cloned()
                        .map(Line::from)
                        .collect::<Vec<_>>(),
                )
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(editor.title.clone())
                        .border_style(Style::default().fg(Color::Cyan)),
                );
                frame.render_widget(help, layout[0]);

                let editor_block = Block::default().borders(Borders::ALL).title("Editor");
                let editor_area = editor_block.inner(layout[1]);
                frame.render_widget(editor_block, layout[1]);
                let editor_paragraph = Paragraph::new(
                    editor
                        .text
                        .split('\n')
                        .map(|line| Line::from(line.to_string()))
                        .collect::<Vec<_>>(),
                )
                .wrap(Wrap { trim: false });
                frame.render_widget(editor_paragraph, editor_area);
                if let Some((x, y)) = self.text_editor_cursor(editor_area, &editor.text) {
                    frame.set_cursor_position((x, y));
                }
            }
            _ => {
                let popup = centered_rect(
                    area,
                    if area.width > 120 { 68 } else { 82 },
                    if area.height > 32 { 40 } else { 56 },
                );
                frame.render_widget(Clear, popup);

                let (title, lines) = match self.overlay.as_ref().expect("overlay") {
                    SetupOverlay::RepairPrompt(offer) => self.repair_prompt_copy(offer),
                    SetupOverlay::RunningRepair { title, .. } => {
                        let spinner = repair_spinner(self.animation_tick);
                        (
                            format!("{title}  {spinner}"),
                            vec![
                                format!("{spinner} {}", self.status_message),
                                String::new(),
                                "Muesli is running the requested repair in the background.".into(),
                                "If it succeeds, the blocked setup will update automatically and validation will refresh.".into(),
                                "This can take a few minutes. The spinner keeps moving while the task is still alive.".into(),
                            ],
                        )
                    }
                    SetupOverlay::Message { title, lines } => (title.clone(), lines.clone()),
                    SetupOverlay::TextEditor(_) => unreachable!(),
                };

                let paragraph =
                    Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
                        .wrap(Wrap { trim: false })
                        .block(
                            Block::default()
                                .borders(Borders::ALL)
                                .title(title)
                                .border_style(Style::default().fg(Color::Cyan)),
                        );
                frame.render_widget(paragraph, popup);
            }
        }
    }

    fn is_text_editable(&self, field_id: FieldId) -> bool {
        matches!(
            field_id,
            FieldId::ConfigPath
                | FieldId::OutputRoot
                | FieldId::TranscriptionCommand
                | FieldId::TranscriptionModelPath
                | FieldId::TranscriptionDevice
                | FieldId::OllamaCustomModel
                | FieldId::DiarizationCommand
                | FieldId::DiarizationModelPath
                | FieldId::DiarizationDevice
                | FieldId::TemplateName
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
        if let Some(overlay) = self.overlay.as_ref() {
            return match overlay {
                SetupOverlay::RepairPrompt(offer) => {
                    let mut lines = vec![Line::from("Enter run suggested repair  Esc cancel")];
                    if match offer {
                        RepairOffer::Whisper(offer) => offer.can_install() || offer.can_download(),
                        RepairOffer::Nemo(offer) => offer.can_install() || offer.can_download(),
                        RepairOffer::Ollama(offer) => offer.can_install() || offer.can_start(),
                    } {
                        lines.push(Line::from("i run alternate automatic repair instead"));
                    }
                    lines
                }
                SetupOverlay::RunningRepair { .. } => {
                    vec![Line::from(format!(
                        "Automatic setup is running {}  Please wait...",
                        repair_spinner(self.animation_tick)
                    ))]
                }
                SetupOverlay::TextEditor(_) => vec![
                    Line::from(
                        "Type edit  Enter newline  Backspace delete  Ctrl+u clear  Ctrl+r reset",
                    ),
                    Line::from("Ctrl+s save  Esc cancel"),
                ],
                SetupOverlay::Message { .. } => vec![Line::from("Enter/Esc dismiss")],
            };
        }

        match self.step {
            WizardStep::Review => {
                let mut lines = vec![
                    Line::from(
                        "Enter run checks or apply when ready  Esc/Shift+Tab back  q cancel",
                    ),
                    Line::from(
                        "First Enter refreshes Review. Second Enter applies when nothing is blocked.",
                    ),
                ];
                if let Some(shortcut) = self.repair_shortcut_line() {
                    lines.push(Line::from(shortcut));
                }
                lines
            }
            _ => {
                let mut lines = vec![
                    Line::from(
                        "Up/Down select  Type edit  Backspace delete  Ctrl+u clear  Ctrl+r reset",
                    ),
                    if self.current_field_supports_editor() {
                        Line::from(
                            "Left/Right/Space adjust  e edit note text  Enter validate + continue  Esc/Shift+Tab back  q cancel",
                        )
                    } else {
                        Line::from(
                            "Left/Right/Space adjust  Enter validate + continue  Esc/Shift+Tab back  q cancel",
                        )
                    },
                ];
                if let Some(shortcut) = self.repair_shortcut_line() {
                    lines.push(Line::from(shortcut));
                }
                lines
            }
        }
    }

    fn completed_step_lines(&self) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        for step in self
            .flow
            .visible_steps()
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
            let repair_issue = self.repair_issue();
            let mut repair_shortcut_inserted = false;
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
                if !repair_shortcut_inserted
                    && repair_issue.is_some()
                    && check.level == ReadinessLevel::Blocked
                    && repair_issue_matches_check(repair_issue, check.label.as_str(), &check.detail)
                {
                    repair_shortcut_inserted = true;
                    lines.push(Line::from(Span::styled(
                        repair_shortcut_message(repair_issue),
                        Style::default().fg(Color::Yellow),
                    )));
                }
            }
            if repair_issue.is_some() && !repair_shortcut_inserted {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    repair_shortcut_message(repair_issue),
                    Style::default().fg(Color::Yellow),
                )));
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

    fn current_checks(&self) -> Option<&[ReadinessCheck]> {
        if self.step == WizardStep::Review {
            self.report
                .as_ref()
                .filter(|_| !self.report_stale)
                .map(|report| report.checks.as_slice())
        } else {
            self.step_validations
                .get(&self.step)
                .map(|validation| validation.checks.as_slice())
        }
    }

    fn current_field_supports_editor(&self) -> bool {
        matches!(
            self.current_field_id(),
            Some(FieldId::TemplateInstructions | FieldId::TemplatePrompt)
        )
    }

    fn text_editor_cursor(&self, editor_area: Rect, text: &str) -> Option<(u16, u16)> {
        let line_count = text.split('\n').count().max(1);
        let last_line = text.rsplit('\n').next().unwrap_or_default();
        let x = editor_area
            .x
            .saturating_add(display_width(last_line))
            .min(editor_area.x + editor_area.width.saturating_sub(1));
        let y = editor_area
            .y
            .saturating_add(line_count as u16 - 1)
            .min(editor_area.y + editor_area.height.saturating_sub(1));
        Some((x, y))
    }

    fn repair_shortcut_line(&self) -> Option<&'static str> {
        let issue = self.repair_issue()?;
        Some(repair_shortcut_message(Some(issue)))
    }

    fn repair_issue(&self) -> Option<RepairIssue> {
        self.current_checks().and_then(|checks| {
            checks.iter().find_map(|check| {
                if check.level != ReadinessLevel::Blocked {
                    return None;
                }
                match check.label.as_str() {
                    "Transcription profile"
                        if self.draft.transcription_preset.provider()
                            == ProviderKind::WhisperCpp =>
                    {
                        if check.detail.contains("runtime command") {
                            Some(RepairIssue::Whisper(WhisperRepairIssue::RuntimeCommand))
                        } else if check.detail.contains("model path")
                            || check.detail.contains("model_path")
                        {
                            Some(RepairIssue::Whisper(WhisperRepairIssue::ModelPath))
                        } else {
                            None
                        }
                    }
                    "Transcription profile"
                        if self.draft.transcription_preset.provider() == ProviderKind::Nemo =>
                    {
                        if check.detail.contains("runtime command") {
                            Some(RepairIssue::Nemo(NemoRepairIssue::RuntimeCommand))
                        } else if check.detail.contains("model path")
                            || check.detail.contains("model_path")
                        {
                            Some(RepairIssue::Nemo(NemoRepairIssue::ModelPath))
                        } else {
                            None
                        }
                    }
                    "Summarization profile"
                        if self
                            .draft
                            .current_summarization_selection()
                            .as_ref()
                            .is_some_and(|selection| {
                                selection.provider == ProviderKind::Ollama
                            }) =>
                    {
                        if check.detail.contains("requested model was not found")
                            || check.detail.contains("not available locally")
                        {
                            Some(RepairIssue::Ollama(OllamaRepairIssue::Model))
                        } else {
                            Some(RepairIssue::Ollama(OllamaRepairIssue::Service))
                        }
                    }
                    _ => None,
                }
            })
        })
    }

    fn repair_prompt_copy(&self, offer: &RepairOffer) -> (String, Vec<String>) {
        match offer {
            RepairOffer::Whisper(offer) => {
                let mut lines = Vec::new();
                match offer.issue {
                    WhisperRepairIssue::RuntimeCommand => {
                        lines.push(
                            "Muesli can help repair the missing whisper.cpp runtime command."
                                .into(),
                        );
                        lines.push(String::new());
                        if let Some(path) = offer.detected_path.as_ref() {
                            lines.push(format!("Detected `whisper-cli` at {}", path.display()));
                            lines.push("Press Enter to use this path now.".into());
                            if offer.can_install() {
                                lines.push(
                                    "Press i to install or refresh whisper.cpp with Homebrew instead."
                                        .into(),
                                );
                            }
                        } else if offer.can_install() {
                            lines.push(
                                "Homebrew is available, so Muesli can install whisper.cpp for you."
                                    .into(),
                            );
                            lines.push(
                                "Press Enter to continue. Muesli will try `brew install whisper-cpp` and then update Runtime command."
                                    .into(),
                            );
                        }
                        lines.push("Press Esc to keep editing manually.".into());
                    }
                    WhisperRepairIssue::ModelPath => {
                        lines.push("Muesli can help repair the missing Whisper model file.".into());
                        lines.push(String::new());
                        if let Some(path) = offer.detected_path.as_ref() {
                            lines.push(format!("Detected model file at {}", path.display()));
                            lines.push("Press Enter to use this path now.".into());
                        } else if let Some(target_path) = offer.target_path.as_ref() {
                            lines.push(format!(
                                "Muesli can download the selected GGML model to {}",
                                target_path.display()
                            ));
                            lines.push(
                                "Press Enter to continue. Muesli will download the selected model and update Model path."
                                    .into(),
                            );
                            lines.push(
                                "If `/opt/...` is not writable, Muesli will use a writable models folder beside your config."
                                    .into(),
                            );
                        }
                        lines.push("Press Esc to keep editing manually.".into());
                    }
                }
                ("Repair Whisper setup".into(), lines)
            }
            RepairOffer::Nemo(offer) => {
                let mut lines = Vec::new();
                match offer.issue {
                    NemoRepairIssue::RuntimeCommand => {
                        lines.push(
                            "Muesli can help repair the missing Parakeet NeMo runtime command."
                                .into(),
                        );
                        lines.push(String::new());
                        if let Some(path) = offer.detected_path.as_ref() {
                            lines.push(format!("Detected runner at {}", path.display()));
                            lines.push("Press Enter to use this path now.".into());
                            if offer.can_install() {
                                lines.push(
                                    "Press i to install Muesli's managed `muesli-nemo-asr` runner instead."
                                        .into(),
                                );
                            }
                        } else if offer.can_install() {
                            lines.push(
                                "On Linux, Muesli can create a local Python runtime for Parakeet and install a managed `muesli-nemo-asr` launcher for you."
                                    .into(),
                            );
                            if let Some(path) = offer.install_target.as_ref() {
                                lines.push(format!(
                                    "Press Enter to continue. Muesli will install the runner and point Runtime command at {}.",
                                    path.display()
                                ));
                            }
                        }
                        lines.push(
                            "This flow expects a Linux host with NVIDIA GPU support. If setup still fails, install your preferred runner manually and point Runtime command at it."
                                .into(),
                        );
                        lines.push("Press Esc to keep editing manually.".into());
                    }
                    NemoRepairIssue::ModelPath => {
                        lines.push(
                            "Muesli can help repair the missing Parakeet `.nemo` model file."
                                .into(),
                        );
                        lines.push(String::new());
                        if let Some(path) = offer.detected_path.as_ref() {
                            lines.push(format!("Detected model file at {}", path.display()));
                            lines.push("Press Enter to use this path now.".into());
                        } else if let Some(target_path) = offer.target_path.as_ref() {
                            lines.push(format!(
                                "Muesli can download the default Parakeet model to {}",
                                target_path.display()
                            ));
                            lines.push(
                                "Press Enter to continue. Muesli will download the `.nemo` checkpoint and update Model path."
                                    .into(),
                            );
                            lines.push(
                                "If `/opt/...` is not writable, Muesli will use a writable models folder beside your config."
                                    .into(),
                            );
                        }
                        lines.push("Press Esc to keep editing manually.".into());
                    }
                }
                ("Repair Parakeet setup".into(), lines)
            }
            RepairOffer::Ollama(offer) => {
                let mut lines = Vec::new();
                match offer.issue {
                    OllamaRepairIssue::Service => {
                        lines.push(
                            "Muesli can help repair the local Ollama service for summarization."
                                .into(),
                        );
                        lines.push(String::new());
                        if offer.can_start() {
                            lines.push(
                                "Press Enter to start Ollama locally and refresh validation. Muesli will try the bundled Ollama service binary first, then fall back to opening the app if needed."
                                    .into(),
                            );
                            if offer.can_install() {
                                lines.push(
                                    "Press i to install or refresh Ollama with Homebrew instead."
                                        .into(),
                                );
                            }
                        } else if offer.can_install() {
                            lines.push(
                                "Homebrew is available, so Muesli can install Ollama for you."
                                    .into(),
                            );
                            lines.push(
                                "Press Enter to continue. Muesli will try `brew install --cask ollama`, start the local service, and refresh validation."
                                    .into(),
                            );
                        }
                        lines.push(
                            "Muesli does not save a local command path for Ollama; it only checks the local API on 127.0.0.1:11434."
                                .into(),
                        );
                        lines.push("Press Esc to keep editing manually.".into());
                    }
                    OllamaRepairIssue::Model => {
                        lines.push(format!(
                            "Muesli can pull the local Ollama model `{}` for you.",
                            offer.model
                        ));
                        lines.push(String::new());
                        lines.push(
                            "Press Enter to pull the selected model through Ollama's local API and refresh validation."
                                .into(),
                        );
                        lines.push(
                            "This can take a few minutes and may download several gigabytes, depending on the model."
                                .into(),
                        );
                        lines.push("Press Esc to keep editing manually.".into());
                    }
                }
                ("Repair Ollama setup".into(), lines)
            }
        }
    }

    fn open_repair_prompt(&mut self) {
        let Some(issue) = self.repair_issue() else {
            return;
        };

        match issue {
            RepairIssue::Whisper(issue) => {
                let offer = match issue {
                    WhisperRepairIssue::RuntimeCommand => {
                        WhisperRemediationOffer::discover_runtime(&self.draft.transcription_command)
                    }
                    WhisperRepairIssue::ModelPath => WhisperRemediationOffer::discover_model(
                        &self.draft.transcription_model_path,
                        &self.draft.config_path(),
                        self.draft.transcription_preset,
                    ),
                };
                if offer.has_automatic_action() {
                    self.overlay = Some(SetupOverlay::RepairPrompt(RepairOffer::Whisper(offer)));
                } else {
                    self.overlay = Some(SetupOverlay::Message {
                        title: "Repair Whisper setup".into(),
                        lines: match issue {
                            WhisperRepairIssue::RuntimeCommand => vec![
                                "Muesli could not find an installed `whisper-cli` binary or a supported automatic installer on this machine.".into(),
                                String::new(),
                                "Install whisper.cpp manually, then point Runtime command at the resulting `whisper-cli` path.".into(),
                            ],
                            WhisperRepairIssue::ModelPath => vec![
                                "Muesli could not find an existing GGML Whisper model file or an automatic downloader on this machine.".into(),
                                String::new(),
                                "Download the selected model manually, then point Model path at the resulting `.bin` file.".into(),
                            ],
                        },
                    });
                }
            }
            RepairIssue::Nemo(issue) => {
                let offer = match issue {
                    NemoRepairIssue::RuntimeCommand => NemoRemediationOffer::discover_runtime(
                        &self.draft.transcription_command,
                        &self.draft.config_path(),
                    ),
                    NemoRepairIssue::ModelPath => NemoRemediationOffer::discover_model(
                        &self.draft.transcription_model_path,
                        &self.draft.config_path(),
                    ),
                };
                if offer.has_automatic_action() {
                    self.overlay = Some(SetupOverlay::RepairPrompt(RepairOffer::Nemo(offer)));
                } else {
                    self.overlay = Some(SetupOverlay::Message {
                        title: "Repair Parakeet setup".into(),
                        lines: match issue {
                            NemoRepairIssue::RuntimeCommand => vec![
                                "Muesli could not find an installed NeMo runner or a supported automatic Parakeet installer on this machine.".into(),
                                String::new(),
                                "Install or script a NeMo-compatible runner such as `nemo-asr`, then point Runtime command at it.".into(),
                            ],
                            NemoRepairIssue::ModelPath => vec![
                                "Muesli could not find an existing Parakeet `.nemo` model file or an automatic downloader on this machine.".into(),
                                String::new(),
                                "Download the Parakeet checkpoint manually, then point Model path at the resulting `.nemo` file.".into(),
                            ],
                        },
                    });
                }
            }
            RepairIssue::Ollama(issue) => {
                let offer = match issue {
                    OllamaRepairIssue::Service => {
                        OllamaRemediationOffer::discover_service(self.draft.current_ollama_model())
                    }
                    OllamaRepairIssue::Model => {
                        OllamaRemediationOffer::discover_model(self.draft.current_ollama_model())
                    }
                };
                if offer.has_automatic_action() {
                    self.overlay = Some(SetupOverlay::RepairPrompt(RepairOffer::Ollama(offer)));
                } else {
                    self.overlay = Some(SetupOverlay::Message {
                        title: "Repair Ollama setup".into(),
                        lines: vec![
                            "Muesli could not find a supported automatic Ollama repair path on this machine."
                                .into(),
                            String::new(),
                            "Install and start Ollama locally, then pull the selected model before re-running validation."
                                .into(),
                        ],
                    });
                }
            }
        }
    }

    fn start_whisper_install(&mut self, brew_path: PathBuf) {
        self.status_message =
            "Installing whisper.cpp with Homebrew. Muesli will update Runtime command if it succeeds."
                .into();
        self.overlay = Some(SetupOverlay::RunningRepair {
            title: "Repairing Whisper setup".into(),
            handle: tokio::spawn(async move { install_whisper_cpp_with_brew(brew_path).await }),
        });
    }

    fn start_nemo_install(
        &mut self,
        python_path: PathBuf,
        install_target: PathBuf,
        managed_root: PathBuf,
    ) {
        self.status_message =
            "Installing the managed Parakeet NeMo runner. Muesli will update Runtime command if it succeeds."
                .into();
        self.overlay = Some(SetupOverlay::RunningRepair {
            title: "Repairing Parakeet setup".into(),
            handle: tokio::spawn(async move {
                install_nemo_runner_with_python(python_path, install_target, managed_root).await
            }),
        });
    }

    fn start_whisper_model_download(
        &mut self,
        curl_path: PathBuf,
        download_url: &'static str,
        target_path: PathBuf,
    ) {
        self.status_message =
            "Downloading the selected Whisper model. Muesli will update Model path if it succeeds."
                .into();
        self.overlay = Some(SetupOverlay::RunningRepair {
            title: "Repairing Whisper setup".into(),
            handle: tokio::spawn(async move {
                download_whisper_model_with_curl(curl_path, download_url, target_path).await
            }),
        });
    }

    fn start_nemo_model_download(&mut self, curl_path: PathBuf, target_path: PathBuf) {
        self.status_message =
            "Downloading the default Parakeet model. Muesli will update Model path if it succeeds."
                .into();
        self.overlay = Some(SetupOverlay::RunningRepair {
            title: "Repairing Parakeet setup".into(),
            handle: tokio::spawn(async move {
                download_nemo_model_with_curl(curl_path, target_path).await
            }),
        });
    }

    fn start_ollama_install(&mut self, brew_path: PathBuf) {
        self.status_message =
            "Installing and launching Ollama. Muesli will refresh validation if it succeeds."
                .into();
        self.overlay = Some(SetupOverlay::RunningRepair {
            title: "Repairing Ollama setup".into(),
            handle: tokio::spawn(async move { install_ollama_with_brew(brew_path).await }),
        });
    }

    fn start_ollama_service(
        &mut self,
        binary_path: Option<PathBuf>,
        open_path: Option<PathBuf>,
        app_bundle_path: Option<PathBuf>,
    ) {
        self.status_message =
            "Starting Ollama locally. Muesli will refresh validation if it succeeds.".into();
        self.overlay = Some(SetupOverlay::RunningRepair {
            title: "Repairing Ollama setup".into(),
            handle: tokio::spawn(async move {
                start_ollama_service(binary_path, open_path, app_bundle_path).await
            }),
        });
    }

    fn start_ollama_model_pull(&mut self, model: String) {
        self.status_message = format!(
            "Pulling Ollama model `{model}` locally. Muesli will refresh validation if it succeeds."
        );
        self.overlay = Some(SetupOverlay::RunningRepair {
            title: "Repairing Ollama setup".into(),
            handle: tokio::spawn(async move { pull_ollama_model_task(model).await }),
        });
    }

    async fn poll_overlay_tasks(&mut self) {
        let is_finished = matches!(
            self.overlay.as_ref(),
            Some(SetupOverlay::RunningRepair { handle, .. }) if handle.is_finished()
        );
        if !is_finished {
            return;
        }

        let Some(SetupOverlay::RunningRepair { handle, .. }) = self.overlay.take() else {
            return;
        };
        match handle.await {
            Ok(RepairTaskResult::SetPath { field, path }) => {
                self.apply_repaired_path(field, path).await;
            }
            Ok(RepairTaskResult::Refresh { status_message }) => {
                self.apply_repair_refresh(status_message).await;
            }
            Ok(RepairTaskResult::Failure { title, detail }) => {
                self.status_message = "Automatic repair did not complete.".into();
                self.overlay = Some(SetupOverlay::Message {
                    title,
                    lines: detail.lines().map(|line| line.to_string()).collect(),
                });
            }
            Err(error) => {
                self.status_message = "Automatic repair failed unexpectedly.".into();
                self.overlay = Some(SetupOverlay::Message {
                    title: "Repair setup".into(),
                    lines: vec![error.to_string()],
                });
            }
        }
    }

    async fn apply_repaired_path(&mut self, field: RepairPathField, path: PathBuf) {
        self.overlay = None;
        let (step, description) = match field {
            RepairPathField::TranscriptionCommand => {
                self.draft.transcription_command = path.display().to_string();
                (
                    WizardStep::Transcription,
                    format!("Updated Runtime command to {}.", path.display()),
                )
            }
            RepairPathField::TranscriptionModelPath => {
                self.draft.transcription_model_path = path.display().to_string();
                (
                    WizardStep::Transcription,
                    format!("Updated Model path to {}.", path.display()),
                )
            }
        };
        self.invalidate_from(step);
        self.refresh_report().await;
        if let Some(report) = self.report.as_ref() {
            if self.step != WizardStep::Review {
                let validation = self.step_validation(self.step, report);
                self.step_validations.insert(self.step, validation);
            }
        }
        self.status_message = if self.step == WizardStep::Review {
            format!("{description} Review was refreshed.")
        } else {
            format!("{description} Review this step and press Enter to continue.")
        };
    }

    async fn apply_repair_refresh(&mut self, status_message: String) {
        self.overlay = None;
        let invalidate_from = match self.repair_issue() {
            Some(RepairIssue::Whisper(_)) => WizardStep::Transcription,
            Some(RepairIssue::Nemo(_)) => WizardStep::Transcription,
            Some(RepairIssue::Ollama(_)) => WizardStep::Providers,
            None => self.step,
        };
        self.invalidate_from(invalidate_from);
        self.refresh_report().await;
        if let Some(report) = self.report.as_ref() {
            if self.step != WizardStep::Review {
                let validation = self.step_validation(self.step, report);
                self.step_validations.insert(self.step, validation);
            }
        }
        self.status_message = status_message;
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
                    self.draft.current_summarization_label(),
                    self.draft.current_summarization_credential_hint()
                ),
                format!("Speaker labels: {}", self.draft.diarization_preset.label()),
            ],
            WizardStep::Notes => {
                if matches!(self.flow, SetupFlow::TemplateCreate) || self.draft.notes_enabled() {
                    vec![format!("Template: {}", self.draft.current_template_name())]
                } else {
                    vec!["Notes: transcript-only output".into()]
                }
            }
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

    fn selected_field_lines(&self, field: &FormField) -> Vec<Line<'static>> {
        let mut lines = vec![detail_kv_line("Field", field.label.clone())];
        match field.id {
            FieldId::ManagedPresets => {
                lines.push(detail_kv_line("Interaction", "automatic value"));
                lines.push(detail_text_line(
                    "This file lives beside Config path and updates automatically. You do not edit it directly here.",
                ));
            }
            field_id if self.is_text_editable(field_id) => {
                lines.push(detail_kv_line("Interaction", "text field"));
                lines.push(detail_text_line(
                    "Type into the highlighted value on the left. The terminal cursor shows the insert point. Backspace deletes, Ctrl+u clears, Ctrl+r resets, and Enter validates this step.",
                ));
            }
            FieldId::TranscriptionPreset
            | FieldId::SummarizationPreset
            | FieldId::OllamaModelPreset
            | FieldId::DiarizationPreset => {
                lines.push(detail_kv_line("Interaction", "choice"));
                lines.push(detail_text_line(
                    "Use Left or Right to move through the available options. Space also advances to the next option. Press Enter to validate this step.",
                ));
            }
            FieldId::TemplateMode => {
                lines.push(detail_kv_line("Interaction", "choice"));
                lines.push(detail_text_line(
                    "Use Left or Right to switch between Muesli's default note template and a custom template. Press Enter to validate this step.",
                ));
            }
            FieldId::TemplateInstructions | FieldId::TemplatePrompt => {
                lines.push(detail_kv_line("Interaction", "multi-line editor"));
                lines.push(detail_text_line(
                    "Press e to open the editor for this note text. The editor supports multiple lines and keeps the real terminal cursor visible.",
                ));
            }
            _ => {
                lines.push(detail_kv_line("Interaction", "toggle"));
                lines.push(detail_text_line(
                    "Press Space to switch this setting on or off, then press Enter to validate this step.",
                ));
            }
        }
        lines.push(Line::from(""));
        lines.push(detail_section_line("What This Controls"));
        lines.push(detail_text_line(field.help.clone()));
        match field.id {
            FieldId::TranscriptionPreset => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("When To Choose It"));
                lines.extend(
                    self.transcription_choice_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::SummarizationPreset => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("When To Choose It"));
                lines.extend(
                    self.summarization_choice_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::OllamaModelPreset | FieldId::OllamaCustomModel => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("When To Choose It"));
                lines.extend(
                    self.ollama_model_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::DiarizationPreset => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("When To Choose It"));
                lines.extend(
                    self.diarization_choice_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::TranscriptionCommand => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("Setup Hint"));
                lines.extend(
                    self.transcription_command_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::TranscriptionModelPath => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("Setup Hint"));
                lines.extend(
                    self.transcription_model_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::TemplateMode => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("When To Choose It"));
                lines.extend(
                    self.template_mode_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::TemplateInstructions => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("Setup Hint"));
                lines.extend(
                    self.template_instructions_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::TemplatePrompt => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("Setup Hint"));
                lines.extend(
                    self.template_prompt_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            FieldId::TranscriptionDevice => {
                lines.push(Line::from(""));
                lines.push(detail_section_line("Setup Hint"));
                lines.extend(
                    self.transcription_device_guidance()
                        .into_iter()
                        .map(detail_text_line),
                );
            }
            _ => {}
        }
        lines
    }

    fn transcription_choice_guidance(&self) -> Vec<String> {
        vec![
            "Whisper Large v3 Turbo: faster local transcription when you want lower latency and can accept a small quality tradeoff.".into(),
            "Whisper Large v3: recommended default for tougher audio, mixed accents, and sessions where accuracy matters more than speed.".into(),
            "Parakeet NeMo: best throughput on Linux with an NVIDIA GPU; this `parakeet-tdt-0.6b-v3` profile supports 25 European languages, not just English.".into(),
        ]
    }

    fn summarization_choice_guidance(&self) -> Vec<String> {
        vec![
            "Disabled: save the raw transcript only. No transcript leaves the machine for note generation.".into(),
            "Ollama (local): keep summarization on-device. This is more private, but slower and heavier than cloud providers, and it needs a local Ollama server plus a pulled model.".into(),
            "Cloud providers: send transcript text to the selected provider in exchange for easier setup and faster summaries.".into(),
        ]
    }

    fn ollama_model_guidance(&self) -> Vec<String> {
        vec![
            "Llama 3.2: balanced default for local meeting notes with good general instruction-following.".into(),
            "Llama 3.2 1B: lighter and easier on RAM, but noticeably weaker on longer or more nuanced transcripts.".into(),
            "Qwen 2.5: strong structured-output and multilingual option when you want local notes that still follow instructions closely.".into(),
            "Mistral: solid general-purpose local model if you prefer it or already have it pulled.".into(),
            "Custom: type any local Ollama model name that your machine already supports.".into(),
        ]
    }

    fn diarization_choice_guidance(&self) -> Vec<String> {
        vec![
            "Disabled: leave the transcript as-is with no speaker labels.".into(),
            "Pyannote sidecar: local post-call speaker labeling through an external executable that you install separately.".into(),
            "Deepgram (env): cloud speaker labeling. Audio leaves the machine for diarization.".into(),
        ]
    }

    fn template_mode_guidance(&self) -> Vec<String> {
        vec![
            "Use Muesli default template: keep the standard summary, decisions, and action-items tone with no extra setup.".into(),
            "Create custom template: keep Muesli's structured note schema, but tune the prompt and instructions for your workflow.".into(),
            "Existing custom template: preserve the template already configured on this machine unless you switch away.".into(),
        ]
    }

    fn template_instructions_guidance(&self) -> Vec<String> {
        vec![
            "This field tells the model what to emphasize inside Muesli's fixed note schema.".into(),
            "Good examples: ask for concise action items, stronger risk callouts, or more factual summaries.".into(),
        ]
    }

    fn template_prompt_guidance(&self) -> Vec<String> {
        vec![
            "This is the higher-level system prompt Muesli sends before the transcript.".into(),
            "Keep it focused on behavior and tone. Muesli still requires structured output with summary, decisions, and action items.".into(),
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
                "Use this profile on a Linux host with NVIDIA GPU support. If validation says the command is missing, press Shift+I to let Muesli install a managed runner or point Runtime command at your own wrapper.".into(),
            ],
        }
    }

    fn transcription_model_guidance(&self) -> Vec<String> {
        match self.draft.transcription_preset {
            TranscriptionPreset::WhisperTurbo => vec![
                "Setup hint: Whisper Large v3 Turbo expects a local GGML model file such as `ggml-large-v3-turbo.bin`.".into(),
                "If validation says the model path is missing, download the file and point Model path at it.".into(),
            ],
            TranscriptionPreset::WhisperHq => vec![
                "Setup hint: Whisper Large v3 expects a local GGML model file such as `ggml-large-v3.bin`.".into(),
                "Use this when you want the full `large-v3` checkpoint instead of the faster turbo variant.".into(),
            ],
            TranscriptionPreset::Parakeet => vec![
                "Setup hint: Parakeet expects a local `.nemo` model artifact or another file your NeMo runner knows how to load.".into(),
                "If validation says the model path is missing, press Shift+I to let Muesli download the default checkpoint or point this field at an existing local model.".into(),
            ],
        }
    }

    fn transcription_device_guidance(&self) -> Vec<String> {
        match self.draft.transcription_preset {
            TranscriptionPreset::WhisperTurbo | TranscriptionPreset::WhisperHq => vec![
                "Setup hint: on Apple Silicon, start with `metal` for whisper.cpp unless you know GPU support is unstable on this machine.".into(),
                "If your whisper.cpp build and local assets include Core ML support, prefer that path for better throughput; otherwise keep using Metal or fall back to `cpu`.".into(),
            ],
            TranscriptionPreset::Parakeet => vec![
                "Setup hint: Parakeet usually wants `cuda` on Linux with an NVIDIA GPU.".into(),
                "Use `cpu` only as a fallback when GPU acceleration is unavailable.".into(),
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
                    help: "This is the main Muesli config file for this machine. Setup writes the starter config here.".into(),
                },
                FormField {
                    id: FieldId::OutputRoot,
                    label: "Output root".into(),
                    value: self.draft.output_root.clone(),
                    help: "Muesli creates session folders directly inside this absolute parent directory.".into(),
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
                    help: "Choose the default speech-to-text engine. Whisper Large v3 Turbo favors speed, Whisper Large v3 favors accuracy, and Parakeet favors Linux + NVIDIA throughput.".into(),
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
                        value: self.draft.current_summarization_label(),
                        help: "Pick how Muesli should generate notes after transcription. Disabled keeps only the transcript, Ollama keeps summary generation local, and cloud providers send transcript text to that provider.".into(),
                    },
                    FormField {
                        id: FieldId::DiarizationPreset,
                        label: "Speaker labels".into(),
                        value: self.draft.diarization_preset.label().into(),
                        help: "Speaker labeling is optional. Pyannote sidecar is the local option and expects an external executable that Muesli does not bundle or install for you.".into(),
                    },
                ];
                if self
                    .draft
                    .current_summarization_selection()
                    .as_ref()
                    .is_some_and(|selection| selection.provider == ProviderKind::Ollama)
                {
                    fields.push(FormField {
                        id: FieldId::OllamaModelPreset,
                        label: "Local model".into(),
                        value: self.draft.ollama_model_preset.label().into(),
                        help: "Choose which local Ollama model should generate notes. Larger models are usually stronger but slower and heavier.".into(),
                    });
                    if self.draft.ollama_model_preset == OllamaModelPreset::Custom {
                        fields.push(FormField {
                            id: FieldId::OllamaCustomModel,
                            label: "Custom model name".into(),
                            value: self.draft.ollama_custom_model.clone(),
                            help: "Type the exact Ollama model tag to use locally, for example llama3.2 or qwen2.5.".into(),
                        });
                    }
                }
                if self.draft.diarization_preset == DiarizationPreset::LocalSidecar {
                    fields.push(FormField {
                        id: FieldId::DiarizationCommand,
                        label: "Sidecar command".into(),
                        value: self.draft.diarization_command.clone(),
                        help: "Point this at an already-installed Pyannote-compatible diarization executable. Muesli does not bundle or install the sidecar.".into(),
                    });
                    fields.push(FormField {
                        id: FieldId::DiarizationModelPath,
                        label: "Sidecar model path".into(),
                        value: self.draft.diarization_model_path.clone(),
                        help: "Optional local model folder or file for the sidecar. If you set it, Review checks that the path exists.".into(),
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
            WizardStep::Notes => {
                if matches!(self.flow, SetupFlow::TemplateCreate) {
                    vec![
                        FormField {
                            id: FieldId::TemplateName,
                            label: "Template name".into(),
                            value: self.draft.template_name.clone(),
                            help: "Friendly name shown in the dashboard notes picker.".into(),
                        },
                        FormField {
                            id: FieldId::TemplateInstructions,
                            label: "Instructions".into(),
                            value: summarize_multiline(&self.draft.template_instructions),
                            help: "What the note should emphasize inside Muesli's fixed summary schema. Press e to edit the full multi-line text.".into(),
                        },
                        FormField {
                            id: FieldId::TemplatePrompt,
                            label: "Prompt".into(),
                            value: summarize_multiline(&self.draft.template_prompt),
                            help: "Higher-level system prompt that shapes tone and behavior. Press e to edit the full multi-line text.".into(),
                        },
                    ]
                } else {
                    let mut fields = vec![FormField {
                        id: FieldId::TemplateMode,
                        label: "Template flow".into(),
                        value: self.draft.current_template_label(),
                        help: "Choose whether to keep Muesli's default note template or preserve/create a custom one for summaries.".into(),
                    }];
                    if self.draft.template_mode == TemplateMode::Custom {
                        fields.push(FormField {
                            id: FieldId::TemplateName,
                            label: "Template name".into(),
                            value: self.draft.template_name.clone(),
                            help: "Friendly name shown in the dashboard template picker and setup review.".into(),
                        });
                        fields.push(FormField {
                            id: FieldId::TemplateInstructions,
                            label: "Instructions".into(),
                            value: summarize_multiline(&self.draft.template_instructions),
                            help: "What the note should emphasize inside Muesli's fixed summary schema. Press e to edit the full multi-line text.".into(),
                        });
                        fields.push(FormField {
                            id: FieldId::TemplatePrompt,
                            label: "Prompt".into(),
                            value: summarize_multiline(&self.draft.template_prompt),
                            help: "Higher-level system prompt that shapes tone and behavior. Press e to edit the full multi-line text.".into(),
                        });
                    }
                    fields
                }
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
                    help: "Save this mix as the default preset so Muesli opens in a ready-to-run state.".into(),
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
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(SetupLoop::Cancelled);
        }

        if self.overlay.is_some() {
            return self.handle_overlay_key(key).await;
        }

        if key.code == KeyCode::Char('q') && self.current_text_mut().is_none() {
            return Ok(SetupLoop::Cancelled);
        }

        match key.code {
            KeyCode::Esc | KeyCode::BackTab => {
                if self.step == self.flow.visible_steps()[0] {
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
            KeyCode::Char(' ') => {
                if let Some(text) = self.current_text_mut() {
                    text.push(' ');
                    self.invalidate_from(self.step);
                } else {
                    self.adjust_current_field(1);
                }
            }
            KeyCode::Enter => {
                if self.step == WizardStep::Review {
                    if self.report.is_none() || self.report_stale {
                        self.refresh_report().await;
                    } else if self
                        .report
                        .as_ref()
                        .is_some_and(|report| report.overall != ReadinessLevel::Blocked)
                    {
                        let apply_result = match &self.flow {
                            SetupFlow::Full => self.draft.write_final_files().map(|()| None),
                            SetupFlow::TemplateCreate => {
                                self.draft.write_template_to_existing_config().map(Some)
                            }
                        };
                        match apply_result {
                            Ok(None) => {
                                self.apply_error = None;
                                self.status_message = format!(
                                    "Wrote starter config to {}",
                                    self.draft.config_path().display()
                                );
                                return Ok(SetupLoop::Completed(SetupOutcome {
                                    config_path: self.draft.config_path(),
                                    launch_dashboard: self.draft.launch_dashboard,
                                    template_id: None,
                                }));
                            }
                            Ok(Some(template_id)) => {
                                self.apply_error = None;
                                self.status_message = "Saved the new notes template.".into();
                                return Ok(SetupLoop::Completed(SetupOutcome {
                                    config_path: self.draft.config_path(),
                                    launch_dashboard: true,
                                    template_id: Some(template_id),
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
            KeyCode::Char('I') if self.repair_issue().is_some() => {
                self.open_repair_prompt();
            }
            KeyCode::Char('e') | KeyCode::Char('E') if self.current_field_supports_editor() => {
                self.open_text_editor();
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

    async fn handle_overlay_key(&mut self, key: KeyEvent) -> Result<SetupLoop> {
        match self.overlay.take() {
            Some(SetupOverlay::RepairPrompt(offer)) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.status_message = "Left automatic repair unchanged.".into();
                    Ok(SetupLoop::Continue)
                }
                KeyCode::Enter => {
                    match offer {
                        RepairOffer::Whisper(offer) => {
                            if let Some(path) = offer.detected_path {
                                match offer.issue {
                                    WhisperRepairIssue::RuntimeCommand => {
                                        self.apply_repaired_path(
                                            RepairPathField::TranscriptionCommand,
                                            path,
                                        )
                                        .await;
                                    }
                                    WhisperRepairIssue::ModelPath => {
                                        self.apply_repaired_path(
                                            RepairPathField::TranscriptionModelPath,
                                            path,
                                        )
                                        .await;
                                    }
                                }
                            } else if let Some(brew_path) = offer.brew_path {
                                self.start_whisper_install(brew_path);
                            } else if let (Some(curl_path), Some(download_url), Some(target_path)) =
                                (offer.curl_path, offer.download_url, offer.target_path)
                            {
                                self.start_whisper_model_download(
                                    curl_path,
                                    download_url,
                                    target_path,
                                );
                            }
                        }
                        RepairOffer::Nemo(offer) => {
                            if let Some(path) = offer.detected_path {
                                match offer.issue {
                                    NemoRepairIssue::RuntimeCommand => {
                                        self.apply_repaired_path(
                                            RepairPathField::TranscriptionCommand,
                                            path,
                                        )
                                        .await;
                                    }
                                    NemoRepairIssue::ModelPath => {
                                        self.apply_repaired_path(
                                            RepairPathField::TranscriptionModelPath,
                                            path,
                                        )
                                        .await;
                                    }
                                }
                            } else if let (
                                Some(python_path),
                                Some(install_target),
                                Some(managed_root),
                            ) =
                                (offer.python_path, offer.install_target, offer.managed_root)
                            {
                                self.start_nemo_install(python_path, install_target, managed_root);
                            } else if let (Some(curl_path), Some(target_path)) =
                                (offer.curl_path, offer.target_path)
                            {
                                self.start_nemo_model_download(curl_path, target_path);
                            }
                        }
                        RepairOffer::Ollama(offer) => match offer.issue {
                            OllamaRepairIssue::Service => {
                                if offer.can_start() {
                                    self.start_ollama_service(
                                        offer.binary_path,
                                        offer.open_path,
                                        offer.app_bundle_path,
                                    );
                                } else if let Some(brew_path) = offer.brew_path {
                                    self.start_ollama_install(brew_path);
                                }
                            }
                            OllamaRepairIssue::Model => {
                                self.start_ollama_model_pull(offer.model);
                            }
                        },
                    }
                    Ok(SetupLoop::Continue)
                }
                KeyCode::Char('i') | KeyCode::Char('I')
                    if match &offer {
                        RepairOffer::Whisper(offer) => offer.can_install() || offer.can_download(),
                        RepairOffer::Nemo(offer) => offer.can_install() || offer.can_download(),
                        RepairOffer::Ollama(offer) => offer.can_install() || offer.can_start(),
                    } =>
                {
                    match offer {
                        RepairOffer::Whisper(offer) => {
                            if let Some(brew_path) = offer.brew_path {
                                self.start_whisper_install(brew_path);
                            } else if let (Some(curl_path), Some(download_url), Some(target_path)) =
                                (offer.curl_path, offer.download_url, offer.target_path)
                            {
                                self.start_whisper_model_download(
                                    curl_path,
                                    download_url,
                                    target_path,
                                );
                            }
                        }
                        RepairOffer::Nemo(offer) => {
                            if let (Some(python_path), Some(install_target), Some(managed_root)) =
                                (offer.python_path, offer.install_target, offer.managed_root)
                            {
                                self.start_nemo_install(python_path, install_target, managed_root);
                            } else if let (Some(curl_path), Some(target_path)) =
                                (offer.curl_path, offer.target_path)
                            {
                                self.start_nemo_model_download(curl_path, target_path);
                            }
                        }
                        RepairOffer::Ollama(offer) => {
                            if let Some(brew_path) = offer.brew_path {
                                self.start_ollama_install(brew_path);
                            } else if offer.can_start() {
                                self.start_ollama_service(
                                    offer.binary_path,
                                    offer.open_path,
                                    offer.app_bundle_path,
                                );
                            }
                        }
                    }
                    Ok(SetupLoop::Continue)
                }
                _ => {
                    self.overlay = Some(SetupOverlay::RepairPrompt(offer));
                    Ok(SetupLoop::Continue)
                }
            },
            Some(SetupOverlay::RunningRepair { title, handle }) => {
                self.overlay = Some(SetupOverlay::RunningRepair { title, handle });
                Ok(SetupLoop::Continue)
            }
            Some(SetupOverlay::TextEditor(mut editor)) => match key.code {
                KeyCode::Esc => Ok(SetupLoop::Continue),
                KeyCode::Enter => {
                    editor.text.push('\n');
                    self.overlay = Some(SetupOverlay::TextEditor(editor));
                    Ok(SetupLoop::Continue)
                }
                KeyCode::Backspace => {
                    editor.text.pop();
                    self.overlay = Some(SetupOverlay::TextEditor(editor));
                    Ok(SetupLoop::Continue)
                }
                KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    editor.text.clear();
                    self.overlay = Some(SetupOverlay::TextEditor(editor));
                    Ok(SetupLoop::Continue)
                }
                KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    editor.text = editor.default_text.clone();
                    self.overlay = Some(SetupOverlay::TextEditor(editor));
                    Ok(SetupLoop::Continue)
                }
                KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.apply_text_editor(editor);
                    Ok(SetupLoop::Continue)
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    editor.text.push(c);
                    self.overlay = Some(SetupOverlay::TextEditor(editor));
                    Ok(SetupLoop::Continue)
                }
                _ => {
                    self.overlay = Some(SetupOverlay::TextEditor(editor));
                    Ok(SetupLoop::Continue)
                }
            },
            Some(SetupOverlay::Message { title, lines }) => match key.code {
                KeyCode::Enter | KeyCode::Esc | KeyCode::Char('q') => Ok(SetupLoop::Continue),
                _ => {
                    self.overlay = Some(SetupOverlay::Message { title, lines });
                    Ok(SetupLoop::Continue)
                }
            },
            None => Ok(SetupLoop::Continue),
        }
    }

    fn move_step(&mut self, delta: isize) {
        let steps = self.flow.visible_steps();
        let current_index = steps
            .iter()
            .position(|step| *step == self.step)
            .expect("step index");
        let mut next_index = current_index as isize;
        loop {
            let candidate = (next_index + delta).clamp(0, steps.len() as isize - 1) as usize;
            next_index = candidate as isize;
            let step = steps[candidate];
            if self.step_enabled(step) || candidate == 0 || candidate == steps.len() - 1 {
                self.step = step;
                break;
            }
        }
        self.field_index = 0;
        self.clamp_field_index();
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
            FieldId::OllamaModelPreset => {
                self.draft.cycle_ollama_model_preset(direction);
            }
            FieldId::DiarizationPreset => {
                self.draft.diarization_preset = if direction >= 0 {
                    self.draft.diarization_preset.next()
                } else {
                    self.draft.diarization_preset.previous()
                };
            }
            FieldId::TemplateMode => {
                self.draft.cycle_template_mode(direction);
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
        self.clamp_field_index();
    }

    fn current_text_mut(&mut self) -> Option<&mut String> {
        match self.current_field_id()? {
            FieldId::ConfigPath => Some(&mut self.draft.config_path),
            FieldId::OutputRoot => Some(&mut self.draft.output_root),
            FieldId::TranscriptionCommand => Some(&mut self.draft.transcription_command),
            FieldId::TranscriptionModelPath => Some(&mut self.draft.transcription_model_path),
            FieldId::TranscriptionDevice => Some(&mut self.draft.transcription_device),
            FieldId::OllamaCustomModel => Some(&mut self.draft.ollama_custom_model),
            FieldId::DiarizationCommand => Some(&mut self.draft.diarization_command),
            FieldId::DiarizationModelPath => Some(&mut self.draft.diarization_model_path),
            FieldId::DiarizationDevice => Some(&mut self.draft.diarization_device),
            FieldId::TemplateName => Some(&mut self.draft.template_name),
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
            FieldId::OllamaCustomModel => {
                self.draft.ollama_custom_model = OLLAMA_SUMMARY_MODEL.into();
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
            FieldId::TemplateName => {
                self.draft.template_name = DEFAULT_TEMPLATE_NAME.into();
            }
            FieldId::PresetName => {
                self.draft.preset_name = DEFAULT_PRESET_NAME.into();
            }
            _ => return,
        }
        self.invalidate_from(self.step);
    }

    fn open_text_editor(&mut self) {
        let Some(field_id) = self.current_field_id() else {
            return;
        };
        let editor = match field_id {
            FieldId::TemplateInstructions => Some(TextEditorState::new(
                TextEditorTarget::TemplateInstructions,
                "Edit Note Instructions",
                vec![
                    "This text tells Muesli what to emphasize inside the summary, decisions, and action-items structure."
                        .into(),
                    "Press Ctrl+S to save or Esc to cancel.".into(),
                ],
                self.draft.template_instructions.clone(),
                DEFAULT_TEMPLATE_OUTPUT_INSTRUCTIONS,
            )),
            FieldId::TemplatePrompt => Some(TextEditorState::new(
                TextEditorTarget::TemplatePrompt,
                "Edit Note Prompt",
                vec![
                    "This is the higher-level system prompt sent before the transcript.".into(),
                    "Press Ctrl+S to save or Esc to cancel.".into(),
                ],
                self.draft.template_prompt.clone(),
                DEFAULT_TEMPLATE_SYSTEM_PROMPT,
            )),
            _ => None,
        };
        if let Some(editor) = editor {
            self.overlay = Some(SetupOverlay::TextEditor(editor));
        }
    }

    fn apply_text_editor(&mut self, editor: TextEditorState) {
        match editor.target {
            TextEditorTarget::TemplateInstructions => {
                self.draft.template_instructions = editor.text;
            }
            TextEditorTarget::TemplatePrompt => {
                self.draft.template_prompt = editor.text;
            }
        }
        self.invalidate_from(WizardStep::Notes);
        self.overlay = None;
        self.status_message = "Updated note template text. Press Enter to validate Notes.".into();
    }

    async fn collect_readiness_report(&self) -> Result<SetupReadinessReport> {
        match self.flow {
            SetupFlow::Full => collect_draft_readiness(&self.draft).await,
            SetupFlow::TemplateCreate => collect_template_draft_readiness(&self.draft).await,
        }
    }

    async fn refresh_report(&mut self) {
        self.status_message = "Running readiness checks against the draft setup...".into();
        self.apply_error = None;
        self.report = Some(match self.collect_readiness_report().await {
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
                        self.flow.review_ready_status().into()
                    } else {
                        "This step validated successfully.".into()
                    }
                }
                ReadinessLevel::Warning => {
                    if self.step == WizardStep::Review {
                        self.flow.review_warning_status().into()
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
            "Muesli will write the starter config here.",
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
        "Muesli creates session folders directly inside this directory.",
    ));

    if draft
        .current_summarization_selection()
        .as_ref()
        .is_some_and(|selection| selection.provider == ProviderKind::Ollama)
        && draft.current_ollama_model().trim().is_empty()
    {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Blocked,
            label: "Summarization profile".into(),
            detail: "ollama local model name is empty".into(),
            next_action: Some(
                "choose a curated Ollama model or type a custom local model name".into(),
            ),
        });
    }

    if draft.notes_enabled() && draft.template_mode == TemplateMode::Custom {
        if non_empty(&draft.template_name).is_none() {
            checks.push(ReadinessCheck {
                level: ReadinessLevel::Blocked,
                label: "Template".into(),
                detail: "custom template name is empty".into(),
                next_action: Some("give the custom template a short descriptive name".into()),
            });
        }
        if non_empty(&draft.template_instructions).is_none() {
            checks.push(ReadinessCheck {
                level: ReadinessLevel::Blocked,
                label: "Template".into(),
                detail: "custom template instructions are empty".into(),
                next_action: Some(
                    "describe what the note should emphasize before continuing".into(),
                ),
            });
        }
        if non_empty(&draft.template_prompt).is_none() {
            checks.push(ReadinessCheck {
                level: ReadinessLevel::Blocked,
                label: "Template".into(),
                detail: "custom template prompt is empty".into(),
                next_action: Some(
                    "add a system prompt or switch back to the Muesli default template".into(),
                ),
            });
        }
    }

    let temp_dir = std::env::temp_dir().join(format!("muesli-setup-review-{}", Uuid::new_v4()));
    fs::create_dir_all(&temp_dir).context("failed to create setup review tempdir")?;
    let temp_output_root = temp_dir.join("output");
    let temp_config_path = temp_dir.join("config.toml");
    let temp_config = draft.build_app_config(
        temp_output_root,
        PathBuf::from(".muesli/index.db"),
        PathBuf::from(".muesli/daemon.sock"),
    );
    if let Some(document) = draft.build_presets_document() {
        write_presets_document(managed_presets_path(&temp_config_path), &document)?;
    }
    write_config_document(&temp_config_path, &temp_config)?;

    let service = DaemonService::from_config_path(&temp_config_path)?;
    let options = service.setup_options_snapshot_with_smoke_tests().await?;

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

async fn collect_template_draft_readiness(draft: &SetupDraft) -> Result<SetupReadinessReport> {
    let config_path = draft.config_path();
    let mut checks = vec![path_check(
        "Config path",
        &config_path,
        "Muesli will update the current config here.",
    )];

    if non_empty(&draft.template_name).is_none() {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Blocked,
            label: "Template".into(),
            detail: "custom template name is empty".into(),
            next_action: Some("give the custom template a short descriptive name".into()),
        });
    }
    if non_empty(&draft.template_instructions).is_none() {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Blocked,
            label: "Template".into(),
            detail: "custom template instructions are empty".into(),
            next_action: Some("describe what the note should emphasize before continuing".into()),
        });
    }
    if non_empty(&draft.template_prompt).is_none() {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Blocked,
            label: "Template".into(),
            detail: "custom template prompt is empty".into(),
            next_action: Some("add a system prompt for the new template".into()),
        });
    }

    let config = AppConfig::load_from_path(&config_path)
        .with_context(|| format!("failed to load existing config {}", config_path.display()))?;
    let mut updated = config.clone();
    let mut template = draft.current_template();
    let template_id = unique_template_id(
        crate::slugify(draft.current_template_name().trim()),
        updated.templates.keys().map(String::as_str),
    );
    template.id = template_id.clone();
    updated.templates.insert(template_id.clone(), template);
    updated.default_template = template_id.clone();
    updated.validate()?;

    checks.push(ReadinessCheck {
        level: ReadinessLevel::Ready,
        label: "Template".into(),
        detail: format!(
            "will save `{}` and arm it as the default notes template",
            draft.current_template_name()
        ),
        next_action: None,
    });

    Ok(report_from_checks(
        config_path,
        draft.managed_presets_path(),
        Some(config.output_root),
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
            "Muesli creates session folders directly inside this directory.",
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
            "System audio permission",
            probe.system_audio_access,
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
    if let Some(profile_id) = setup.summarization_profile_id.as_ref() {
        checks.push(verification_check_for_selection(
            "Summarization profile",
            options.summarization_profiles.get(profile_id),
            verification_for(options, SelectionKind::SummarizationProfile, profile_id),
            false,
        ));
    } else {
        checks.push(ReadinessCheck {
            level: ReadinessLevel::Ready,
            label: "Summarization profile".into(),
            detail: "disabled; Muesli will save the raw transcript only".into(),
            next_action: None,
        });
    }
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
            detail: "disabled; no speaker labels will be added".into(),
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

fn unique_template_id<'a>(base: String, existing_ids: impl IntoIterator<Item = &'a str>) -> String {
    let existing_ids = existing_ids.into_iter().collect::<BTreeSet<_>>();
    let base = if base.is_empty() {
        DEFAULT_CUSTOM_TEMPLATE_ID.into()
    } else {
        base
    };
    if !existing_ids.contains(base.as_str()) {
        return base;
    }

    let mut counter = 2_u32;
    loop {
        let candidate = format!("{base}-{counter}");
        if !existing_ids.contains(candidate.as_str()) {
            return candidate;
        }
        counter += 1;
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
                "Use a Linux host with NVIDIA GPU support, then install a NeMo/Parakeet runner such as `nemo-asr` or press Shift+I to let setup install Muesli's managed runner.".into()
            } else if mentions_model_path {
                "Download the local `.nemo` model artifact for Parakeet or press Shift+I to let setup fetch the default checkpoint, then point Model path at it."
                    .into()
            } else if mentions_nvidia {
                "Use this profile on a Linux host with working NVIDIA GPU tooling, or switch to a Whisper profile for CPU or macOS use.".into()
            } else {
                "Configure the NeMo/Parakeet runtime command, local model path, and NVIDIA GPU environment, then re-run validation.".into()
            }
        }
        ProviderKind::LocalSidecar => {
            if mentions_runtime_command || detail.is_some_and(|detail| detail.contains("command")) {
                "Install or point to a Pyannote-compatible sidecar executable, then update Sidecar command. If you do not want local speaker labels, disable speaker labels instead.".into()
            } else if mentions_model_path {
                "Point Sidecar model path at an existing model folder or clear the field if your sidecar does not need one.".into()
            } else {
                "Install/configure the Pyannote sidecar executable or disable speaker labels, then re-run validation.".into()
            }
        }
        ProviderKind::OpenAi | ProviderKind::Anthropic | ProviderKind::Google => {
            if let CredentialReference::Environment { variable } = &selection.credential {
                format!(
                    "Export {variable} in the shell that launches `muesli`, or switch to a provider option with different credentials."
                )
            } else {
                "Fix the configured API credential for this provider, then re-run validation."
                    .into()
            }
        }
        ProviderKind::Deepgram => {
            if let CredentialReference::Environment { variable } = &selection.credential {
                format!(
                    "Export {variable} in the shell that launches `muesli`, or disable this optional backend."
                )
            } else if warning_only {
                "Fix the Deepgram credential or disable speaker labels, then re-run validation."
                    .into()
            } else {
                "Fix the Deepgram credential, then re-run validation.".into()
            }
        }
        ProviderKind::Ollama => {
            if detail.is_some_and(|detail| {
                detail.contains("requested model was not found")
                    || detail.contains("not available locally")
            }) {
                "Start Ollama locally if needed, then pull the selected local model and re-run validation.".into()
            } else {
                "Start Ollama locally by opening the app once or running `ollama serve`, make sure it is reachable on 127.0.0.1:11434, and then re-run validation.".into()
            }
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
        WizardStep::Notes => matches!(label, "Template"),
        WizardStep::Capture => matches!(
            label,
            "Capture sources"
                | "Capture helper"
                | "System audio permission"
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
                            "{detail}; Muesli will create missing folders beneath {}",
                            anchor.display()
                        );
                    }
                    (ReadinessLevel::Ready, None)
                }
                Err(_) => (
                    ReadinessLevel::Warning,
                    Some("confirm that Muesli can read and write beneath this directory".into()),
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
        id: DEFAULT_TEMPLATE_ID.into(),
        name: DEFAULT_TEMPLATE_NAME.into(),
        system_prompt: DEFAULT_TEMPLATE_SYSTEM_PROMPT.into(),
        output_instructions: DEFAULT_TEMPLATE_OUTPUT_INSTRUCTIONS.into(),
    }
}

fn centered_rect(area: Rect, width_percent: u16, height_percent: u16) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - height_percent) / 2),
            Constraint::Percentage(height_percent),
            Constraint::Percentage((100 - height_percent) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - width_percent) / 2),
            Constraint::Percentage(width_percent),
            Constraint::Percentage((100 - width_percent) / 2),
        ])
        .split(vertical[1])[1]
}

fn detail_section_line(title: &'static str) -> Line<'static> {
    Line::from(Span::styled(
        title,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    ))
}

fn detail_kv_line(label: &'static str, value: impl Into<String>) -> Line<'static> {
    Line::from(vec![
        Span::styled(
            format!("{label}: "),
            Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(value.into(), Style::default().fg(Color::White)),
    ])
}

fn detail_text_line(text: impl Into<String>) -> Line<'static> {
    Line::from(Span::styled(text.into(), Style::default().fg(Color::White)))
}

fn summarize_multiline(text: &str) -> String {
    let compact = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if compact.is_empty() {
        "(empty)".into()
    } else if compact.chars().count() > 56 {
        format!("{}...", compact.chars().take(53).collect::<String>())
    } else {
        compact
    }
}

fn repair_issue_matches_check(issue: Option<RepairIssue>, label: &str, detail: &str) -> bool {
    match issue {
        Some(RepairIssue::Whisper(WhisperRepairIssue::RuntimeCommand)) => {
            label == "Transcription profile" && detail.contains("runtime command")
        }
        Some(RepairIssue::Whisper(WhisperRepairIssue::ModelPath)) => {
            label == "Transcription profile"
                && (detail.contains("model path") || detail.contains("model_path"))
        }
        Some(RepairIssue::Nemo(NemoRepairIssue::RuntimeCommand)) => {
            label == "Transcription profile" && detail.contains("runtime command")
        }
        Some(RepairIssue::Nemo(NemoRepairIssue::ModelPath)) => {
            label == "Transcription profile"
                && (detail.contains("model path") || detail.contains("model_path"))
        }
        Some(RepairIssue::Ollama(OllamaRepairIssue::Service)) => {
            label == "Summarization profile"
                && !detail.contains("requested model was not found")
                && !detail.contains("not available locally")
        }
        Some(RepairIssue::Ollama(OllamaRepairIssue::Model)) => {
            label == "Summarization profile"
                && (detail.contains("requested model was not found")
                    || detail.contains("not available locally"))
        }
        None => false,
    }
}

fn repair_shortcut_message(issue: Option<RepairIssue>) -> &'static str {
    match issue {
        Some(RepairIssue::Whisper(WhisperRepairIssue::RuntimeCommand)) => {
            "Shortcut: press Shift+I to let Muesli find or install whisper.cpp for this profile."
        }
        Some(RepairIssue::Whisper(WhisperRepairIssue::ModelPath)) => {
            "Shortcut: press Shift+I to let Muesli find or download the selected Whisper model."
        }
        Some(RepairIssue::Nemo(NemoRepairIssue::RuntimeCommand)) => {
            "Shortcut: press Shift+I to let Muesli find or install the managed Parakeet runner."
        }
        Some(RepairIssue::Nemo(NemoRepairIssue::ModelPath)) => {
            "Shortcut: press Shift+I to let Muesli find or download the selected Parakeet model."
        }
        Some(RepairIssue::Ollama(OllamaRepairIssue::Service)) => {
            "Shortcut: press Shift+I to let Muesli install or start Ollama locally."
        }
        Some(RepairIssue::Ollama(OllamaRepairIssue::Model)) => {
            "Shortcut: press Shift+I to let Muesli pull the selected Ollama model."
        }
        None => "",
    }
}

fn display_width(value: &str) -> u16 {
    value.chars().count().min(u16::MAX as usize) as u16
}

fn repair_spinner(tick: usize) -> &'static str {
    const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
    FRAMES[tick % FRAMES.len()]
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
        ProviderKind::OpenAi => "openai",
        ProviderKind::Deepgram => "deepgram",
        ProviderKind::Google => "google/gemini",
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::Ollama => "ollama",
        ProviderKind::LocalSidecar => "pyannote-sidecar",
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

fn find_executable_on_path(program: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|value| {
        std::env::split_paths(&value)
            .map(|path| path.join(program))
            .find(|candidate| candidate.exists())
    })
}

fn discover_open_command() -> Option<PathBuf> {
    find_executable_on_path("open").or_else(|| {
        let path = PathBuf::from("/usr/bin/open");
        path.exists().then_some(path)
    })
}

fn discover_ollama_app_bundle() -> Option<PathBuf> {
    let mut candidates = vec![PathBuf::from("/Applications/Ollama.app")];
    if let Some(home) = dirs_home_dir() {
        candidates.push(home.join("Applications/Ollama.app"));
    }
    candidates.into_iter().find(|candidate| candidate.exists())
}

fn discover_ollama_binary() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(path_candidate) = find_executable_on_path("ollama") {
        push_unique_path(&mut candidates, path_candidate);
    }
    for candidate in [
        PathBuf::from("/opt/homebrew/bin/ollama"),
        PathBuf::from("/usr/local/bin/ollama"),
        PathBuf::from("/Applications/Ollama.app/Contents/Resources/ollama"),
    ] {
        if candidate.exists() {
            push_unique_path(&mut candidates, candidate);
        }
    }
    if let Some(home) = dirs_home_dir() {
        for candidate in [home.join("Applications/Ollama.app/Contents/Resources/ollama")] {
            if candidate.exists() {
                push_unique_path(&mut candidates, candidate);
            }
        }
    }
    candidates.into_iter().next()
}

fn discover_python_interpreter() -> Option<PathBuf> {
    find_executable_on_path("python3")
        .or_else(|| find_executable_on_path("python"))
        .or_else(|| {
            let path = PathBuf::from("/usr/bin/python3");
            path.exists().then_some(path)
        })
}

fn managed_nemo_runtime_root(config_path: &Path) -> PathBuf {
    if let Some(config_dir) = config_path.parent() {
        return config_dir.join("runtime").join("parakeet-nemo");
    }
    PathBuf::from("runtime/parakeet-nemo")
}

fn preferred_nemo_launcher_target(current_command: &str, config_path: &Path) -> PathBuf {
    let trimmed = current_command.trim();
    if !trimmed.is_empty() {
        let current = PathBuf::from(trimmed);
        if current.exists()
            || (!current.starts_with("/usr/local/bin")
                && !current.starts_with("/usr/bin")
                && path_parent_is_creatable(&current))
        {
            return current;
        }
    }

    if let Some(config_dir) = config_path.parent() {
        return config_dir.join("bin").join("muesli-nemo-asr");
    }

    dirs_home_dir()
        .map(|home| home.join(".local/bin/muesli-nemo-asr"))
        .unwrap_or_else(|| PathBuf::from("muesli-nemo-asr"))
}

fn discover_nemo_runner_candidates(current_command: &str, config_path: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let trimmed = current_command.trim();
    if !trimmed.is_empty() {
        let current = PathBuf::from(trimmed);
        if current.exists() {
            push_unique_path(&mut candidates, current);
        } else if current.components().count() == 1 {
            if let Some(path_candidate) = find_executable_on_path(trimmed) {
                push_unique_path(&mut candidates, path_candidate);
            }
        }
    }

    for program in ["muesli-nemo-asr", "nemo-asr"] {
        if let Some(path_candidate) = find_executable_on_path(program) {
            push_unique_path(&mut candidates, path_candidate);
        }
    }

    if let Some(config_dir) = config_path.parent() {
        let managed = config_dir.join("bin").join("muesli-nemo-asr");
        if managed.exists() {
            push_unique_path(&mut candidates, managed);
        }
    }

    if let Some(home) = dirs_home_dir() {
        for candidate in [
            home.join(".local/bin/muesli-nemo-asr"),
            home.join(".local/bin/nemo-asr"),
        ] {
            if candidate.exists() {
                push_unique_path(&mut candidates, candidate);
            }
        }
    }

    for candidate in [
        PathBuf::from("/usr/local/bin/nemo-asr"),
        PathBuf::from("/usr/bin/nemo-asr"),
    ] {
        if candidate.exists() {
            push_unique_path(&mut candidates, candidate);
        }
    }

    candidates
}

fn whisper_model_download_url(preset: TranscriptionPreset) -> Option<&'static str> {
    match preset {
        TranscriptionPreset::WhisperTurbo => Some(
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin",
        ),
        TranscriptionPreset::WhisperHq => {
            Some("https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3.bin")
        }
        TranscriptionPreset::Parakeet => None,
    }
}

fn parakeet_model_download_url() -> &'static str {
    "https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/resolve/main/parakeet-tdt-0.6b-v3.nemo?download=true"
}

fn preferred_transcription_model_target(
    current_model_path: &str,
    config_path: &Path,
    preset: TranscriptionPreset,
) -> PathBuf {
    preferred_whisper_model_target(current_model_path, config_path, preset)
}

fn discover_transcription_model_candidates(
    current_model_path: &str,
    config_path: &Path,
    preset: TranscriptionPreset,
    preferred_target: &Path,
) -> Vec<PathBuf> {
    discover_whisper_model_candidates(current_model_path, config_path, preset, preferred_target)
}

fn preferred_whisper_model_target(
    current_model_path: &str,
    config_path: &Path,
    preset: TranscriptionPreset,
) -> PathBuf {
    let trimmed = current_model_path.trim();
    if !trimmed.is_empty() {
        let current = PathBuf::from(trimmed);
        if current.exists()
            || (!current.starts_with("/opt/muesli/models") && path_parent_is_creatable(&current))
        {
            return current;
        }
    }

    let file_name = whisper_model_filename(preset);
    if let Some(config_dir) = config_path.parent() {
        return config_dir.join("models").join(file_name);
    }

    PathBuf::from(file_name)
}

fn discover_whisper_model_candidates(
    current_model_path: &str,
    config_path: &Path,
    preset: TranscriptionPreset,
    preferred_target: &Path,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let trimmed = current_model_path.trim();
    if !trimmed.is_empty() {
        let current = PathBuf::from(trimmed);
        if current.exists() {
            push_unique_path(&mut candidates, current);
        }
    }

    if preferred_target.exists() {
        push_unique_path(&mut candidates, preferred_target.to_path_buf());
    }

    let file_name = whisper_model_filename(preset);
    let common_candidates = [
        PathBuf::from("/opt/muesli/models").join(file_name),
        AppConfig::default_config_path()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("models")
            .join(file_name),
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("models")
            .join(file_name),
        dirs_home_dir()
            .map(|home| home.join("models").join(file_name))
            .unwrap_or_else(|| PathBuf::from(file_name)),
        dirs_home_dir()
            .map(|home| home.join("whisper.cpp/models").join(file_name))
            .unwrap_or_else(|| PathBuf::from(file_name)),
    ];
    for candidate in common_candidates {
        if candidate.exists() {
            push_unique_path(&mut candidates, candidate);
        }
    }

    if let Some(config_dir) = config_path.parent() {
        let sibling = config_dir.join("models").join(file_name);
        if sibling.exists() {
            push_unique_path(&mut candidates, sibling);
        }
    }

    candidates
}

fn whisper_model_filename(preset: TranscriptionPreset) -> &'static str {
    match preset {
        TranscriptionPreset::WhisperTurbo => "ggml-large-v3-turbo.bin",
        TranscriptionPreset::WhisperHq => "ggml-large-v3.bin",
        TranscriptionPreset::Parakeet => "parakeet-tdt-0.6b-v3.nemo",
    }
}

fn dirs_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn path_parent_is_creatable(path: &Path) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    let anchor = if parent.exists() {
        Some(parent)
    } else {
        parent.ancestors().find(|candidate| candidate.exists())
    };
    let Some(anchor) = anchor else {
        return false;
    };
    std::fs::metadata(anchor)
        .map(|metadata| metadata.is_dir() && !metadata.permissions().readonly())
        .unwrap_or(false)
}

fn discover_whisper_cli_candidates(
    current_command: &str,
    brew_path: Option<&Path>,
) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    let trimmed = current_command.trim();
    if !trimmed.is_empty() {
        let current = PathBuf::from(trimmed);
        if current.exists() {
            push_unique_path(&mut candidates, current);
        }
    }

    if let Some(path_candidate) = find_executable_on_path("whisper-cli") {
        push_unique_path(&mut candidates, path_candidate);
    }
    for candidate in [
        PathBuf::from("/opt/homebrew/bin/whisper-cli"),
        PathBuf::from("/usr/local/bin/whisper-cli"),
    ] {
        if candidate.exists() {
            push_unique_path(&mut candidates, candidate);
        }
    }

    if let Some(brew) = brew_path {
        if let Some(prefix) = brew_formula_prefix(brew, "whisper-cpp") {
            let candidate = prefix.join("bin/whisper-cli");
            if candidate.exists() {
                push_unique_path(&mut candidates, candidate);
            }
        }
    }

    candidates
}

fn push_unique_path(paths: &mut Vec<PathBuf>, candidate: PathBuf) {
    if !paths.iter().any(|existing| existing == &candidate) {
        paths.push(candidate);
    }
}

fn brew_formula_prefix(brew_path: &Path, formula: &str) -> Option<PathBuf> {
    let output = ProcessCommand::new(brew_path)
        .arg("--prefix")
        .arg(formula)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let prefix = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!prefix.is_empty()).then(|| PathBuf::from(prefix))
}

fn managed_nemo_runner_source() -> &'static str {
    include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/parakeet_nemo_runner.py"
    ))
}

fn sh_quote_path(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\"'\"'"))
}

fn set_executable_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions)?;
    }
    Ok(())
}

fn write_managed_nemo_runner(launcher_path: &Path, managed_root: &Path) -> std::io::Result<()> {
    let runner_script = managed_root.join("muesli_nemo_asr.py");
    let venv_python = managed_root.join("venv").join("bin").join("python");
    fs::write(&runner_script, managed_nemo_runner_source())?;

    let launcher = format!(
        "#!/bin/sh\nexec {} {} \"$@\"\n",
        sh_quote_path(&venv_python),
        sh_quote_path(&runner_script)
    );
    fs::write(launcher_path, launcher)?;
    set_executable_permissions(launcher_path)?;
    Ok(())
}

async fn install_whisper_cpp_with_brew(brew_path: PathBuf) -> RepairTaskResult {
    let output = match TokioCommand::new(&brew_path)
        .arg("install")
        .arg("whisper-cpp")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
    {
        Ok(output) => output,
        Err(error) => {
            return RepairTaskResult::Failure {
                title: "Repair Whisper setup".into(),
                detail: format!("Failed to start Homebrew: {error}"),
            };
        }
    };

    if !output.status.success() {
        return RepairTaskResult::Failure {
            title: "Repair Whisper setup".into(),
            detail: format!(
                "Homebrew could not install whisper.cpp.\n\n{}",
                summarize_command_output(&output.stdout, &output.stderr)
            ),
        };
    }

    if let Some(command_path) = discover_whisper_cli_candidates("", Some(brew_path.as_path()))
        .into_iter()
        .next()
    {
        RepairTaskResult::SetPath {
            field: RepairPathField::TranscriptionCommand,
            path: command_path,
        }
    } else {
        RepairTaskResult::Failure {
            title: "Repair Whisper setup".into(),
            detail: "Homebrew completed, but Muesli could not find the installed `whisper-cli` binary automatically. Point Runtime command at the installed binary path manually.".into(),
        }
    }
}

async fn install_nemo_runner_with_python(
    python_path: PathBuf,
    install_target: PathBuf,
    managed_root: PathBuf,
) -> RepairTaskResult {
    if !cfg!(target_os = "linux") {
        return RepairTaskResult::Failure {
            title: "Repair Parakeet setup".into(),
            detail: "Automatic Parakeet installation is only supported on Linux hosts.".into(),
        };
    }

    if let Some(parent) = install_target.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return RepairTaskResult::Failure {
                title: "Repair Parakeet setup".into(),
                detail: format!(
                    "Muesli could not create {} before installing the managed runner: {error}",
                    parent.display()
                ),
            };
        }
    }

    if let Err(error) = fs::create_dir_all(&managed_root) {
        return RepairTaskResult::Failure {
            title: "Repair Parakeet setup".into(),
            detail: format!(
                "Muesli could not create {} for the managed Parakeet runtime: {error}",
                managed_root.display()
            ),
        };
    }

    let venv_dir = managed_root.join("venv");
    let output = match TokioCommand::new(&python_path)
        .arg("-m")
        .arg("venv")
        .arg(&venv_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
    {
        Ok(output) => output,
        Err(error) => {
            return RepairTaskResult::Failure {
                title: "Repair Parakeet setup".into(),
                detail: format!("Failed to start Python: {error}"),
            };
        }
    };

    if !output.status.success() {
        return RepairTaskResult::Failure {
            title: "Repair Parakeet setup".into(),
            detail: format!(
                "Python could not create the managed Parakeet virtual environment.\n\n{}",
                summarize_command_output(&output.stdout, &output.stderr)
            ),
        };
    }

    let venv_python = venv_dir.join("bin").join("python");
    if !venv_python.exists() {
        return RepairTaskResult::Failure {
            title: "Repair Parakeet setup".into(),
            detail: format!(
                "Python reported success, but {} was not created.",
                venv_python.display()
            ),
        };
    }

    let bootstrap_output = match TokioCommand::new(&venv_python)
        .args([
            "-m",
            "pip",
            "install",
            "--upgrade",
            "pip",
            "setuptools",
            "wheel",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
    {
        Ok(output) => output,
        Err(error) => {
            return RepairTaskResult::Failure {
                title: "Repair Parakeet setup".into(),
                detail: format!("Failed to start pip inside the managed runtime: {error}"),
            };
        }
    };

    if !bootstrap_output.status.success() {
        return RepairTaskResult::Failure {
            title: "Repair Parakeet setup".into(),
            detail: format!(
                "Muesli could not prepare pip inside the managed Parakeet runtime.\n\n{}",
                summarize_command_output(&bootstrap_output.stdout, &bootstrap_output.stderr)
            ),
        };
    }

    let install_output = match TokioCommand::new(&venv_python)
        .args([
            "-m",
            "pip",
            "install",
            "Cython",
            "packaging",
            "nemo_toolkit[asr]",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
    {
        Ok(output) => output,
        Err(error) => {
            return RepairTaskResult::Failure {
                title: "Repair Parakeet setup".into(),
                detail: format!("Failed to start the NeMo installer: {error}"),
            };
        }
    };

    if !install_output.status.success() {
        return RepairTaskResult::Failure {
            title: "Repair Parakeet setup".into(),
            detail: format!(
                "Muesli could not install the managed Parakeet runtime.\n\n{}\n\nNext: make sure Python 3.10+, `venv`, and Linux audio dependencies such as `libsndfile` are available, then try again or install NeMo manually.",
                summarize_command_output(&install_output.stdout, &install_output.stderr)
            ),
        };
    }

    if let Err(error) = write_managed_nemo_runner(&install_target, &managed_root) {
        return RepairTaskResult::Failure {
            title: "Repair Parakeet setup".into(),
            detail: format!(
                "NeMo installed successfully, but Muesli could not write the managed runner launcher: {error}"
            ),
        };
    }

    RepairTaskResult::SetPath {
        field: RepairPathField::TranscriptionCommand,
        path: install_target,
    }
}

async fn download_whisper_model_with_curl(
    curl_path: PathBuf,
    download_url: &'static str,
    target_path: PathBuf,
) -> RepairTaskResult {
    download_model_with_curl(
        curl_path,
        download_url,
        target_path,
        "Repair Whisper setup",
        "Whisper model",
    )
    .await
}

async fn download_nemo_model_with_curl(
    curl_path: PathBuf,
    target_path: PathBuf,
) -> RepairTaskResult {
    download_model_with_curl(
        curl_path,
        parakeet_model_download_url(),
        target_path,
        "Repair Parakeet setup",
        "Parakeet model",
    )
    .await
}

async fn download_model_with_curl(
    curl_path: PathBuf,
    download_url: &'static str,
    target_path: PathBuf,
    title: &'static str,
    artifact_label: &'static str,
) -> RepairTaskResult {
    if let Some(parent) = target_path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return RepairTaskResult::Failure {
                title: title.into(),
                detail: format!(
                    "Muesli could not create {} before downloading the model: {error}",
                    parent.display()
                ),
            };
        }
    }

    let output = match TokioCommand::new(&curl_path)
        .arg("-L")
        .arg("--fail")
        .arg("--silent")
        .arg("--show-error")
        .arg("-o")
        .arg(&target_path)
        .arg(download_url)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
    {
        Ok(output) => output,
        Err(error) => {
            return RepairTaskResult::Failure {
                title: title.into(),
                detail: format!("Failed to start curl: {error}"),
            };
        }
    };

    if !output.status.success() {
        return RepairTaskResult::Failure {
            title: title.into(),
            detail: format!(
                "Muesli could not download the {artifact_label}.\n\n{}",
                summarize_command_output(&output.stdout, &output.stderr)
            ),
        };
    }

    RepairTaskResult::SetPath {
        field: RepairPathField::TranscriptionModelPath,
        path: target_path,
    }
}

async fn install_ollama_with_brew(brew_path: PathBuf) -> RepairTaskResult {
    let output = match TokioCommand::new(&brew_path)
        .arg("install")
        .arg("--cask")
        .arg("ollama")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
    {
        Ok(output) => output,
        Err(error) => {
            return RepairTaskResult::Failure {
                title: "Repair Ollama setup".into(),
                detail: format!("Failed to start Homebrew: {error}"),
            };
        }
    };

    if !output.status.success() {
        return RepairTaskResult::Failure {
            title: "Repair Ollama setup".into(),
            detail: format!(
                "Homebrew could not install Ollama.\n\n{}",
                summarize_command_output(&output.stdout, &output.stderr)
            ),
        };
    }

    start_ollama_service(
        discover_ollama_binary(),
        discover_open_command(),
        discover_ollama_app_bundle(),
    )
    .await
}

async fn start_ollama_service(
    binary_path: Option<PathBuf>,
    open_path: Option<PathBuf>,
    app_bundle_path: Option<PathBuf>,
) -> RepairTaskResult {
    let mut failure_details = Vec::new();

    if let Some(binary_path) = binary_path {
        match TokioCommand::new(&binary_path)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(_) => {
                if wait_for_ollama_service_ready(45).await {
                    return RepairTaskResult::Refresh {
                        status_message:
                            "Ollama is running locally now. Review Providers and press Enter to continue."
                                .into(),
                    };
                }
                failure_details.push(format!(
                    "Muesli started `{} serve`, but the local API still did not become reachable on 127.0.0.1:11434.",
                    binary_path.display()
                ));
            }
            Err(error) => {
                failure_details.push(format!(
                    "Muesli found `{}`, but could not run `ollama serve`: {error}",
                    binary_path.display()
                ));
            }
        }
    }

    if cfg!(target_os = "macos") {
        if let (Some(open_path), Some(app_bundle_path)) = (open_path, app_bundle_path) {
            let open_result = TokioCommand::new(open_path)
                .arg(&app_bundle_path)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await;

            match open_result {
                Ok(output) if output.status.success() => {
                    if wait_for_ollama_service_ready(45).await {
                        return RepairTaskResult::Refresh {
                            status_message:
                                "Ollama started successfully. Review Providers and press Enter to continue."
                                    .into(),
                        };
                    }
                    failure_details.push(format!(
                        "Muesli opened {}, but the local API still did not become reachable on 127.0.0.1:11434.",
                        app_bundle_path.display()
                    ));
                }
                Ok(output) => {
                    failure_details.push(format!(
                        "Muesli could not open {}.\n\n{}",
                        app_bundle_path.display(),
                        summarize_command_output(&output.stdout, &output.stderr)
                    ));
                }
                Err(error) => {
                    failure_details.push(format!(
                        "Muesli could not open {}: {error}",
                        app_bundle_path.display()
                    ));
                }
            }
        }
    }

    if failure_details.is_empty() {
        return RepairTaskResult::Failure {
            title: "Repair Ollama setup".into(),
            detail:
                "Muesli could not find an Ollama service binary or app bundle to launch automatically. Install Ollama manually, then start it once so 127.0.0.1:11434 becomes reachable."
                    .into(),
        };
    }

    failure_details.push(
        "Next: open the Ollama app manually and wait for it to finish starting, or run `ollama serve` in another terminal, then press Enter to re-run validation."
            .into(),
    );

    RepairTaskResult::Failure {
        title: "Repair Ollama setup".into(),
        detail: failure_details.join("\n\n"),
    }
}

async fn wait_for_ollama_service_ready(max_attempts: usize) -> bool {
    let verifier = OllamaCredentialVerifier::local(CredentialReference::NotRequired);
    for _ in 0..max_attempts {
        let verification = verifier
            .verify(meeting_provider_api::VerificationRequest {
                provider_name: "ollama".into(),
                credential: CredentialReference::NotRequired,
                model: None,
            })
            .await;
        if verification.is_ok() {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    false
}

async fn pull_ollama_model_task(model: String) -> RepairTaskResult {
    match pull_ollama_model(OLLAMA_BASE_URL, &model).await {
        Ok(()) => RepairTaskResult::Refresh {
            status_message: format!(
                "Pulled Ollama model `{model}` locally. Review Providers and press Enter to continue."
            ),
        },
        Err(error) => RepairTaskResult::Failure {
            title: "Repair Ollama setup".into(),
            detail: error.to_string(),
        },
    }
}

fn summarize_command_output(stdout: &[u8], stderr: &[u8]) -> String {
    let stderr_text = String::from_utf8_lossy(stderr).trim().to_string();
    if !stderr_text.is_empty() {
        return tail_lines(&stderr_text, 8);
    }
    let stdout_text = String::from_utf8_lossy(stdout).trim().to_string();
    if !stdout_text.is_empty() {
        return tail_lines(&stdout_text, 8);
    }
    "The installer exited without additional output.".into()
}

fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines = text.lines().collect::<Vec<_>>();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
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
                "output_root = \"{}\"\ndatabase_path = \".muesli/index.db\"\nsocket_path = \".muesli/daemon.sock\"\ndefault_transcription_profile = \"local-whisper\"\ndefault_summarization_profile = \"{}\"\ndefault_template = \"default\"\n\n[transcription_profiles.local-whisper]\nprovider = \"whisper-cpp\"\nmodel = \"whisper-large-v3-turbo\"\ncredential = \"not-required\"\n\n[transcription_profiles.local-whisper.runtime]\ncommand = \"/usr/local/bin/whisper-cli\"\nargs = [\"--threads\", \"6\"]\nmodel_path = \"/opt/muesli/models/ggml-large-v3-turbo.bin\"\ndevice = \"cpu\"\n\n{}\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
                temp_dir.join("output").display(),
                default_summary_id,
                summary_block
            ),
        )
        .expect("config");
        config_path
    }

    fn write_template_config(
        temp_dir: &Path,
        default_summary_id: &str,
        summary_block: &str,
        default_template_id: &str,
        template_block: &str,
    ) -> PathBuf {
        let config_path = temp_dir.join("config.toml");
        fs::write(
            &config_path,
            format!(
                "output_root = \"{}\"\ndatabase_path = \".muesli/index.db\"\nsocket_path = \".muesli/daemon.sock\"\ndefault_transcription_profile = \"local-whisper\"\ndefault_summarization_profile = \"{}\"\ndefault_template = \"{}\"\n\n[transcription_profiles.local-whisper]\nprovider = \"whisper-cpp\"\nmodel = \"whisper-large-v3-turbo\"\ncredential = \"not-required\"\n\n[transcription_profiles.local-whisper.runtime]\ncommand = \"/usr/local/bin/whisper-cli\"\nargs = [\"--threads\", \"6\"]\nmodel_path = \"/opt/muesli/models/ggml-large-v3-turbo.bin\"\ndevice = \"cpu\"\n\n{}\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n\n{}\n",
                temp_dir.join("output").display(),
                default_summary_id,
                default_template_id,
                summary_block,
                template_block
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
            Path::new("/tmp/muesli/config.toml"),
            &SetupEntryReason::Explicit,
        );
        let config = draft.build_app_config(
            PathBuf::from("/tmp/out"),
            PathBuf::from(".muesli/index.db"),
            PathBuf::from(".muesli/daemon.sock"),
        );

        assert_eq!(draft.transcription_preset, TranscriptionPreset::WhisperHq);
        assert_eq!(config.transcription_profiles.len(), 1);
        assert_eq!(config.default_transcription_profile, "local-whisper-hq");
        assert_eq!(
            config.transcription_profiles["local-whisper-hq"].model,
            "whisper-large-v3"
        );
        assert_eq!(
            config.transcription_profiles["local-whisper-hq"]
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.device.as_deref()),
            Some(if cfg!(target_os = "macos") {
                "metal"
            } else {
                "cpu"
            })
        );
        assert_eq!(config.summarization_profiles.len(), 1);
        assert!(config.summarization_profiles.contains_key("ollama-summary"));
        assert!(config.diarization_profiles.contains_key("local-sidecar"));
        assert_eq!(config.default_summarization_profile, None);
        assert_eq!(config.default_diarization_profile, None);
        assert!(config.templates.contains_key("default"));
        assert_eq!(config.default_session_preset, None);
    }

    #[test]
    fn fresh_setup_defaults_to_summary_off_and_speaker_labels_off() {
        let draft = SetupDraft::new(
            Path::new("/tmp/muesli/config.toml"),
            &SetupEntryReason::Explicit,
        );

        assert_eq!(draft.summarization_option().selection_id, None);
        assert_eq!(
            draft.summarization_option().label,
            "Disabled (raw transcript only)"
        );
        assert_eq!(draft.diarization_preset, DiarizationPreset::Disabled);
    }

    #[test]
    fn ollama_provider_exposes_model_picker_and_custom_model_field() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/muesli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.step = WizardStep::Providers;
        app.draft.cycle_summarization_option(1);

        let fields = app.fields_for_step();
        assert!(fields
            .iter()
            .any(|field| field.id == FieldId::OllamaModelPreset));
        assert!(!fields
            .iter()
            .any(|field| field.id == FieldId::OllamaCustomModel));

        app.draft.ollama_model_preset = OllamaModelPreset::Custom;
        let fields = app.fields_for_step();
        assert!(fields
            .iter()
            .any(|field| field.id == FieldId::OllamaCustomModel));
    }

    #[test]
    fn disabled_summary_skips_notes_step() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/muesli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.step = WizardStep::Providers;

        app.move_step(1);

        assert_eq!(app.step, WizardStep::Capture);
    }

    #[test]
    fn google_summary_option_writes_expected_profile() {
        let mut draft = SetupDraft::new(
            Path::new("/tmp/muesli/config.toml"),
            &SetupEntryReason::Explicit,
        );
        let google = SummarizationOption::google_env();
        draft.select_summarization_option(
            google.selection_id.as_deref().expect("google id"),
            google.selection.as_ref().expect("google selection"),
        );

        let config = draft.build_app_config(
            PathBuf::from("/tmp/out"),
            PathBuf::from(".muesli/index.db"),
            PathBuf::from(".muesli/daemon.sock"),
        );
        let google_profile = config
            .summarization_profiles
            .get("google-summary")
            .expect("google profile");

        assert_eq!(
            config.default_summarization_profile.as_deref(),
            Some("google-summary")
        );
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
            PathBuf::from(".muesli/index.db"),
            PathBuf::from(".muesli/daemon.sock"),
        );

        assert_eq!(
            draft.summarization_option().selection_id.as_deref(),
            Some("google-summary")
        );
        assert_eq!(
            config.default_summarization_profile.as_deref(),
            Some("google-summary")
        );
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
            PathBuf::from(".muesli/index.db"),
            PathBuf::from(".muesli/daemon.sock"),
        );

        assert_eq!(
            draft.summarization_option().selection_id.as_deref(),
            Some("team-gemini")
        );
        assert!(draft
            .summarization_option()
            .label
            .starts_with("Existing custom:"));
        assert_eq!(
            config.default_summarization_profile.as_deref(),
            Some("team-gemini")
        );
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
    fn existing_custom_template_is_preserved() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_template_config(
            temp_dir.path(),
            "ollama-summary",
            r#"[summarization_profiles.ollama-summary]
provider = "ollama"
model = "qwen2.5"
credential = "not-required""#,
            "team-notes",
            r#"[templates.team-notes]
id = "team-notes"
name = "Team Notes"
system_prompt = "Write with a delivery focus."
output_instructions = "Return a concise summary, decisions, and action items with blockers first.""#,
        );

        let draft = SetupDraft::new(&config_path, &SetupEntryReason::Explicit);
        let config = draft.build_app_config(
            PathBuf::from("/tmp/out"),
            PathBuf::from(".muesli/index.db"),
            PathBuf::from(".muesli/daemon.sock"),
        );

        assert_eq!(draft.template_mode, TemplateMode::Custom);
        assert_eq!(draft.custom_template_id, "team-notes");
        assert_eq!(draft.template_name, "Team Notes");
        assert_eq!(config.default_template, "team-notes");
        assert_eq!(config.templates["team-notes"].name, "Team Notes");
    }

    #[test]
    fn template_create_flow_starts_on_notes_with_direct_fields() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_template_config(
            temp_dir.path(),
            "ollama-summary",
            r#"[summarization_profiles.ollama-summary]
provider = "ollama"
model = "qwen2.5"
credential = "not-required""#,
            "team-notes",
            r#"[templates.team-notes]
id = "team-notes"
name = "Team Notes"
system_prompt = "Write with a delivery focus."
output_instructions = "Return a concise summary, decisions, and action items with blockers first.""#,
        );

        let app = SetupWizardApp::new_template_create(&config_path, starter_template());
        let fields = app.fields_for_step();

        assert_eq!(app.step, WizardStep::Notes);
        assert_eq!(fields[0].id, FieldId::TemplateName);
        assert!(!fields.iter().any(|field| field.id == FieldId::TemplateMode));
    }

    #[test]
    fn write_template_to_existing_config_adds_unique_template_id() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_template_config(
            temp_dir.path(),
            "ollama-summary",
            r#"[summarization_profiles.ollama-summary]
provider = "ollama"
model = "qwen2.5"
credential = "not-required""#,
            "team-notes",
            r#"[templates.team-notes]
id = "team-notes"
name = "Team Notes"
system_prompt = "Write with a delivery focus."
output_instructions = "Return a concise summary, decisions, and action items with blockers first.""#,
        );

        let mut draft = SetupDraft::new(&config_path, &SetupEntryReason::Explicit);
        draft.template_mode = TemplateMode::Custom;
        draft.custom_template_existing = false;
        draft.template_name = "Team Notes".into();
        draft.template_prompt = "Focus on execution.".into();
        draft.template_instructions = "Call out blockers first.".into();

        let template_id = draft
            .write_template_to_existing_config()
            .expect("template write");
        let config = AppConfig::load_from_path(&config_path).expect("config");

        assert_eq!(template_id, "team-notes-2");
        assert!(config.templates.contains_key("team-notes"));
        assert!(config.templates.contains_key("team-notes-2"));
        assert_eq!(config.default_template, "team-notes-2");
    }

    #[tokio::test]
    async fn template_create_flow_allows_typing_q_and_spaces_in_template_name() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_template_config(
            temp_dir.path(),
            "ollama-summary",
            r#"[summarization_profiles.ollama-summary]
provider = "ollama"
model = "qwen2.5"
credential = "not-required""#,
            "team-notes",
            r#"[templates.team-notes]
id = "team-notes"
name = "Team Notes"
system_prompt = "Write with a delivery focus."
output_instructions = "Return a concise summary, decisions, and action items with blockers first.""#,
        );

        let mut app = SetupWizardApp::new_template_create(&config_path, starter_template());
        app.draft.template_name.clear();

        for ch in ['q', '2', ' ', 's', 'y', 'n', 'c'] {
            let outcome = app
                .handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE))
                .await
                .expect("key");
            assert!(matches!(outcome, SetupLoop::Continue));
        }

        assert_eq!(app.draft.template_name, "q2 sync");
    }

    #[test]
    fn write_template_to_existing_config_does_not_leak_managed_default_preset() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_template_config(
            temp_dir.path(),
            "ollama-summary",
            r#"[summarization_profiles.ollama-summary]
provider = "ollama"
model = "qwen2.5"
credential = "not-required""#,
            "team-notes",
            r#"[templates.team-notes]
id = "team-notes"
name = "Team Notes"
system_prompt = "Write with a delivery focus."
output_instructions = "Return a concise summary, decisions, and action items with blockers first.""#,
        );

        let presets_path = managed_presets_path(&config_path);
        write_presets_document(
            &presets_path,
            &SessionPresetsDocument {
                default_session_preset: Some("weekly".into()),
                session_presets: BTreeMap::from([(
                    "weekly".into(),
                    SessionPreset {
                        id: "weekly".into(),
                        name: "Weekly".into(),
                        setup: SessionSetup {
                            transcription_profile_id: "local-whisper".into(),
                            summarization_profile_id: Some("ollama-summary".into()),
                            diarization_profile_id: None,
                            template_id: "team-notes".into(),
                            capture: CapturePlan::default(),
                        },
                    },
                )]),
            },
        )
        .expect("presets");

        let mut draft = SetupDraft::new(&config_path, &SetupEntryReason::Explicit);
        draft.template_mode = TemplateMode::Custom;
        draft.custom_template_existing = false;
        draft.template_name = "Quarterly Sync".into();
        draft.template_prompt = "Focus on goals.".into();
        draft.template_instructions = "List metrics first.".into();

        draft
            .write_template_to_existing_config()
            .expect("template write");

        let raw_config = fs::read_to_string(&config_path).expect("raw config");
        let standalone = AppConfig::load_from_str(&raw_config)
            .expect("config.toml alone must stay valid without session-presets.toml");
        assert_eq!(standalone.default_session_preset, None);

        let merged = AppConfig::load_from_path(&config_path).expect("merged config");
        assert_eq!(merged.default_session_preset.as_deref(), Some("weekly"));
    }

    #[test]
    fn path_check_accepts_missing_but_creatable_parents() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = temp_dir.path().join("nested/muesli/config.toml");

        let check = path_check(
            "Config path",
            &config_path,
            "Muesli writes the starter config here.",
        );

        assert_eq!(check.level, ReadinessLevel::Ready);
        assert!(check
            .detail
            .contains("Muesli will create missing folders beneath"));
        assert!(check.next_action.is_none());
    }

    #[test]
    fn missing_whisper_model_uses_writable_fallback_target() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = temp_dir.path().join("config.toml");

        let target = preferred_whisper_model_target(
            "/opt/muesli/models/ggml-large-v3-turbo.bin",
            &config_path,
            TranscriptionPreset::WhisperTurbo,
        );

        assert_eq!(
            target,
            temp_dir
                .path()
                .join("models")
                .join("ggml-large-v3-turbo.bin")
        );
    }

    #[test]
    fn missing_parakeet_runtime_uses_managed_launcher_target() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = temp_dir.path().join("config.toml");

        let target = preferred_nemo_launcher_target("/usr/local/bin/nemo-asr", &config_path);

        assert_eq!(target, temp_dir.path().join("bin").join("muesli-nemo-asr"));
    }

    #[test]
    fn whisper_runtime_failures_show_setup_hint() {
        let selection = ProviderSelection {
            provider: ProviderKind::WhisperCpp,
            model: "whisper-large-v3-turbo".into(),
            credential: CredentialReference::NotRequired,
            language: None,
            runtime: Some(LocalRuntimeConfig {
                command: Some(PathBuf::from("/usr/local/bin/whisper-cli")),
                args: vec![],
                model_path: Some(PathBuf::from("/opt/muesli/models/ggml-large-v3-turbo.bin")),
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
            Path::new("/tmp/muesli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.step = WizardStep::Transcription;
        let mut fields = app.fields_for_step();
        let field = fields.remove(0);
        let detail = app
            .selected_field_lines(&field)
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join(" ");

        assert!(detail.contains("Whisper Large v3 Turbo"));
        assert!(detail.contains("Whisper Large v3"));
        assert!(detail.contains("Parakeet NeMo"));
        assert!(detail.contains("25 European languages"));
    }

    #[test]
    fn transcription_labels_use_model_names() {
        assert_eq!(
            TranscriptionPreset::WhisperTurbo.label(),
            "Whisper Large v3 Turbo"
        );
        assert_eq!(TranscriptionPreset::WhisperHq.label(), "Whisper Large v3");
    }

    #[test]
    fn managed_presets_path_tracks_config_path() {
        let mut draft = SetupDraft::new(
            Path::new("/tmp/muesli/config.toml"),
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
            Path::new("/tmp/muesli/config.toml"),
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
            Path::new("/tmp/muesli/config.toml"),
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
            Path::new("/tmp/muesli/config.toml"),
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
            Path::new("/tmp/muesli/config.toml"),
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

    #[test]
    fn footer_mentions_whisper_repair_when_runtime_command_is_blocked() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/muesli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.step = WizardStep::Transcription;
        app.step_validations.insert(
            WizardStep::Transcription,
            StepValidation {
                level: ReadinessLevel::Blocked,
                headline: "blocked".into(),
                checks: vec![ReadinessCheck {
                    level: ReadinessLevel::Blocked,
                    label: "Transcription profile".into(),
                    detail: "runtime command /usr/local/bin/whisper-cli is not available".into(),
                    next_action: Some("install whisper.cpp".into()),
                }],
            },
        );

        let footer = app
            .footer_lines()
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(footer.contains("Shift+I"));
        assert!(footer.contains("whisper.cpp"));
    }

    #[test]
    fn footer_mentions_whisper_repair_when_model_path_is_blocked() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/muesli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.step = WizardStep::Transcription;
        app.step_validations.insert(
            WizardStep::Transcription,
            StepValidation {
                level: ReadinessLevel::Blocked,
                headline: "blocked".into(),
                checks: vec![ReadinessCheck {
                    level: ReadinessLevel::Blocked,
                    label: "Transcription profile".into(),
                    detail: "model path /opt/muesli/models/ggml-large-v3-turbo.bin does not exist"
                        .into(),
                    next_action: Some("download a GGML model".into()),
                }],
            },
        );

        let footer = app
            .footer_lines()
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(footer.contains("Shift+I"));
        assert!(footer.contains("Whisper model"));
    }

    #[test]
    fn footer_mentions_parakeet_repair_when_runtime_command_is_blocked() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/muesli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.draft.transcription_preset = TranscriptionPreset::Parakeet;
        app.step = WizardStep::Transcription;
        app.step_validations.insert(
            WizardStep::Transcription,
            StepValidation {
                level: ReadinessLevel::Blocked,
                headline: "blocked".into(),
                checks: vec![ReadinessCheck {
                    level: ReadinessLevel::Blocked,
                    label: "Transcription profile".into(),
                    detail: "runtime command /usr/local/bin/nemo-asr is not available".into(),
                    next_action: Some("install a NeMo runner".into()),
                }],
            },
        );

        let footer = app
            .footer_lines()
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(footer.contains("Shift+I"));
        assert!(footer.contains("Parakeet runner"));
    }

    #[test]
    fn footer_mentions_parakeet_repair_when_model_path_is_blocked() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/muesli/config.toml"),
            SetupEntryReason::Explicit,
        );
        app.draft.transcription_preset = TranscriptionPreset::Parakeet;
        app.step = WizardStep::Transcription;
        app.step_validations.insert(
            WizardStep::Transcription,
            StepValidation {
                level: ReadinessLevel::Blocked,
                headline: "blocked".into(),
                checks: vec![ReadinessCheck {
                    level: ReadinessLevel::Blocked,
                    label: "Transcription profile".into(),
                    detail:
                        "model path /opt/muesli/models/parakeet-tdt-0.6b-v3.nemo does not exist"
                            .into(),
                    next_action: Some("download the Parakeet checkpoint".into()),
                }],
            },
        );

        let footer = app
            .footer_lines()
            .into_iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(footer.contains("Shift+I"));
        assert!(footer.contains("Parakeet model"));
    }

    #[tokio::test]
    async fn blocked_step_does_not_advance() {
        let mut app = SetupWizardApp::new(
            Path::new("/tmp/muesli/config.toml"),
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
            Path::new("/tmp/muesli/config.toml"),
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
            Path::new("/tmp/muesli/config.toml"),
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
            Path::new("/tmp/muesli/config.toml"),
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

    #[test]
    fn text_editor_cursor_advances_after_trailing_newline() {
        let app = SetupWizardApp::new(
            Path::new("/tmp/muesli/config.toml"),
            SetupEntryReason::Explicit,
        );
        let area = Rect::new(2, 4, 40, 10);
        assert_eq!(app.text_editor_cursor(area, "hello"), Some((7, 4)));
        assert_eq!(app.text_editor_cursor(area, "hello\n"), Some((2, 5)));
        assert_eq!(app.text_editor_cursor(area, "hello\nworld"), Some((7, 5)));
    }

    #[tokio::test]
    async fn setup_outcome_preserves_edited_config_path_and_ctrl_c_cancels() {
        let temp_dir = tempdir().expect("tempdir");
        let initial_path = temp_dir.path().join("initial.toml");
        let edited_path = temp_dir.path().join("custom/config.toml");

        let mut app = SetupWizardApp::new(&initial_path, SetupEntryReason::Explicit);
        assert!(matches!(
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
                .await
                .expect("ctrl+c"),
            SetupLoop::Cancelled
        ));

        app.draft.config_path = edited_path.display().to_string();
        app.draft.output_root = temp_dir.path().join("output").display().to_string();
        app.draft.launch_dashboard = true;
        app.step = WizardStep::Review;
        app.report = Some(report_with_checks(vec![ReadinessCheck {
            level: ReadinessLevel::Ready,
            label: "Capture sources".into(),
            detail: "system=on microphone=on".into(),
            next_action: None,
        }]));
        app.report_stale = false;

        let result = app
            .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .expect("apply");
        match result {
            SetupLoop::Completed(outcome) => {
                assert_eq!(outcome.config_path, edited_path);
                assert!(outcome.launch_dashboard);
            }
            _ => panic!("expected completed setup outcome"),
        }
        assert!(edited_path.exists());
    }
}
