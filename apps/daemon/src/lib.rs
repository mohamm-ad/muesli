use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use meeting_config::{
    load_presets_document, managed_presets_path, write_presets_document, AppConfig,
};
use meeting_domain::{
    CapturePlan, ImportMetadata, MeetingInsights, MeetingSession, ProviderKind, ProviderProfile,
    ProviderSelection, SessionPresetsDocument, SessionSelectionProvenance, SessionSetup,
    SessionSource, SessionStatus, TranscriptEvent, TranscriptSource, TranscriptState,
    VerificationStatus,
};
use meeting_export_markdown::{regenerate_note, render_note};
use meeting_ipc::{
    read_client_message, write_server_message, AudioMeterState, CaptureLifecycleState,
    ClientMessage, DaemonEvent, DaemonRequest, DaemonResponse, DaemonStatus, EventEnvelope,
    FinalizationStage, ImportSessionRequest, OperationResult, ResponseEnvelope,
    SaveSessionPresetRequest, SelectionKind, SelectionVerificationResult, ServerMessage,
    SessionDetail, SessionPresetMutationResult, SessionSummary, SetupDefaults, SetupOptions,
    StartSessionRequest, StartSessionResult, VerifySelectionRequest,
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
use std::sync::{Arc, Mutex};
use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;
use tokio::time::{sleep, Duration};

#[derive(Clone)]
pub struct DaemonService {
    inner: Arc<DaemonState>,
}

struct DaemonState {
    config_path: PathBuf,
    config: Arc<AsyncMutex<AppConfig>>,
    socket_path: PathBuf,
    index_path: PathBuf,
    busy: Arc<Mutex<bool>>,
    live_session: Arc<AsyncMutex<Option<ActiveSession>>>,
}

struct ActiveSession {
    session_id: uuid::Uuid,
    snapshot: Arc<AsyncMutex<LiveSessionSnapshot>>,
    stop_tx: Option<oneshot::Sender<()>>,
    join_handle: JoinHandle<Result<OperationResult>>,
}

#[derive(Debug, Clone)]
struct LiveSessionSnapshot {
    audio_meter: AudioMeterState,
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
                config: Arc::new(AsyncMutex::new(config)),
                socket_path,
                index_path,
                busy: Arc::new(Mutex::new(false)),
                live_session: Arc::new(AsyncMutex::new(None)),
            }),
        })
    }

    pub async fn status_snapshot(&self) -> DaemonStatus {
        let config = self.inner.config.lock().await.clone();
        let active_session_id = self
            .inner
            .live_session
            .lock()
            .await
            .as_ref()
            .map(|active| active.session_id);

        DaemonStatus {
            config_path: self.inner.config_path.clone(),
            socket_path: self.inner.socket_path.clone(),
            busy: *self.inner.busy.lock().expect("busy lock"),
            active_session_id,
            transcription_profile_ids: config.transcription_profiles.keys().cloned().collect(),
            summarization_profile_ids: config.summarization_profiles.keys().cloned().collect(),
            diarization_profile_ids: config.diarization_profiles.keys().cloned().collect(),
            template_ids: config.templates.keys().cloned().collect(),
            default_session_preset: config.default_session_preset.clone(),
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
                    status: self.status_snapshot().await,
                },
                Vec::new(),
            ),
            DaemonRequest::GetSetupOptions => match self.get_setup_options().await {
                Ok(options) => (DaemonResponse::SetupOptions { options }, Vec::new()),
                Err(error) => error_response(error),
            },
            DaemonRequest::ListSessions => match self.list_sessions() {
                Ok(sessions) => (DaemonResponse::Sessions { sessions }, Vec::new()),
                Err(error) => error_response(error),
            },
            DaemonRequest::GetSession { session_id } => {
                match self.get_session_detail(session_id).await {
                    Ok(detail) => (DaemonResponse::SessionDetail { detail }, Vec::new()),
                    Err(error) => error_response(error),
                }
            }
            DaemonRequest::ImportSession { request } => match self.import_session(request).await {
                Ok((result, events)) => (DaemonResponse::ImportResult { result }, events),
                Err(error) => error_response(error),
            },
            DaemonRequest::StartSession { request } => match self.start_session(request).await {
                Ok((result, events)) => (DaemonResponse::StartSessionResult { result }, events),
                Err(error) => error_response(error),
            },
            DaemonRequest::StopSession { session_id } => {
                match self.stop_session(session_id).await {
                    Ok((result, events)) => (DaemonResponse::StopSessionResult { result }, events),
                    Err(error) => error_response(error),
                }
            }
            DaemonRequest::RerunSummary { request } => match self.rerun_summary(request).await {
                Ok((result, events)) => (DaemonResponse::RerunResult { result }, events),
                Err(error) => error_response(error),
            },
            DaemonRequest::SaveSessionPreset { request } => {
                match self.save_session_preset(request).await {
                    Ok(result) => (DaemonResponse::SessionPresetSaved { result }, Vec::new()),
                    Err(error) => error_response(error),
                }
            }
            DaemonRequest::DeleteSessionPreset { preset_id } => {
                match self.delete_session_preset(&preset_id).await {
                    Ok(result) => (DaemonResponse::SessionPresetDeleted { result }, Vec::new()),
                    Err(error) => error_response(error),
                }
            }
            DaemonRequest::VerifySelection { request } => {
                match self.verify_selection(request).await {
                    Ok((result, events)) => {
                        (DaemonResponse::SelectionVerification { result }, events)
                    }
                    Err(error) => error_response(error),
                }
            }
        }
    }

    async fn get_setup_options(&self) -> Result<SetupOptions> {
        let config = self.inner.config.lock().await.clone();
        let last_used_setup = self
            .open_index()?
            .load_last_used_setup()?
            .filter(|setup| config.validate_setup(setup).is_ok());
        let recommended_local_setup = self.recommended_local_setup(&config);
        let mut verification_results = Vec::new();

        for selection_id in config.transcription_profiles.keys() {
            verification_results.push(
                self.verify_selection_inner(
                    &config,
                    SelectionKind::TranscriptionProfile,
                    selection_id,
                )
                .await,
            );
        }
        for selection_id in config.summarization_profiles.keys() {
            verification_results.push(
                self.verify_selection_inner(
                    &config,
                    SelectionKind::SummarizationProfile,
                    selection_id,
                )
                .await,
            );
        }
        for selection_id in config.diarization_profiles.keys() {
            verification_results.push(
                self.verify_selection_inner(
                    &config,
                    SelectionKind::DiarizationProfile,
                    selection_id,
                )
                .await,
            );
        }
        for template_id in config.templates.keys() {
            verification_results.push(SelectionVerificationResult {
                kind: SelectionKind::Template,
                selection_id: template_id.clone(),
                ok: true,
                detail: "template is available".into(),
                checked_at: Utc::now(),
            });
        }
        for preset_id in config.session_presets.keys() {
            verification_results.push(
                self.verify_selection_inner(&config, SelectionKind::SessionPreset, preset_id)
                    .await,
            );
        }

        Ok(SetupOptions {
            transcription_profiles: config.transcription_profiles,
            summarization_profiles: config.summarization_profiles,
            diarization_profiles: config.diarization_profiles,
            templates: config.templates,
            session_presets: config.session_presets,
            defaults: SetupDefaults {
                default_transcription_profile: config.default_transcription_profile,
                default_summarization_profile: config.default_summarization_profile,
                default_diarization_profile: config.default_diarization_profile,
                default_template: config.default_template,
                default_session_preset: config.default_session_preset,
            },
            last_used_setup,
            recommended_local_setup,
            verification_results,
        })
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

    async fn get_session_detail(&self, session_id: uuid::Uuid) -> Result<SessionDetail> {
        let session = self
            .open_index()?
            .list_sessions()?
            .into_iter()
            .find(|session| session.id == session_id)
            .ok_or_else(|| anyhow!("unknown session {session_id}"))?;
        let config = self.inner.config.lock().await.clone();
        let bundle = ArtifactLayout::new(config.output_root.clone())
            .load_session_bundle(&session.artifact_dir)?;
        let artifacts =
            ArtifactLayout::new(config.output_root.clone()).for_session(&bundle.session);
        let audio_meter = self
            .inner
            .live_session
            .lock()
            .await
            .as_ref()
            .filter(|active| active.session_id == session_id)
            .map(|active| active.snapshot.clone());
        let audio_meter = if let Some(snapshot) = audio_meter {
            Some(snapshot.lock().await.audio_meter.clone())
        } else {
            None
        };

        Ok(SessionDetail {
            session: bundle.session,
            transcript: bundle.transcript,
            note_path: artifacts.note_path,
            transcript_path: artifacts.transcript_path,
            audio_meter,
        })
    }

    async fn import_session(
        &self,
        request: ImportSessionRequest,
    ) -> Result<(OperationResult, Vec<DaemonEvent>)> {
        let _busy = self.acquire_busy()?;
        let config = self.inner.config.lock().await.clone();
        let transcription_profile_id = config.default_transcription_profile.clone();
        let setup = SessionSetup {
            transcription_profile_id: transcription_profile_id.clone(),
            summarization_profile_id: request.summarization_profile_id.clone(),
            diarization_profile_id: request.diarization_profile_id.clone(),
            template_id: request.template_id.clone(),
            capture: CapturePlan::default(),
        };
        config.validate_setup(&setup)?;
        let (profile, provenance) =
            resolve_setup(&config, &setup, None, Some("import-session".into()))?;
        let parsed = parse_transcript_file(&request.transcript_path)?;
        let output_root =
            resolved_output_root(&config.output_root, request.output_root_override.as_deref());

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
        session.selection_provenance = Some(provenance);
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
        session.artifact_dir = layout.allocate_session_dir(&session);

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

    async fn start_session(
        &self,
        request: StartSessionRequest,
    ) -> Result<(StartSessionResult, Vec<DaemonEvent>)> {
        if self.inner.live_session.lock().await.is_some() {
            return Err(anyhow!("a live session is already running"));
        }

        let config = self.inner.config.lock().await.clone();
        config.validate_setup(&request.setup)?;
        let transcription_verification = self
            .verify_selection_inner(
                &config,
                SelectionKind::TranscriptionProfile,
                &request.setup.transcription_profile_id,
            )
            .await;
        if !transcription_verification.ok {
            return Err(anyhow!(transcription_verification.detail));
        }

        let (profile, provenance) =
            resolve_setup(&config, &request.setup, request.preset_id.clone(), None)?;
        let output_root =
            resolved_output_root(&config.output_root, request.output_root_override.as_deref());
        let layout = ArtifactLayout::new(output_root.clone());
        let mut session = MeetingSession::new(
            request.title,
            request.slug,
            request.started_at,
            "",
            profile.clone(),
        );
        session.selection_provenance = Some(provenance);
        session.artifact_dir = layout.allocate_session_dir(&session);
        session.start_recording()?;

        let initial_note = render_note(&session, &transcript_first_insights(), &[]);
        layout.persist_session_bundle(&session, &[], &initial_note)?;
        self.open_index()?.upsert_session(&session)?;
        self.open_index()?.save_last_used_setup(&request.setup)?;

        let session_id = session.id;
        let artifact_dir = session.artifact_dir.clone();
        let snapshot = Arc::new(AsyncMutex::new(LiveSessionSnapshot {
            audio_meter: AudioMeterState {
                system_peak: 0.0,
                microphone_peak: 0.0,
            },
        }));
        let (stop_tx, stop_rx) = oneshot::channel();
        let join_handle = tokio::spawn(run_live_session(
            self.inner.index_path.clone(),
            output_root,
            session,
            snapshot.clone(),
            stop_rx,
        ));

        *self.inner.live_session.lock().await = Some(ActiveSession {
            session_id,
            snapshot,
            stop_tx: Some(stop_tx),
            join_handle,
        });

        Ok((
            StartSessionResult {
                session_id,
                artifact_dir,
                status: SessionStatus::Recording,
            },
            vec![
                DaemonEvent::CaptureStateChanged {
                    session_id,
                    state: CaptureLifecycleState::Starting,
                    at: Utc::now(),
                },
                DaemonEvent::SessionStatusUpdated {
                    session_id,
                    status: SessionStatus::Recording,
                    at: Utc::now(),
                },
            ],
        ))
    }

    async fn stop_session(
        &self,
        session_id: uuid::Uuid,
    ) -> Result<(OperationResult, Vec<DaemonEvent>)> {
        let mut guard = self.inner.live_session.lock().await;
        let mut active = guard
            .take()
            .ok_or_else(|| anyhow!("no live session is currently running"))?;
        if active.session_id != session_id {
            *guard = Some(active);
            return Err(anyhow!(
                "session {session_id} is not the active live session"
            ));
        }
        drop(guard);

        if let Some(stop_tx) = active.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        let result = active.join_handle.await??;

        Ok((
            result.clone(),
            vec![
                DaemonEvent::CaptureStateChanged {
                    session_id,
                    state: CaptureLifecycleState::Stopping,
                    at: Utc::now(),
                },
                DaemonEvent::CaptureStateChanged {
                    session_id,
                    state: CaptureLifecycleState::Stopped,
                    at: Utc::now(),
                },
                DaemonEvent::SessionStatusUpdated {
                    session_id,
                    status: result.status.clone(),
                    at: Utc::now(),
                },
                DaemonEvent::NoteExported {
                    session_id,
                    note_path: result.note_path.clone(),
                },
            ],
        ))
    }

    async fn rerun_summary(
        &self,
        request: meeting_ipc::RerunSummaryRequest,
    ) -> Result<(OperationResult, Vec<DaemonEvent>)> {
        let _busy = self.acquire_busy()?;
        let config = self.inner.config.lock().await.clone();
        let summarization = config
            .summarization_profiles
            .get(&request.summarization_profile_id)
            .cloned()
            .ok_or_else(|| {
                anyhow!(
                    "unknown summarization profile {}",
                    request.summarization_profile_id
                )
            })?;
        let template = config
            .templates
            .get(&request.template_id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown template {}", request.template_id))?;
        let summary_provider = self
            .summary_provider_for(&summarization)
            .ok_or_else(|| anyhow!("unsupported summarization provider"))?;
        let summary = self
            .open_index()?
            .list_sessions()?
            .into_iter()
            .find(|session| session.id == request.session_id)
            .ok_or_else(|| anyhow!("unknown session {}", request.session_id))?;
        let layout = ArtifactLayout::new(config.output_root.clone());
        let SessionBundle {
            mut session,
            transcript,
            note_markdown,
        } = layout.load_session_bundle(&summary.artifact_dir)?;

        session.provider_profile.summarization = summarization.clone();
        session.provider_profile.template = template.clone();
        if let Some(provenance) = session.selection_provenance.as_mut() {
            provenance.summarization_profile_id = Some(request.summarization_profile_id.clone());
            provenance.template_id = request.template_id.clone();
        }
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
                template,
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
                        profile_name: session.provider_profile.name.clone(),
                        template_id: session.provider_profile.template.id.clone(),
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

    async fn save_session_preset(
        &self,
        request: SaveSessionPresetRequest,
    ) -> Result<SessionPresetMutationResult> {
        let mut config = self.inner.config.lock().await;
        config.validate_setup(&request.preset.setup)?;

        let preset_path = managed_presets_path(&self.inner.config_path);
        let mut document = if preset_path.exists() {
            load_presets_document(&preset_path)?
        } else {
            SessionPresetsDocument::default()
        };
        document
            .session_presets
            .insert(request.preset.id.clone(), request.preset.clone());
        if request.make_default {
            document.default_session_preset = Some(request.preset.id.clone());
        }
        write_presets_document(&preset_path, &document)?;
        config.merge_presets_document(&document);

        Ok(SessionPresetMutationResult {
            preset_id: request.preset.id,
            default_session_preset: config.default_session_preset.clone(),
        })
    }

    async fn delete_session_preset(&self, preset_id: &str) -> Result<SessionPresetMutationResult> {
        let mut config = self.inner.config.lock().await;
        let preset_path = managed_presets_path(&self.inner.config_path);
        let mut document = if preset_path.exists() {
            load_presets_document(&preset_path)?
        } else {
            SessionPresetsDocument::default()
        };
        document.session_presets.remove(preset_id);
        if document.default_session_preset.as_deref() == Some(preset_id) {
            document.default_session_preset = None;
        }
        write_presets_document(&preset_path, &document)?;
        config.merge_presets_document(&document);

        Ok(SessionPresetMutationResult {
            preset_id: preset_id.to_string(),
            default_session_preset: config.default_session_preset.clone(),
        })
    }

    async fn verify_selection(
        &self,
        request: VerifySelectionRequest,
    ) -> Result<(SelectionVerificationResult, Vec<DaemonEvent>)> {
        let _busy = self.acquire_busy()?;
        let config = self.inner.config.lock().await.clone();
        let result = self
            .verify_selection_inner(&config, request.kind, &request.selection_id)
            .await;
        Ok((
            result.clone(),
            vec![DaemonEvent::SelectionVerification { result }],
        ))
    }

    async fn verify_selection_inner(
        &self,
        config: &AppConfig,
        kind: SelectionKind,
        selection_id: &str,
    ) -> SelectionVerificationResult {
        let checked_at = Utc::now();
        let outcome = match kind {
            SelectionKind::Template => config
                .templates
                .get(selection_id)
                .map(|_| "template is available".to_string())
                .ok_or_else(|| anyhow!("unknown template {selection_id}")),
            SelectionKind::SessionPreset => config
                .session_presets
                .get(selection_id)
                .ok_or_else(|| anyhow!("unknown session preset {selection_id}"))
                .and_then(|preset| {
                    config
                        .validate_setup(&preset.setup)
                        .map_err(anyhow::Error::from)
                })
                .map(|_| "session preset is valid".to_string()),
            SelectionKind::TranscriptionProfile => {
                verify_provider_selection(
                    config.transcription_profiles.get(selection_id),
                    selection_id,
                    self.credential_verifier_for_selection(
                        config.transcription_profiles.get(selection_id),
                    ),
                )
                .await
            }
            SelectionKind::SummarizationProfile => {
                verify_provider_selection(
                    config.summarization_profiles.get(selection_id),
                    selection_id,
                    self.credential_verifier_for_selection(
                        config.summarization_profiles.get(selection_id),
                    ),
                )
                .await
            }
            SelectionKind::DiarizationProfile => {
                verify_provider_selection(
                    config.diarization_profiles.get(selection_id),
                    selection_id,
                    self.credential_verifier_for_selection(
                        config.diarization_profiles.get(selection_id),
                    ),
                )
                .await
            }
        };

        match outcome {
            Ok(detail) => SelectionVerificationResult {
                kind,
                selection_id: selection_id.to_string(),
                ok: true,
                detail,
                checked_at,
            },
            Err(error) => SelectionVerificationResult {
                kind,
                selection_id: selection_id.to_string(),
                ok: false,
                detail: error.to_string(),
                checked_at,
            },
        }
    }

    fn recommended_local_setup(&self, config: &AppConfig) -> Option<SessionSetup> {
        let whisper = config
            .transcription_profiles
            .iter()
            .find(|(_, selection)| selection.provider == ProviderKind::WhisperCpp)
            .map(|(id, _)| id.clone());
        let parakeet = config
            .transcription_profiles
            .iter()
            .find(|(_, selection)| selection.provider == ProviderKind::Nemo)
            .map(|(id, _)| id.clone());

        let transcription_profile_id = if cfg!(target_os = "linux") && nvidia_smi_available() {
            parakeet.or(whisper)
        } else {
            whisper.or(parakeet)
        }?;

        Some(SessionSetup {
            transcription_profile_id,
            summarization_profile_id: config.default_summarization_profile.clone(),
            diarization_profile_id: config.default_diarization_profile.clone(),
            template_id: config.default_template.clone(),
            capture: CapturePlan::default(),
        })
    }

    fn acquire_busy(&self) -> Result<BusyGuard> {
        let mut busy = self.inner.busy.lock().expect("busy lock");
        if *busy {
            return Err(anyhow!("daemon is busy"));
        }
        *busy = true;
        Ok(BusyGuard {
            busy: self.inner.busy.clone(),
        })
    }

    fn summary_provider_for(
        &self,
        selection: &ProviderSelection,
    ) -> Option<Box<dyn SummaryProvider>> {
        match selection.provider {
            ProviderKind::OpenAi => Some(Box::new(OpenAiSummaryProvider::official(
                selection.model.clone(),
                selection.credential.clone(),
            ))),
            ProviderKind::Anthropic => Some(Box::new(AnthropicSummaryProvider::official(
                selection.model.clone(),
                selection.credential.clone(),
            ))),
            ProviderKind::Google => Some(Box::new(GoogleSummaryProvider::official(
                selection.model.clone(),
                selection.credential.clone(),
            ))),
            ProviderKind::Ollama => Some(Box::new(OllamaSummaryProvider::local(
                selection.model.clone(),
                selection.credential.clone(),
            ))),
            ProviderKind::Deepgram
            | ProviderKind::LocalSidecar
            | ProviderKind::WhisperCpp
            | ProviderKind::Nemo => None,
        }
    }

    fn credential_verifier_for_selection(
        &self,
        selection: Option<&ProviderSelection>,
    ) -> Option<Box<dyn CredentialVerifier>> {
        let selection = selection?;
        match selection.provider {
            ProviderKind::OpenAi => Some(Box::new(OpenAiCredentialVerifier::official(
                selection.credential.clone(),
            ))),
            ProviderKind::Anthropic => Some(Box::new(AnthropicCredentialVerifier::official(
                selection.credential.clone(),
            ))),
            ProviderKind::Deepgram => Some(Box::new(DeepgramCredentialVerifier::official(
                selection.credential.clone(),
            ))),
            ProviderKind::Google => Some(Box::new(GoogleCredentialVerifier::official(
                selection.credential.clone(),
            ))),
            ProviderKind::Ollama => Some(Box::new(OllamaCredentialVerifier::local(
                selection.credential.clone(),
            ))),
            ProviderKind::LocalSidecar | ProviderKind::WhisperCpp | ProviderKind::Nemo => None,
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
        if let Ok(mut busy) = self.busy.lock() {
            *busy = false;
        }
    }
}

async fn run_live_session(
    index_path: PathBuf,
    output_root: PathBuf,
    mut session: MeetingSession,
    snapshot: Arc<AsyncMutex<LiveSessionSnapshot>>,
    mut stop_rx: oneshot::Receiver<()>,
) -> Result<OperationResult> {
    let layout = ArtifactLayout::new(output_root);
    let mut transcript = Vec::new();
    let mut step = 0usize;
    let script = scripted_live_events(&session.provider_profile.transcription);
    let initial_note = render_note(&session, &transcript_first_insights(), &transcript);
    layout.persist_session_bundle(&session, &transcript, &initial_note)?;
    StorageIndex::open(&index_path)?.upsert_session(&session)?;

    loop {
        tokio::select! {
            _ = sleep(Duration::from_millis(280)) => {
                if let Some((event, audio_meter)) = script.get(step.min(script.len().saturating_sub(1))).cloned() {
                    transcript = meeting_domain::merge_transcript_event(transcript, event);
                    snapshot.lock().await.audio_meter = audio_meter.clone();
                    let note_markdown = render_note(&session, &transcript_first_insights(), &transcript);
                    layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
                    StorageIndex::open(&index_path)?.upsert_session(&session)?;
                }
                step = step.saturating_add(1);
            }
            _ = &mut stop_rx => {
                break;
            }
        }
    }

    let ended_at = Utc::now();
    session.stop_recording(ended_at)?;
    session.begin_finalization()?;

    let insights = transcript_first_insights();
    session.mark_finalized()?;
    let note_markdown = render_note(&session, &insights, &transcript);
    let artifacts = layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
    layout.write_finalization_receipt(
        &session,
        &FinalizationReceipt {
            operation: FinalizationOperation::Import,
            profile_name: session.provider_profile.name.clone(),
            template_id: session.provider_profile.template.id.clone(),
            outcome: FinalizationOutcome::Success,
            recorded_at: Utc::now(),
        },
    )?;
    StorageIndex::open(&index_path)?.upsert_session(&session)?;

    Ok(OperationResult {
        session_id: session.id,
        note_path: artifacts.note_path,
        status: session.status,
    })
}

fn resolve_setup(
    config: &AppConfig,
    setup: &SessionSetup,
    preset_id: Option<String>,
    name_override: Option<String>,
) -> Result<(ProviderProfile, SessionSelectionProvenance)> {
    let transcription = config
        .transcription_profiles
        .get(&setup.transcription_profile_id)
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "unknown transcription profile {}",
                setup.transcription_profile_id
            )
        })?;
    let summarization = config
        .summarization_profiles
        .get(&setup.summarization_profile_id)
        .cloned()
        .ok_or_else(|| {
            anyhow!(
                "unknown summarization profile {}",
                setup.summarization_profile_id
            )
        })?;
    let diarization = setup
        .diarization_profile_id
        .as_ref()
        .map(|diarization_profile_id| {
            config
                .diarization_profiles
                .get(diarization_profile_id)
                .cloned()
                .ok_or_else(|| anyhow!("unknown diarization profile {diarization_profile_id}"))
        })
        .transpose()?;
    let template = config
        .templates
        .get(&setup.template_id)
        .cloned()
        .ok_or_else(|| anyhow!("unknown template {}", setup.template_id))?;

    let name = name_override.unwrap_or_else(|| {
        preset_id.clone().unwrap_or_else(|| {
            format!(
                "{} + {}",
                setup.transcription_profile_id, setup.summarization_profile_id
            )
        })
    });

    Ok((
        ProviderProfile {
            name,
            transcription,
            diarization,
            summarization,
            template: template.clone(),
            verification: VerificationStatus::Unchecked,
        },
        SessionSelectionProvenance {
            preset_id,
            transcription_profile_id: Some(setup.transcription_profile_id.clone()),
            summarization_profile_id: Some(setup.summarization_profile_id.clone()),
            diarization_profile_id: setup.diarization_profile_id.clone(),
            template_id: template.id,
        },
    ))
}

async fn verify_provider_selection(
    selection: Option<&ProviderSelection>,
    selection_id: &str,
    verifier: Option<Box<dyn CredentialVerifier>>,
) -> Result<String> {
    let selection = selection.ok_or_else(|| anyhow!("unknown selection {selection_id}"))?;
    match selection.provider {
        ProviderKind::WhisperCpp | ProviderKind::Nemo | ProviderKind::LocalSidecar => {
            verify_local_runtime(selection)
        }
        _ => {
            let verifier = verifier.ok_or_else(|| anyhow!("unsupported verifier"))?;
            verifier
                .verify(VerificationRequest {
                    provider_name: selection_id.to_string(),
                    credential: selection.credential.clone(),
                })
                .await
                .map(|result| result.detail)
                .map_err(anyhow::Error::from)
        }
    }
}

fn verify_local_runtime(selection: &ProviderSelection) -> Result<String> {
    let runtime = selection.runtime.as_ref().ok_or_else(|| {
        anyhow!(
            "local selection {} is missing runtime metadata",
            selection.model
        )
    })?;
    let command = runtime.command.as_ref().ok_or_else(|| {
        anyhow!(
            "local selection {} is missing a runtime command",
            selection.model
        )
    })?;
    if !command_available(command) {
        return Err(anyhow!(
            "runtime command {} is not available",
            command.display()
        ));
    }
    let model_path = runtime.model_path.as_ref().ok_or_else(|| {
        anyhow!(
            "local selection {} is missing a model_path",
            selection.model
        )
    })?;
    if !model_path.exists() {
        return Err(anyhow!(
            "model path {} does not exist",
            model_path.display()
        ));
    }

    if selection.provider == ProviderKind::Nemo {
        if !cfg!(target_os = "linux") {
            return Err(anyhow!("NeMo/Parakeet is only recommended on Linux hosts"));
        }
        if !nvidia_smi_available() {
            return Err(anyhow!(
                "nvidia-smi is not available; GPU support could not be verified"
            ));
        }
    }

    Ok(format!(
        "validated local runtime {} ({})",
        command.display(),
        selection.model
    ))
}

fn command_available(command: &Path) -> bool {
    if command.is_absolute() {
        return command.exists();
    }

    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
        .any(|path| path.join(command).exists())
}

fn nvidia_smi_available() -> bool {
    command_available(Path::new("nvidia-smi"))
}

fn scripted_live_events(selection: &ProviderSelection) -> Vec<(TranscriptEvent, AudioMeterState)> {
    let prefix = match selection.provider {
        ProviderKind::WhisperCpp => "whisper",
        ProviderKind::Nemo => "parakeet",
        _ => "live",
    };

    vec![
        (
            TranscriptEvent {
                utterance_id: format!("{prefix}-utt-1"),
                start_ms: 0,
                end_ms: 700,
                text: "Files first".into(),
                speaker_label: Some("Alex".into()),
                confidence: Some(0.72),
                source: TranscriptSource::Live,
                state: TranscriptState::Partial,
            },
            AudioMeterState {
                system_peak: 0.28,
                microphone_peak: 0.64,
            },
        ),
        (
            TranscriptEvent {
                utterance_id: format!("{prefix}-utt-1"),
                start_ms: 0,
                end_ms: 1_400,
                text: "Files first means notes stay useful outside the app.".into(),
                speaker_label: Some("Alex".into()),
                confidence: Some(0.94),
                source: TranscriptSource::Live,
                state: TranscriptState::Final,
            },
            AudioMeterState {
                system_peak: 0.42,
                microphone_peak: 0.58,
            },
        ),
        (
            TranscriptEvent {
                utterance_id: format!("{prefix}-utt-2"),
                start_ms: 1_500,
                end_ms: 2_100,
                text: "Let users mix".into(),
                speaker_label: Some("Sam".into()),
                confidence: Some(0.77),
                source: TranscriptSource::Live,
                state: TranscriptState::Partial,
            },
            AudioMeterState {
                system_peak: 0.33,
                microphone_peak: 0.61,
            },
        ),
        (
            TranscriptEvent {
                utterance_id: format!("{prefix}-utt-2"),
                start_ms: 1_500,
                end_ms: 3_100,
                text: "Let users mix local transcription with cloud summarization.".into(),
                speaker_label: Some("Sam".into()),
                confidence: Some(0.95),
                source: TranscriptSource::Live,
                state: TranscriptState::Final,
            },
            AudioMeterState {
                system_peak: 0.47,
                microphone_peak: 0.56,
            },
        ),
    ]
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
    use meeting_domain::{SessionPreset, SessionSetup};
    use tempfile::tempdir;

    fn write_config(temp_dir: &Path) -> PathBuf {
        let config_path = temp_dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "output_root = \"{}\"\ndatabase_path = \".oss-meeting-tui/index.db\"\nsocket_path = \".oss-meeting-tui/daemon.sock\"\ndefault_transcription_profile = \"local-whisper\"\ndefault_summarization_profile = \"deepgram-summary\"\ndefault_template = \"default\"\n\n[transcription_profiles.local-whisper]\nprovider = \"whisper-cpp\"\nmodel = \"whisper-large-v3-turbo\"\ncredential = \"not-required\"\n\n[transcription_profiles.local-whisper.runtime]\ncommand = \"{}\"\nmodel_path = \"{}\"\ndevice = \"auto\"\n\n[summarization_profiles.deepgram-summary]\nprovider = \"deepgram\"\nmodel = \"nova-3\"\n\n[summarization_profiles.deepgram-summary.credential.environment]\nvariable = \"DEEPGRAM_API_KEY\"\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
                temp_dir.join("output").display(),
                std::env::current_exe().expect("current exe").display(),
                temp_dir.join("model.bin").display(),
            ),
        )
        .expect("config");
        std::fs::write(temp_dir.join("model.bin"), "model").expect("model");
        config_path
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
                summarization_profile_id: "deepgram-summary".into(),
                diarization_profile_id: None,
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
        assert_eq!(
            bundle
                .session
                .selection_provenance
                .as_ref()
                .and_then(|provenance| provenance.summarization_profile_id.as_deref()),
            Some("deepgram-summary")
        );
    }

    #[tokio::test]
    async fn save_and_delete_session_preset_updates_managed_file() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_config(temp_dir.path());
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let saved = service
            .save_session_preset(SaveSessionPresetRequest {
                preset: SessionPreset {
                    id: "daily-default".into(),
                    name: "Daily Default".into(),
                    setup: SessionSetup {
                        transcription_profile_id: "local-whisper".into(),
                        summarization_profile_id: "deepgram-summary".into(),
                        diarization_profile_id: None,
                        template_id: "default".into(),
                        capture: CapturePlan::default(),
                    },
                },
                make_default: true,
            })
            .await
            .expect("preset saves");
        assert_eq!(
            saved.default_session_preset.as_deref(),
            Some("daily-default")
        );

        let deleted = service
            .delete_session_preset("daily-default")
            .await
            .expect("preset deletes");
        assert_eq!(deleted.default_session_preset, None);
    }

    #[tokio::test]
    async fn start_and_stop_live_session_persists_last_used_setup() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_config(temp_dir.path());
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Live".into(),
                slug: "live".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: "deepgram-summary".into(),
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        sleep(Duration::from_millis(650)).await;

        let (stopped, _) = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        assert_eq!(stopped.status, SessionStatus::Finalized);

        let last_used_setup = service
            .open_index()
            .expect("index")
            .load_last_used_setup()
            .expect("load last used")
            .expect("last used setup");
        assert_eq!(last_used_setup.transcription_profile_id, "local-whisper");
    }
}
