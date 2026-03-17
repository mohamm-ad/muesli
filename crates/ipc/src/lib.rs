use chrono::{DateTime, Utc};
use meeting_domain::{MeetingSession, SessionSource, SessionStatus, TranscriptEvent};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 2;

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
        .join("oss-meeting-tui")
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

impl EventEnvelope {
    pub fn new(payload: DaemonEvent) -> Self {
        Self {
            protocol_version: PROTOCOL_VERSION,
            payload,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum DaemonRequest {
    GetStatus,
    ListSessions,
    GetSession { session_id: Uuid },
    ImportSession { request: ImportSessionRequest },
    RerunSummary { request: RerunSummaryRequest },
    VerifyProfile { profile_name: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
#[allow(clippy::large_enum_variant)]
pub enum DaemonResponse {
    Status { status: DaemonStatus },
    Sessions { sessions: Vec<SessionSummary> },
    SessionDetail { detail: SessionDetail },
    ImportResult { result: OperationResult },
    RerunResult { result: OperationResult },
    ProfileVerification { result: ProfileVerificationResult },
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
    FinalizationProgress {
        session_id: Uuid,
        stage: FinalizationStage,
        percent: u8,
    },
    ProfileVerification {
        result: ProfileVerificationResult,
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
    pub profile_names: Vec<String>,
    pub template_ids: Vec<String>,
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
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportSessionRequest {
    pub title: String,
    pub slug: String,
    pub started_at: DateTime<Utc>,
    pub transcript_path: PathBuf,
    pub audio_path: Option<PathBuf>,
    pub profile_name: String,
    pub template_id: String,
    pub output_root_override: Option<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RerunSummaryRequest {
    pub session_id: Uuid,
    pub profile_name: String,
    pub template_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperationResult {
    pub session_id: Uuid,
    pub note_path: PathBuf,
    pub status: SessionStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileVerificationResult {
    pub profile_name: String,
    pub ok: bool,
    pub detail: String,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FinalizationStage {
    Importing,
    Summarizing,
    Exporting,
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

    async fn read_server_message(&mut self) -> Result<ServerMessage, IpcError> {
        let mut line = String::new();
        let bytes = self.reader.read_line(&mut line).await?;
        if bytes == 0 {
            return Err(IpcError::Protocol("connection closed".into()));
        }
        Ok(serde_json::from_str(line.trim_end())?)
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
    Ok(serde_json::from_str(line.trim_end())?)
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
        CredentialReference, ImportMetadata, ProviderKind, ProviderProfile, ProviderSelection,
        SummaryTemplate, TranscriptFormat, VerificationStatus,
    };
    use std::fs;

    fn fixture_path(relative: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/contracts/ipc")
            .join(relative)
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
            capture: meeting_domain::CapturePlan::default(),
            source: SessionSource::ImportedTranscriptWithAudio,
            import: Some(ImportMetadata {
                transcript_format: TranscriptFormat::Srt,
                original_transcript_file_name: "sample.srt".into(),
                original_audio_file_name: Some("audio.wav".into()),
            }),
            provider_profile: ProviderProfile {
                name: "default".into(),
                transcription: ProviderSelection {
                    provider: ProviderKind::OpenAi,
                    model: "gpt-4o-transcribe".into(),
                    credential: CredentialReference::Environment {
                        variable: "OPENAI_API_KEY".into(),
                    },
                },
                diarization: None,
                summarization: ProviderSelection {
                    provider: ProviderKind::Anthropic,
                    model: "claude".into(),
                    credential: CredentialReference::Environment {
                        variable: "ANTHROPIC_API_KEY".into(),
                    },
                },
                template: SummaryTemplate {
                    id: "default".into(),
                    name: "Default".into(),
                    system_prompt: "Summarize faithfully.".into(),
                    output_instructions: "Return summary.".into(),
                },
                verification: VerificationStatus::Unchecked,
            },
            artifact_dir: PathBuf::from("/tmp/meetings"),
            status: SessionStatus::Finalized,
            retention: meeting_domain::RetentionPolicy::default(),
        }
    }

    #[test]
    fn request_round_trip_is_stable() {
        let request = RequestEnvelope::new(DaemonRequest::ImportSession {
            request: ImportSessionRequest {
                title: "Weekly Sync".into(),
                slug: "weekly-sync".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                transcript_path: PathBuf::from("/tmp/sample.srt"),
                audio_path: Some(PathBuf::from("/tmp/audio.wav")),
                profile_name: "default".into(),
                template_id: "default".into(),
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
            DaemonResponse::ImportResult {
                result: OperationResult {
                    session_id: request_id,
                    note_path: PathBuf::from("/tmp/note.md"),
                    status: SessionStatus::Finalized,
                },
            },
        );

        let encoded = serde_json::to_string(&response).expect("serializes");
        let decoded: ResponseEnvelope = serde_json::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded, response);
    }

    #[test]
    fn event_round_trip_is_stable() {
        let event = EventEnvelope::new(DaemonEvent::SessionStatusUpdated {
            session_id: Uuid::parse_str("64bdce5d-d59d-4ef8-b4f3-c3061710dd1e")
                .expect("valid uuid"),
            status: SessionStatus::Finalized,
            at: Utc
                .with_ymd_and_hms(2026, 3, 16, 21, 3, 0)
                .single()
                .expect("time"),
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
                    profile_name: "default".into(),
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
    fn import_result_fixture_matches_canonical_json() {
        let response = ResponseEnvelope {
            protocol_version: PROTOCOL_VERSION,
            request_id: Uuid::parse_str("d12465dd-3346-43d7-8e19-f4c763ddfa10")
                .expect("request id"),
            payload: DaemonResponse::ImportResult {
                result: OperationResult {
                    session_id: sample_session().id,
                    note_path: PathBuf::from("/tmp/repo/Meetings/2026/03/16/weekly-sync/note.md"),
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
}
