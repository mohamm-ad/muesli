use chrono::{DateTime, Utc};
use meeting_capture_core::CaptureProbe;
use meeting_domain::{
    MeetingSession, ProviderSelection, SessionPreset, SessionSetup, SessionSource, SessionStatus,
    SummaryTemplate, TranscriptEvent,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 6;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IpcConfig {
    pub socket_path: PathBuf,
}

impl Default for IpcConfig {
    fn default() -> Self {
        Self {
            socket_path: default_socket_path(),
        }
    }
}

pub fn default_socket_path() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| PathBuf::from(".cache"))
        .join("muesli")
        .join("daemon.sock")
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestEnvelope {
    pub protocol_version: u32,
    pub request_id: Uuid,
    pub payload: DaemonRequest,
}

impl RequestEnvelope {
    pub fn new(payload: DaemonRequest) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::new_v4(),
            payload,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ResponseEnvelope {
    pub protocol_version: u32,
    pub request_id: Uuid,
    pub payload: DaemonResponse,
}

impl ResponseEnvelope {
    pub fn new(request_id: Uuid, payload: DaemonResponse) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            request_id,
            payload,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventEnvelope {
    pub protocol_version: u32,
    pub payload: DaemonEvent,
}

impl EventEnvelope {
    pub fn new(payload: DaemonEvent) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            payload,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ClientMessage {
    Request(RequestEnvelope),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "kebab-case")]
#[allow(clippy::large_enum_variant)]
pub enum ServerMessage {
    Response(ResponseEnvelope),
    Event(EventEnvelope),
}

fn protocol_version_mismatch_message(peer: &str, received: u32) -> String {
    format!(
        "protocol version mismatch with {peer}: expected {}, received {received}; restart muesli and muesli-daemon so both use the same build",
        PROTOCOL_VERSION
    )
}

fn validate_client_message_protocol(message: &ClientMessage) -> Result<(), IpcError> {
    match message {
        ClientMessage::Request(request) if request.protocol_version != PROTOCOL_VERSION => {
            Err(IpcError::Protocol(protocol_version_mismatch_message(
                "client",
                request.protocol_version,
            )))
        }
        ClientMessage::Request(_) => Ok(()),
    }
}

fn validate_server_message_protocol(message: &ServerMessage) -> Result<(), IpcError> {
    match message {
        ServerMessage::Response(response) if response.protocol_version != PROTOCOL_VERSION => {
            Err(IpcError::Protocol(protocol_version_mismatch_message(
                "daemon",
                response.protocol_version,
            )))
        }
        ServerMessage::Event(event) if event.protocol_version != PROTOCOL_VERSION => {
            Err(IpcError::Protocol(protocol_version_mismatch_message(
                "daemon",
                event.protocol_version,
            )))
        }
        ServerMessage::Response(_) | ServerMessage::Event(_) => Ok(()),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum DaemonRequest {
    GetStatus,
    GetSetupOptions,
    ReloadConfig,
    Shutdown,
    SubscribeEvents { session_id: Option<Uuid> },
    UnsubscribeEvents,
    ListSessions,
    GetSession { session_id: Uuid },
    ImportSession { request: ImportSessionRequest },
    StartSession { request: StartSessionRequest },
    StopSession { session_id: Uuid },
    RerunSummary { request: RerunSummaryRequest },
    SaveSessionPreset { request: SaveSessionPresetRequest },
    DeleteSessionPreset { preset_id: String },
    VerifySelection { request: VerifySelectionRequest },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
#[allow(clippy::large_enum_variant)]
pub enum DaemonResponse {
    Status { status: DaemonStatus },
    SetupOptions { options: SetupOptions },
    ConfigReloaded,
    ShutdownAccepted,
    SubscriptionStarted { session_id: Option<Uuid> },
    SubscriptionStopped,
    Sessions { sessions: Vec<SessionSummary> },
    SessionDetail { detail: SessionDetail },
    ImportResult { result: OperationResult },
    StartSessionResult { result: StartSessionResult },
    StopSessionResult { result: OperationResult },
    RerunResult { result: OperationResult },
    SessionPresetSaved { result: SessionPresetMutationResult },
    SessionPresetDeleted { result: SessionPresetMutationResult },
    SelectionVerification { result: SelectionVerificationResult },
    Error { message: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum DaemonEvent {
    SessionStatusUpdated {
        session_id: Uuid,
        status: SessionStatus,
        at: DateTime<Utc>,
    },
    CaptureStateChanged {
        session_id: Uuid,
        state: CaptureLifecycleState,
        at: DateTime<Utc>,
    },
    TranscriptDelta {
        session_id: Uuid,
        events: Vec<TranscriptEvent>,
    },
    AudioLevel {
        session_id: Uuid,
        system_peak: f32,
        microphone_peak: f32,
        at: DateTime<Utc>,
    },
    CheckpointPersisted {
        session_id: Uuid,
        transcript_path: PathBuf,
    },
    FinalizationProgress {
        session_id: Uuid,
        stage: FinalizationStage,
        percent: u8,
    },
    SelectionVerification {
        result: SelectionVerificationResult,
    },
    NoteExported {
        session_id: Uuid,
        note_path: PathBuf,
    },
    Failure {
        session_id: Option<Uuid>,
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DaemonStatus {
    pub config_path: PathBuf,
    pub socket_path: PathBuf,
    pub busy: bool,
    pub active_session_id: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post_processing: Option<PostProcessingStatus>,
    pub transcription_profile_ids: Vec<String>,
    pub summarization_profile_ids: Vec<String>,
    pub diarization_profile_ids: Vec<String>,
    pub template_ids: Vec<String>,
    pub default_session_preset: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PostProcessingStatus {
    pub session_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<FinalizationStage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SetupDefaults {
    pub default_transcription_profile: String,
    pub default_summarization_profile: Option<String>,
    pub default_diarization_profile: Option<String>,
    pub default_template: String,
    pub default_session_preset: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SetupOptions {
    pub transcription_profiles: BTreeMap<String, ProviderSelection>,
    pub summarization_profiles: BTreeMap<String, ProviderSelection>,
    pub diarization_profiles: BTreeMap<String, ProviderSelection>,
    pub templates: BTreeMap<String, SummaryTemplate>,
    pub session_presets: BTreeMap<String, SessionPreset>,
    pub defaults: SetupDefaults,
    pub last_used_setup: Option<SessionSetup>,
    pub recommended_local_setup: Option<SessionSetup>,
    pub capture_probe: CaptureProbe,
    pub verification_results: Vec<SelectionVerificationResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: Uuid,
    pub title: String,
    pub slug: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub updated_at: DateTime<Utc>,
    pub status: String,
    pub source: SessionSource,
    pub profile_name: String,
    pub artifact_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SessionDetail {
    pub session: MeetingSession,
    pub transcript: Vec<TranscriptEvent>,
    pub note_path: PathBuf,
    pub transcript_path: PathBuf,
    pub audio_meter: Option<AudioMeterState>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportSessionRequest {
    pub title: String,
    pub slug: String,
    pub started_at: DateTime<Utc>,
    pub transcript_path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub summarization_profile_id: Option<String>,
    pub diarization_profile_id: Option<String>,
    pub template_id: String,
    pub output_root_override: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartSessionRequest {
    pub title: String,
    pub slug: String,
    pub started_at: DateTime<Utc>,
    pub setup: SessionSetup,
    pub preset_id: Option<String>,
    pub output_root_override: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RerunSummaryRequest {
    pub session_id: Uuid,
    pub summarization_profile_id: String,
    pub template_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SaveSessionPresetRequest {
    pub preset: SessionPreset,
    pub make_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerifySelectionRequest {
    pub kind: SelectionKind,
    pub selection_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartSessionResult {
    pub session_id: Uuid,
    pub artifact_dir: PathBuf,
    pub status: SessionStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AudioMeterState {
    pub system_peak: f32,
    pub microphone_peak: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperationResult {
    pub session_id: Uuid,
    pub note_path: PathBuf,
    pub status: SessionStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionPresetMutationResult {
    pub preset_id: String,
    pub default_session_preset: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SelectionVerificationResult {
    pub kind: SelectionKind,
    pub selection_id: String,
    pub ok: bool,
    pub detail: String,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SelectionKind {
    TranscriptionProfile,
    SummarizationProfile,
    DiarizationProfile,
    Template,
    SessionPreset,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FinalizationStage {
    Importing,
    Transcribing,
    Diarizing,
    Summarizing,
    Exporting,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureLifecycleState {
    Starting,
    Recording,
    Stopping,
    Stopped,
}

#[derive(Debug)]
pub struct DaemonClient {
    reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    writer: tokio::net::unix::OwnedWriteHalf,
}

impl DaemonClient {
    pub async fn connect(socket_path: impl Into<PathBuf>) -> Result<Self, IpcError> {
        let stream = UnixStream::connect(socket_path.into()).await?;
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(read_half),
            writer: write_half,
        })
    }

    pub async fn send_request(
        &mut self,
        payload: DaemonRequest,
    ) -> Result<(DaemonResponse, Vec<DaemonEvent>), IpcError> {
        let request = RequestEnvelope::new(payload);
        let request_id = request.request_id;
        let message = ClientMessage::Request(request);
        let encoded = serde_json::to_string(&message)?;
        self.writer.write_all(encoded.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;

        let mut events = Vec::new();
        loop {
            let server_message = self.read_server_message().await?;
            match server_message {
                ServerMessage::Event(event) => events.push(event.payload),
                ServerMessage::Response(response) if response.request_id == request_id => {
                    return Ok((response.payload, events));
                }
                ServerMessage::Response(_) => {
                    return Err(IpcError::Protocol(
                        "received response for a different request".into(),
                    ));
                }
            }
        }
    }

    pub async fn subscribe(&mut self, session_id: Option<Uuid>) -> Result<(), IpcError> {
        let request = RequestEnvelope::new(DaemonRequest::SubscribeEvents { session_id });
        let request_id = request.request_id;
        let message = ClientMessage::Request(request);
        let encoded = serde_json::to_string(&message)?;
        self.writer.write_all(encoded.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;

        loop {
            let server_message = self.read_server_message().await?;
            match server_message {
                ServerMessage::Response(response) if response.request_id == request_id => {
                    match response.payload {
                        DaemonResponse::SubscriptionStarted { .. } => return Ok(()),
                        DaemonResponse::Error { message } => {
                            return Err(IpcError::Protocol(message));
                        }
                        _ => {
                            return Err(IpcError::Protocol(
                                "expected subscription start response".into(),
                            ));
                        }
                    }
                }
                ServerMessage::Event(_) => {}
                ServerMessage::Response(_) => {
                    return Err(IpcError::Protocol(
                        "received response for a different request".into(),
                    ));
                }
            }
        }
    }

    pub async fn unsubscribe(&mut self) -> Result<(), IpcError> {
        let request = RequestEnvelope::new(DaemonRequest::UnsubscribeEvents);
        let request_id = request.request_id;
        let message = ClientMessage::Request(request);
        let encoded = serde_json::to_string(&message)?;
        self.writer.write_all(encoded.as_bytes()).await?;
        self.writer.write_all(b"\n").await?;
        self.writer.flush().await?;

        loop {
            let server_message = self.read_server_message().await?;
            match server_message {
                ServerMessage::Response(response) if response.request_id == request_id => {
                    match response.payload {
                        DaemonResponse::SubscriptionStopped => return Ok(()),
                        DaemonResponse::Error { message } => {
                            return Err(IpcError::Protocol(message));
                        }
                        _ => {
                            return Err(IpcError::Protocol(
                                "expected subscription stopped response".into(),
                            ));
                        }
                    }
                }
                ServerMessage::Event(_) => {}
                ServerMessage::Response(_) => {
                    return Err(IpcError::Protocol(
                        "received response for a different request".into(),
                    ));
                }
            }
        }
    }

    pub async fn read_event(&mut self) -> Result<DaemonEvent, IpcError> {
        match self.read_server_message().await? {
            ServerMessage::Event(event) => Ok(event.payload),
            ServerMessage::Response(_) => Err(IpcError::Protocol(
                "received response while waiting for event".into(),
            )),
        }
    }

    async fn read_server_message(&mut self) -> Result<ServerMessage, IpcError> {
        let mut line = String::new();
        let bytes = self.reader.read_line(&mut line).await?;
        if bytes == 0 {
            return Err(IpcError::Protocol("connection closed".into()));
        }
        let message: ServerMessage = serde_json::from_str(line.trim_end())?;
        validate_server_message_protocol(&message)?;
        Ok(message)
    }
}

pub async fn write_server_message(
    writer: &mut (impl AsyncWriteExt + Unpin),
    message: &ServerMessage,
) -> Result<(), IpcError> {
    let encoded = serde_json::to_string(message)?;
    writer.write_all(encoded.as_bytes()).await?;
    writer.write_all(b"\n").await?;
    writer.flush().await?;
    Ok(())
}

pub async fn read_client_message(
    reader: &mut BufReader<tokio::net::unix::OwnedReadHalf>,
) -> Result<ClientMessage, IpcError> {
    let mut line = String::new();
    let bytes = reader.read_line(&mut line).await?;
    if bytes == 0 {
        return Err(IpcError::Protocol("connection closed".into()));
    }
    let message: ClientMessage = serde_json::from_str(line.trim_end())?;
    validate_client_message_protocol(&message)?;
    Ok(message)
}

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("protocol error: {0}")]
    Protocol(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use meeting_domain::{
        CapturePlan, CredentialReference, FinalizationMetadata, FinalizationStepMetadata,
        FinalizationStepOutcome, ImportMetadata, LocalRuntimeConfig, ProviderKind, ProviderProfile,
        SessionSelectionProvenance, TranscriptFormat, VerificationStatus,
    };
    use std::fs;

    fn fixture_path(relative: &str) -> PathBuf {
        let manifest_candidate =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/contracts/ipc");
        if manifest_candidate.exists() {
            return manifest_candidate.join(relative);
        }

        if let Ok(current_dir) = std::env::current_dir() {
            for ancestor in current_dir.ancestors() {
                let current_candidate = ancestor.join("fixtures/contracts/ipc");
                if current_candidate.exists() {
                    return current_candidate.join(relative);
                }
            }
        }

        if let Ok(current_exe) = std::env::current_exe() {
            for ancestor in current_exe.ancestors() {
                let exe_candidate = ancestor.join("fixtures/contracts/ipc");
                if exe_candidate.exists() {
                    return exe_candidate.join(relative);
                }
            }
        }

        manifest_candidate.join(relative)
    }

    fn sample_session() -> MeetingSession {
        let started_at = Utc
            .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
            .single()
            .expect("fixed timestamp");
        MeetingSession {
            format_version: meeting_domain::FORMAT_VERSION,
            id: Uuid::parse_str("64bdce5d-d59d-4ef8-b4f3-c3061710dd1e").expect("valid uuid"),
            title: "Weekly Sync".into(),
            slug: "weekly-sync".into(),
            started_at,
            ended_at: None,
            participants: vec!["Alex".into(), "Sam".into()],
            capture: CapturePlan::default(),
            source: SessionSource::ImportedTranscriptWithAudio,
            import: Some(ImportMetadata {
                transcript_format: TranscriptFormat::Srt,
                original_transcript_file_name: "sample.srt".into(),
                original_audio_file_name: Some("audio.wav".into()),
            }),
            provider_profile: ProviderProfile {
                name: "local-whisper + openai-summary".into(),
                transcription: ProviderSelection {
                    provider: ProviderKind::WhisperCpp,
                    model: "whisper-large-v3-turbo".into(),
                    credential: CredentialReference::NotRequired,
                    language: None,
                    runtime: Some(LocalRuntimeConfig {
                        command: Some(PathBuf::from("/usr/local/bin/whisper-cli")),
                        args: vec!["--threads".into(), "6".into()],
                        model_path: Some(PathBuf::from(
                            "/opt/muesli/models/ggml-large-v3-turbo.bin",
                        )),
                        device: Some("auto".into()),
                    }),
                },
                diarization: None,
                summarization: Some(ProviderSelection {
                    provider: ProviderKind::OpenAi,
                    model: "gpt-5-mini".into(),
                    credential: CredentialReference::Environment {
                        variable: "OPENAI_API_KEY".into(),
                    },
                    language: None,
                    runtime: None,
                }),
                template: SummaryTemplate {
                    id: "default".into(),
                    name: "Default".into(),
                    system_prompt: "Summarize faithfully.".into(),
                    output_instructions: "Return summary.".into(),
                },
                verification: VerificationStatus::Unchecked,
            },
            selection_provenance: Some(SessionSelectionProvenance {
                preset_id: Some("daily-default".into()),
                transcription_profile_id: Some("local-whisper".into()),
                summarization_profile_id: Some("openai-summary".into()),
                diarization_profile_id: None,
                template_id: "default".into(),
            }),
            finalization: FinalizationMetadata {
                diarization: FinalizationStepMetadata {
                    outcome: FinalizationStepOutcome::Skipped,
                    retries: 0,
                    detail: Some("no diarization provider configured".into()),
                },
                summarization: FinalizationStepMetadata {
                    outcome: FinalizationStepOutcome::Applied,
                    retries: 0,
                    detail: None,
                },
            },
            artifact_dir: PathBuf::from("/tmp/meetings"),
            status: SessionStatus::Finalized,
            retention: meeting_domain::RetentionPolicy::default(),
        }
    }

    #[test]
    fn request_round_trip_is_stable() {
        let request = RequestEnvelope::new(DaemonRequest::StartSession {
            request: StartSessionRequest {
                title: "Weekly Sync".into(),
                slug: "weekly-sync".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: Some("openai-summary".into()),
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: Some("daily-default".into()),
                output_root_override: None,
            },
        });

        let encoded = serde_json::to_string(&request).expect("serializes");
        let decoded: RequestEnvelope = serde_json::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded, request);
    }

    #[test]
    fn response_round_trip_is_stable() {
        let request_id =
            Uuid::parse_str("64bdce5d-d59d-4ef8-b4f3-c3061710dd1e").expect("valid uuid");
        let response = ResponseEnvelope::new(
            request_id,
            DaemonResponse::StartSessionResult {
                result: StartSessionResult {
                    session_id: request_id,
                    artifact_dir: PathBuf::from("/tmp/Meetings/2026-03-16/weekly-sync"),
                    status: SessionStatus::Recording,
                },
            },
        );

        let encoded = serde_json::to_string(&response).expect("serializes");
        let decoded: ResponseEnvelope = serde_json::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded, response);
    }

    #[test]
    fn event_round_trip_is_stable() {
        let event = EventEnvelope::new(DaemonEvent::TranscriptDelta {
            session_id: Uuid::parse_str("64bdce5d-d59d-4ef8-b4f3-c3061710dd1e")
                .expect("valid uuid"),
            events: vec![TranscriptEvent {
                utterance_id: "utt-1".into(),
                start_ms: 0,
                end_ms: 900,
                text: "Filesystem-first wins.".into(),
                speaker_label: Some("Alex".into()),
                confidence: Some(0.94),
                source: meeting_domain::TranscriptSource::Live,
                state: meeting_domain::TranscriptState::Partial,
            }],
        });

        let encoded = serde_json::to_string(&event).expect("serializes");
        let decoded: EventEnvelope = serde_json::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded, event);
    }

    #[test]
    fn import_request_fixture_matches_canonical_json() {
        let request = RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::parse_str("d12465dd-3346-43d7-8e19-f4c763ddfa10")
                .expect("request id"),
            payload: DaemonRequest::ImportSession {
                request: ImportSessionRequest {
                    title: "Weekly Sync".into(),
                    slug: "weekly-sync".into(),
                    started_at: Utc
                        .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                        .single()
                        .expect("time"),
                    transcript_path: PathBuf::from("/tmp/sample.srt"),
                    audio_path: Some(PathBuf::from("/tmp/audio.wav")),
                    summarization_profile_id: Some("openai-summary".into()),
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    output_root_override: None,
                },
            },
        };
        let encoded = serde_json::to_string_pretty(&request).expect("serializes");
        let expected =
            fs::read_to_string(fixture_path("import-session.request.json")).expect("fixture");

        assert_eq!(encoded, expected.trim_end());
    }

    #[test]
    fn subscribe_request_fixture_matches_canonical_json() {
        let request = RequestEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::parse_str("8595c325-cd43-46d2-b678-eb0c09a32995")
                .expect("request id"),
            payload: DaemonRequest::SubscribeEvents { session_id: None },
        };
        let encoded = serde_json::to_string_pretty(&request).expect("serializes");
        let expected =
            fs::read_to_string(fixture_path("subscribe-events.request.json")).expect("fixture");

        assert_eq!(encoded, expected.trim_end());
    }

    #[test]
    fn import_result_fixture_matches_canonical_json() {
        let response = ResponseEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::parse_str("d12465dd-3346-43d7-8e19-f4c763ddfa10")
                .expect("request id"),
            payload: DaemonResponse::ImportResult {
                result: OperationResult {
                    session_id: sample_session().id,
                    note_path: PathBuf::from("/tmp/repo/Meetings/2026-03-16/weekly-sync/note.md"),
                    status: SessionStatus::Finalized,
                },
            },
        };
        let encoded = serde_json::to_string_pretty(&response).expect("serializes");
        let expected =
            fs::read_to_string(fixture_path("import-result.response.json")).expect("fixture");

        assert_eq!(encoded, expected.trim_end());
    }

    #[test]
    fn subscribe_result_fixture_matches_canonical_json() {
        let response = ResponseEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::parse_str("8595c325-cd43-46d2-b678-eb0c09a32995")
                .expect("request id"),
            payload: DaemonResponse::SubscriptionStarted { session_id: None },
        };
        let encoded = serde_json::to_string_pretty(&response).expect("serializes");
        let expected = fs::read_to_string(fixture_path("subscription-started.response.json"))
            .expect("fixture");

        assert_eq!(encoded, expected.trim_end());
    }

    #[test]
    fn status_event_fixture_matches_canonical_json() {
        let event = EventEnvelope::new(DaemonEvent::SessionStatusUpdated {
            session_id: sample_session().id,
            status: SessionStatus::Finalized,
            at: Utc
                .with_ymd_and_hms(2026, 3, 16, 21, 3, 0)
                .single()
                .expect("time"),
        });
        let encoded = serde_json::to_string_pretty(&event).expect("serializes");
        let expected =
            fs::read_to_string(fixture_path("session-status.event.json")).expect("fixture");

        assert_eq!(encoded, expected.trim_end());
    }

    #[test]
    fn finalization_progress_fixture_matches_canonical_json() {
        let event = EventEnvelope::new(DaemonEvent::FinalizationProgress {
            session_id: sample_session().id,
            stage: FinalizationStage::Diarizing,
            percent: 55,
        });
        let encoded = serde_json::to_string_pretty(&event).expect("serializes");
        let expected =
            fs::read_to_string(fixture_path("finalization-progress.event.json")).expect("fixture");

        assert_eq!(encoded, expected.trim_end());
    }

    #[test]
    fn stale_client_protocol_is_rejected() {
        let message = ClientMessage::Request(RequestEnvelope {
            protocol_version: PROTOCOL_VERSION - 1,
            request_id: Uuid::nil(),
            payload: DaemonRequest::GetStatus,
        });

        let error = validate_client_message_protocol(&message).expect_err("must reject");
        assert!(error
            .to_string()
            .contains("protocol version mismatch with client"));
    }

    #[test]
    fn stale_daemon_protocol_is_rejected() {
        let message = ServerMessage::Response(ResponseEnvelope {
            protocol_version: PROTOCOL_VERSION - 1,
            request_id: Uuid::nil(),
            payload: DaemonResponse::SubscriptionStopped,
        });

        let error = validate_server_message_protocol(&message).expect_err("must reject");
        assert!(error
            .to_string()
            .contains("protocol version mismatch with daemon"));
    }
}
