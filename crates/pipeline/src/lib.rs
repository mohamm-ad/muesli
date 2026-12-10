use meeting_domain::{
    FinalizationMetadata, FinalizationStepMetadata, FinalizationStepOutcome, MeetingInsights,
    MeetingSession, TranscriptEvent,
};
use meeting_export_markdown::render_note;
use meeting_provider_api::{
    AudioReference, DiarizationProvider, DiarizationRequest, ProviderFailure, SummaryProvider,
    SummaryRequest, TranscriptionProvider, TranscriptionRequest,
};
use meeting_storage::{ArtifactLayout, SessionArtifacts, StorageError, StorageIndex};
use thiserror::Error;

pub struct PipelineCoordinator<T, D, S> {
    transcription: T,
    diarization: Option<D>,
    summarization: S,
}

impl<T, D, S> PipelineCoordinator<T, D, S>
where
    T: TranscriptionProvider,
    D: DiarizationProvider,
    S: SummaryProvider,
{
    pub fn new(transcription: T, diarization: Option<D>, summarization: S) -> Self {
        Self {
            transcription,
            diarization,
            summarization,
        }
    }

    pub async fn finalize(
        &self,
        layout: &ArtifactLayout,
        index: &StorageIndex,
        request: FinalizeRequest,
    ) -> Result<FinalizeResult, PipelineError> {
        let mut session = request.session;
        session.begin_finalization()?;

        let transcript = self
            .transcription
            .transcribe(TranscriptionRequest {
                session_id: session.id,
                audio: request.audio.clone(),
                language: session.provider_profile.transcription.language.clone(),
            })
            .await?
            .value;

        let (transcript, diarization_metadata) = match &self.diarization {
            Some(diarizer) => {
                let result = diarizer
                    .diarize(DiarizationRequest {
                        session_id: session.id,
                        audio: request.audio,
                        transcript,
                    })
                    .await?;
                (
                    result.value,
                    FinalizationStepMetadata {
                        outcome: FinalizationStepOutcome::Applied,
                        retries: result.retries,
                        detail: Some("speaker labels applied".into()),
                    },
                )
            }
            None => (
                transcript,
                FinalizationStepMetadata {
                    outcome: FinalizationStepOutcome::Skipped,
                    retries: 0,
                    detail: Some("no diarization provider configured".into()),
                },
            ),
        };

        let insights = self
            .summarization
            .summarize(SummaryRequest {
                session_id: session.id,
                meeting_title: session.title.clone(),
                template: session.provider_profile.template.clone(),
                transcript: transcript.clone(),
            })
            .await?;
        session.finalization = FinalizationMetadata {
            diarization: diarization_metadata,
            summarization: FinalizationStepMetadata {
                outcome: FinalizationStepOutcome::Applied,
                retries: insights.retries,
                detail: None,
            },
        };
        let insights = insights.value;

        let artifacts = layout.for_session(&session);
        session.artifact_dir = artifacts.session_dir.clone();
        session.mark_finalized()?;

        let note_markdown = render_note(&session, &insights, &transcript);
        let persisted = layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
        index.upsert_session(&session)?;

        Ok(FinalizeResult {
            session,
            transcript,
            insights,
            note_markdown,
            artifacts: persisted,
        })
    }
}

#[derive(Debug, Clone)]
pub struct FinalizeRequest {
    pub session: MeetingSession,
    pub audio: AudioReference,
}

#[derive(Debug, Clone)]
pub struct FinalizeResult {
    pub session: MeetingSession,
    pub transcript: Vec<TranscriptEvent>,
    pub insights: MeetingInsights,
    pub note_markdown: String,
    pub artifacts: SessionArtifacts,
}

#[derive(Debug, Error)]
pub enum PipelineError {
    #[error("domain error: {0}")]
    Domain(#[from] meeting_domain::DomainError),
    #[error("provider error: {0}")]
    Provider(#[from] ProviderFailure),
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
}
