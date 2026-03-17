use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use meeting_config::AppConfig;
use meeting_domain::{
    ImportMetadata, MeetingInsights, MeetingSession, ProviderProfile, ProviderSelection,
    SessionSource, SessionStatus,
};
use meeting_export_markdown::{regenerate_note, render_note};
use meeting_ipc::{
    read_client_message, write_server_message, ClientMessage, DaemonEvent, DaemonRequest,
    DaemonResponse, DaemonStatus, EventEnvelope, FinalizationStage, ImportSessionRequest,
    OperationResult, ProfileVerificationResult, RerunSummaryRequest, ResponseEnvelope,
    ServerMessage, SessionDetail, SessionSummary,
};
use meeting_provider_anthropic::{AnthropicCredentialVerifier, AnthropicSummaryProvider};
use meeting_provider_api::{
    CredentialVerifier, SummaryProvider, SummaryRequest, VerificationRequest,
};
use meeting_provider_deepgram::DeepgramCredentialVerifier;
use meeting_provider_google::{GoogleCredentialVerifier, GoogleSummaryProvider};
use meeting_provider_ollama::{OllamaCredentialVerifier, OllamaSummaryProvider};
use meeting_provider_openai::{OpenAiCredentialVerifier, OpenAiSummaryProvider};
use meeting_storage::{
    derive_session_ended_at, parse_transcript_file, ArtifactLayout, FinalizationOperation,
    FinalizationOutcome, FinalizationReceipt, SessionBundle, StorageIndex,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct DaemonService {
    inner: Arc<DaemonState>,
}

struct DaemonState {
    config_path: PathBuf,
    config: AppConfig,
    socket_path: PathBuf,
    index_path: PathBuf,
    busy: Arc<Mutex<bool>>,
}

impl DaemonService {
    pub fn from_config_path(path: impl AsRef<Path>) -> Result<Self> {
        let config_path = path.as_ref().to_path_buf();
        let config = AppConfig::load_from_path(&config_path)
            .with_context(|| format!("failed to load config {}", config_path.display()))?
            .apply_env_overrides();
        let socket_path = config.resolved_socket_path();
        let index_path = config.resolved_database_path();

        Ok(Self {
            inner: Arc::new(DaemonState {
                config_path,
                config,
                socket_path,
                index_path,
                busy: Arc::new(Mutex::new(false)),
            }),
        })
    }

    pub fn status_snapshot(&self) -> DaemonStatus {
        DaemonStatus {
            config_path: self.inner.config_path.clone(),
            socket_path: self.inner.socket_path.clone(),
            busy: false,
            profile_names: self.inner.config.profiles.keys().cloned().collect(),
            template_ids: self.inner.config.templates.keys().cloned().collect(),
        }
    }

    pub async fn serve(self) -> Result<()> {
        prepare_socket_path(&self.inner.socket_path).await?;
        let listener = UnixListener::bind(&self.inner.socket_path)
            .with_context(|| format!("failed to bind {}", self.inner.socket_path.display()))?;

        loop {
            let (stream, _) = listener.accept().await?;
            let service = self.clone();
            tokio::spawn(async move {
                let _ = service.handle_connection(stream).await;
            });
        }
    }

    async fn handle_connection(&self, stream: UnixStream) -> Result<()> {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        loop {
            match read_client_message(&mut reader).await {
                Ok(ClientMessage::Request(request)) => {
                    let (response, events) = self.handle_request(request.payload).await;
                    for event in events {
                        write_server_message(
                            &mut write_half,
                            &ServerMessage::Event(EventEnvelope::new(event)),
                        )
                        .await?;
                    }
                    write_server_message(
                        &mut write_half,
                        &ServerMessage::Response(ResponseEnvelope::new(
                            request.request_id,
                            response,
                        )),
                    )
                    .await?;
                }
                Err(meeting_ipc::IpcError::Protocol(message)) if message == "connection closed" => {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn handle_request(&self, request: DaemonRequest) -> (DaemonResponse, Vec<DaemonEvent>) {
        match request {
            DaemonRequest::GetStatus => (
                DaemonResponse::Status {
                    status: self.status_snapshot_with_busy().await,
                },
                Vec::new(),
            ),
            DaemonRequest::ListSessions => match self.list_sessions() {
                Ok(sessions) => (DaemonResponse::Sessions { sessions }, Vec::new()),
                Err(error) => error_response(error),
            },
            DaemonRequest::GetSession { session_id } => match self.get_session_detail(session_id) {
                Ok(detail) => (DaemonResponse::SessionDetail { detail }, Vec::new()),
                Err(error) => error_response(error),
            },
            DaemonRequest::ImportSession { request } => match self.import_session(request).await {
                Ok((result, events)) => (DaemonResponse::ImportResult { result }, events),
                Err(error) => error_response(error),
            },
            DaemonRequest::RerunSummary { request } => match self.rerun_summary(request).await {
                Ok((result, events)) => (DaemonResponse::RerunResult { result }, events),
                Err(error) => error_response(error),
            },
            DaemonRequest::VerifyProfile { profile_name } => {
                match self.verify_profile(&profile_name).await {
                    Ok((result, events)) => {
                        (DaemonResponse::ProfileVerification { result }, events)
                    }
                    Err(error) => error_response(error),
                }
            }
        }
    }

    async fn status_snapshot_with_busy(&self) -> DaemonStatus {
        let mut status = self.status_snapshot();
        status.busy = *self.inner.busy.lock().await;
        status
    }

    fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        Ok(self
            .open_index()?
            .list_sessions()?
            .into_iter()
            .map(|session| SessionSummary {
                id: session.id,
                title: session.title,
                slug: session.slug,
                started_at: session.started_at,
                ended_at: session.ended_at,
                updated_at: session.updated_at,
                status: session.status,
                source: session.source,
                profile_name: session.profile_name,
                artifact_dir: session.artifact_dir,
            })
            .collect())
    }

    fn get_session_detail(&self, session_id: uuid::Uuid) -> Result<SessionDetail> {
        let session = self
            .open_index()?
            .list_sessions()?
            .into_iter()
            .find(|session| session.id == session_id)
            .ok_or_else(|| anyhow!("unknown session {session_id}"))?;
        let bundle = ArtifactLayout::new(self.inner.config.output_root.clone())
            .load_session_bundle(&session.artifact_dir)?;
        let artifacts =
            ArtifactLayout::new(self.inner.config.output_root.clone()).for_session(&bundle.session);

        Ok(SessionDetail {
            session: bundle.session,
            transcript: bundle.transcript,
            note_path: artifacts.note_path,
            transcript_path: artifacts.transcript_path,
        })
    }

    async fn import_session(
        &self,
        request: ImportSessionRequest,
    ) -> Result<(OperationResult, Vec<DaemonEvent>)> {
        let _busy = self.acquire_busy().await?;
        let profile = self.profile_with_template(&request.profile_name, &request.template_id)?;
        let parsed = parse_transcript_file(&request.transcript_path)?;
        let output_root = resolved_output_root(
            &self.inner.config.output_root,
            request.output_root_override.as_deref(),
        );

        let source = if request.audio_path.is_some() {
            SessionSource::ImportedTranscriptWithAudio
        } else {
            SessionSource::ImportedTranscript
        };

        let mut session = MeetingSession::new(
            request.title,
            request.slug,
            request.started_at,
            "",
            profile.clone(),
        );
        session.source = source;
        session.import = Some(ImportMetadata {
            transcript_format: parsed.format.clone(),
            original_transcript_file_name: file_name_string(&request.transcript_path)?,
            original_audio_file_name: request
                .audio_path
                .as_ref()
                .map(|path| file_name_string(path))
                .transpose()?,
        });
        session.ended_at = Some(derive_session_ended_at(session.started_at, &parsed.events));
        session.status = SessionStatus::Captured;
        session.begin_finalization()?;

        let layout = ArtifactLayout::new(output_root);
        session.artifact_dir = layout.for_session(&session).session_dir.clone();

        let mut events = vec![
            DaemonEvent::SessionStatusUpdated {
                session_id: session.id,
                status: session.status.clone(),
                at: Utc::now(),
            },
            DaemonEvent::FinalizationProgress {
                session_id: session.id,
                stage: FinalizationStage::Importing,
                percent: 25,
            },
        ];

        layout.copy_imported_sources(
            &session,
            &request.transcript_path,
            parsed.format.clone(),
            request.audio_path.as_deref(),
        )?;

        let summary_result = match self.summary_provider_for(&profile.summarization) {
            Some(provider) => {
                events.push(DaemonEvent::FinalizationProgress {
                    session_id: session.id,
                    stage: FinalizationStage::Summarizing,
                    percent: 70,
                });
                provider
                    .summarize(SummaryRequest {
                        session_id: session.id,
                        meeting_title: session.title.clone(),
                        template: profile.template.clone(),
                        transcript: parsed.events.clone(),
                    })
                    .await
                    .map(Some)
            }
            None => Ok(None),
        };

        let mut receipt = None;
        let insights = match summary_result {
            Ok(Some(insights)) => {
                session.mark_finalized()?;
                receipt = Some(FinalizationReceipt {
                    operation: FinalizationOperation::Import,
                    profile_name: profile.name.clone(),
                    template_id: profile.template.id.clone(),
                    outcome: FinalizationOutcome::Success,
                    recorded_at: Utc::now(),
                });
                insights
            }
            Ok(None) => {
                session.mark_finalized()?;
                transcript_first_insights()
            }
            Err(error) => {
                session.mark_failed(error.to_string());
                events.push(DaemonEvent::Failure {
                    session_id: Some(session.id),
                    message: error.to_string(),
                });
                transcript_first_insights()
            }
        };

        let note_markdown = render_note(&session, &insights, &parsed.events);
        let artifacts = layout.persist_session_bundle(&session, &parsed.events, &note_markdown)?;
        if let Some(receipt) = receipt.as_ref() {
            layout.write_finalization_receipt(&session, receipt)?;
        }
        self.open_index()?.upsert_session(&session)?;

        events.push(DaemonEvent::FinalizationProgress {
            session_id: session.id,
            stage: FinalizationStage::Exporting,
            percent: 100,
        });
        events.push(DaemonEvent::NoteExported {
            session_id: session.id,
            note_path: artifacts.note_path.clone(),
        });
        events.push(DaemonEvent::SessionStatusUpdated {
            session_id: session.id,
            status: session.status.clone(),
            at: Utc::now(),
        });

        Ok((
            OperationResult {
                session_id: session.id,
                note_path: artifacts.note_path,
                status: session.status,
            },
            events,
        ))
    }

    async fn rerun_summary(
        &self,
        request: RerunSummaryRequest,
    ) -> Result<(OperationResult, Vec<DaemonEvent>)> {
        let _busy = self.acquire_busy().await?;
        let profile = self.profile_with_template(&request.profile_name, &request.template_id)?;
        let summary_provider = self
            .summary_provider_for(&profile.summarization)
            .ok_or_else(|| anyhow!("unsupported summarization provider"))?;
        let summary = self
            .open_index()?
            .list_sessions()?
            .into_iter()
            .find(|session| session.id == request.session_id)
            .ok_or_else(|| anyhow!("unknown session {}", request.session_id))?;
        let layout = ArtifactLayout::new(self.inner.config.output_root.clone());
        let SessionBundle {
            mut session,
            transcript,
            note_markdown,
        } = layout.load_session_bundle(&summary.artifact_dir)?;

        session.provider_profile = profile.clone();
        session.status = SessionStatus::Captured;
        session.begin_finalization()?;

        let mut events = vec![
            DaemonEvent::SessionStatusUpdated {
                session_id: session.id,
                status: session.status.clone(),
                at: Utc::now(),
            },
            DaemonEvent::FinalizationProgress {
                session_id: session.id,
                stage: FinalizationStage::Summarizing,
                percent: 70,
            },
        ];

        let result = summary_provider
            .summarize(SummaryRequest {
                session_id: session.id,
                meeting_title: session.title.clone(),
                template: profile.template.clone(),
                transcript: transcript.clone(),
            })
            .await;

        let artifacts = layout.for_session(&session);
        let note_path = artifacts.note_path.clone();

        match result {
            Ok(insights) => {
                session.mark_finalized()?;
                let updated_note =
                    regenerate_note(&note_markdown, &session, &insights, &transcript);
                layout.persist_session_bundle(&session, &transcript, &updated_note)?;
                layout.write_finalization_receipt(
                    &session,
                    &FinalizationReceipt {
                        operation: FinalizationOperation::RerunSummary,
                        profile_name: profile.name.clone(),
                        template_id: profile.template.id.clone(),
                        outcome: FinalizationOutcome::Success,
                        recorded_at: Utc::now(),
                    },
                )?;
                self.open_index()?.upsert_session(&session)?;
                events.push(DaemonEvent::FinalizationProgress {
                    session_id: session.id,
                    stage: FinalizationStage::Exporting,
                    percent: 100,
                });
                events.push(DaemonEvent::NoteExported {
                    session_id: session.id,
                    note_path: note_path.clone(),
                });
                events.push(DaemonEvent::SessionStatusUpdated {
                    session_id: session.id,
                    status: session.status.clone(),
                    at: Utc::now(),
                });

                Ok((
                    OperationResult {
                        session_id: session.id,
                        note_path,
                        status: session.status,
                    },
                    events,
                ))
            }
            Err(error) => {
                session.mark_failed(error.to_string());
                layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
                self.open_index()?.upsert_session(&session)?;
                events.push(DaemonEvent::Failure {
                    session_id: Some(session.id),
                    message: error.to_string(),
                });
                events.push(DaemonEvent::SessionStatusUpdated {
                    session_id: session.id,
                    status: session.status.clone(),
                    at: Utc::now(),
                });

                Ok((
                    OperationResult {
                        session_id: session.id,
                        note_path,
                        status: session.status,
                    },
                    events,
                ))
            }
        }
    }

    async fn verify_profile(
        &self,
        profile_name: &str,
    ) -> Result<(ProfileVerificationResult, Vec<DaemonEvent>)> {
        let _busy = self.acquire_busy().await?;
        let profile = self
            .inner
            .config
            .profiles
            .get(profile_name)
            .cloned()
            .ok_or_else(|| anyhow!("unknown profile {profile_name}"))?;

        let mut details = Vec::new();
        for selection in verification_worklist(&profile) {
            let verifier = self
                .credential_verifier_for(&selection)
                .ok_or_else(|| anyhow!("unsupported provider verifier"))?;
            match verifier
                .verify(VerificationRequest {
                    provider_name: format!("{:?}", selection.provider),
                    credential: selection.credential.clone(),
                })
                .await
            {
                Ok(result) => details.push(result.detail),
                Err(error) => {
                    let result = ProfileVerificationResult {
                        profile_name: profile_name.to_string(),
                        ok: false,
                        detail: error.to_string(),
                        checked_at: Utc::now(),
                    };
                    return Ok((
                        result.clone(),
                        vec![DaemonEvent::ProfileVerification { result }],
                    ));
                }
            }
        }

        let result = ProfileVerificationResult {
            profile_name: profile_name.to_string(),
            ok: true,
            detail: details.join("; "),
            checked_at: Utc::now(),
        };
        Ok((
            result.clone(),
            vec![DaemonEvent::ProfileVerification { result }],
        ))
    }

    async fn acquire_busy(&self) -> Result<BusyGuard> {
        let mut busy = self.inner.busy.lock().await;
        if *busy {
            return Err(anyhow!("daemon is busy"));
        }
        *busy = true;
        Ok(BusyGuard {
            busy: self.inner.busy.clone(),
        })
    }

    fn profile_with_template(
        &self,
        profile_name: &str,
        template_id: &str,
    ) -> Result<ProviderProfile> {
        let mut profile = self
            .inner
            .config
            .profiles
            .get(profile_name)
            .cloned()
            .ok_or_else(|| anyhow!("unknown profile {profile_name}"))?;
        profile.template = self
            .inner
            .config
            .templates
            .get(template_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown template {template_id}"))?;
        Ok(profile)
    }

    fn summary_provider_for(
        &self,
        selection: &ProviderSelection,
    ) -> Option<Box<dyn SummaryProvider>> {
        match selection.provider {
            meeting_domain::ProviderKind::OpenAi => {
                Some(Box::new(OpenAiSummaryProvider::official(
                    selection.model.clone(),
                    selection.credential.clone(),
                )))
            }
            meeting_domain::ProviderKind::Anthropic => {
                Some(Box::new(AnthropicSummaryProvider::official(
                    selection.model.clone(),
                    selection.credential.clone(),
                )))
            }
            meeting_domain::ProviderKind::Google => {
                Some(Box::new(GoogleSummaryProvider::official(
                    selection.model.clone(),
                    selection.credential.clone(),
                )))
            }
            meeting_domain::ProviderKind::Ollama => Some(Box::new(OllamaSummaryProvider::local(
                selection.model.clone(),
                selection.credential.clone(),
            ))),
            meeting_domain::ProviderKind::Deepgram | meeting_domain::ProviderKind::LocalSidecar => {
                None
            }
        }
    }

    fn credential_verifier_for(
        &self,
        selection: &ProviderSelection,
    ) -> Option<Box<dyn CredentialVerifier>> {
        match selection.provider {
            meeting_domain::ProviderKind::OpenAi => Some(Box::new(
                OpenAiCredentialVerifier::official(selection.credential.clone()),
            )),
            meeting_domain::ProviderKind::Anthropic => Some(Box::new(
                AnthropicCredentialVerifier::official(selection.credential.clone()),
            )),
            meeting_domain::ProviderKind::Deepgram => Some(Box::new(
                DeepgramCredentialVerifier::official(selection.credential.clone()),
            )),
            meeting_domain::ProviderKind::Google => Some(Box::new(
                GoogleCredentialVerifier::official(selection.credential.clone()),
            )),
            meeting_domain::ProviderKind::Ollama => Some(Box::new(
                OllamaCredentialVerifier::local(selection.credential.clone()),
            )),
            meeting_domain::ProviderKind::LocalSidecar => None,
        }
    }

    fn open_index(&self) -> Result<StorageIndex> {
        StorageIndex::open(&self.inner.index_path).context("failed to open storage index")
    }
}

struct BusyGuard {
    busy: Arc<Mutex<bool>>,
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if let Ok(mut busy) = self.busy.try_lock() {
            *busy = false;
        }
    }
}

async fn prepare_socket_path(socket_path: &Path) -> Result<()> {
    if let Some(parent) = socket_path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    if socket_path.exists() {
        if UnixStream::connect(socket_path).await.is_ok() {
            return Err(anyhow!("daemon socket is already in use"));
        }
        std::fs::remove_file(socket_path)?;
    }

    Ok(())
}

fn resolved_output_root(base: &Path, override_root: Option<&Path>) -> PathBuf {
    match override_root {
        Some(path) if path.is_absolute() => path.to_path_buf(),
        Some(path) => base.join(path),
        None => base.to_path_buf(),
    }
}

fn file_name_string(path: &Path) -> Result<String> {
    path.file_name()
        .and_then(|value| value.to_str())
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow!("invalid file name for {}", path.display()))
}

fn transcript_first_insights() -> MeetingInsights {
    MeetingInsights {
        summary: String::new(),
        decisions: Vec::new(),
        action_items: Vec::new(),
    }
}

fn profile_selections(profile: &ProviderProfile) -> Vec<&ProviderSelection> {
    let mut selections = vec![&profile.transcription, &profile.summarization];
    if let Some(diarization) = profile.diarization.as_ref() {
        selections.push(diarization);
    }
    selections
}

fn verification_worklist(profile: &ProviderProfile) -> Vec<ProviderSelection> {
    let mut unique = Vec::new();
    let mut seen = Vec::new();

    for selection in profile_selections(profile) {
        let key = (selection.provider.clone(), selection.credential.clone());
        if seen.iter().any(|existing| existing == &key) {
            continue;
        }
        seen.push(key);
        unique.push(selection.clone());
    }

    unique
}

fn error_response(error: anyhow::Error) -> (DaemonResponse, Vec<DaemonEvent>) {
    let message = error.to_string();
    (
        DaemonResponse::Error {
            message: message.clone(),
        },
        vec![DaemonEvent::Failure {
            session_id: None,
            message,
        }],
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use meeting_domain::{
        CredentialReference, ProviderKind, SessionSource, SummaryTemplate, VerificationStatus,
    };
    use meeting_ipc::ImportSessionRequest;
    use tempfile::tempdir;

    fn write_config(temp_dir: &Path) -> PathBuf {
        let config_path = temp_dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "output_root = \"{}\"\ndatabase_path = \".oss-meeting-tui/index.db\"\nsocket_path = \".oss-meeting-tui/daemon.sock\"\nactive_profile = \"default\"\n\n[profiles.default]\nname = \"default\"\nverification = \"unchecked\"\n\n[profiles.default.transcription]\nprovider = \"open-ai\"\nmodel = \"gpt-4o-transcribe\"\n\n[profiles.default.transcription.credential]\nenvironment = {{ variable = \"OPENAI_API_KEY\" }}\n\n[profiles.default.diarization]\nprovider = \"deepgram\"\nmodel = \"nova-3\"\n\n[profiles.default.diarization.credential]\nenvironment = {{ variable = \"DEEPGRAM_API_KEY\" }}\n\n[profiles.default.summarization]\nprovider = \"deepgram\"\nmodel = \"nova-3\"\n\n[profiles.default.summarization.credential]\nenvironment = {{ variable = \"DEEPGRAM_API_KEY\" }}\n\n[profiles.default.template]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
                temp_dir.join("output").display()
            ),
        )
        .expect("config");
        config_path
    }

    fn sample_template() -> SummaryTemplate {
        SummaryTemplate {
            id: "default".into(),
            name: "Default".into(),
            system_prompt: "Summarize faithfully.".into(),
            output_instructions: "Return summary, decisions, and action items.".into(),
        }
    }

    #[tokio::test]
    async fn import_transcript_only_creates_finalized_session() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_config(temp_dir.path());
        let transcript_path = temp_dir.path().join("sample.srt");
        std::fs::write(
            &transcript_path,
            "1\n00:00:00,000 --> 00:00:01,000\nAlex: Hello\n",
        )
        .expect("transcript");

        let service = DaemonService::from_config_path(&config_path).expect("service");
        let (result, _) = service
            .import_session(ImportSessionRequest {
                title: "Imported".into(),
                slug: "imported".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                transcript_path,
                audio_path: None,
                profile_name: "default".into(),
                template_id: "default".into(),
                output_root_override: None,
            })
            .await
            .expect("import");

        assert_eq!(result.status, SessionStatus::Finalized);
        let bundle = ArtifactLayout::new(temp_dir.path().join("output"))
            .load_session_bundle(result.note_path.parent().expect("session dir"))
            .expect("bundle");
        assert_eq!(bundle.session.source, SessionSource::ImportedTranscript);
        assert!(bundle
            .note_markdown
            .contains("<!-- managed:summary:start -->\n\n<!-- managed:summary:end -->"));
        assert!(bundle.note_markdown.contains("- None captured."));
    }

    #[tokio::test]
    async fn import_with_audio_copies_sources_and_records_provenance() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_config(temp_dir.path());
        let transcript_path = temp_dir.path().join("sample.vtt");
        let audio_path = temp_dir.path().join("meeting.wav");
        std::fs::write(
            &transcript_path,
            "WEBVTT\n\n00:00:00.000 --> 00:00:01.000\nAlex: Hello\n",
        )
        .expect("transcript");
        std::fs::write(&audio_path, "wav").expect("audio");

        let service = DaemonService::from_config_path(&config_path).expect("service");
        let (result, _) = service
            .import_session(ImportSessionRequest {
                title: "Imported Audio".into(),
                slug: "imported-audio".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 22, 0, 0)
                    .single()
                    .expect("time"),
                transcript_path,
                audio_path: Some(audio_path),
                profile_name: "default".into(),
                template_id: "default".into(),
                output_root_override: None,
            })
            .await
            .expect("import");

        let bundle = ArtifactLayout::new(temp_dir.path().join("output"))
            .load_session_bundle(result.note_path.parent().expect("session dir"))
            .expect("bundle");
        let artifacts =
            ArtifactLayout::new(temp_dir.path().join("output")).for_session(&bundle.session);

        assert_eq!(
            bundle.session.source,
            SessionSource::ImportedTranscriptWithAudio
        );
        assert_eq!(
            bundle
                .session
                .import
                .as_ref()
                .expect("import metadata")
                .original_audio_file_name
                .as_deref(),
            Some("meeting.wav")
        );
        assert!(artifacts.audio_dir.join("meeting.wav").exists());
        assert!(artifacts.imports_dir.join("sample.vtt").exists());
    }

    #[test]
    fn google_is_supported_for_summary_provider_selection() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_config(temp_dir.path());
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let provider = service.summary_provider_for(&ProviderSelection {
            provider: ProviderKind::Google,
            model: "gemini-2.5-flash".into(),
            credential: CredentialReference::Environment {
                variable: "GEMINI_API_KEY".into(),
            },
        });

        assert!(provider.is_some());
    }

    #[test]
    fn google_is_supported_for_credential_verification() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_config(temp_dir.path());
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let verifier = service.credential_verifier_for(&ProviderSelection {
            provider: ProviderKind::Google,
            model: "gemini-2.5-flash".into(),
            credential: CredentialReference::Environment {
                variable: "GEMINI_API_KEY".into(),
            },
        });

        assert!(verifier.is_some());
    }

    #[test]
    fn verification_worklist_dedupes_repeated_google_credentials() {
        let profile = ProviderProfile {
            name: "google".into(),
            transcription: ProviderSelection {
                provider: ProviderKind::Google,
                model: "gemini-2.5-flash".into(),
                credential: CredentialReference::Environment {
                    variable: "GEMINI_API_KEY".into(),
                },
            },
            diarization: None,
            summarization: ProviderSelection {
                provider: ProviderKind::Google,
                model: "gemini-2.5-flash".into(),
                credential: CredentialReference::Environment {
                    variable: "GEMINI_API_KEY".into(),
                },
            },
            template: sample_template(),
            verification: VerificationStatus::Unchecked,
        };

        let worklist = verification_worklist(&profile);

        assert_eq!(worklist.len(), 1);
        assert_eq!(worklist[0].provider, ProviderKind::Google);
        assert_eq!(
            worklist[0].credential,
            CredentialReference::Environment {
                variable: "GEMINI_API_KEY".into()
            }
        );
    }
}
