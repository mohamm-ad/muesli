use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use meeting_domain::{
    ActionItem, CredentialReference, MeetingInsights, MeetingSession, ProviderKind,
    ProviderProfile, ProviderSelection, SummaryTemplate, TranscriptEvent, TranscriptSource,
    TranscriptState, VerificationStatus,
};
use meeting_provider_api::{
    DiarizationProvider, DiarizationRequest, ProviderError, SummaryProvider, SummaryRequest,
    TranscriptionProvider, TranscriptionRequest,
};
use std::path::PathBuf;

pub fn sample_template() -> SummaryTemplate {
    SummaryTemplate {
        id: "default".into(),
        name: "Default".into(),
        system_prompt: "Summarize faithfully.".into(),
        output_instructions: "Return summary, decisions, and action items.".into(),
    }
}

pub fn sample_provider_profile() -> ProviderProfile {
    ProviderProfile {
        name: "default".into(),
        transcription: ProviderSelection {
            provider: ProviderKind::OpenAi,
            model: "gpt-4o-transcribe".into(),
            credential: CredentialReference::Environment {
                variable: "OPENAI_API_KEY".into(),
            },
        },
        diarization: Some(ProviderSelection {
            provider: ProviderKind::Deepgram,
            model: "nova-3".into(),
            credential: CredentialReference::Environment {
                variable: "DEEPGRAM_API_KEY".into(),
            },
        }),
        summarization: ProviderSelection {
            provider: ProviderKind::Anthropic,
            model: "claude-3-7-sonnet-latest".into(),
            credential: CredentialReference::Environment {
                variable: "ANTHROPIC_API_KEY".into(),
            },
        },
        template: sample_template(),
        verification: VerificationStatus::Unchecked,
    }
}

pub fn sample_session() -> MeetingSession {
    let started_at = Utc
        .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
        .single()
        .expect("timestamp");
    let mut session = MeetingSession::new(
        "Weekly Sync",
        "weekly-sync",
        started_at,
        PathBuf::new(),
        sample_provider_profile(),
    );
    session.start_recording().expect("recording");
    session
        .stop_recording(started_at + chrono::Duration::minutes(30))
        .expect("stopped");
    session
}

pub fn sample_transcript() -> Vec<TranscriptEvent> {
    vec![
        TranscriptEvent {
            utterance_id: "utt-1".into(),
            start_ms: 0,
            end_ms: 1_800,
            text: "We should keep notes in markdown.".into(),
            speaker_label: None,
            confidence: Some(0.94),
            source: TranscriptSource::Live,
            state: TranscriptState::Final,
        },
        TranscriptEvent {
            utterance_id: "utt-2".into(),
            start_ms: 1_900,
            end_ms: 3_700,
            text: "That lets people run their own automations.".into(),
            speaker_label: None,
            confidence: Some(0.93),
            source: TranscriptSource::Live,
            state: TranscriptState::Final,
        },
    ]
}

pub fn sample_diarized_transcript() -> Vec<TranscriptEvent> {
    vec![
        TranscriptEvent {
            speaker_label: Some("Alex".into()),
            source: TranscriptSource::PostProcessed,
            ..sample_transcript()[0].clone()
        },
        TranscriptEvent {
            speaker_label: Some("Sam".into()),
            source: TranscriptSource::PostProcessed,
            ..sample_transcript()[1].clone()
        },
    ]
}

pub fn sample_insights() -> MeetingInsights {
    MeetingInsights {
        summary: "The team aligned on filesystem-first meeting notes.".into(),
        decisions: vec![
            "Ship a daemon plus TUI architecture.".into(),
            "Favor post-call diarization for final quality.".into(),
        ],
        action_items: vec![ActionItem {
            owner: Some("Alex".into()),
            text: "Prototype provider verification flows.".into(),
            due: Some("2026-03-20".into()),
        }],
    }
}

#[derive(Debug, Clone)]
pub struct MockTranscriptionProvider {
    transcript: Vec<TranscriptEvent>,
}

impl MockTranscriptionProvider {
    pub fn new(transcript: Vec<TranscriptEvent>) -> Self {
        Self { transcript }
    }
}

#[async_trait]
impl TranscriptionProvider for MockTranscriptionProvider {
    async fn transcribe(
        &self,
        _request: TranscriptionRequest,
    ) -> Result<Vec<TranscriptEvent>, ProviderError> {
        Ok(self.transcript.clone())
    }
}

#[derive(Debug, Clone)]
pub struct MockDiarizationProvider {
    transcript: Vec<TranscriptEvent>,
}

impl MockDiarizationProvider {
    pub fn new(transcript: Vec<TranscriptEvent>) -> Self {
        Self { transcript }
    }
}

#[async_trait]
impl DiarizationProvider for MockDiarizationProvider {
    async fn diarize(
        &self,
        _request: DiarizationRequest,
    ) -> Result<Vec<TranscriptEvent>, ProviderError> {
        Ok(self.transcript.clone())
    }
}

#[derive(Debug, Clone)]
pub struct MockSummaryProvider {
    insights: MeetingInsights,
}

impl MockSummaryProvider {
    pub fn new(insights: MeetingInsights) -> Self {
        Self { insights }
    }
}

#[async_trait]
impl SummaryProvider for MockSummaryProvider {
    async fn summarize(&self, _request: SummaryRequest) -> Result<MeetingInsights, ProviderError> {
        Ok(self.insights.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_session_is_ready_for_finalization() {
        assert_eq!(
            sample_session().status,
            meeting_domain::SessionStatus::Captured
        );
    }
}
