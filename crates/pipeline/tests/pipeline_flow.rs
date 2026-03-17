use meeting_pipeline::{FinalizeRequest, PipelineCoordinator};
use meeting_provider_api::AudioReference;
use meeting_storage::{ArtifactLayout, StorageIndex};
use meeting_test_support::{
    sample_diarized_transcript, sample_insights, sample_session, sample_transcript,
    MockDiarizationProvider, MockSummaryProvider, MockTranscriptionProvider,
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
