use async_trait::async_trait;
use chrono::{DateTime, Utc};
use meeting_domain::{CredentialReference, MeetingInsights, SummaryTemplate, TranscriptEvent};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AudioReference {
    pub path: PathBuf,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TranscriptionRequest {
    pub session_id: Uuid,
    pub audio: AudioReference,
    pub language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiarizationRequest {
    pub session_id: Uuid,
    pub audio: AudioReference,
    pub transcript: Vec<TranscriptEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SummaryRequest {
    pub session_id: Uuid,
    pub meeting_title: String,
    pub template: SummaryTemplate,
    pub transcript: Vec<TranscriptEvent>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerificationRequest {
    pub provider_name: String,
    pub credential: CredentialReference,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VerificationResult {
    pub valid: bool,
    pub checked_at: DateTime<Utc>,
    pub detail: String,
}

#[async_trait]
pub trait TranscriptionProvider: Send + Sync {
    async fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<Vec<TranscriptEvent>, ProviderError>;
}

#[async_trait]
pub trait DiarizationProvider: Send + Sync {
    async fn diarize(
        &self,
        request: DiarizationRequest,
    ) -> Result<Vec<TranscriptEvent>, ProviderError>;
}

#[async_trait]
pub trait SummaryProvider: Send + Sync {
    async fn summarize(&self, request: SummaryRequest) -> Result<MeetingInsights, ProviderError>;
}

#[async_trait]
pub trait CredentialVerifier: Send + Sync {
    async fn verify(
        &self,
        request: VerificationRequest,
    ) -> Result<VerificationResult, ProviderError>;
}

pub fn resolve_credential_value(
    credential: &CredentialReference,
) -> Result<Option<String>, ProviderError> {
    match credential {
        CredentialReference::Environment { variable } => {
            std::env::var(variable).map(Some).map_err(|_| {
                ProviderError::Authentication(format!("missing environment variable {variable}"))
            })
        }
        CredentialReference::Keychain { service, account } => Err(ProviderError::Unsupported(
            format!("keychain credentials are not implemented yet for {service}/{account}"),
        )),
        CredentialReference::NotRequired => Ok(None),
    }
}

pub fn build_summary_prompt(request: &SummaryRequest) -> String {
    let transcript = request
        .transcript
        .iter()
        .map(|event| {
            let speaker = event.speaker_label.as_deref().unwrap_or("Unknown Speaker");
            format!(
                "[{}-{}] {}: {}",
                event.start_ms, event.end_ms, speaker, event.text
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    format!(
        "{system_prompt}\n\nMeeting title: {meeting_title}\n\nOutput instructions: {output_instructions}\n\nReturn valid JSON matching this shape exactly:\n{{\"summary\":\"...\",\"decisions\":[\"...\"],\"action_items\":[{{\"owner\":\"... or null\",\"text\":\"...\",\"due\":\"... or null\"}}]}}\n\nTranscript:\n{transcript}",
        system_prompt = request.template.system_prompt,
        meeting_title = request.meeting_title,
        output_instructions = request.template.output_instructions,
        transcript = transcript,
    )
}

pub fn parse_meeting_insights_json(input: &str) -> Result<MeetingInsights, ProviderError> {
    serde_json::from_str(input).map_err(|error| ProviderError::MalformedResponse(error.to_string()))
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProviderError {
    #[error("authentication failed: {0}")]
    Authentication(String),
    #[error("request timed out: {0}")]
    Timeout(String),
    #[error("quota exceeded: {0}")]
    Quota(String),
    #[error("malformed provider response: {0}")]
    MalformedResponse(String),
    #[error("requested model was not found: {0}")]
    ModelNotFound(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    #[error("other provider failure: {0}")]
    Other(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_request_round_trips() {
        let request = SummaryRequest {
            session_id: Uuid::parse_str("7e654ee5-d5d2-4331-9f61-8937815f8bb0").expect("uuid"),
            meeting_title: "Design Review".into(),
            template: SummaryTemplate {
                id: "default".into(),
                name: "Default".into(),
                system_prompt: "Summarize faithfully.".into(),
                output_instructions: "Return summary, decisions, and action items.".into(),
            },
            transcript: Vec::new(),
        };

        let encoded = serde_json::to_string(&request).expect("serializes");
        let decoded: SummaryRequest = serde_json::from_str(&encoded).expect("deserializes");
        assert_eq!(decoded, request);
    }
}
