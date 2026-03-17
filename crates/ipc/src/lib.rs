use chrono::{DateTime, Utc};
use meeting_domain::{MeetingSession, TranscriptEvent};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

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
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum DaemonRequest {
    GetStatus,
    StartSession { session: Box<MeetingSession> },
    StopSession { session_id: Uuid },
    VerifyProfile { profile_name: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum DaemonEvent {
    SessionLifecycle {
        session_id: Uuid,
        status: LifecycleStatus,
        at: DateTime<Utc>,
    },
    TranscriptUpdate {
        session_id: Uuid,
        event: TranscriptEvent,
    },
    ProviderVerification {
        profile_name: String,
        ok: bool,
        detail: String,
    },
    FinalizationProgress {
        session_id: Uuid,
        stage: FinalizationStage,
        percent: u8,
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
#[serde(rename_all = "kebab-case")]
pub enum LifecycleStatus {
    Requested,
    Recording,
    Finalizing,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum FinalizationStage {
    Transcribing,
    Diarizing,
    Summarizing,
    Exporting,
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use meeting_domain::{
        CredentialReference, ProviderKind, ProviderProfile, ProviderSelection, SessionStatus,
        SummaryTemplate, VerificationStatus,
    };

    fn sample_session() -> MeetingSession {
        let started_at = Utc
            .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
            .single()
            .expect("fixed timestamp");
        MeetingSession {
            id: Uuid::parse_str("64bdce5d-d59d-4ef8-b4f3-c3061710dd1e").expect("valid uuid"),
            title: "Weekly Sync".into(),
            slug: "weekly-sync".into(),
            started_at,
            ended_at: None,
            participants: vec!["Alex".into(), "Sam".into()],
            capture: meeting_domain::CapturePlan::default(),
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
            status: SessionStatus::Recording,
            retention: meeting_domain::RetentionPolicy::default(),
        }
    }

    #[test]
    fn request_round_trip_is_stable() {
        let request = DaemonRequest::StartSession {
            session: Box::new(sample_session()),
        };

        let encoded = serde_json::to_string(&request).expect("serializes");
        let decoded: DaemonRequest = serde_json::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded, request);
    }

    #[test]
    fn event_round_trip_is_stable() {
        let event = DaemonEvent::FinalizationProgress {
            session_id: Uuid::parse_str("64bdce5d-d59d-4ef8-b4f3-c3061710dd1e")
                .expect("valid uuid"),
            stage: FinalizationStage::Summarizing,
            percent: 75,
        };

        let encoded = serde_json::to_string(&event).expect("serializes");
        let decoded: DaemonEvent = serde_json::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded, event);
    }
}
