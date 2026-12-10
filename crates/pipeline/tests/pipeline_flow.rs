use meeting_pipeline::{FinalizeRequest, PipelineCoordinator};
use meeting_provider_api::{AudioReference, ProviderError};
use meeting_storage::{ArtifactLayout, StorageIndex};
use meeting_test_support::{
    sample_diarized_transcript, sample_insights, sample_session, sample_transcript,
    FailingSummaryProvider, MockDiarizationProvider, MockSummaryProvider,
    MockTranscriptionProvider,
};
use tempfile::tempdir;

#[tokio::test]
async fn finalize_pipeline_persists_bundle_and_indexes_session() {
    let temp_dir = tempdir().expect("tempdir");
    let layout = ArtifactLayout::new(temp_dir.path());
    let index = StorageIndex::open(temp_dir.path().join("index.db")).expect("index");

    let coordinator = PipelineCoordinator::new(
        MockTranscriptionProvider::new(sample_transcript()),
        Some(MockDiarizationProvider::new(sample_diarized_transcript())),
        MockSummaryProvider::new(sample_insights()),
    );

    let result = coordinator
        .finalize(
            &layout,
            &index,
            FinalizeRequest {
                session: sample_session(),
                audio: AudioReference {
                    path: temp_dir.path().join("fixture.wav"),
                    description: Some("fixture audio".into()),
                },
            },
        )
        .await
        .expect("pipeline finalizes");

    assert_eq!(
        result.session.status,
        meeting_domain::SessionStatus::Finalized
    );
    assert!(result
        .note_markdown
        .contains("filesystem-first meeting notes"));
    assert!(result.artifacts.note_path.exists());
    assert!(result.artifacts.session_path.exists());
    assert!(result.artifacts.transcript_path.exists());

    let sessions = index.list_sessions().expect("sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].slug, "weekly-sync");
}

#[tokio::test]
async fn finalize_pipeline_succeeds_without_diarization_provider() {
    let temp_dir = tempdir().expect("tempdir");
    let layout = ArtifactLayout::new(temp_dir.path());
    let index = StorageIndex::open(temp_dir.path().join("index.db")).expect("index");

    let coordinator = PipelineCoordinator::new(
        MockTranscriptionProvider::new(sample_transcript()),
        Option::<MockDiarizationProvider>::None,
        MockSummaryProvider::new(sample_insights()),
    );

    let result = coordinator
        .finalize(
            &layout,
            &index,
            FinalizeRequest {
                session: sample_session(),
                audio: AudioReference {
                    path: temp_dir.path().join("fixture.wav"),
                    description: Some("fixture audio".into()),
                },
            },
        )
        .await
        .expect("pipeline finalizes");

    assert_eq!(result.transcript, sample_transcript());
    assert_eq!(
        result.session.status,
        meeting_domain::SessionStatus::Finalized
    );
}

#[tokio::test]
async fn provider_failure_does_not_persist_a_false_finalized_bundle() {
    let temp_dir = tempdir().expect("tempdir");
    let layout = ArtifactLayout::new(temp_dir.path());
    let index = StorageIndex::open(temp_dir.path().join("index.db")).expect("index");

    let coordinator = PipelineCoordinator::new(
        MockTranscriptionProvider::new(sample_transcript()),
        Some(MockDiarizationProvider::new(sample_diarized_transcript())),
        FailingSummaryProvider::new(ProviderError::Timeout(
            "summary provider unavailable".into(),
        )),
    );

    let session = sample_session();
    let expected_session_dir = layout.allocate_session_dir(&session);
    let result = coordinator
        .finalize(
            &layout,
            &index,
            FinalizeRequest {
                session,
                audio: AudioReference {
                    path: temp_dir.path().join("fixture.wav"),
                    description: Some("fixture audio".into()),
                },
            },
        )
        .await;

    assert!(result.is_err());
    assert!(index.list_sessions().expect("sessions").is_empty());
    assert!(!expected_session_dir.join("note.md").exists());
}

#[tokio::test]
async fn finalize_pipeline_forwards_configured_transcription_language() {
    let temp_dir = tempdir().expect("tempdir");
    let layout = ArtifactLayout::new(temp_dir.path());
    let index = StorageIndex::open(temp_dir.path().join("index.db")).expect("index");

    let transcription = MockTranscriptionProvider::new(sample_transcript());
    let coordinator = PipelineCoordinator::new(
        transcription.clone(),
        Option::<MockDiarizationProvider>::None,
        MockSummaryProvider::new(sample_insights()),
    );

    let mut session = sample_session();
    session.provider_profile.transcription.language = Some("es".into());

    coordinator
        .finalize(
            &layout,
            &index,
            FinalizeRequest {
                session,
                audio: AudioReference {
                    path: temp_dir.path().join("fixture.wav"),
                    description: Some("fixture audio".into()),
                },
            },
        )
        .await
        .expect("pipeline finalizes");

    let requests = transcription.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].language.as_deref(), Some("es"));
}
