use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use thiserror::Error;
use uuid::Uuid;

pub const FORMAT_VERSION: u32 = 4;

pub const fn default_format_version() -> u32 {
    FORMAT_VERSION
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeetingSession {
    #[serde(default = "default_format_version")]
    pub format_version: u32,
    pub id: Uuid,
    pub title: String,
    pub slug: String,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    pub participants: Vec<String>,
    pub capture: CapturePlan,
    #[serde(default = "default_session_source")]
    pub source: SessionSource,
    #[serde(default)]
    pub import: Option<ImportMetadata>,
    pub provider_profile: ProviderProfile,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selection_provenance: Option<SessionSelectionProvenance>,
    #[serde(default)]
    pub finalization: FinalizationMetadata,
    pub artifact_dir: PathBuf,
    pub status: SessionStatus,
    pub retention: RetentionPolicy,
}

impl MeetingSession {
    pub fn new(
        title: impl Into<String>,
        slug: impl Into<String>,
        started_at: DateTime<Utc>,
        artifact_dir: impl Into<PathBuf>,
        provider_profile: ProviderProfile,
    ) -> Self {
        Self {
            format_version: FORMAT_VERSION,
            id: Uuid::new_v4(),
            title: title.into(),
            slug: slug.into(),
            started_at,
            ended_at: None,
            participants: Vec::new(),
            capture: CapturePlan::default(),
            source: SessionSource::LiveCapture,
            import: None,
            provider_profile,
            selection_provenance: None,
            finalization: FinalizationMetadata::default(),
            artifact_dir: artifact_dir.into(),
            status: SessionStatus::Draft,
            retention: RetentionPolicy::default(),
        }
    }

    pub fn start_recording(&mut self) -> Result<(), DomainError> {
        match self.status {
            SessionStatus::Draft => {
                self.status = SessionStatus::Recording;
                Ok(())
            }
            _ => Err(DomainError::InvalidTransition {
                from: self.status.clone(),
                to: "recording",
            }),
        }
    }

    pub fn stop_recording(&mut self, ended_at: DateTime<Utc>) -> Result<(), DomainError> {
        match self.status {
            SessionStatus::Recording => {
                self.ended_at = Some(ended_at);
                self.status = SessionStatus::Captured;
                Ok(())
            }
            _ => Err(DomainError::InvalidTransition {
                from: self.status.clone(),
                to: "captured",
            }),
        }
    }

    pub fn begin_finalization(&mut self) -> Result<(), DomainError> {
        match self.status {
            SessionStatus::Captured => {
                self.status = SessionStatus::Finalizing;
                Ok(())
            }
            _ => Err(DomainError::InvalidTransition {
                from: self.status.clone(),
                to: "finalizing",
            }),
        }
    }

    pub fn mark_finalized(&mut self) -> Result<(), DomainError> {
        match self.status {
            SessionStatus::Finalizing => {
                self.status = SessionStatus::Finalized;
                Ok(())
            }
            _ => Err(DomainError::InvalidTransition {
                from: self.status.clone(),
                to: "finalized",
            }),
        }
    }

    pub fn mark_failed(&mut self, reason: impl Into<String>) {
        self.status = SessionStatus::Failed(reason.into());
    }
}

pub fn default_session_source() -> SessionSource {
    SessionSource::LiveCapture
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionSource {
    LiveCapture,
    ImportedTranscript,
    ImportedTranscriptWithAudio,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ImportMetadata {
    pub transcript_format: TranscriptFormat,
    pub original_transcript_file_name: String,
    pub original_audio_file_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TranscriptFormat {
    Jsonl,
    Srt,
    Vtt,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapturePlan {
    pub include_system_audio: bool,
    pub include_microphone: bool,
}

impl Default for CapturePlan {
    fn default() -> Self {
        Self {
            include_system_audio: true,
            include_microphone: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub retain_audio: bool,
    pub retain_provider_payloads: bool,
    pub retain_debug_artifacts: bool,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            retain_audio: true,
            retain_provider_payloads: false,
            retain_debug_artifacts: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FinalizationMetadata {
    #[serde(default)]
    pub diarization: FinalizationStepMetadata,
    #[serde(default)]
    pub summarization: FinalizationStepMetadata,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct FinalizationStepMetadata {
    #[serde(default)]
    pub outcome: FinalizationStepOutcome,
    #[serde(default)]
    pub retries: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "kebab-case")]
pub enum FinalizationStepOutcome {
    #[default]
    Pending,
    Applied,
    Skipped,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum SessionStatus {
    Draft,
    Recording,
    Captured,
    Finalizing,
    Finalized,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderProfile {
    pub name: String,
    pub transcription: ProviderSelection,
    pub diarization: Option<ProviderSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization: Option<ProviderSelection>,
    pub template: SummaryTemplate,
    pub verification: VerificationStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderSelection {
    pub provider: ProviderKind,
    pub model: String,
    pub credential: CredentialReference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<LocalRuntimeConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LocalRuntimeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKind {
    OpenAi,
    Deepgram,
    Google,
    Anthropic,
    Ollama,
    LocalSidecar,
    WhisperCpp,
    Nemo,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum CredentialReference {
    Environment { variable: String },
    Keychain { service: String, account: String },
    NotRequired,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum VerificationStatus {
    Unchecked,
    Verified {
        verified_at: DateTime<Utc>,
    },
    Failed {
        checked_at: DateTime<Utc>,
        reason: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SummaryTemplate {
    pub id: String,
    pub name: String,
    pub system_prompt: String,
    pub output_instructions: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSetup {
    pub transcription_profile_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_profile_id: Option<String>,
    pub diarization_profile_id: Option<String>,
    pub template_id: String,
    pub capture: CapturePlan,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionPreset {
    pub id: String,
    pub name: String,
    pub setup: SessionSetup,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SessionPresetsDocument {
    #[serde(default)]
    pub default_session_preset: Option<String>,
    #[serde(default)]
    pub session_presets: BTreeMap<String, SessionPreset>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionSelectionProvenance {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcription_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summarization_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diarization_profile_id: Option<String>,
    pub template_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MeetingInsights {
    pub summary: String,
    pub decisions: Vec<String>,
    pub action_items: Vec<ActionItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ActionItem {
    pub owner: Option<String>,
    pub text: String,
    pub due: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TranscriptEvent {
    pub utterance_id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub speaker_label: Option<String>,
    pub confidence: Option<f32>,
    pub source: TranscriptSource,
    pub state: TranscriptState,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TranscriptSource {
    Live,
    PostProcessed,
    Imported,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum TranscriptState {
    Partial,
    Final,
}

pub fn merge_transcript_event(
    mut existing: Vec<TranscriptEvent>,
    incoming: TranscriptEvent,
) -> Vec<TranscriptEvent> {
    if let Some(position) = existing
        .iter()
        .position(|event| event.utterance_id == incoming.utterance_id)
    {
        let should_replace = matches!(existing[position].state, TranscriptState::Partial)
            || matches!(incoming.state, TranscriptState::Final);
        if should_replace {
            existing[position] = incoming;
        }
    } else {
        existing.push(incoming);
    }

    existing.sort_by(|left, right| {
        left.start_ms
            .cmp(&right.start_ms)
            .then(left.end_ms.cmp(&right.end_ms))
            .then(left.utterance_id.cmp(&right.utterance_id))
    });
    existing
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DomainError {
    #[error("invalid session transition from {from:?} to {to}")]
    InvalidTransition {
        from: SessionStatus,
        to: &'static str,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn fixed_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
            .single()
            .expect("fixed timestamp")
    }

    fn sample_profile() -> ProviderProfile {
        ProviderProfile {
            name: "default".into(),
            transcription: ProviderSelection {
                provider: ProviderKind::OpenAi,
                model: "gpt-4o-transcribe".into(),
                credential: CredentialReference::Environment {
                    variable: "OPENAI_API_KEY".into(),
                },
                language: None,
                runtime: None,
            },
            diarization: Some(ProviderSelection {
                provider: ProviderKind::Deepgram,
                model: "nova-3".into(),
                credential: CredentialReference::Environment {
                    variable: "DEEPGRAM_API_KEY".into(),
                },
                language: None,
                runtime: None,
            }),
            summarization: Some(ProviderSelection {
                provider: ProviderKind::Anthropic,
                model: "claude-3-7-sonnet-latest".into(),
                credential: CredentialReference::Environment {
                    variable: "ANTHROPIC_API_KEY".into(),
                },
                language: None,
                runtime: None,
            }),
            template: SummaryTemplate {
                id: "default".into(),
                name: "Default".into(),
                system_prompt: "Summarize faithfully.".into(),
                output_instructions: "Return summary, decisions, and action items.".into(),
            },
            verification: VerificationStatus::Unchecked,
        }
    }

    #[test]
    fn session_state_transitions_follow_happy_path() {
        let started_at = fixed_time();
        let mut session = MeetingSession::new(
            "Weekly Sync",
            "weekly-sync",
            started_at,
            "",
            sample_profile(),
        );

        session.start_recording().expect("recording should start");
        session
            .stop_recording(started_at + chrono::Duration::minutes(25))
            .expect("recording should stop");
        session
            .begin_finalization()
            .expect("finalization should begin");
        session.mark_finalized().expect("finalization should end");

        assert_eq!(session.status, SessionStatus::Finalized);
        assert!(session.ended_at.is_some());
    }

    #[test]
    fn invalid_transition_is_rejected() {
        let mut session = MeetingSession::new(
            "Weekly Sync",
            "weekly-sync",
            fixed_time(),
            "",
            sample_profile(),
        );

        let error = session
            .begin_finalization()
            .expect_err("must not skip capture");
        assert_eq!(
            error,
            DomainError::InvalidTransition {
                from: SessionStatus::Draft,
                to: "finalizing",
            }
        );
    }

    #[test]
    fn invalid_transitions_are_rejected_across_the_state_machine() {
        let started_at = fixed_time();
        let mut draft = MeetingSession::new(
            "Weekly Sync",
            "weekly-sync",
            started_at,
            "",
            sample_profile(),
        );
        assert!(matches!(
            draft.stop_recording(started_at + chrono::Duration::minutes(5)),
            Err(DomainError::InvalidTransition {
                from: SessionStatus::Draft,
                to: "captured",
            })
        ));
        assert!(matches!(
            draft.mark_finalized(),
            Err(DomainError::InvalidTransition {
                from: SessionStatus::Draft,
                to: "finalized",
            })
        ));

        draft.start_recording().expect("recording should start");
        assert!(matches!(
            draft.begin_finalization(),
            Err(DomainError::InvalidTransition {
                from: SessionStatus::Recording,
                to: "finalizing",
            })
        ));

        draft
            .stop_recording(started_at + chrono::Duration::minutes(25))
            .expect("recording should stop");
        assert!(matches!(
            draft.start_recording(),
            Err(DomainError::InvalidTransition {
                from: SessionStatus::Captured,
                to: "recording",
            })
        ));

        draft
            .begin_finalization()
            .expect("finalization should begin");
        assert!(matches!(
            draft.stop_recording(started_at + chrono::Duration::minutes(30)),
            Err(DomainError::InvalidTransition {
                from: SessionStatus::Finalizing,
                to: "captured",
            })
        ));

        draft.mark_finalized().expect("finalization should end");
        assert!(matches!(
            draft.begin_finalization(),
            Err(DomainError::InvalidTransition {
                from: SessionStatus::Finalized,
                to: "finalizing",
            })
        ));
    }

    #[test]
    fn new_sessions_carry_the_current_format_version() {
        let session = MeetingSession::new(
            "Weekly Sync",
            "weekly-sync",
            fixed_time(),
            "",
            sample_profile(),
        );

        assert_eq!(session.format_version, FORMAT_VERSION);
        assert_eq!(session.source, SessionSource::LiveCapture);
        assert_eq!(session.import, None);
        assert_eq!(session.selection_provenance, None);
        assert_eq!(session.finalization, FinalizationMetadata::default());
    }

    #[test]
    fn imported_session_metadata_round_trips() {
        let mut session = MeetingSession::new(
            "Imported Session",
            "imported-session",
            fixed_time(),
            "",
            sample_profile(),
        );
        session.source = SessionSource::ImportedTranscriptWithAudio;
        session.import = Some(ImportMetadata {
            transcript_format: TranscriptFormat::Srt,
            original_transcript_file_name: "sample.srt".into(),
            original_audio_file_name: Some("audio.wav".into()),
        });
        session.selection_provenance = Some(SessionSelectionProvenance {
            preset_id: Some("local-default".into()),
            transcription_profile_id: Some("whisper-local".into()),
            summarization_profile_id: Some("summary-default".into()),
            diarization_profile_id: Some("deepgram-diarize".into()),
            template_id: "default".into(),
        });
        session.finalization = FinalizationMetadata {
            diarization: FinalizationStepMetadata {
                outcome: FinalizationStepOutcome::Applied,
                retries: 1,
                detail: Some("speaker labels applied".into()),
            },
            summarization: FinalizationStepMetadata {
                outcome: FinalizationStepOutcome::Applied,
                retries: 0,
                detail: None,
            },
        };

        let encoded = toml::to_string(&session).expect("serializes");
        let decoded: MeetingSession = toml::from_str(&encoded).expect("deserializes");

        assert_eq!(decoded.source, SessionSource::ImportedTranscriptWithAudio);
        assert_eq!(
            decoded.import.expect("import metadata").transcript_format,
            TranscriptFormat::Srt
        );
        assert_eq!(
            decoded
                .selection_provenance
                .expect("selection provenance")
                .preset_id
                .as_deref(),
            Some("local-default")
        );
        assert_eq!(
            decoded.finalization.diarization.outcome,
            FinalizationStepOutcome::Applied
        );
        assert_eq!(decoded.finalization.diarization.retries, 1);
    }

    #[test]
    fn provider_selection_round_trips_runtime_metadata() {
        let selection = ProviderSelection {
            provider: ProviderKind::WhisperCpp,
            model: "whisper-large-v3-turbo".into(),
            credential: CredentialReference::NotRequired,
            language: None,
            runtime: Some(LocalRuntimeConfig {
                command: Some(PathBuf::from("/usr/local/bin/whisper-cli")),
                args: vec!["--threads".into(), "6".into()],
                model_path: Some(PathBuf::from("/models/ggml-large-v3-turbo.bin")),
                device: Some("metal".into()),
            }),
        };

        let encoded = toml::to_string(&selection).expect("serializes");
        let decoded: ProviderSelection = toml::from_str(&encoded).expect("deserializes");

        assert!(encoded.contains("provider = \"whisper-cpp\""));
        assert_eq!(decoded.provider, ProviderKind::WhisperCpp);
        assert_eq!(
            decoded.runtime.expect("runtime metadata").device.as_deref(),
            Some("metal")
        );
    }

    #[test]
    fn session_preset_document_round_trips() {
        let document = SessionPresetsDocument {
            default_session_preset: Some("daily-default".into()),
            session_presets: BTreeMap::from([(
                "daily-default".into(),
                SessionPreset {
                    id: "daily-default".into(),
                    name: "Daily Default".into(),
                    setup: SessionSetup {
                        transcription_profile_id: "whisper-local".into(),
                        summarization_profile_id: Some("anthropic-summary".into()),
                        diarization_profile_id: Some("deepgram-diarize".into()),
                        template_id: "default".into(),
                        capture: CapturePlan::default(),
                    },
                },
            )]),
        };

        let encoded = toml::to_string(&document).expect("serializes");
        let decoded: SessionPresetsDocument = toml::from_str(&encoded).expect("deserializes");

        assert_eq!(
            decoded.default_session_preset.as_deref(),
            Some("daily-default")
        );
        assert!(decoded.session_presets.contains_key("daily-default"));
    }

    #[test]
    fn merge_replaces_partial_event_with_final_version() {
        let existing = vec![TranscriptEvent {
            utterance_id: "utt-1".into(),
            start_ms: 0,
            end_ms: 500,
            text: "shipping sta".into(),
            speaker_label: None,
            confidence: Some(0.45),
            source: TranscriptSource::Live,
            state: TranscriptState::Partial,
        }];

        let merged = merge_transcript_event(
            existing,
            TranscriptEvent {
                utterance_id: "utt-1".into(),
                start_ms: 0,
                end_ms: 900,
                text: "shipping status is green".into(),
                speaker_label: Some("Speaker 1".into()),
                confidence: Some(0.96),
                source: TranscriptSource::PostProcessed,
                state: TranscriptState::Final,
            },
        );

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].text, "shipping status is green");
        assert_eq!(merged[0].speaker_label.as_deref(), Some("Speaker 1"));
        assert_eq!(merged[0].state, TranscriptState::Final);
    }

    #[test]
    fn merge_keeps_existing_final_when_incoming_event_is_partial() {
        let existing = vec![TranscriptEvent {
            utterance_id: "utt-1".into(),
            start_ms: 0,
            end_ms: 900,
            text: "shipping status is green".into(),
            speaker_label: Some("Speaker 1".into()),
            confidence: Some(0.96),
            source: TranscriptSource::PostProcessed,
            state: TranscriptState::Final,
        }];

        let merged = merge_transcript_event(
            existing,
            TranscriptEvent {
                utterance_id: "utt-1".into(),
                start_ms: 0,
                end_ms: 400,
                text: "shipping".into(),
                speaker_label: None,
                confidence: Some(0.40),
                source: TranscriptSource::Live,
                state: TranscriptState::Partial,
            },
        );

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].text, "shipping status is green");
        assert_eq!(merged[0].state, TranscriptState::Final);
    }

    #[test]
    fn merge_sorts_events_by_start_then_end_then_id() {
        let merged = merge_transcript_event(
            vec![
                TranscriptEvent {
                    utterance_id: "utt-3".into(),
                    start_ms: 1_000,
                    end_ms: 1_200,
                    text: "third".into(),
                    speaker_label: None,
                    confidence: None,
                    source: TranscriptSource::Live,
                    state: TranscriptState::Final,
                },
                TranscriptEvent {
                    utterance_id: "utt-2".into(),
                    start_ms: 500,
                    end_ms: 900,
                    text: "second".into(),
                    speaker_label: None,
                    confidence: None,
                    source: TranscriptSource::Live,
                    state: TranscriptState::Final,
                },
            ],
            TranscriptEvent {
                utterance_id: "utt-1".into(),
                start_ms: 500,
                end_ms: 600,
                text: "first".into(),
                speaker_label: None,
                confidence: None,
                source: TranscriptSource::Live,
                state: TranscriptState::Final,
            },
        );

        assert_eq!(
            merged
                .iter()
                .map(|event| event.utterance_id.as_str())
                .collect::<Vec<_>>(),
            vec!["utt-1", "utt-2", "utt-3"]
        );
    }
}
