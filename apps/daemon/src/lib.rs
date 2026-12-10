use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use meeting_capture_core::{
    read_helper_event, write_helper_command, CaptureAudioChunk, CaptureBackend,
    CaptureHelperCommand, CaptureHelperEvent, CapturePermissionState, CaptureProbe,
    CaptureSourceKind, CaptureTransport,
};
use meeting_capture_linux::LinuxCaptureBackend;
use meeting_capture_macos::MacOsCaptureBackend;
use meeting_config::{
    load_presets_document, managed_presets_path, write_presets_document, AppConfig,
};
use meeting_domain::{
    CapturePlan, FinalizationMetadata, FinalizationStepMetadata, FinalizationStepOutcome,
    ImportMetadata, MeetingInsights, MeetingSession, ProviderKind, ProviderProfile,
    ProviderSelection, SessionPresetsDocument, SessionSelectionProvenance, SessionSetup,
    SessionSource, SessionStatus, TranscriptEvent, TranscriptSource, TranscriptState,
    VerificationStatus,
};
use meeting_export_markdown::{regenerate_note, render_note};
use meeting_ipc::{
    read_client_message, write_server_message, AudioMeterState, CaptureLifecycleState,
    ClientMessage, DaemonEvent, DaemonRequest, DaemonResponse, DaemonStatus, EventEnvelope,
    FinalizationStage, ImportSessionRequest, OperationResult, PostProcessingStatus,
    ResponseEnvelope, SaveSessionPresetRequest, SelectionKind, SelectionVerificationResult,
    ServerMessage, SessionDetail, SessionPresetMutationResult, SessionSummary, SetupDefaults,
    SetupOptions, StartSessionRequest, StartSessionResult, VerifySelectionRequest,
};
use meeting_provider_anthropic::{AnthropicCredentialVerifier, AnthropicSummaryProvider};
use meeting_provider_api::{
    AudioReference, CredentialVerifier, DiarizationProvider, ProviderFailure, SummaryProvider,
    SummaryRequest, VerificationRequest,
};
use meeting_provider_deepgram::{DeepgramCredentialVerifier, DeepgramDiarizationProvider};
use meeting_provider_google::{GoogleCredentialVerifier, GoogleSummaryProvider};
use meeting_provider_local_sidecar::LocalSidecarDiarizationProvider;
use meeting_provider_ollama::{OllamaCredentialVerifier, OllamaSummaryProvider};
use meeting_provider_openai::{OpenAiCredentialVerifier, OpenAiSummaryProvider};
use meeting_storage::{
    derive_session_ended_at, parse_transcript_file, ArtifactLayout, FinalizationOperation,
    FinalizationOutcome, FinalizationReceipt, SessionBundle, StorageIndex,
};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use tokio::io::BufReader;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, oneshot, watch, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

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
    event_tx: broadcast::Sender<DaemonEvent>,
    live_session: Arc<AsyncMutex<Option<ActiveSession>>>,
    session_start_lock: Arc<AsyncMutex<()>>,
    post_processing: Arc<AsyncMutex<Option<PostProcessingStatus>>>,
    shutdown_tx: watch::Sender<bool>,
}

struct ActiveSession {
    session_id: uuid::Uuid,
    snapshot: Arc<AsyncMutex<LiveSessionSnapshot>>,
    stop_tx: Option<oneshot::Sender<()>>,
    join_handle: JoinHandle<Result<OperationResult>>,
}

struct SocketFileGuard {
    path: PathBuf,
}

impl SocketFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for SocketFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[derive(Debug, Clone)]
struct LiveSessionSnapshot {
    audio_meter: AudioMeterState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalRuntimeVerificationMode {
    Basic,
    SmokeTest,
}

#[derive(Debug, Clone)]
struct TranscriptionNoticeTarget {
    session_id: uuid::Uuid,
    event_tx: broadcast::Sender<DaemonEvent>,
}

const LIVE_TRANSCRIPTION_INITIAL_WINDOW_MS: u64 = 6_000;
const LIVE_TRANSCRIPTION_WINDOW_MS: u64 = 8_000;
const LIVE_TRANSCRIPTION_STEP_MS: u64 = 2_000;
const SIGNAL_ANALYSIS_FRAME_MS: u64 = 100;
const SIGNAL_ACTIVE_RMS_THRESHOLD: f32 = 0.01;
const SIGNAL_MIN_PEAK_THRESHOLD: f32 = 0.02;
const SIGNAL_MIN_ACTIVE_FRAMES: usize = 4;
const SMART_MIX_FRAME_MS: u64 = 20;
const SMART_MIX_SWITCH_MARGIN_DB: f32 = 3.0;
const SMART_MIX_HOLD_MS: u64 = 200;
const SMART_MIX_CROSSFADE_MS: u64 = 10;
const WHISPER_CPP_DEFAULT_NO_SPEECH_THRESHOLD: &str = "0.80";

impl DaemonService {
    pub fn from_config_path(path: impl AsRef<Path>) -> Result<Self> {
        let config_path = path.as_ref().to_path_buf();
        let config = AppConfig::load_from_path(&config_path)
            .with_context(|| format!("failed to load config {}", config_path.display()))?
            .apply_env_overrides();
        let socket_path = config.resolved_socket_path();
        let index_path = config.resolved_database_path();
        let (event_tx, _) = broadcast::channel(512);
        let (shutdown_tx, _) = watch::channel(false);

        Ok(Self {
            inner: Arc::new(DaemonState {
                config_path,
                config: Arc::new(AsyncMutex::new(config)),
                socket_path,
                index_path,
                busy: Arc::new(Mutex::new(false)),
                event_tx,
                live_session: Arc::new(AsyncMutex::new(None)),
                session_start_lock: Arc::new(AsyncMutex::new(())),
                post_processing: Arc::new(AsyncMutex::new(None)),
                shutdown_tx,
            }),
        })
    }

    pub async fn status_snapshot(&self) -> DaemonStatus {
        self.reap_finished_live_session().await;
        let config = self.inner.config.lock().await.clone();
        let active_session_id = self
            .inner
            .live_session
            .lock()
            .await
            .as_ref()
            .map(|active| active.session_id);
        let post_processing = self.inner.post_processing.lock().await.clone();

        DaemonStatus {
            config_path: self.inner.config_path.clone(),
            socket_path: self.inner.socket_path.clone(),
            busy: *self.inner.busy.lock().expect("busy lock"),
            active_session_id,
            post_processing,
            transcription_profile_ids: config.transcription_profiles.keys().cloned().collect(),
            summarization_profile_ids: config.summarization_profiles.keys().cloned().collect(),
            diarization_profile_ids: config.diarization_profiles.keys().cloned().collect(),
            template_ids: config.templates.keys().cloned().collect(),
            default_session_preset: config.default_session_preset.clone(),
        }
    }

    pub async fn capture_probe_snapshot(&self) -> CaptureProbe {
        probe_capture_backend().await
    }

    pub async fn setup_options_snapshot(&self) -> Result<SetupOptions> {
        self.get_setup_options(LocalRuntimeVerificationMode::Basic)
            .await
    }

    pub async fn setup_options_snapshot_with_smoke_tests(&self) -> Result<SetupOptions> {
        self.get_setup_options(LocalRuntimeVerificationMode::SmokeTest)
            .await
    }

    pub async fn serve(self) -> Result<()> {
        prepare_socket_path(&self.inner.socket_path).await?;
        let listener = UnixListener::bind(&self.inner.socket_path)
            .with_context(|| format!("failed to bind {}", self.inner.socket_path.display()))?;
        let _socket_guard = SocketFileGuard::new(self.inner.socket_path.clone());
        let mut shutdown_rx = self.inner.shutdown_tx.subscribe();
        let signal_shutdown = wait_for_termination_signal();
        tokio::pin!(signal_shutdown);

        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = &mut signal_shutdown => {
                    let _ = self.inner.shutdown_tx.send(true);
                    break;
                }
                accepted = listener.accept() => {
                    let (stream, _) = accepted?;
                    let service = self.clone();
                    tokio::spawn(async move {
                        let _ = service.handle_connection(stream).await;
                    });
                }
            }
        }

        Ok(())
    }

    async fn handle_connection(&self, stream: UnixStream) -> Result<()> {
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        loop {
            match read_client_message(&mut reader).await {
                Ok(ClientMessage::Request(request)) => {
                    if let DaemonRequest::SubscribeEvents { session_id } = request.payload.clone() {
                        write_server_message(
                            &mut write_half,
                            &ServerMessage::Response(ResponseEnvelope::new(
                                request.request_id,
                                DaemonResponse::SubscriptionStarted { session_id },
                            )),
                        )
                        .await?;
                        return self
                            .stream_subscription_events(&mut write_half, session_id)
                            .await;
                    }

                    let (response, events) = self.handle_request(request.payload).await;
                    let should_shutdown = matches!(&response, DaemonResponse::ShutdownAccepted);
                    for event in events {
                        self.broadcast_event(event.clone());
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
                    if should_shutdown {
                        let _ = self.inner.shutdown_tx.send(true);
                        return Ok(());
                    }
                }
                Err(meeting_ipc::IpcError::Protocol(message)) if message == "connection closed" => {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn stream_subscription_events(
        &self,
        writer: &mut tokio::net::unix::OwnedWriteHalf,
        session_id: Option<uuid::Uuid>,
    ) -> Result<()> {
        let mut receiver = self.inner.event_tx.subscribe();
        loop {
            match receiver.recv().await {
                Ok(event) if event_matches_session(&event, session_id) => {
                    if write_server_message(
                        writer,
                        &ServerMessage::Event(EventEnvelope::new(event)),
                    )
                    .await
                    .is_err()
                    {
                        return Ok(());
                    }
                }
                Ok(_) => {}
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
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
            DaemonRequest::GetSetupOptions => {
                match self
                    .get_setup_options(LocalRuntimeVerificationMode::Basic)
                    .await
                {
                    Ok(options) => (DaemonResponse::SetupOptions { options }, Vec::new()),
                    Err(error) => error_response(error),
                }
            }
            DaemonRequest::ReloadConfig => match self.reload_config().await {
                Ok(()) => (DaemonResponse::ConfigReloaded, Vec::new()),
                Err(error) => error_response(error),
            },
            DaemonRequest::Shutdown => match self.request_shutdown().await {
                Ok(()) => (DaemonResponse::ShutdownAccepted, Vec::new()),
                Err(error) => error_response(error),
            },
            DaemonRequest::SubscribeEvents { session_id } => (
                DaemonResponse::SubscriptionStarted { session_id },
                Vec::new(),
            ),
            DaemonRequest::UnsubscribeEvents => (DaemonResponse::SubscriptionStopped, Vec::new()),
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

    async fn get_setup_options(
        &self,
        verification_mode: LocalRuntimeVerificationMode,
    ) -> Result<SetupOptions> {
        let config = self.inner.config.lock().await.clone();
        let last_used_setup = self
            .open_index()?
            .load_last_used_setup()?
            .filter(|setup| config.validate_setup(setup).is_ok());
        let recommended_local_setup = self.recommended_local_setup(&config);
        let capture_probe = probe_capture_backend().await;
        let mut verification_results = Vec::new();

        for selection_id in config.transcription_profiles.keys() {
            verification_results.push(
                self.verify_selection_inner(
                    &config,
                    SelectionKind::TranscriptionProfile,
                    selection_id,
                    verification_mode,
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
                    LocalRuntimeVerificationMode::Basic,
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
                    LocalRuntimeVerificationMode::Basic,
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
                self.verify_selection_inner(
                    &config,
                    SelectionKind::SessionPreset,
                    preset_id,
                    LocalRuntimeVerificationMode::Basic,
                )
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
            capture_probe,
            verification_results,
        })
    }

    async fn reload_config(&self) -> Result<()> {
        let config = AppConfig::load_from_path(&self.inner.config_path)
            .with_context(|| format!("failed to load config {}", self.inner.config_path.display()))?
            .apply_env_overrides();
        let socket_path = config.resolved_socket_path();
        let index_path = config.resolved_database_path();
        if socket_path != self.inner.socket_path || index_path != self.inner.index_path {
            return Err(anyhow!(
                "reload requires the existing socket_path and database_path to stay unchanged while the daemon is running"
            ));
        }

        let mut current = self.inner.config.lock().await;
        *current = config;
        Ok(())
    }

    async fn request_shutdown(&self) -> Result<()> {
        self.reap_finished_live_session().await;

        if *self.inner.busy.lock().expect("busy lock") {
            return Err(anyhow!("cannot shut down daemon while it is busy"));
        }

        if self.inner.session_start_lock.try_lock().is_err()
            || self.inner.live_session.lock().await.is_some()
        {
            return Err(anyhow!(
                "cannot shut down daemon while a live session is running"
            ));
        }

        if self.inner.post_processing.lock().await.is_some() {
            return Err(anyhow!(
                "cannot shut down daemon while post-processing is running"
            ));
        }

        Ok(())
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

        let imported_sources = layout.copy_imported_sources(
            &session,
            &request.transcript_path,
            parsed.format.clone(),
            request.audio_path.as_deref(),
        )?;

        let mut transcript = parsed.events.clone();
        let diarization_metadata = if session.provider_profile.diarization.is_some() {
            events.push(DaemonEvent::FinalizationProgress {
                session_id: session.id,
                stage: FinalizationStage::Diarizing,
                percent: 55,
            });
            match maybe_diarize_transcript(
                &session,
                imported_sources.audio_copy.as_deref(),
                &transcript,
            )
            .await
            {
                Ok((diarized, metadata)) => {
                    if metadata.outcome == FinalizationStepOutcome::Applied {
                        transcript = diarized;
                    } else if metadata.outcome == FinalizationStepOutcome::Failed {
                        events.push(DaemonEvent::Failure {
                            session_id: Some(session.id),
                            message: metadata
                                .detail
                                .clone()
                                .unwrap_or_else(|| "post-call diarization failed".into()),
                        });
                    }
                    metadata
                }
                Err(error) => {
                    events.push(DaemonEvent::Failure {
                        session_id: Some(session.id),
                        message: error.to_string(),
                    });
                    step_metadata(
                        FinalizationStepOutcome::Failed,
                        error.retries,
                        Some(error.to_string()),
                    )
                }
            }
        } else {
            step_metadata(
                FinalizationStepOutcome::Skipped,
                0,
                Some("no diarization provider configured".into()),
            )
        };

        events.push(DaemonEvent::FinalizationProgress {
            session_id: session.id,
            stage: FinalizationStage::Summarizing,
            percent: 75,
        });

        let summary_result = summarize_transcript(
            &session,
            self.summary_provider_for(profile.summarization.as_ref()),
            &transcript,
        )
        .await;

        let (insights, summarization_metadata, receipt_outcome, receipt_error) =
            match summary_result {
                Ok((insights, metadata)) => {
                    session.finalization = FinalizationMetadata {
                        diarization: diarization_metadata,
                        summarization: metadata,
                    };
                    session.mark_finalized()?;
                    (
                        insights,
                        session.finalization.summarization.clone(),
                        FinalizationOutcome::Success,
                        None,
                    )
                }
                Err(error) => {
                    session.finalization = FinalizationMetadata {
                        diarization: diarization_metadata,
                        summarization: step_metadata(
                            FinalizationStepOutcome::Failed,
                            error.retries,
                            Some(error.to_string()),
                        ),
                    };
                    session.mark_failed(error.to_string());
                    events.push(DaemonEvent::Failure {
                        session_id: Some(session.id),
                        message: error.to_string(),
                    });
                    (
                        transcript_first_insights(),
                        session.finalization.summarization.clone(),
                        FinalizationOutcome::Failure,
                        Some(error.to_string()),
                    )
                }
            };

        let note_markdown = render_note(&session, &insights, &transcript);
        let artifacts = layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
        layout.write_finalization_receipt(
            &session,
            &FinalizationReceipt {
                operation: FinalizationOperation::Import,
                profile_name: profile.name.clone(),
                template_id: profile.template.id.clone(),
                outcome: receipt_outcome,
                finalization: FinalizationMetadata {
                    diarization: session.finalization.diarization.clone(),
                    summarization: summarization_metadata,
                },
                error_message: receipt_error,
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
        let _start_guard = self
            .inner
            .session_start_lock
            .try_lock()
            .map_err(|_| anyhow!("a live session is already starting"))?;
        self.reap_finished_live_session().await;
        if self.inner.live_session.lock().await.is_some() {
            return Err(anyhow!("a live session is already running"));
        }
        if self.inner.post_processing.lock().await.is_some() {
            return Err(anyhow!("a prior session is still being post-processed"));
        }

        let config = self.inner.config.lock().await.clone();
        config.validate_setup(&request.setup)?;
        let transcription_verification = self
            .verify_selection_inner(
                &config,
                SelectionKind::TranscriptionProfile,
                &request.setup.transcription_profile_id,
                LocalRuntimeVerificationMode::Basic,
            )
            .await;
        if !transcription_verification.ok {
            return Err(anyhow!(transcription_verification.detail));
        }
        let capture_probe = probe_capture_backend().await;
        validate_capture_probe(&capture_probe, &request.setup.capture)?;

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
        session.capture = request.setup.capture.clone();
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
            LiveSessionStorage {
                index_path: self.inner.index_path.clone(),
                layout: layout.clone(),
            },
            session,
            capture_probe.transport,
            snapshot.clone(),
            stop_rx,
            self.inner.event_tx.clone(),
            self.inner.post_processing.clone(),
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
        self.reap_finished_live_session().await;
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

        {
            let mut post_processing = self.inner.post_processing.lock().await;
            *post_processing = Some(PostProcessingStatus {
                session_id,
                stage: None,
                percent: None,
            });
        }

        if let Some(stop_tx) = active.stop_tx.take() {
            let _ = stop_tx.send(());
        }
        let join_result = active.join_handle.await;
        *self.inner.post_processing.lock().await = None;
        let result = join_result??;

        Ok((result, Vec::new()))
    }

    async fn reap_finished_live_session(&self) {
        let finished = {
            let mut guard = self.inner.live_session.lock().await;
            if guard
                .as_ref()
                .is_some_and(|active| active.join_handle.is_finished())
            {
                guard.take()
            } else {
                None
            }
        };

        let Some(active) = finished else {
            return;
        };

        let session_id = active.session_id;
        match active.join_handle.await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                emit_live_event(
                    &self.inner.event_tx,
                    DaemonEvent::Failure {
                        session_id: Some(session_id),
                        message: format!("live session failed: {error}"),
                    },
                );
            }
            Err(error) => {
                emit_live_event(
                    &self.inner.event_tx,
                    DaemonEvent::Failure {
                        session_id: Some(session_id),
                        message: format!("live session task failed: {error}"),
                    },
                );
            }
        }

        clear_post_processing_state(&self.inner.post_processing, session_id).await;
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
            .summary_provider_for(Some(&summarization))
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

        session.provider_profile.summarization = Some(summarization.clone());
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

        let result = summarize_transcript(&session, Some(summary_provider), &transcript).await;

        let artifacts = layout.for_session(&session);
        let note_path = artifacts.note_path.clone();

        match result {
            Ok((insights, summarization_metadata)) => {
                session.finalization.summarization = summarization_metadata.clone();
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
                        finalization: session.finalization.clone(),
                        error_message: None,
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
                session.finalization.summarization = step_metadata(
                    FinalizationStepOutcome::Failed,
                    error.retries,
                    Some(error.to_string()),
                );
                session.mark_failed(error.to_string());
                layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
                layout.write_finalization_receipt(
                    &session,
                    &FinalizationReceipt {
                        operation: FinalizationOperation::RerunSummary,
                        profile_name: session.provider_profile.name.clone(),
                        template_id: session.provider_profile.template.id.clone(),
                        outcome: FinalizationOutcome::Failure,
                        finalization: session.finalization.clone(),
                        error_message: Some(error.to_string()),
                        recorded_at: Utc::now(),
                    },
                )?;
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
            .verify_selection_inner(
                &config,
                request.kind,
                &request.selection_id,
                LocalRuntimeVerificationMode::SmokeTest,
            )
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
        verification_mode: LocalRuntimeVerificationMode,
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
                    verification_mode,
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
                    LocalRuntimeVerificationMode::Basic,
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
                    LocalRuntimeVerificationMode::Basic,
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
        let preferred_local_profile = |provider| {
            config
                .transcription_profiles
                .get(&config.default_transcription_profile)
                .filter(|selection| selection.provider == provider)
                .map(|_| config.default_transcription_profile.clone())
                .or_else(|| {
                    config
                        .transcription_profiles
                        .iter()
                        .find(|(_, selection)| selection.provider == provider)
                        .map(|(id, _)| id.clone())
                })
        };
        let whisper = preferred_local_profile(ProviderKind::WhisperCpp);
        let parakeet = preferred_local_profile(ProviderKind::Nemo);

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
        selection: Option<&ProviderSelection>,
    ) -> Option<Box<dyn SummaryProvider>> {
        let selection = selection?;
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

    fn broadcast_event(&self, event: DaemonEvent) {
        let _ = self.inner.event_tx.send(event);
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

struct LiveSessionStorage {
    index_path: PathBuf,
    layout: ArtifactLayout,
}

async fn run_live_session(
    storage: LiveSessionStorage,
    mut session: MeetingSession,
    capture_transport: CaptureTransport,
    snapshot: Arc<AsyncMutex<LiveSessionSnapshot>>,
    mut stop_rx: oneshot::Receiver<()>,
    event_tx: broadcast::Sender<DaemonEvent>,
    post_processing: Arc<AsyncMutex<Option<PostProcessingStatus>>>,
) -> Result<OperationResult> {
    let LiveSessionStorage { index_path, layout } = storage;
    let artifacts = layout.for_session(&session);
    let audio_path = artifacts.audio_dir.join("captured.wav");
    let mut transcript = Vec::new();
    let diagnostics_path = session
        .retention
        .retain_debug_artifacts
        .then(|| artifacts.audio_dir.join("capture-diagnostics.jsonl"));
    let mut helper = match CaptureHelperProcess::spawn(
        &session.capture,
        &artifacts.audio_dir,
        session.retention.retain_debug_artifacts,
        diagnostics_path.as_deref(),
    )
    .await
    {
        Ok(helper) => helper,
        Err(error) => {
            return finalize_failed_live_session(
                index_path,
                &layout,
                session,
                transcript,
                error,
                &event_tx,
                &post_processing,
            )
            .await;
        }
    };
    let mut mixer = CaptureMixer::default();
    let mut next_checkpoint_end_ms = LIVE_TRANSCRIPTION_INITIAL_WINDOW_MS;
    let mut stop_requested = false;
    let mut saw_explicit_stop = false;

    let initial_note = render_note(&session, &transcript_first_insights(), &transcript);
    layout.persist_session_bundle(&session, &transcript, &initial_note)?;
    StorageIndex::open(&index_path)?.upsert_session(&session)?;
    emit_live_event(
        &event_tx,
        DaemonEvent::CaptureStateChanged {
            session_id: session.id,
            state: CaptureLifecycleState::Starting,
            at: Utc::now(),
        },
    );

    loop {
        tokio::select! {
            _ = &mut stop_rx, if !stop_requested => {
                stop_requested = true;
                if let Err(error) = helper.request_stop().await {
                    emit_live_event(
                        &event_tx,
                        DaemonEvent::Failure {
                            session_id: Some(session.id),
                            message: format!("capture helper stop signal failed: {error}"),
                        },
                    );
                }
                emit_live_event(
                    &event_tx,
                    DaemonEvent::CaptureStateChanged {
                        session_id: session.id,
                        state: CaptureLifecycleState::Stopping,
                        at: Utc::now(),
                    },
                );
            }
            helper_event = helper.read_event() => {
                match helper_event {
                    Ok(Some(CaptureHelperEvent::Probed { .. })) => {}
                    Ok(Some(CaptureHelperEvent::Ready { .. })) => {
                        emit_live_event(
                            &event_tx,
                            DaemonEvent::CaptureStateChanged {
                                session_id: session.id,
                                state: CaptureLifecycleState::Recording,
                                at: Utc::now(),
                            },
                        );
                    }
                    Ok(Some(CaptureHelperEvent::AudioChunk { chunk })) => {
                        if capture_transport != CaptureTransport::StreamingChunks {
                            continue;
                        }
                        if let Err(error) = mixer
                            .apply_chunk(&chunk)
                            .and_then(|()| mixer.write_wav(&audio_path, 0, mixer.duration_ms()))
                        {
                            helper.kill().await;
                            return finalize_failed_live_session(
                                index_path,
                                &layout,
                                session,
                                transcript,
                                error,
                                &event_tx,
                                &post_processing,
                            )
                            .await;
                        }

                        while mixer.duration_ms() >= next_checkpoint_end_ms {
                            let checkpoint_start_ms = next_checkpoint_end_ms
                                .saturating_sub(LIVE_TRANSCRIPTION_WINDOW_MS);
                            let checkpoint_signal =
                                mixer.window_signal_stats(checkpoint_start_ms, next_checkpoint_end_ms);

                            if checkpoint_signal.looks_transcribable()
                                && local_live_transcript_enabled(
                                    &session.provider_profile.transcription,
                                )
                            {
                                let checkpoint_path = artifacts.checkpoints_dir.join(format!(
                                    "checkpoint-{:06}.wav",
                                    next_checkpoint_end_ms
                                ));
                                if let Err(error) = mixer.write_wav(
                                    &checkpoint_path,
                                    checkpoint_start_ms,
                                    next_checkpoint_end_ms,
                                ) {
                                    helper.kill().await;
                                    return finalize_failed_live_session(
                                        index_path,
                                        &layout,
                                        session,
                                        transcript,
                                        error,
                                        &event_tx,
                                        &post_processing,
                                    )
                                    .await;
                                }

                                let checkpoint_events = match transcribe_audio_window(
                                    &session.provider_profile.transcription,
                                    &checkpoint_path,
                                    checkpoint_start_ms,
                                    next_checkpoint_end_ms,
                                    TranscriptSource::Live,
                                    TranscriptState::Partial,
                                    None,
                                )
                                .await
                                {
                                    Ok(events) => events,
                                    Err(error) => {
                                        if !session.retention.retain_debug_artifacts {
                                            let _ = std::fs::remove_file(&checkpoint_path);
                                        }
                                        helper.kill().await;
                                        return finalize_failed_live_session(
                                            index_path,
                                            &layout,
                                            session,
                                            transcript,
                                            error,
                                            &event_tx,
                                            &post_processing,
                                        )
                                        .await;
                                    }
                                };
                                transcript = merge_live_checkpoint(
                                    transcript,
                                    checkpoint_events.clone(),
                                    checkpoint_start_ms,
                                    next_checkpoint_end_ms,
                                );

                                let note_markdown =
                                    render_note(&session, &transcript_first_insights(), &transcript);
                                layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
                                StorageIndex::open(&index_path)?.upsert_session(&session)?;
                                emit_live_event(
                                    &event_tx,
                                    DaemonEvent::CheckpointPersisted {
                                        session_id: session.id,
                                        transcript_path: artifacts.transcript_path.clone(),
                                    },
                                );
                                if !checkpoint_events.is_empty() {
                                    emit_live_event(
                                        &event_tx,
                                        DaemonEvent::TranscriptDelta {
                                            session_id: session.id,
                                            events: checkpoint_events,
                                        },
                                    );
                                }

                                if !session.retention.retain_debug_artifacts {
                                    let _ = std::fs::remove_file(&checkpoint_path);
                                }
                            }
                            next_checkpoint_end_ms = next_checkpoint_end_ms
                                .saturating_add(LIVE_TRANSCRIPTION_STEP_MS);
                        }
                    }
                    Ok(Some(CaptureHelperEvent::Meter { source, peak, .. })) => {
                        let mut guard = snapshot.lock().await;
                        match source {
                            CaptureSourceKind::SystemAudio => guard.audio_meter.system_peak = peak,
                            CaptureSourceKind::Microphone => {
                                guard.audio_meter.microphone_peak = peak;
                            }
                        }
                        emit_live_event(
                            &event_tx,
                            DaemonEvent::AudioLevel {
                                session_id: session.id,
                                system_peak: guard.audio_meter.system_peak,
                                microphone_peak: guard.audio_meter.microphone_peak,
                                at: Utc::now(),
                            },
                        );
                    }
                    Ok(Some(CaptureHelperEvent::Warning { message })) => {
                        emit_live_event(
                            &event_tx,
                            DaemonEvent::Failure {
                                session_id: Some(session.id),
                                message,
                            },
                        );
                    }
                    Ok(Some(CaptureHelperEvent::Error { message })) => {
                        helper.kill().await;
                        return finalize_failed_live_session(
                            index_path,
                            &layout,
                            session,
                            transcript,
                            anyhow!(message),
                            &event_tx,
                            &post_processing,
                        )
                        .await;
                    }
                    Ok(Some(CaptureHelperEvent::Stopped)) => {
                        saw_explicit_stop = true;
                        break;
                    }
                    Ok(None) => {
                        break;
                    }
                    Err(error) => {
                        helper.kill().await;
                        return finalize_failed_live_session(
                            index_path,
                            &layout,
                            session,
                            transcript,
                            error,
                            &event_tx,
                            &post_processing,
                        )
                        .await;
                    }
                }
            }
        }
    }

    let helper_exit = helper.wait_status().await;
    if !stop_requested && !saw_explicit_stop {
        if let Some(status) = helper_exit {
            if !status.success() {
                return finalize_failed_live_session(
                    index_path,
                    &layout,
                    session,
                    transcript,
                    anyhow!("capture helper exited unexpectedly ({status})"),
                    &event_tx,
                    &post_processing,
                )
                .await;
            }
        }
    }
    let ended_at = Utc::now();
    session.stop_recording(ended_at)?;
    session.begin_finalization()?;
    update_post_processing_state(&post_processing, session.id, None, None).await;

    let capture_output = match match capture_transport {
        CaptureTransport::StreamingChunks => finalize_streaming_capture(
            &mixer,
            &audio_path,
            &artifacts.audio_dir,
            session.retention.retain_debug_artifacts,
        ),
        CaptureTransport::ArtifactBacked => finalize_artifact_backed_capture(
            &artifacts.audio_dir,
            session.retention.retain_debug_artifacts,
        ),
    } {
        Ok(output) => output,
        Err(error) => {
            return finalize_failed_live_session(
                index_path,
                &layout,
                session,
                transcript,
                error,
                &event_tx,
                &post_processing,
            )
            .await;
        }
    };
    let note_markdown = render_note(&session, &transcript_first_insights(), &transcript);
    layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
    StorageIndex::open(&index_path)?.upsert_session(&session)?;
    emit_live_event(
        &event_tx,
        DaemonEvent::CaptureStateChanged {
            session_id: session.id,
            state: CaptureLifecycleState::Stopped,
            at: Utc::now(),
        },
    );
    emit_live_event(
        &event_tx,
        DaemonEvent::SessionStatusUpdated {
            session_id: session.id,
            status: session.status.clone(),
            at: Utc::now(),
        },
    );
    let final_transcript = if let Some(capture_output) = capture_output.as_ref() {
        update_post_processing_state(
            &post_processing,
            session.id,
            Some(FinalizationStage::Transcribing),
            Some(70),
        )
        .await;
        emit_live_event(
            &event_tx,
            DaemonEvent::FinalizationProgress {
                session_id: session.id,
                stage: FinalizationStage::Transcribing,
                percent: 70,
            },
        );
        match transcribe_audio_window(
            &session.provider_profile.transcription,
            &capture_output.audio_path,
            0,
            capture_output.duration_ms,
            TranscriptSource::PostProcessed,
            TranscriptState::Final,
            Some(TranscriptionNoticeTarget {
                session_id: session.id,
                event_tx: event_tx.clone(),
            }),
        )
        .await
        {
            Ok(events) => events,
            Err(error) => {
                return finalize_failed_live_session(
                    index_path,
                    &layout,
                    session,
                    transcript,
                    error,
                    &event_tx,
                    &post_processing,
                )
                .await;
            }
        }
    } else {
        Vec::new()
    };
    transcript = final_transcript.clone();
    emit_live_event(
        &event_tx,
        DaemonEvent::TranscriptDelta {
            session_id: session.id,
            events: final_transcript,
        },
    );

    let diarization_metadata = if session.provider_profile.diarization.is_some() {
        update_post_processing_state(
            &post_processing,
            session.id,
            Some(FinalizationStage::Diarizing),
            Some(85),
        )
        .await;
        emit_live_event(
            &event_tx,
            DaemonEvent::FinalizationProgress {
                session_id: session.id,
                stage: FinalizationStage::Diarizing,
                percent: 85,
            },
        );
        match maybe_diarize_transcript(
            &session,
            capture_output
                .as_ref()
                .map(|output| output.audio_path.as_path()),
            &transcript,
        )
        .await
        {
            Ok((diarized, metadata)) => {
                if metadata.outcome == FinalizationStepOutcome::Applied {
                    transcript = diarized.clone();
                    emit_live_event(
                        &event_tx,
                        DaemonEvent::TranscriptDelta {
                            session_id: session.id,
                            events: diarized,
                        },
                    );
                } else if metadata.outcome == FinalizationStepOutcome::Failed {
                    emit_live_event(
                        &event_tx,
                        DaemonEvent::Failure {
                            session_id: Some(session.id),
                            message: metadata
                                .detail
                                .clone()
                                .unwrap_or_else(|| "post-call diarization failed".into()),
                        },
                    );
                }
                metadata
            }
            Err(error) => {
                emit_live_event(
                    &event_tx,
                    DaemonEvent::Failure {
                        session_id: Some(session.id),
                        message: error.to_string(),
                    },
                );
                step_metadata(
                    FinalizationStepOutcome::Failed,
                    error.retries,
                    Some(error.to_string()),
                )
            }
        }
    } else {
        step_metadata(
            FinalizationStepOutcome::Skipped,
            0,
            Some("no diarization provider configured".into()),
        )
    };

    update_post_processing_state(
        &post_processing,
        session.id,
        Some(FinalizationStage::Summarizing),
        Some(92),
    )
    .await;
    emit_live_event(
        &event_tx,
        DaemonEvent::FinalizationProgress {
            session_id: session.id,
            stage: FinalizationStage::Summarizing,
            percent: 92,
        },
    );
    let (insights, summarization_metadata) = match summarize_transcript(
        &session,
        summary_provider_for_selection(session.provider_profile.summarization.as_ref()),
        &transcript,
    )
    .await
    {
        Ok((insights, metadata)) => (insights, metadata),
        Err(error) => {
            session.finalization = FinalizationMetadata {
                diarization: diarization_metadata,
                summarization: step_metadata(
                    FinalizationStepOutcome::Failed,
                    error.retries,
                    Some(error.to_string()),
                ),
            };
            return finalize_failed_live_session(
                index_path,
                &layout,
                session,
                transcript,
                anyhow!(error.to_string()),
                &event_tx,
                &post_processing,
            )
            .await;
        }
    };

    session.finalization = FinalizationMetadata {
        diarization: diarization_metadata,
        summarization: summarization_metadata,
    };
    session.mark_finalized()?;
    let note_markdown = render_note(&session, &insights, &transcript);
    let artifacts = layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
    layout.write_finalization_receipt(
        &session,
        &FinalizationReceipt {
            operation: FinalizationOperation::LiveCapture,
            profile_name: session.provider_profile.name.clone(),
            template_id: session.provider_profile.template.id.clone(),
            outcome: FinalizationOutcome::Success,
            finalization: session.finalization.clone(),
            error_message: None,
            recorded_at: Utc::now(),
        },
    )?;
    StorageIndex::open(&index_path)?.upsert_session(&session)?;
    update_post_processing_state(
        &post_processing,
        session.id,
        Some(FinalizationStage::Exporting),
        Some(100),
    )
    .await;
    emit_live_event(
        &event_tx,
        DaemonEvent::FinalizationProgress {
            session_id: session.id,
            stage: FinalizationStage::Exporting,
            percent: 100,
        },
    );
    emit_live_event(
        &event_tx,
        DaemonEvent::NoteExported {
            session_id: session.id,
            note_path: artifacts.note_path.clone(),
        },
    );
    emit_live_event(
        &event_tx,
        DaemonEvent::SessionStatusUpdated {
            session_id: session.id,
            status: session.status.clone(),
            at: Utc::now(),
        },
    );
    clear_post_processing_state(&post_processing, session.id).await;

    Ok(OperationResult {
        session_id: session.id,
        note_path: artifacts.note_path,
        status: session.status,
    })
}

#[derive(Debug)]
struct CaptureHelperProcess {
    child: Child,
    reader: BufReader<tokio::process::ChildStdout>,
    writer: tokio::process::ChildStdin,
}

impl CaptureHelperProcess {
    async fn probe() -> Result<CaptureProbe> {
        let helper_path = resolve_capture_helper_path()?;
        let mut command = Command::new(&helper_path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = command.spawn().with_context(|| {
            format!("failed to launch capture helper {}", helper_path.display())
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("capture helper stdout was not piped"))?;
        let mut reader = BufReader::new(stdout);
        let mut writer = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("capture helper stdin was not piped"))?;

        write_helper_command(&mut writer, &CaptureHelperCommand::Probe).await?;
        let event = read_helper_event(&mut reader).await?;
        let _ = child.wait().await;
        match event {
            CaptureHelperEvent::Probed { probe } => Ok(probe),
            other => Err(anyhow!("expected capture probe, received {other:?}")),
        }
    }

    async fn spawn(
        plan: &CapturePlan,
        artifact_dir: &Path,
        retain_debug_artifacts: bool,
        diagnostics_path: Option<&Path>,
    ) -> Result<Self> {
        let helper_path = resolve_capture_helper_path()?;
        let mut command = Command::new(&helper_path);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(diagnostics_path) = diagnostics_path {
            command.env("MUESLI_CAPTURE_DIAGNOSTICS_PATH", diagnostics_path);
            command.env("OSS_MEETING_TUI_CAPTURE_DIAGNOSTICS_PATH", diagnostics_path);
        }
        let mut child = command.spawn().with_context(|| {
            format!("failed to launch capture helper {}", helper_path.display())
        })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("capture helper stdout was not piped"))?;
        let mut process = Self {
            writer: child
                .stdin
                .take()
                .ok_or_else(|| anyhow!("capture helper stdin was not piped"))?,
            reader: BufReader::new(stdout),
            child,
        };
        write_helper_command(
            &mut process.writer,
            &CaptureHelperCommand::StartCapture {
                include_system_audio: plan.include_system_audio,
                include_microphone: plan.include_microphone,
                artifact_dir: artifact_dir.to_path_buf(),
                retain_debug_artifacts,
            },
        )
        .await?;
        Ok(process)
    }

    async fn read_event(&mut self) -> Result<Option<CaptureHelperEvent>> {
        match read_helper_event(&mut self.reader).await {
            Ok(event) => Ok(Some(event)),
            Err(meeting_capture_core::CaptureError::Protocol(message))
                if message == "connection closed" =>
            {
                Ok(None)
            }
            Err(error) => Err(error.into()),
        }
    }

    async fn request_stop(&mut self) -> Result<()> {
        write_helper_command(&mut self.writer, &CaptureHelperCommand::StopCapture).await?;
        Ok(())
    }

    async fn kill(&mut self) {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;
    }

    async fn wait_status(&mut self) -> Option<std::process::ExitStatus> {
        self.child.wait().await.ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CaptureOutput {
    audio_path: PathBuf,
    duration_ms: u64,
}

#[derive(Debug, Clone, Default, serde::Deserialize)]
struct SourceArtifactManifest {
    #[serde(default)]
    system_audio: SourceArtifactDescriptor,
    #[serde(default)]
    microphone: SourceArtifactDescriptor,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Default, serde::Deserialize)]
struct SourceArtifactDescriptor {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    recorded: bool,
    #[serde(default)]
    sample_rate_hz: u32,
    #[serde(default)]
    channels: u16,
    #[serde(default)]
    total_timeline_frames: u64,
    #[serde(default)]
    first_callback_seconds: Option<f64>,
    #[serde(default)]
    last_callback_seconds: Option<f64>,
    #[serde(default)]
    inserted_silence_frames: u64,
    #[serde(default)]
    discontinuity_count: u64,
    #[serde(default)]
    dropped_callback_count: u64,
}

#[derive(Debug, Default)]
struct CaptureMixer {
    system_audio: SourceTrack,
    microphone: SourceTrack,
    duration_ms: u64,
}

impl CaptureMixer {
    fn apply_chunk(&mut self, chunk: &CaptureAudioChunk) -> Result<()> {
        if chunk.sample_rate_hz != 16_000 || chunk.channels != 1 {
            return Err(anyhow!(
                "expected 16kHz mono PCM from capture helper, received {}Hz/{}ch",
                chunk.sample_rate_hz,
                chunk.channels
            ));
        }
        let bytes = chunk.decode_audio()?;
        let samples = decode_pcm_s16le(&bytes)?;
        let start_index = ms_to_sample_index(chunk.start_ms);
        match chunk.source {
            CaptureSourceKind::SystemAudio => {
                self.system_audio.write_samples(start_index, &samples)
            }
            CaptureSourceKind::Microphone => self.microphone.write_samples(start_index, &samples),
        }
        self.duration_ms = self.duration_ms.max(chunk.start_ms + chunk.duration_ms);
        Ok(())
    }

    fn write_wav(&self, path: &Path, start_ms: u64, end_ms: u64) -> Result<()> {
        let samples = self.window_samples(start_ms, end_ms);
        write_pcm_wav(path, 16_000, &samples)
    }

    fn write_source_wav(
        &self,
        source: CaptureSourceKind,
        path: &Path,
        start_ms: u64,
        end_ms: u64,
    ) -> Result<()> {
        let samples = self.source_track(source).window_samples(
            ms_to_sample_index(start_ms),
            ms_to_sample_index(end_ms.max(start_ms)),
        );
        write_pcm_wav(path, 16_000, &samples)
    }

    fn duration_ms(&self) -> u64 {
        self.duration_ms
    }

    fn from_source_samples(system_audio: Vec<i16>, microphone: Vec<i16>) -> Self {
        let max_samples = system_audio.len().max(microphone.len());
        Self {
            system_audio: SourceTrack::from_samples(system_audio),
            microphone: SourceTrack::from_samples(microphone),
            duration_ms: duration_ms_for_sample_count(max_samples, 16_000),
        }
    }

    fn window_signal_stats(&self, start_ms: u64, end_ms: u64) -> AudioSignalStats {
        analyze_pcm_signal(&self.window_samples(start_ms, end_ms), 16_000)
    }

    fn window_samples(&self, start_ms: u64, end_ms: u64) -> Vec<i16> {
        let start_index = ms_to_sample_index(start_ms);
        let end_index = ms_to_sample_index(end_ms.max(start_ms));
        let total_samples = end_index.saturating_sub(start_index);
        let frame_samples = ms_to_sample_index(SMART_MIX_FRAME_MS).max(1);
        let crossfade_samples = ms_to_sample_index(SMART_MIX_CROSSFADE_MS).min(frame_samples);
        let hold_frames = ((SMART_MIX_HOLD_MS + SMART_MIX_FRAME_MS.saturating_sub(1))
            / SMART_MIX_FRAME_MS)
            .max(1) as usize;
        let mut output = Vec::with_capacity(total_samples);
        let mut previous_source = DominantSource::None;
        let mut frames_since_switch = hold_frames;

        for frame_start in (start_index..end_index).step_by(frame_samples) {
            let frame_end = (frame_start + frame_samples).min(end_index);
            let system_signal = self.system_audio.frame_signal(frame_start, frame_end);
            let microphone_signal = self.microphone.frame_signal(frame_start, frame_end);
            let current_source = dominant_source_for_frame(
                previous_source,
                frames_since_switch,
                hold_frames,
                system_signal,
                microphone_signal,
            );
            output.extend(render_smart_mix_frame(
                &self.system_audio,
                &self.microphone,
                frame_start,
                frame_end,
                previous_source,
                current_source,
                crossfade_samples,
            ));

            if current_source != previous_source {
                frames_since_switch = 0;
            } else {
                frames_since_switch = frames_since_switch.saturating_add(1);
            }
            previous_source = current_source;
        }

        output
    }

    fn source_track(&self, source: CaptureSourceKind) -> &SourceTrack {
        match source {
            CaptureSourceKind::SystemAudio => &self.system_audio,
            CaptureSourceKind::Microphone => &self.microphone,
        }
    }
}

#[derive(Debug, Default)]
struct SourceTrack {
    samples: Vec<i16>,
    present: Vec<bool>,
}

impl SourceTrack {
    fn from_samples(samples: Vec<i16>) -> Self {
        let present = vec![true; samples.len()];
        Self { samples, present }
    }

    fn write_samples(&mut self, start_index: usize, input: &[i16]) {
        let end_index = start_index.saturating_add(input.len());
        if self.samples.len() < end_index {
            self.samples.resize(end_index, 0);
        }
        if self.present.len() < end_index {
            self.present.resize(end_index, false);
        }
        self.samples[start_index..end_index].copy_from_slice(input);
        self.present[start_index..end_index].fill(true);
    }

    fn window_samples(&self, start_index: usize, end_index: usize) -> Vec<i16> {
        (start_index..end_index)
            .map(|index| self.sample_at(index))
            .collect()
    }

    fn frame_signal(&self, start_index: usize, end_index: usize) -> FrameSignal {
        let mut peak = 0.0f32;
        let mut sum_squares = 0.0f64;
        let mut count = 0usize;

        for index in start_index..end_index {
            if !self.present_at(index) {
                continue;
            }
            let sample = self.sample_at(index);
            let value = f64::from(sample) / f64::from(i16::MAX);
            sum_squares += value * value;
            peak = peak.max(value.abs() as f32);
            count = count.saturating_add(1);
        }

        if count == 0 {
            return FrameSignal::default();
        }

        let rms = (sum_squares / count as f64).sqrt() as f32;
        FrameSignal {
            active: rms >= SIGNAL_ACTIVE_RMS_THRESHOLD || peak >= SIGNAL_MIN_PEAK_THRESHOLD,
            rms,
        }
    }

    fn sample_at(&self, index: usize) -> i16 {
        if self.present_at(index) {
            *self.samples.get(index).unwrap_or(&0)
        } else {
            0
        }
    }

    fn present_at(&self, index: usize) -> bool {
        self.present.get(index).copied().unwrap_or(false)
    }
}

fn finalize_streaming_capture(
    mixer: &CaptureMixer,
    audio_path: &Path,
    audio_dir: &Path,
    retain_debug_artifacts: bool,
) -> Result<Option<CaptureOutput>> {
    if mixer.duration_ms() == 0 {
        return Ok(None);
    }

    mixer.write_wav(audio_path, 0, mixer.duration_ms())?;
    if retain_debug_artifacts {
        mixer.write_source_wav(
            CaptureSourceKind::SystemAudio,
            &audio_dir.join("captured-system.wav"),
            0,
            mixer.duration_ms(),
        )?;
        mixer.write_source_wav(
            CaptureSourceKind::Microphone,
            &audio_dir.join("captured-microphone.wav"),
            0,
            mixer.duration_ms(),
        )?;
    }

    Ok(Some(CaptureOutput {
        audio_path: audio_path.to_path_buf(),
        duration_ms: mixer.duration_ms(),
    }))
}

fn finalize_artifact_backed_capture(
    audio_dir: &Path,
    retain_debug_artifacts: bool,
) -> Result<Option<CaptureOutput>> {
    let manifest = load_source_artifact_manifest(&audio_dir.join("source-manifest.json"))?;
    let mut system_audio = load_source_track_for_render(
        CaptureSourceKind::SystemAudio,
        audio_dir,
        &manifest.system_audio,
    )?;
    let mut microphone = load_source_track_for_render(
        CaptureSourceKind::Microphone,
        audio_dir,
        &manifest.microphone,
    )?;

    align_source_tracks_by_manifest(
        &mut system_audio,
        &manifest.system_audio,
        &mut microphone,
        &manifest.microphone,
    );

    if retain_debug_artifacts {
        if !system_audio.is_empty() {
            write_pcm_wav(
                &audio_dir.join("captured-system.wav"),
                16_000,
                &system_audio,
            )?;
        }
        if !microphone.is_empty() {
            write_pcm_wav(
                &audio_dir.join("captured-microphone.wav"),
                16_000,
                &microphone,
            )?;
        }
    }

    let mixer = CaptureMixer::from_source_samples(system_audio, microphone);
    if mixer.duration_ms() == 0 {
        return Ok(None);
    }

    let mixed = mixer.window_samples(0, mixer.duration_ms());
    if !mixed.iter().any(|sample| *sample != 0) {
        return Ok(None);
    }

    let audio_path = audio_dir.join("captured.wav");
    write_pcm_wav(&audio_path, 16_000, &mixed)?;
    Ok(Some(CaptureOutput {
        audio_path,
        duration_ms: mixer.duration_ms(),
    }))
}

fn load_source_artifact_manifest(path: &Path) -> Result<SourceArtifactManifest> {
    if !path.exists() {
        return Ok(SourceArtifactManifest::default());
    }
    let bytes = std::fs::read(path)?;
    Ok(serde_json::from_slice(&bytes)?)
}

fn load_source_track_for_render(
    source: CaptureSourceKind,
    audio_dir: &Path,
    descriptor: &SourceArtifactDescriptor,
) -> Result<Vec<i16>> {
    let path = match source {
        CaptureSourceKind::SystemAudio => audio_dir.join("source-system.wav"),
        CaptureSourceKind::Microphone => audio_dir.join("source-microphone.wav"),
    };
    if !path.exists() {
        return Ok(Vec::new());
    }

    let wav = read_pcm_wav(&path)?;
    let mut mono_samples = if wav.channels == 1 {
        wav.samples
    } else {
        downmix_interleaved_to_mono(&wav.samples, wav.channels as usize)
    };

    if descriptor.total_timeline_frames > 0 {
        let expected_frames = usize::try_from(descriptor.total_timeline_frames)
            .map_err(|_| anyhow!("source artifact timeline is too large to render"))?;
        if mono_samples.len() < expected_frames {
            mono_samples.resize(expected_frames, 0);
        } else if mono_samples.len() > expected_frames {
            mono_samples.truncate(expected_frames);
        }
    }

    Ok(resample_mono_pcm(&mono_samples, wav.sample_rate_hz, 16_000))
}

fn align_source_tracks_by_manifest(
    system_audio: &mut Vec<i16>,
    system_descriptor: &SourceArtifactDescriptor,
    microphone: &mut Vec<i16>,
    microphone_descriptor: &SourceArtifactDescriptor,
) {
    if system_audio.is_empty() || microphone.is_empty() {
        return;
    }
    let (Some(system_first), Some(microphone_first)) = (
        system_descriptor.first_callback_seconds,
        microphone_descriptor.first_callback_seconds,
    ) else {
        return;
    };
    if !system_first.is_finite() || !microphone_first.is_finite() {
        return;
    }

    let delta_seconds = (system_first - microphone_first).abs();
    if delta_seconds < 0.001 {
        return;
    }

    // Reject implausible offsets caused by mismatched clock domains (e.g., hostTime vs sampleTime).
    let max_duration_seconds = (system_audio.len().max(microphone.len()) as f64) / 16_000.0;
    if delta_seconds > (max_duration_seconds + 60.0).min(3_600.0) {
        return;
    }

    let pad_samples = (delta_seconds * 16_000.0).round() as usize;
    if pad_samples == 0 {
        return;
    }

    if system_first > microphone_first {
        let mut aligned = vec![0_i16; pad_samples];
        aligned.append(system_audio);
        *system_audio = aligned;
    } else {
        let mut aligned = vec![0_i16; pad_samples];
        aligned.append(microphone);
        *microphone = aligned;
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct FrameSignal {
    active: bool,
    rms: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DominantSource {
    None,
    SystemAudio,
    Microphone,
}

impl DominantSource {
    fn sample(self, system_audio: &SourceTrack, microphone: &SourceTrack, index: usize) -> i16 {
        match self {
            Self::None => 0,
            Self::SystemAudio => system_audio.sample_at(index),
            Self::Microphone => microphone.sample_at(index),
        }
    }
}

fn dominant_source_for_frame(
    previous_source: DominantSource,
    frames_since_switch: usize,
    hold_frames: usize,
    system_signal: FrameSignal,
    microphone_signal: FrameSignal,
) -> DominantSource {
    match (system_signal.active, microphone_signal.active) {
        (false, false) => DominantSource::None,
        (true, false) => DominantSource::SystemAudio,
        (false, true) => DominantSource::Microphone,
        (true, true) => {
            if previous_source != DominantSource::None && frames_since_switch < hold_frames {
                return previous_source;
            }

            let margin_ratio = 10_f32.powf(SMART_MIX_SWITCH_MARGIN_DB / 20.0);
            match previous_source {
                DominantSource::SystemAudio => {
                    if microphone_signal.rms > system_signal.rms * margin_ratio {
                        DominantSource::Microphone
                    } else {
                        DominantSource::SystemAudio
                    }
                }
                DominantSource::Microphone => {
                    if system_signal.rms > microphone_signal.rms * margin_ratio {
                        DominantSource::SystemAudio
                    } else {
                        DominantSource::Microphone
                    }
                }
                DominantSource::None => {
                    if system_signal.rms >= microphone_signal.rms {
                        DominantSource::SystemAudio
                    } else {
                        DominantSource::Microphone
                    }
                }
            }
        }
    }
}

fn render_smart_mix_frame(
    system_audio: &SourceTrack,
    microphone: &SourceTrack,
    frame_start: usize,
    frame_end: usize,
    previous_source: DominantSource,
    current_source: DominantSource,
    crossfade_samples: usize,
) -> Vec<i16> {
    let frame_len = frame_end.saturating_sub(frame_start);
    let mut frame = Vec::with_capacity(frame_len);
    let should_crossfade = previous_source != DominantSource::None
        && current_source != DominantSource::None
        && previous_source != current_source;

    for offset in 0..frame_len {
        let global_index = frame_start + offset;
        let current_sample = current_source.sample(system_audio, microphone, global_index);
        let rendered = if should_crossfade && offset < crossfade_samples {
            let previous_sample = previous_source.sample(system_audio, microphone, global_index);
            blend_samples(previous_sample, current_sample, offset, crossfade_samples)
        } else {
            current_sample
        };
        frame.push(rendered);
    }

    frame
}

fn blend_samples(
    previous_sample: i16,
    current_sample: i16,
    offset: usize,
    crossfade_samples: usize,
) -> i16 {
    if crossfade_samples == 0 {
        return current_sample;
    }

    let progress = (offset as f32 / crossfade_samples as f32).clamp(0.0, 1.0);
    let previous_weight = 1.0 - progress;
    let current_weight = progress;
    let blended = (f32::from(previous_sample) * previous_weight)
        + (f32::from(current_sample) * current_weight);
    blended
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

#[derive(Debug, Clone, Copy, Default)]
struct AudioSignalStats {
    peak: f32,
    active_frames: usize,
}

impl AudioSignalStats {
    fn looks_transcribable(self) -> bool {
        self.peak >= SIGNAL_MIN_PEAK_THRESHOLD && self.active_frames >= SIGNAL_MIN_ACTIVE_FRAMES
    }
}

fn analyze_pcm_signal(samples: &[i16], sample_rate_hz: u32) -> AudioSignalStats {
    let frame_samples =
        ((u64::from(sample_rate_hz) * SIGNAL_ANALYSIS_FRAME_MS) / 1_000).max(1) as usize;
    let mut stats = AudioSignalStats::default();

    for frame in samples.chunks(frame_samples) {
        if frame.is_empty() {
            continue;
        }

        let peak = frame
            .iter()
            .map(|sample| (i32::from(*sample).abs() as f32) / (i16::MAX as f32))
            .fold(0.0f32, f32::max);
        let rms = (frame
            .iter()
            .map(|sample| {
                let value = f64::from(*sample) / f64::from(i16::MAX);
                value * value
            })
            .sum::<f64>()
            / frame.len() as f64)
            .sqrt() as f32;

        stats.peak = stats.peak.max(peak);
        if rms >= SIGNAL_ACTIVE_RMS_THRESHOLD {
            stats.active_frames = stats.active_frames.saturating_add(1);
        }
    }

    stats
}

fn summary_provider_for_selection(
    selection: Option<&ProviderSelection>,
) -> Option<Box<dyn SummaryProvider>> {
    let selection = selection?;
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

fn diarization_provider_for_selection(
    selection: &ProviderSelection,
) -> std::result::Result<Option<Box<dyn DiarizationProvider>>, meeting_provider_api::ProviderError>
{
    match selection.provider {
        ProviderKind::Deepgram => Ok(Some(Box::new(
            DeepgramDiarizationProvider::official(
                selection.model.clone(),
                selection.credential.clone(),
            )
            .with_language(selection.language.clone()),
        ))),
        ProviderKind::LocalSidecar => Ok(Some(Box::new(
            LocalSidecarDiarizationProvider::from_selection(selection)?,
        ))),
        ProviderKind::OpenAi
        | ProviderKind::Anthropic
        | ProviderKind::Google
        | ProviderKind::Ollama
        | ProviderKind::WhisperCpp
        | ProviderKind::Nemo => Ok(None),
    }
}

fn step_metadata(
    outcome: FinalizationStepOutcome,
    retries: u32,
    detail: impl Into<Option<String>>,
) -> FinalizationStepMetadata {
    FinalizationStepMetadata {
        outcome,
        retries,
        detail: detail.into(),
    }
}

fn has_speaker_labels(transcript: &[TranscriptEvent]) -> bool {
    transcript.iter().any(|event| event.speaker_label.is_some())
}

async fn summarize_transcript(
    session: &MeetingSession,
    provider: Option<Box<dyn SummaryProvider>>,
    transcript: &[TranscriptEvent],
) -> Result<(MeetingInsights, FinalizationStepMetadata), ProviderFailure> {
    if transcript.is_empty() {
        return Ok((
            transcript_first_insights(),
            step_metadata(
                FinalizationStepOutcome::Skipped,
                0,
                Some("transcript was empty".into()),
            ),
        ));
    }

    match provider {
        Some(provider) => {
            let result = provider
                .summarize(SummaryRequest {
                    session_id: session.id,
                    meeting_title: session.title.clone(),
                    template: session.provider_profile.template.clone(),
                    transcript: transcript.to_vec(),
                })
                .await?;
            Ok((
                result.value,
                step_metadata(FinalizationStepOutcome::Applied, result.retries, None),
            ))
        }
        None => Ok((
            transcript_first_insights(),
            step_metadata(
                FinalizationStepOutcome::Skipped,
                0,
                Some("no summarization provider configured".into()),
            ),
        )),
    }
}

async fn maybe_diarize_transcript(
    session: &MeetingSession,
    audio_path: Option<&Path>,
    transcript: &[TranscriptEvent],
) -> Result<(Vec<TranscriptEvent>, FinalizationStepMetadata), ProviderFailure> {
    if transcript.is_empty() {
        return Ok((
            transcript.to_vec(),
            step_metadata(
                FinalizationStepOutcome::Skipped,
                0,
                Some("transcript was empty".into()),
            ),
        ));
    }

    let Some(selection) = session.provider_profile.diarization.as_ref() else {
        return Ok((
            transcript.to_vec(),
            step_metadata(
                FinalizationStepOutcome::Skipped,
                0,
                Some("no diarization provider configured".into()),
            ),
        ));
    };
    let Some(audio_path) = audio_path else {
        return Ok((
            transcript.to_vec(),
            step_metadata(
                FinalizationStepOutcome::Skipped,
                0,
                Some("no audio available for post-call diarization".into()),
            ),
        ));
    };

    let provider = diarization_provider_for_selection(selection)?.ok_or_else(|| {
        ProviderFailure::from(meeting_provider_api::ProviderError::Unsupported(format!(
            "unsupported diarization provider {}",
            selection.model
        )))
    })?;
    let result = provider
        .diarize(meeting_provider_api::DiarizationRequest {
            session_id: session.id,
            audio: AudioReference {
                path: audio_path.to_path_buf(),
                description: Some("post-call diarization source".into()),
            },
            transcript: transcript.to_vec(),
        })
        .await?;
    if result.value.is_empty() || !has_speaker_labels(&result.value) {
        return Ok((
            transcript.to_vec(),
            step_metadata(
                FinalizationStepOutcome::Failed,
                result.retries,
                Some("diarization response did not contain usable speaker labels".into()),
            ),
        ));
    }

    Ok((
        result.value,
        step_metadata(
            FinalizationStepOutcome::Applied,
            result.retries,
            Some("speaker labels applied".into()),
        ),
    ))
}

async fn finalize_failed_live_session(
    index_path: PathBuf,
    layout: &ArtifactLayout,
    mut session: MeetingSession,
    transcript: Vec<TranscriptEvent>,
    error: anyhow::Error,
    event_tx: &broadcast::Sender<DaemonEvent>,
    post_processing: &Arc<AsyncMutex<Option<PostProcessingStatus>>>,
) -> Result<OperationResult> {
    clear_post_processing_state(post_processing, session.id).await;
    session.mark_failed(error.to_string());
    let note_markdown = render_note(&session, &transcript_first_insights(), &transcript);
    let artifacts = layout.persist_session_bundle(&session, &transcript, &note_markdown)?;
    layout.write_finalization_receipt(
        &session,
        &FinalizationReceipt {
            operation: FinalizationOperation::LiveCapture,
            profile_name: session.provider_profile.name.clone(),
            template_id: session.provider_profile.template.id.clone(),
            outcome: FinalizationOutcome::Failure,
            finalization: session.finalization.clone(),
            error_message: Some(error.to_string()),
            recorded_at: Utc::now(),
        },
    )?;
    StorageIndex::open(&index_path)?.upsert_session(&session)?;
    emit_live_event(
        event_tx,
        DaemonEvent::Failure {
            session_id: Some(session.id),
            message: error.to_string(),
        },
    );
    emit_live_event(
        event_tx,
        DaemonEvent::SessionStatusUpdated {
            session_id: session.id,
            status: session.status.clone(),
            at: Utc::now(),
        },
    );

    Ok(OperationResult {
        session_id: session.id,
        note_path: artifacts.note_path,
        status: session.status,
    })
}

async fn transcribe_audio_window(
    selection: &ProviderSelection,
    audio_path: &Path,
    window_start_ms: u64,
    window_end_ms: u64,
    source: TranscriptSource,
    state: TranscriptState,
    notice_target: Option<TranscriptionNoticeTarget>,
) -> Result<Vec<TranscriptEvent>> {
    match std::fs::metadata(audio_path) {
        Ok(metadata) if metadata.len() == 0 => return Ok(Vec::new()),
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    }

    let runtime = selection.runtime.as_ref().ok_or_else(|| {
        anyhow!(
            "local transcription selection {} is missing runtime metadata",
            selection.model
        )
    })?;
    let command_path = runtime.command.as_ref().ok_or_else(|| {
        anyhow!(
            "local transcription selection {} is missing a runtime command",
            selection.model
        )
    })?;
    let output_prefix = audio_path.with_extension("transcript");
    let build_command = |force_cpu: bool| -> Result<Command> {
        let mut command = Command::new(command_path);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(&runtime.args)
            .env("MUESLI_PROVIDER", provider_kind_name(selection.provider))
            .env(
                "OSS_MEETING_TUI_PROVIDER",
                provider_kind_name(selection.provider),
            )
            .env("MUESLI_MODEL", &selection.model)
            .env("OSS_MEETING_TUI_MODEL", &selection.model)
            .env("MUESLI_AUDIO_PATH", audio_path)
            .env("OSS_MEETING_TUI_AUDIO_PATH", audio_path)
            .env("MUESLI_OUTPUT_PREFIX", &output_prefix)
            .env("OSS_MEETING_TUI_OUTPUT_PREFIX", &output_prefix)
            .env(
                "MUESLI_MODE",
                if state == TranscriptState::Partial {
                    "checkpoint"
                } else {
                    "final"
                },
            )
            .env(
                "OSS_MEETING_TUI_MODE",
                if state == TranscriptState::Partial {
                    "checkpoint"
                } else {
                    "final"
                },
            )
            .env("MUESLI_WINDOW_START_MS", window_start_ms.to_string())
            .env(
                "OSS_MEETING_TUI_WINDOW_START_MS",
                window_start_ms.to_string(),
            )
            .env("MUESLI_WINDOW_END_MS", window_end_ms.to_string())
            .env("OSS_MEETING_TUI_WINDOW_END_MS", window_end_ms.to_string());

        if let Some(model_path) = runtime.model_path.as_ref() {
            command.env("MUESLI_MODEL_PATH", model_path);
            command.env("OSS_MEETING_TUI_MODEL_PATH", model_path);
        }
        if let Some(device) = runtime.device.as_ref() {
            command.env("MUESLI_DEVICE", device);
            command.env("OSS_MEETING_TUI_DEVICE", device);
        }
        if let Some(language) = selection
            .language
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            command.env("MUESLI_LANGUAGE", language);
            command.env("OSS_MEETING_TUI_LANGUAGE", language);
        }

        match selection.provider {
            ProviderKind::WhisperCpp => {
                let model_path = runtime.model_path.as_ref().ok_or_else(|| {
                    anyhow!(
                        "local selection {} is missing a model_path",
                        selection.model
                    )
                })?;
                if is_whisper_cli_command(command_path) {
                    append_default_whisper_cpp_args(&mut command, &runtime.args);
                    append_whisper_cpp_device_args(
                        &mut command,
                        &runtime.args,
                        runtime.device.as_deref(),
                        force_cpu,
                    );
                    append_whisper_cpp_language_args(
                        &mut command,
                        &runtime.args,
                        selection.language.as_deref(),
                    );
                }
                command
                    .arg("-m")
                    .arg(model_path)
                    .arg("-f")
                    .arg(audio_path)
                    .arg("-otxt")
                    .arg("-of")
                    .arg(&output_prefix);
            }
            ProviderKind::Nemo => {
                let model_path = runtime.model_path.as_ref().ok_or_else(|| {
                    anyhow!(
                        "local selection {} is missing a model_path",
                        selection.model
                    )
                })?;
                command
                    .arg("--model-path")
                    .arg(model_path)
                    .arg("--audio-path")
                    .arg(audio_path)
                    .arg("--output-prefix")
                    .arg(&output_prefix);
                if let Some(device) = runtime.device.as_ref() {
                    command.arg("--device").arg(device);
                }
            }
            ProviderKind::LocalSidecar => {
                command.arg(audio_path);
            }
            _ => {
                return Err(anyhow!(
                    "provider {} is not supported for local live transcription",
                    selection.model
                ));
            }
        }

        Ok(command)
    };

    let mut output = build_command(false)?.output().await.with_context(|| {
        format!(
            "failed to launch transcription command {}",
            command_path.display()
        )
    })?;
    if !output.status.success()
        && selection.provider == ProviderKind::WhisperCpp
        && is_whisper_cli_command(command_path)
        && should_retry_whisper_on_cpu(runtime.device.as_deref(), &output)
    {
        cleanup_transcription_outputs(&output_prefix);
        if let Some(target) = notice_target.as_ref() {
            emit_live_event(
                &target.event_tx,
                DaemonEvent::Failure {
                    session_id: Some(target.session_id),
                    message: "Whisper GPU startup failed; retrying on CPU.".into(),
                },
            );
        }
        output = build_command(true)?.output().await.with_context(|| {
            format!(
                "failed to relaunch transcription command {} on CPU",
                command_path.display()
            )
        })?;
    }
    if !output.status.success() {
        return Err(anyhow!(
            "transcription command {} failed: {}",
            command_path.display(),
            transcription_failure_detail(&output)
        ));
    }

    read_transcription_output(
        &output_prefix,
        &output,
        window_start_ms,
        window_end_ms,
        source,
        state,
    )
}

fn append_default_whisper_cpp_args(command: &mut Command, runtime_args: &[String]) {
    if !runtime_arg_present(runtime_args, &["-sns", "--suppress-nst"]) {
        command.arg("--suppress-nst");
    }
    if !runtime_arg_present(runtime_args, &["-nth", "--no-speech-thold"]) {
        command
            .arg("--no-speech-thold")
            .arg(WHISPER_CPP_DEFAULT_NO_SPEECH_THRESHOLD);
    }
}

fn append_whisper_cpp_device_args(
    command: &mut Command,
    runtime_args: &[String],
    device: Option<&str>,
    force_cpu: bool,
) {
    if (force_cpu || whisper_device_prefers_cpu(device))
        && !runtime_arg_present(runtime_args, &["--no-gpu"])
    {
        command.arg("--no-gpu");
    }
}

fn append_whisper_cpp_language_args(
    command: &mut Command,
    runtime_args: &[String],
    language: Option<&str>,
) {
    let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    if !runtime_arg_present(runtime_args, &["-l", "--language"]) {
        command.arg("-l").arg(language);
    }
}

fn whisper_device_prefers_cpu(device: Option<&str>) -> bool {
    device.is_some_and(|device| device.eq_ignore_ascii_case("cpu"))
}

fn should_retry_whisper_on_cpu(device: Option<&str>, output: &std::process::Output) -> bool {
    !whisper_device_prefers_cpu(device) && is_known_whisper_gpu_failure(output)
}

fn is_known_whisper_gpu_failure(output: &std::process::Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    let stdout = String::from_utf8_lossy(&output.stdout).to_ascii_lowercase();
    let combined = format!("{stderr}\n{stdout}");
    output
        .status
        .code()
        .is_some_and(|code| code == 134 || code == 139)
        || combined.contains("ggml_metal_buffer_init")
        || combined.contains("ggml_backend_metal")
        || combined.contains("metal") && combined.contains("failed")
        || combined.contains("failed to allocate buffer")
}

fn transcription_failure_detail(output: &std::process::Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if !stderr.is_empty() {
        stderr
    } else {
        String::from_utf8_lossy(&output.stdout)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }
}

fn cleanup_transcription_outputs(output_prefix: &Path) {
    let _ = std::fs::remove_file(output_prefix_artifact_path(output_prefix, "jsonl"));
    let _ = std::fs::remove_file(output_prefix_artifact_path(output_prefix, "txt"));
}

fn read_transcription_output(
    output_prefix: &Path,
    output: &std::process::Output,
    window_start_ms: u64,
    window_end_ms: u64,
    source: TranscriptSource,
    state: TranscriptState,
) -> Result<Vec<TranscriptEvent>> {
    let jsonl_path = output_prefix_artifact_path(output_prefix, "jsonl");
    if jsonl_path.exists() {
        let parsed = parse_transcript_file(&jsonl_path)?;
        let _ = std::fs::remove_file(&jsonl_path);
        return Ok(parsed
            .events
            .into_iter()
            .enumerate()
            .map(|(index, event)| TranscriptEvent {
                utterance_id: deterministic_utterance_id(state.clone(), window_start_ms, index),
                start_ms: window_start_ms + event.start_ms,
                end_ms: window_start_ms + event.end_ms,
                text: event.text,
                speaker_label: event.speaker_label,
                confidence: event.confidence,
                source: source.clone(),
                state: state.clone(),
            })
            .collect());
    }

    let txt_path = output_prefix_artifact_path(output_prefix, "txt");
    let transcript_text = if txt_path.exists() {
        let text = std::fs::read_to_string(&txt_path)?;
        let _ = std::fs::remove_file(&txt_path);
        text
    } else {
        String::from_utf8_lossy(&output.stdout).into_owned()
    };

    parse_transcription_text(
        &transcript_text,
        window_start_ms,
        window_end_ms,
        source,
        state,
    )
}

fn is_whisper_cli_command(command_path: &Path) -> bool {
    command_path
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case("whisper-cli"))
}

fn local_live_transcript_enabled(selection: &ProviderSelection) -> bool {
    match selection.provider {
        ProviderKind::WhisperCpp | ProviderKind::Nemo => experimental_live_transcript_enabled(),
        _ => true,
    }
}

fn experimental_live_transcript_enabled() -> bool {
    std::env::var("MUESLI_EXPERIMENTAL_LIVE_TRANSCRIPT")
        .ok()
        .as_deref()
        .map(|value| {
            matches!(
                value.to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn runtime_arg_present(runtime_args: &[String], flags: &[&str]) -> bool {
    runtime_args.iter().any(|arg| {
        flags
            .iter()
            .any(|flag| arg == flag || arg.starts_with(&format!("{flag}=")))
    })
}

fn output_prefix_artifact_path(output_prefix: &Path, extension: &str) -> PathBuf {
    let mut value = output_prefix.as_os_str().to_os_string();
    value.push(".");
    value.push(extension);
    PathBuf::from(value)
}

fn parse_transcription_text(
    text: &str,
    window_start_ms: u64,
    window_end_ms: u64,
    source: TranscriptSource,
    state: TranscriptState,
) -> Result<Vec<TranscriptEvent>> {
    let lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.rsplit_once(']')
                .map(|(_, tail)| tail.trim().to_string())
                .unwrap_or_else(|| line.to_string())
        })
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return Ok(Vec::new());
    }

    let line_count = lines.len();
    let total_duration = (window_end_ms.saturating_sub(window_start_ms)).max(1);
    let slice_duration = (total_duration / line_count as u64).max(1);

    Ok(lines
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            let start_ms = window_start_ms + slice_duration.saturating_mul(index as u64);
            let end_ms = if index + 1 == line_count {
                window_end_ms.max(start_ms + 1)
            } else {
                window_start_ms + slice_duration.saturating_mul(index as u64 + 1)
            };
            TranscriptEvent {
                utterance_id: deterministic_utterance_id(state.clone(), window_start_ms, index),
                start_ms,
                end_ms,
                text,
                speaker_label: None,
                confidence: None,
                source: source.clone(),
                state: state.clone(),
            }
        })
        .collect())
}

fn merge_live_checkpoint(
    mut existing: Vec<TranscriptEvent>,
    incoming: Vec<TranscriptEvent>,
    checkpoint_start_ms: u64,
    checkpoint_end_ms: u64,
) -> Vec<TranscriptEvent> {
    existing.retain(|event| {
        !(event.source == TranscriptSource::Live
            && event.state == TranscriptState::Partial
            && event.start_ms < checkpoint_end_ms
            && event.end_ms > checkpoint_start_ms)
    });
    existing.extend(incoming);
    existing.sort_by(|left, right| {
        left.start_ms
            .cmp(&right.start_ms)
            .then(left.end_ms.cmp(&right.end_ms))
            .then(left.utterance_id.cmp(&right.utterance_id))
    });
    existing
}

fn decode_pcm_s16le(bytes: &[u8]) -> Result<Vec<i16>> {
    if bytes.len() % 2 != 0 {
        return Err(anyhow!("expected even-length PCM buffer"));
    }
    Ok(bytes
        .chunks_exact(2)
        .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
        .collect())
}

fn ms_to_sample_index(ms: u64) -> usize {
    ((ms * 16_000) / 1_000) as usize
}

fn duration_ms_for_sample_count(sample_count: usize, sample_rate_hz: u32) -> u64 {
    if sample_count == 0 || sample_rate_hz == 0 {
        return 0;
    }
    ((sample_count as u64) * 1_000) / u64::from(sample_rate_hz)
}

fn write_pcm_wav(path: &Path, sample_rate_hz: u32, samples: &[i16]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let file = std::fs::File::create(path)?;
    let mut writer = std::io::BufWriter::new(file);
    let data_len = std::mem::size_of_val(samples) as u32;
    let chunk_size = 36 + data_len;
    writer.write_all(b"RIFF")?;
    writer.write_all(&chunk_size.to_le_bytes())?;
    writer.write_all(b"WAVE")?;
    writer.write_all(b"fmt ")?;
    writer.write_all(&16u32.to_le_bytes())?;
    writer.write_all(&1u16.to_le_bytes())?;
    writer.write_all(&1u16.to_le_bytes())?;
    writer.write_all(&sample_rate_hz.to_le_bytes())?;
    let byte_rate = sample_rate_hz * 2;
    writer.write_all(&byte_rate.to_le_bytes())?;
    writer.write_all(&2u16.to_le_bytes())?;
    writer.write_all(&16u16.to_le_bytes())?;
    writer.write_all(b"data")?;
    writer.write_all(&data_len.to_le_bytes())?;
    for sample in samples {
        writer.write_all(&sample.to_le_bytes())?;
    }
    writer.flush()?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WavPcm {
    sample_rate_hz: u32,
    channels: u16,
    samples: Vec<i16>,
}

fn read_pcm_wav(path: &Path) -> Result<WavPcm> {
    let bytes = std::fs::read(path)?;
    if bytes.len() < 12 {
        return Err(anyhow!("wav file was truncated"));
    }
    if &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(anyhow!("wav file used an unsupported container"));
    }

    let mut offset = 12usize;
    let mut sample_rate_hz = None;
    let mut channels = None;
    let mut sample_bytes = None;

    while offset + 8 <= bytes.len() {
        let chunk_id = &bytes[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        offset += 8;
        let chunk_end = offset
            .checked_add(chunk_size)
            .ok_or_else(|| anyhow!("wav chunk length overflowed"))?;
        if chunk_end > bytes.len() {
            return Err(anyhow!("wav chunk extended past the end of the file"));
        }

        match chunk_id {
            b"fmt " => {
                if chunk_size < 16 {
                    return Err(anyhow!("wav fmt chunk was truncated"));
                }
                let audio_format = u16::from_le_bytes([bytes[offset], bytes[offset + 1]]);
                let channel_count = u16::from_le_bytes([bytes[offset + 2], bytes[offset + 3]]);
                let sample_rate = u32::from_le_bytes([
                    bytes[offset + 4],
                    bytes[offset + 5],
                    bytes[offset + 6],
                    bytes[offset + 7],
                ]);
                let bits_per_sample = u16::from_le_bytes([bytes[offset + 14], bytes[offset + 15]]);
                if audio_format != 1 || bits_per_sample != 16 {
                    return Err(anyhow!(
                        "expected 16-bit PCM wav, received format {audio_format} / {bits_per_sample} bits"
                    ));
                }
                sample_rate_hz = Some(sample_rate);
                channels = Some(channel_count);
            }
            b"data" => {
                sample_bytes = Some(bytes[offset..chunk_end].to_vec());
            }
            _ => {}
        }

        offset = chunk_end + (chunk_size % 2);
    }

    let sample_rate_hz = sample_rate_hz.ok_or_else(|| anyhow!("wav file was missing fmt data"))?;
    let channels = channels.ok_or_else(|| anyhow!("wav file was missing channel metadata"))?;
    let sample_bytes = sample_bytes.ok_or_else(|| anyhow!("wav file was missing audio data"))?;
    let samples = decode_pcm_s16le(&sample_bytes)?;

    Ok(WavPcm {
        sample_rate_hz,
        channels,
        samples,
    })
}

fn downmix_interleaved_to_mono(samples: &[i16], channels: usize) -> Vec<i16> {
    if channels <= 1 {
        return samples.to_vec();
    }

    samples
        .chunks(channels)
        .map(|frame| {
            let sum: i32 = frame.iter().map(|sample| i32::from(*sample)).sum();
            (sum / frame.len() as i32).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
        })
        .collect()
}

fn resample_mono_pcm(samples: &[i16], source_rate_hz: u32, target_rate_hz: u32) -> Vec<i16> {
    if samples.is_empty() || source_rate_hz == 0 || target_rate_hz == 0 {
        return Vec::new();
    }
    if source_rate_hz == target_rate_hz {
        return samples.to_vec();
    }

    let output_len = ((samples.len() as u64) * u64::from(target_rate_hz))
        .div_ceil(u64::from(source_rate_hz)) as usize;
    let mut output = Vec::with_capacity(output_len);

    for output_index in 0..output_len {
        let source_position =
            (output_index as f64) * f64::from(source_rate_hz) / f64::from(target_rate_hz);
        let lower_index = source_position.floor() as usize;
        let upper_index = (lower_index + 1).min(samples.len().saturating_sub(1));
        let fraction = (source_position - lower_index as f64) as f32;
        let lower = f32::from(samples[lower_index]);
        let upper = f32::from(samples[upper_index]);
        let interpolated = (lower * (1.0 - fraction)) + (upper * fraction);
        output.push(
            interpolated
                .round()
                .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16,
        );
    }

    output
}

fn deterministic_utterance_id(
    state: TranscriptState,
    window_start_ms: u64,
    index: usize,
) -> String {
    let prefix = match state {
        TranscriptState::Partial => "live",
        TranscriptState::Final => "final",
    };
    format!("{prefix}-{window_start_ms:08}-{index:02}")
}

fn provider_kind_name(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::OpenAi => "open-ai",
        ProviderKind::Deepgram => "deepgram",
        ProviderKind::Google => "google",
        ProviderKind::Anthropic => "anthropic",
        ProviderKind::Ollama => "ollama",
        ProviderKind::LocalSidecar => "local-sidecar",
        ProviderKind::WhisperCpp => "whisper-cpp",
        ProviderKind::Nemo => "nemo",
    }
}

fn emit_live_event(event_tx: &broadcast::Sender<DaemonEvent>, event: DaemonEvent) {
    let _ = event_tx.send(event);
}

async fn update_post_processing_state(
    state: &Arc<AsyncMutex<Option<PostProcessingStatus>>>,
    session_id: uuid::Uuid,
    stage: Option<FinalizationStage>,
    percent: Option<u8>,
) {
    *state.lock().await = Some(PostProcessingStatus {
        session_id,
        stage,
        percent,
    });
}

async fn clear_post_processing_state(
    state: &Arc<AsyncMutex<Option<PostProcessingStatus>>>,
    session_id: uuid::Uuid,
) {
    let mut guard = state.lock().await;
    if guard.as_ref().map(|status| status.session_id) == Some(session_id) {
        *guard = None;
    }
}

async fn probe_capture_backend() -> CaptureProbe {
    let mut static_probe = default_capture_backend().probe();
    let helper_path = resolve_capture_helper_path().ok();
    if helper_path.is_none() {
        static_probe.helper_available = false;
        if static_probe.detail.is_empty() {
            static_probe.detail = "capture helper was not found".into();
        }
        return static_probe;
    }
    static_probe.helper_available = true;
    if !static_probe.supported {
        return static_probe;
    }

    match CaptureHelperProcess::probe().await {
        Ok(mut probe) => {
            probe.helper_available = true;
            if probe.helper_binary_name.is_empty() {
                probe.helper_binary_name = default_capture_backend().helper_binary_name().into();
            }
            probe
        }
        Err(error) => {
            let mut probe = static_probe;
            probe.detail = format!("{} ({error})", probe.detail);
            probe
        }
    }
}

fn validate_capture_probe(probe: &CaptureProbe, plan: &CapturePlan) -> Result<()> {
    if !probe.supported {
        return Err(anyhow!(probe.detail.clone()));
    }
    if !probe.helper_available {
        return Err(anyhow!(probe.detail.clone()));
    }
    if plan.include_system_audio {
        if !probe.supports_system_audio {
            return Err(anyhow!("system audio capture is unavailable on this host"));
        }
        ensure_capture_permission(
            probe.system_audio_access,
            "system audio capture",
            &probe.detail,
        )?;
    }
    if plan.include_microphone {
        if !probe.supports_microphone {
            return Err(anyhow!("microphone capture is unavailable on this host"));
        }
        ensure_capture_permission(probe.microphone_access, "microphone capture", &probe.detail)?;
    }
    if !plan.include_system_audio && !plan.include_microphone {
        return Err(anyhow!("at least one capture source must be enabled"));
    }
    Ok(())
}

fn ensure_capture_permission(
    state: CapturePermissionState,
    label: &str,
    detail: &str,
) -> Result<()> {
    match state {
        CapturePermissionState::Denied => Err(anyhow!("{label} permission is denied ({detail})")),
        CapturePermissionState::Unsupported => {
            Err(anyhow!("{label} is unsupported on this host ({detail})"))
        }
        CapturePermissionState::Granted
        | CapturePermissionState::NotDetermined
        | CapturePermissionState::NotRequired => Ok(()),
    }
}

fn resolve_capture_helper_path() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("MUESLI_CAPTURE_HELPER") {
        return Ok(PathBuf::from(path));
    }

    if let Some(path) = std::env::var_os("OSS_MEETING_TUI_CAPTURE_HELPER") {
        return Ok(PathBuf::from(path));
    }

    if cfg!(target_os = "macos") {
        if let Some(path) = meeting_capture_macos::built_helper_path() {
            return Ok(path);
        }
    }

    let helper_name = if cfg!(target_os = "macos") {
        meeting_capture_macos::HELPER_BINARY_NAME
    } else if cfg!(target_os = "linux") {
        meeting_capture_linux::HELPER_BINARY_NAME
    } else {
        return Err(anyhow!("live capture is unsupported on this platform"));
    };

    find_executable(helper_name).ok_or_else(|| {
        anyhow!(
            "capture helper {helper_name} was not found; set MUESLI_CAPTURE_HELPER or add it to PATH"
        )
    })
}

fn default_capture_backend() -> Box<dyn CaptureBackend> {
    if cfg!(target_os = "macos") {
        Box::new(MacOsCaptureBackend)
    } else if cfg!(target_os = "linux") {
        Box::new(LinuxCaptureBackend)
    } else {
        struct UnsupportedBackend;
        impl CaptureBackend for UnsupportedBackend {
            fn backend_id(&self) -> &'static str {
                "unsupported"
            }

            fn helper_binary_name(&self) -> &'static str {
                ""
            }

            fn describe(&self) -> meeting_capture_core::CaptureBackendDescriptor {
                meeting_capture_core::CaptureBackendDescriptor {
                    backend_id: "unsupported",
                    platform: "Unsupported",
                    helper_binary_name: "",
                    notes: "Live capture is unsupported on this platform.",
                    live_capture: false,
                    transport: CaptureTransport::StreamingChunks,
                    supported_sources: Vec::new(),
                }
            }

            fn probe(&self) -> CaptureProbe {
                CaptureProbe {
                    backend_id: "unsupported".into(),
                    platform: "Unsupported".into(),
                    helper_binary_name: String::new(),
                    supported: false,
                    helper_available: false,
                    live_capture: false,
                    transport: CaptureTransport::StreamingChunks,
                    supports_system_audio: false,
                    supports_microphone: false,
                    system_audio_access: CapturePermissionState::Unsupported,
                    microphone_access: CapturePermissionState::Unsupported,
                    detail: "live capture is unsupported on this platform".into(),
                }
            }
        }

        Box::new(UnsupportedBackend)
    }
}

fn find_executable(binary_name: &str) -> Option<PathBuf> {
    let direct = PathBuf::from(binary_name);
    if direct.is_absolute() && direct.exists() {
        return Some(direct);
    }

    if let Some(path) = std::env::var_os("PATH").and_then(|value| {
        std::env::split_paths(&value)
            .map(|candidate| candidate.join(binary_name))
            .find(|candidate| candidate.exists())
    }) {
        return Some(path);
    }

    let current_exe = std::env::current_exe().ok()?;
    executable_candidates_from_exe(&current_exe, binary_name)
        .into_iter()
        .find(|candidate| candidate.exists())
}

fn executable_candidates_from_exe(current_exe: &Path, binary_name: &str) -> BTreeSet<PathBuf> {
    let mut candidates = BTreeSet::new();
    if let Some(parent) = current_exe.parent() {
        candidates.insert(parent.join(binary_name));
        if parent.file_name().and_then(|name| name.to_str()) == Some("deps") {
            if let Some(grandparent) = parent.parent() {
                candidates.insert(grandparent.join(binary_name));
                candidates.insert(grandparent.join("deps").join(binary_name));
            }
        } else if let Some(grandparent) = parent.parent() {
            candidates.insert(grandparent.join(binary_name));
        }
    }
    candidates
}

fn event_matches_session(event: &DaemonEvent, session_id: Option<uuid::Uuid>) -> bool {
    match session_id {
        None => true,
        Some(session_id) => match event {
            DaemonEvent::SessionStatusUpdated {
                session_id: event_session_id,
                ..
            }
            | DaemonEvent::CaptureStateChanged {
                session_id: event_session_id,
                ..
            }
            | DaemonEvent::TranscriptDelta {
                session_id: event_session_id,
                ..
            }
            | DaemonEvent::AudioLevel {
                session_id: event_session_id,
                ..
            }
            | DaemonEvent::CheckpointPersisted {
                session_id: event_session_id,
                ..
            }
            | DaemonEvent::FinalizationProgress {
                session_id: event_session_id,
                ..
            }
            | DaemonEvent::NoteExported {
                session_id: event_session_id,
                ..
            } => *event_session_id == session_id,
            DaemonEvent::Failure {
                session_id: Some(event_session_id),
                ..
            } => *event_session_id == session_id,
            DaemonEvent::Failure {
                session_id: None, ..
            }
            | DaemonEvent::SelectionVerification { .. } => false,
        },
    }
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
    let summarization = setup
        .summarization_profile_id
        .as_ref()
        .map(|summarization_profile_id| {
            config
                .summarization_profiles
                .get(summarization_profile_id)
                .cloned()
                .ok_or_else(|| anyhow!("unknown summarization profile {summarization_profile_id}"))
        })
        .transpose()?;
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

    let preset_name = preset_id
        .as_ref()
        .and_then(|preset_id| config.session_presets.get(preset_id))
        .map(|preset| preset.name.clone());
    let name = name_override
        .unwrap_or_else(|| preset_name.unwrap_or_else(|| friendly_profile_name(config, setup)));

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
            summarization_profile_id: setup.summarization_profile_id.clone(),
            diarization_profile_id: setup.diarization_profile_id.clone(),
            template_id: template.id,
        },
    ))
}

fn friendly_profile_name(config: &AppConfig, setup: &SessionSetup) -> String {
    let transcription = config
        .transcription_profiles
        .get(&setup.transcription_profile_id)
        .map(friendly_transcription_name)
        .unwrap_or_else(|| setup.transcription_profile_id.clone());
    let summarization = setup
        .summarization_profile_id
        .as_ref()
        .and_then(|selection_id| config.summarization_profiles.get(selection_id))
        .map(friendly_summarization_name)
        .unwrap_or_else(|| "Transcript only".into());
    format!("{transcription} + {summarization}")
}

fn friendly_transcription_name(selection: &ProviderSelection) -> String {
    match selection.provider {
        ProviderKind::WhisperCpp if selection.model.contains("large-v3-turbo") => {
            "Whisper Large v3 Turbo".into()
        }
        ProviderKind::WhisperCpp if selection.model.contains("large-v3") => {
            "Whisper Large v3".into()
        }
        ProviderKind::WhisperCpp => format!("Whisper ({})", selection.model),
        ProviderKind::Nemo => "Parakeet NeMo".into(),
        _ => selection.model.clone(),
    }
}

fn friendly_summarization_name(selection: &ProviderSelection) -> String {
    match selection.provider {
        ProviderKind::Ollama => format!("Ollama / {}", selection.model),
        ProviderKind::OpenAi => format!("OpenAI / {}", selection.model),
        ProviderKind::Google => format!("Google / Gemini / {}", selection.model),
        ProviderKind::Anthropic => format!("Anthropic / {}", selection.model),
        _ => selection.model.clone(),
    }
}

async fn verify_provider_selection(
    selection: Option<&ProviderSelection>,
    selection_id: &str,
    verifier: Option<Box<dyn CredentialVerifier>>,
    verification_mode: LocalRuntimeVerificationMode,
) -> Result<String> {
    let selection = selection.ok_or_else(|| anyhow!("unknown selection {selection_id}"))?;
    match selection.provider {
        ProviderKind::WhisperCpp | ProviderKind::Nemo | ProviderKind::LocalSidecar => {
            verify_local_runtime(selection, verification_mode)
        }
        _ => {
            let verifier = verifier.ok_or_else(|| anyhow!("unsupported verifier"))?;
            verifier
                .verify(VerificationRequest {
                    provider_name: selection_id.to_string(),
                    credential: selection.credential.clone(),
                    model: Some(selection.model.clone()),
                })
                .await
                .map(|result| result.value.detail)
                .map_err(|error| anyhow!(error.to_string()))
        }
    }
}

fn verify_local_runtime(
    selection: &ProviderSelection,
    verification_mode: LocalRuntimeVerificationMode,
) -> Result<String> {
    let runtime = selection.runtime.as_ref().ok_or_else(|| {
        if selection.provider == ProviderKind::LocalSidecar {
            anyhow!(
                "local sidecar selection {} is missing runtime metadata; Muesli expects an external diarization executable and does not bundle it",
                selection.model
            )
        } else {
            anyhow!(
                "local selection {} is missing runtime metadata",
                selection.model
            )
        }
    })?;
    let command = runtime.command.as_ref().ok_or_else(|| {
        if selection.provider == ProviderKind::LocalSidecar {
            anyhow!(
                "local sidecar selection {} is missing a runtime command; point it at an installed external executable because Muesli does not bundle the sidecar",
                selection.model
            )
        } else if selection.provider == ProviderKind::WhisperCpp {
            anyhow!(
                "whisper profile {} is missing a runtime command; point it at a local `whisper-cli` binary from `whisper.cpp`",
                selection.model
            )
        } else if selection.provider == ProviderKind::Nemo {
            anyhow!(
                "parakeet profile {} is missing a runtime command; point it at a local NeMo-compatible runner such as `nemo-asr`",
                selection.model
            )
        } else {
            anyhow!(
                "local selection {} is missing a runtime command",
                selection.model
            )
        }
    })?;
    if !command_available(command) {
        if selection.provider == ProviderKind::LocalSidecar {
            return Err(anyhow!(
                "local sidecar command {} is not available; install or configure an external sidecar executable because Muesli does not bundle it",
                command.display()
            ));
        } else if selection.provider == ProviderKind::WhisperCpp {
            return Err(anyhow!(
                "runtime command {} is not available; install/build `whisper.cpp` and point this profile at the resulting `whisper-cli` binary",
                command.display()
            ));
        } else if selection.provider == ProviderKind::Nemo {
            return Err(anyhow!(
                "runtime command {} is not available; install or configure a local NeMo/Parakeet runner such as `nemo-asr`",
                command.display()
            ));
        }
        return Err(anyhow!(
            "runtime command {} is not available",
            command.display()
        ));
    }
    if selection.provider != ProviderKind::LocalSidecar {
        let model_path = runtime.model_path.as_ref().ok_or_else(|| {
            if selection.provider == ProviderKind::WhisperCpp {
                anyhow!(
                    "whisper profile {} is missing a model_path; point it at a local GGML model file such as `ggml-large-v3-turbo.bin` or `ggml-large-v3.bin`",
                    selection.model
                )
            } else if selection.provider == ProviderKind::Nemo {
                anyhow!(
                    "parakeet profile {} is missing a model_path; point it at a local `.nemo` model artifact",
                    selection.model
                )
            } else {
                anyhow!(
                    "local selection {} is missing a model_path",
                    selection.model
                )
            }
        })?;
        if !model_path.exists() {
            if selection.provider == ProviderKind::WhisperCpp {
                return Err(anyhow!(
                    "model path {} does not exist; download a local GGML Whisper model and point this profile at it",
                    model_path.display()
                ));
            } else if selection.provider == ProviderKind::Nemo {
                return Err(anyhow!(
                    "model path {} does not exist; install the Parakeet `.nemo` model locally and point this profile at it",
                    model_path.display()
                ));
            }
            return Err(anyhow!(
                "model path {} does not exist",
                model_path.display()
            ));
        }
    } else if let Some(model_path) = runtime.model_path.as_ref() {
        if !model_path.exists() {
            return Err(anyhow!(
                "model path {} does not exist",
                model_path.display()
            ));
        }
    }

    if selection.provider == ProviderKind::WhisperCpp
        && verification_mode == LocalRuntimeVerificationMode::SmokeTest
    {
        smoke_test_whisper_runtime(selection, runtime)
            .context("whisper runtime smoke test failed")?;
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
        "{} {} ({})",
        if selection.provider == ProviderKind::LocalSidecar {
            "validated external sidecar runtime"
        } else {
            "validated local runtime"
        },
        command.display(),
        selection.model
    ))
}

fn smoke_test_whisper_runtime(
    selection: &ProviderSelection,
    runtime: &meeting_domain::LocalRuntimeConfig,
) -> Result<()> {
    let command_path = runtime.command.as_ref().ok_or_else(|| {
        anyhow!(
            "whisper profile {} is missing a runtime command",
            selection.model
        )
    })?;
    if !is_whisper_cli_command(command_path) {
        return Ok(());
    }
    let model_path = runtime.model_path.as_ref().ok_or_else(|| {
        anyhow!(
            "whisper profile {} is missing a model_path",
            selection.model
        )
    })?;
    let temp_dir =
        std::env::temp_dir().join(format!("muesli-whisper-smoke-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&temp_dir)?;
    let audio_path = temp_dir.join("smoke.wav");
    let output_prefix = temp_dir.join("smoke");
    write_smoke_test_wav(&audio_path)?;

    let result = (|| -> Result<()> {
        let mut command = std::process::Command::new(command_path);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args(&runtime.args);
        append_default_whisper_cpp_args_sync(&mut command, &runtime.args);
        append_whisper_cpp_device_args_sync(&mut command, &runtime.args, runtime.device.as_deref());
        append_whisper_cpp_language_args_sync(
            &mut command,
            &runtime.args,
            selection.language.as_deref(),
        );
        command
            .arg("-m")
            .arg(model_path)
            .arg("-f")
            .arg(&audio_path)
            .arg("-otxt")
            .arg("-of")
            .arg(&output_prefix);

        let output = command
            .output()
            .with_context(|| format!("failed to launch {}", command_path.display()))?;
        if !output.status.success() {
            return Err(anyhow!("{}", transcription_failure_detail(&output)));
        }
        Ok(())
    })();

    cleanup_transcription_outputs(&output_prefix);
    let _ = std::fs::remove_file(&audio_path);
    let _ = std::fs::remove_dir_all(&temp_dir);
    result
}

fn write_smoke_test_wav(path: &Path) -> Result<()> {
    let sample_rate_hz = 16_000_u32;
    let sample_count = (sample_rate_hz / 5) as usize;
    let samples = vec![0_i16; sample_count];
    let data_len = (samples.len() * std::mem::size_of::<i16>()) as u32;
    let byte_rate = sample_rate_hz * 2;
    let block_align = 2_u16;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVE");
    bytes.extend_from_slice(b"fmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&sample_rate_hz.to_le_bytes());
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&block_align.to_le_bytes());
    bytes.extend_from_slice(&16_u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(path, bytes)?;
    Ok(())
}

fn append_default_whisper_cpp_args_sync(
    command: &mut std::process::Command,
    runtime_args: &[String],
) {
    if !runtime_arg_present(runtime_args, &["-sns", "--suppress-nst"]) {
        command.arg("--suppress-nst");
    }
    if !runtime_arg_present(runtime_args, &["-nth", "--no-speech-thold"]) {
        command
            .arg("--no-speech-thold")
            .arg(WHISPER_CPP_DEFAULT_NO_SPEECH_THRESHOLD);
    }
}

fn append_whisper_cpp_device_args_sync(
    command: &mut std::process::Command,
    runtime_args: &[String],
    device: Option<&str>,
) {
    if whisper_device_prefers_cpu(device) && !runtime_arg_present(runtime_args, &["--no-gpu"]) {
        command.arg("--no-gpu");
    }
}

fn append_whisper_cpp_language_args_sync(
    command: &mut std::process::Command,
    runtime_args: &[String],
    language: Option<&str>,
) {
    let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) else {
        return;
    };
    if !runtime_arg_present(runtime_args, &["-l", "--language"]) {
        command.arg("-l").arg(language);
    }
}

fn command_available(command: &Path) -> bool {
    if command.is_absolute() {
        return command.exists();
    }

    command.exists() || command.to_str().and_then(find_executable).is_some()
}

fn nvidia_smi_available() -> bool {
    command_available(Path::new("nvidia-smi"))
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

async fn wait_for_termination_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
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
    use meeting_ipc::DaemonClient;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::OnceLock;
    use tempfile::tempdir;

    fn capture_helper_env_lock() -> &'static AsyncMutex<()> {
        static LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| AsyncMutex::new(()))
    }

    #[test]
    fn executable_candidates_include_packaged_helper_neighbor() {
        let candidates = executable_candidates_from_exe(
            Path::new("/tmp/muesli/bin/muesli-daemon"),
            "muesli-capture-linux-helper",
        );

        assert!(candidates.contains(&PathBuf::from(
            "/tmp/muesli/bin/muesli-capture-linux-helper"
        )));
        assert!(candidates.contains(&PathBuf::from("/tmp/muesli/muesli-capture-linux-helper")));
    }

    fn write_config(temp_dir: &Path) -> (PathBuf, PathBuf) {
        write_config_with_transcriber_and_sidecar_args(temp_dir, &["--fixtures"], &["success"])
    }

    fn write_config_with_sidecar_args(
        temp_dir: &Path,
        sidecar_args: &[&str],
    ) -> (PathBuf, PathBuf) {
        write_config_with_transcriber_and_sidecar_args(temp_dir, &["--fixtures"], sidecar_args)
    }

    fn write_config_with_transcriber_args(
        temp_dir: &Path,
        transcriber_args: &[&str],
    ) -> (PathBuf, PathBuf) {
        write_config_with_transcriber_and_sidecar_args(temp_dir, transcriber_args, &["success"])
    }

    fn write_config_with_transcriber_and_sidecar_args(
        temp_dir: &Path,
        transcriber_args: &[&str],
        sidecar_args: &[&str],
    ) -> (PathBuf, PathBuf) {
        let config_path = temp_dir.join("config.toml");
        let transcriber_path = write_fake_transcriber(temp_dir);
        let helper_path = write_fake_helper(temp_dir);
        let sidecar_path = write_fake_sidecar(temp_dir);
        let transcriber_args = transcriber_args
            .iter()
            .map(|arg| format!("\"{arg}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let sidecar_args = sidecar_args
            .iter()
            .map(|arg| format!("\"{arg}\""))
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            &config_path,
            format!(
                "output_root = \"{}\"\ndatabase_path = \".muesli/index.db\"\nsocket_path = \".muesli/daemon.sock\"\ndefault_transcription_profile = \"local-whisper\"\ndefault_summarization_profile = \"deepgram-summary\"\ndefault_template = \"default\"\n\n[transcription_profiles.local-whisper]\nprovider = \"whisper-cpp\"\nmodel = \"whisper-large-v3-turbo\"\ncredential = \"not-required\"\n\n[transcription_profiles.local-whisper.runtime]\ncommand = \"{}\"\nargs = [{}]\nmodel_path = \"{}\"\ndevice = \"auto\"\n\n[summarization_profiles.deepgram-summary]\nprovider = \"deepgram\"\nmodel = \"nova-3\"\n\n[summarization_profiles.deepgram-summary.credential.environment]\nvariable = \"DEEPGRAM_API_KEY\"\n\n[diarization_profiles.local-sidecar]\nprovider = \"local-sidecar\"\nmodel = \"fixture-speaker-diarizer\"\ncredential = \"not-required\"\n\n[diarization_profiles.local-sidecar.runtime]\ncommand = \"{}\"\nargs = [{}]\ndevice = \"cpu\"\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
                temp_dir.join("output").display(),
                transcriber_path.display(),
                transcriber_args,
                temp_dir.join("model.bin").display(),
                sidecar_path.display(),
                sidecar_args,
            ),
        )
        .expect("config");
        std::fs::write(temp_dir.join("model.bin"), "model").expect("model");
        (config_path, helper_path)
    }

    fn write_fake_transcriber(temp_dir: &Path) -> PathBuf {
        let script_path = temp_dir.join("fake-transcriber.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
set -eu
output_prefix="${MUESLI_OUTPUT_PREFIX:-${OSS_MEETING_TUI_OUTPUT_PREFIX:?}}"
mode="${MUESLI_MODE:-${OSS_MEETING_TUI_MODE:-final}}"
format="${2:-txt}"
if [ "$mode" = "checkpoint" ]; then
  if [ "$format" = "jsonl" ]; then
    printf '%s\n' '{"utterance_id":"checkpoint-1","start_ms":0,"end_ms":1000,"text":"checkpoint jsonl line","speaker_label":null,"confidence":0.91,"source":"live","state":"partial"}' > "${output_prefix}.jsonl"
  else
    printf 'live checkpoint from %s\n' "${MUESLI_WINDOW_START_MS:-${OSS_MEETING_TUI_WINDOW_START_MS:-0}}" > "${output_prefix}.txt"
  fi
else
  if [ "$format" = "jsonl" ]; then
    cat <<'EOF' > "${output_prefix}.jsonl"
{"utterance_id":"fixture-1","start_ms":0,"end_ms":500,"text":"final jsonl line one","speaker_label":"Alex","confidence":0.99,"source":"post-processed","state":"final"}
{"utterance_id":"fixture-2","start_ms":500,"end_ms":1000,"text":"final jsonl line two","speaker_label":"Sam","confidence":0.98,"source":"post-processed","state":"final"}
EOF
  else
    printf 'final transcript line one\nfinal transcript line two\n' > "${output_prefix}.txt"
  fi
fi
"#,
        )
        .expect("fake transcriber");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_fake_whisper_cli(temp_dir: &Path, body: &str) -> PathBuf {
        let script_path = temp_dir.join("whisper-cli");
        std::fs::write(&script_path, body).expect("fake whisper-cli");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn sample_whisper_selection(
        command_path: PathBuf,
        model_path: PathBuf,
        device: &str,
    ) -> ProviderSelection {
        ProviderSelection {
            provider: ProviderKind::WhisperCpp,
            model: "whisper-large-v3-turbo".into(),
            credential: meeting_domain::CredentialReference::NotRequired,
            language: None,
            runtime: Some(meeting_domain::LocalRuntimeConfig {
                command: Some(command_path),
                args: vec!["--threads".into(), "2".into()],
                model_path: Some(model_path),
                device: Some(device.into()),
            }),
        }
    }

    #[derive(Debug, Clone)]
    struct FixtureChunkSpec {
        source: CaptureSourceKind,
        start_ms: u64,
        samples: Vec<i16>,
    }

    fn source_name(source: CaptureSourceKind) -> &'static str {
        match source {
            CaptureSourceKind::SystemAudio => "system-audio",
            CaptureSourceKind::Microphone => "microphone",
        }
    }

    fn duration_ms_for_samples(sample_count: usize) -> u64 {
        ((sample_count as u64) * 1_000) / 16_000
    }

    fn pcm_bytes(samples: &[i16]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(std::mem::size_of_val(samples));
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        bytes
    }

    fn encode_base64(bytes: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
        let mut index = 0usize;

        while index + 3 <= bytes.len() {
            let chunk = &bytes[index..index + 3];
            let value = ((chunk[0] as u32) << 16) | ((chunk[1] as u32) << 8) | u32::from(chunk[2]);
            encoded.push(TABLE[((value >> 18) & 0x3f) as usize] as char);
            encoded.push(TABLE[((value >> 12) & 0x3f) as usize] as char);
            encoded.push(TABLE[((value >> 6) & 0x3f) as usize] as char);
            encoded.push(TABLE[(value & 0x3f) as usize] as char);
            index += 3;
        }

        match bytes.len().saturating_sub(index) {
            1 => {
                let value = (bytes[index] as u32) << 16;
                encoded.push(TABLE[((value >> 18) & 0x3f) as usize] as char);
                encoded.push(TABLE[((value >> 12) & 0x3f) as usize] as char);
                encoded.push('=');
                encoded.push('=');
            }
            2 => {
                let value = ((bytes[index] as u32) << 16) | ((bytes[index + 1] as u32) << 8);
                encoded.push(TABLE[((value >> 18) & 0x3f) as usize] as char);
                encoded.push(TABLE[((value >> 12) & 0x3f) as usize] as char);
                encoded.push(TABLE[((value >> 6) & 0x3f) as usize] as char);
                encoded.push('=');
            }
            _ => {}
        }

        encoded
    }

    fn constant_samples(duration_ms: u64, amplitude: i16) -> Vec<i16> {
        vec![amplitude; ms_to_sample_index(duration_ms)]
    }

    fn capture_chunk(
        source: CaptureSourceKind,
        start_ms: u64,
        samples: &[i16],
    ) -> CaptureAudioChunk {
        let duration_ms = duration_ms_for_samples(samples.len());
        CaptureAudioChunk::from_pcm_s16le(
            source,
            0,
            16_000,
            1,
            start_ms,
            duration_ms,
            &pcm_bytes(samples),
        )
    }

    fn read_wav_samples(path: &Path) -> Vec<i16> {
        let bytes = std::fs::read(path).expect("wav exists");
        assert!(bytes.len() >= 44, "wav header is present");
        bytes[44..]
            .chunks_exact(2)
            .map(|chunk| i16::from_le_bytes([chunk[0], chunk[1]]))
            .collect()
    }

    fn write_capture_fixture_helper(temp_dir: &Path, chunks: &[FixtureChunkSpec]) -> PathBuf {
        let script_path = temp_dir.join("fixture-helper.sh");
        let mut body = String::from(
            r#"#!/bin/sh
set -eu
IFS= read -r first
case "$first" in
  *probe*)
    printf '%s\n' '{"type":"probed","probe":{"backend_id":"fixture","platform":"Test","helper_binary_name":"fixture-helper.sh","supported":true,"helper_available":true,"live_capture":true,"transport":"streaming-chunks","supports_system_audio":true,"supports_microphone":true,"system_audio_access":"granted","microphone_access":"granted","detail":"fixture probe ready"}}'
    exit 0
    ;;
esac
printf '%s\n' '{"type":"ready","backend_id":"fixture","detail":"fixture helper ready"}'
"#,
        );

        for (sequence, chunk) in chunks.iter().enumerate() {
            let bytes = pcm_bytes(&chunk.samples);
            let duration_ms = duration_ms_for_samples(chunk.samples.len());
            let peak = chunk
                .samples
                .iter()
                .map(|sample| (f32::from(*sample) / f32::from(i16::MAX)).abs())
                .fold(0.0f32, f32::max);
            body.push_str(&format!(
                "printf '%s\\n' '{{\"type\":\"audio-chunk\",\"chunk\":{{\"source\":\"{}\",\"sequence\":{},\"sample_rate_hz\":16000,\"channels\":1,\"encoding\":\"pcm-s16-le\",\"start_ms\":{},\"duration_ms\":{},\"audio_base64\":\"{}\"}}}}'\n",
                source_name(chunk.source),
                sequence,
                chunk.start_ms,
                duration_ms,
                encode_base64(&bytes),
            ));
            body.push_str(&format!(
                "printf '%s\\n' '{{\"type\":\"meter\",\"source\":\"{}\",\"peak\":{},\"sequence\":{}}}'\n",
                source_name(chunk.source),
                peak,
                sequence,
            ));
        }

        body.push_str(
            r#"while IFS= read -r line; do
  case "$line" in
    *stop-capture*)
      printf '%s\n' '{"type":"stopped"}'
      exit 0
      ;;
  esac
done
"#,
        );

        std::fs::write(&script_path, body).expect("fixture helper");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_fake_sidecar(temp_dir: &Path) -> PathBuf {
        let script_path = temp_dir.join("fake-sidecar.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
set -eu
cat >/dev/null
case "${1:-success}" in
  fail)
    printf '%s\n' 'sidecar failed' >&2
    exit 9
    ;;
  malformed)
    printf '%s\n' 'not-json'
    ;;
  no-speakers)
    printf '%s\n' '{"transcript":[{"utterance_id":"utt-1","start_ms":0,"end_ms":1000,"text":"Hello","speaker_label":null,"confidence":0.98,"source":"post-processed","state":"final"}],"metadata":{"provider_name":"local-sidecar","model":"fixture-speaker-diarizer","speaker_labels_present":false}}'
    ;;
  *)
    printf '%s\n' '{"transcript":[{"utterance_id":"utt-1","start_ms":0,"end_ms":1000,"text":"Alex: Hello","speaker_label":"Alex","confidence":0.98,"source":"post-processed","state":"final"}],"metadata":{"provider_name":"local-sidecar","model":"fixture-speaker-diarizer","speaker_labels_present":true}}'
    ;;
esac
"#,
        )
        .expect("fake sidecar");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_fake_helper(temp_dir: &Path) -> PathBuf {
        let script_path = temp_dir.join("fake-helper.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
set -eu
IFS= read -r first
case "$first" in
  *probe*)
    printf '%s\n' '{"type":"probed","probe":{"backend_id":"fixture","platform":"Test","helper_binary_name":"fake-helper.sh","supported":true,"helper_available":true,"live_capture":true,"transport":"streaming-chunks","supports_system_audio":true,"supports_microphone":true,"system_audio_access":"granted","microphone_access":"granted","detail":"fixture probe ready"}}'
    exit 0
    ;;
esac
printf '%s\n' '{"type":"ready","backend_id":"fixture","detail":"fixture helper ready"}'
printf '%s\n' '{"type":"audio-chunk","chunk":{"source":"system-audio","sequence":0,"sample_rate_hz":16000,"channels":1,"encoding":"pcm-s16-le","start_ms":0,"duration_ms":1000,"audio_base64":"AAAAAA=="}}'
printf '%s\n' '{"type":"meter","source":"system-audio","peak":0.31,"sequence":0}'
printf '%s\n' '{"type":"audio-chunk","chunk":{"source":"microphone","sequence":1,"sample_rate_hz":16000,"channels":1,"encoding":"pcm-s16-le","start_ms":1000,"duration_ms":1000,"audio_base64":"AAAAAA=="}}'
printf '%s\n' '{"type":"meter","source":"microphone","peak":0.62,"sequence":1}'
while IFS= read -r line; do
  case "$line" in
    *stop-capture*)
      printf '%s\n' '{"type":"stopped"}'
      exit 0
      ;;
  esac
done
"#,
        )
        .expect("fake helper");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_empty_helper(temp_dir: &Path) -> PathBuf {
        let script_path = temp_dir.join("empty-helper.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
set -eu
read -r line || exit 0
case "$line" in
  *probe*)
    printf '%s\n' '{"type":"probed","probe":{"backend_id":"fixture","platform":"Test","helper_binary_name":"empty-helper.sh","supported":true,"helper_available":true,"live_capture":true,"transport":"streaming-chunks","supports_system_audio":true,"supports_microphone":true,"system_audio_access":"granted","microphone_access":"granted","detail":"fixture probe ready"}}'
    exit 0
    ;;
esac
printf '%s\n' '{"type":"ready","backend_id":"fixture","detail":"fixture helper ready"}'
while IFS= read -r line; do
  case "$line" in
    *stop-capture*)
      printf '%s\n' '{"type":"stopped"}'
      exit 0
      ;;
  esac
done
"#,
        )
        .expect("empty helper");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_self_stopping_helper(temp_dir: &Path) -> PathBuf {
        let script_path = temp_dir.join("self-stopping-helper.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
set -eu
read -r line || exit 0
case "$line" in
  *probe*)
    printf '%s\n' '{"type":"probed","probe":{"backend_id":"fixture","platform":"Test","helper_binary_name":"self-stopping-helper.sh","supported":true,"helper_available":true,"live_capture":true,"transport":"streaming-chunks","supports_system_audio":true,"supports_microphone":true,"system_audio_access":"granted","microphone_access":"granted","detail":"fixture probe ready"}}'
    exit 0
    ;;
esac
printf '%s\n' '{"type":"ready","backend_id":"fixture","detail":"fixture helper ready"}'
printf '%s\n' '{"type":"stopped"}'
"#,
        )
        .expect("self-stopping helper");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_delayed_stop_helper(temp_dir: &Path) -> PathBuf {
        let script_path = temp_dir.join("delayed-stop-helper.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
set -eu
IFS= read -r first
case "$first" in
  *probe*)
    printf '%s\n' '{"type":"probed","probe":{"backend_id":"fixture","platform":"Test","helper_binary_name":"delayed-stop-helper.sh","supported":true,"helper_available":true,"live_capture":true,"transport":"streaming-chunks","supports_system_audio":true,"supports_microphone":true,"system_audio_access":"granted","microphone_access":"granted","detail":"fixture probe ready"}}'
    exit 0
    ;;
esac
printf '%s\n' '{"type":"ready","backend_id":"fixture","detail":"fixture helper ready"}'
printf '%s\n' '{"type":"audio-chunk","chunk":{"source":"system-audio","sequence":0,"sample_rate_hz":16000,"channels":1,"encoding":"pcm-s16-le","start_ms":0,"duration_ms":1000,"audio_base64":"AAAAAA=="}}'
printf '%s\n' '{"type":"meter","source":"system-audio","peak":0.31,"sequence":0}'
while IFS= read -r line; do
  case "$line" in
    *stop-capture*)
      sleep 0.3
      printf '%s\n' '{"type":"stopped"}'
      exit 0
      ;;
  esac
done
"#,
        )
        .expect("delayed helper");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_artifact_backed_helper(temp_dir: &Path) -> PathBuf {
        let script_path = temp_dir.join("artifact-backed-helper.sh");
        std::fs::write(
            &script_path,
            r#"#!/bin/sh
set -eu
IFS= read -r first
case "$first" in
  *probe*)
    printf '%s\n' '{"type":"probed","probe":{"backend_id":"fixture","platform":"Test","helper_binary_name":"artifact-backed-helper.sh","supported":true,"helper_available":true,"live_capture":true,"transport":"artifact-backed","supports_system_audio":true,"supports_microphone":true,"system_audio_access":"granted","microphone_access":"granted","detail":"artifact-backed fixture probe ready"}}'
    exit 0
    ;;
esac
printf '%s\n' '{"type":"ready","backend_id":"fixture","detail":"artifact-backed fixture helper ready"}'
while IFS= read -r line; do
  case "$line" in
    *stop-capture*)
      printf '%s\n' '{"type":"stopped"}'
      exit 0
      ;;
  esac
done
"#,
        )
        .expect("artifact-backed helper");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn write_source_manifest(audio_dir: &Path, system_frames: u64, microphone_frames: u64) {
        let manifest = serde_json::json!({
            "system_audio": {
                "enabled": true,
                "recorded": system_frames > 0,
                "sample_rate_hz": 48_000,
                "channels": 1,
                "total_timeline_frames": system_frames,
                "first_callback_seconds": 0.0,
                "last_callback_seconds": if system_frames > 0 { Some(system_frames as f64 / 48_000.0) } else { Option::<f64>::None },
                "inserted_silence_frames": 0,
                "discontinuity_count": 0,
                "dropped_callback_count": 0
            },
            "microphone": {
                "enabled": true,
                "recorded": microphone_frames > 0,
                "sample_rate_hz": 48_000,
                "channels": 1,
                "total_timeline_frames": microphone_frames,
                "first_callback_seconds": 0.0,
                "last_callback_seconds": if microphone_frames > 0 { Some(microphone_frames as f64 / 48_000.0) } else { Option::<f64>::None },
                "inserted_silence_frames": 0,
                "discontinuity_count": 0,
                "dropped_callback_count": 0
            }
        });
        std::fs::create_dir_all(audio_dir).expect("audio dir");
        std::fs::write(
            audio_dir.join("source-manifest.json"),
            serde_json::to_vec_pretty(&manifest).expect("manifest"),
        )
        .expect("write source manifest");
    }

    async fn connect_client_with_retry(socket_path: &Path) -> DaemonClient {
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
        loop {
            match DaemonClient::connect(socket_path).await {
                Ok(client) => return client,
                Err(error) if tokio::time::Instant::now() < deadline => {
                    let _ = error;
                    tokio::time::sleep(tokio::time::Duration::from_millis(25)).await;
                }
                Err(error) => panic!(
                    "failed to connect to daemon at {}: {error}",
                    socket_path.display()
                ),
            }
        }
    }

    #[tokio::test]
    async fn import_transcript_only_creates_finalized_session() {
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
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
                summarization_profile_id: None,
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
            bundle.session.finalization.summarization.outcome,
            FinalizationStepOutcome::Skipped
        );
        assert_eq!(
            bundle
                .session
                .selection_provenance
                .as_ref()
                .and_then(|provenance| provenance.summarization_profile_id.as_deref()),
            None
        );
        assert!(!bundle.note_markdown.contains("## Summary"));
    }

    #[tokio::test]
    async fn import_with_audio_applies_local_sidecar_diarization() {
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let transcript_path = temp_dir.path().join("sample.srt");
        let audio_path = temp_dir.path().join("sample.wav");
        std::fs::write(
            &transcript_path,
            "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
        )
        .expect("transcript");
        std::fs::write(&audio_path, "wav").expect("audio");

        let service = DaemonService::from_config_path(&config_path).expect("service");
        let (result, _) = service
            .import_session(ImportSessionRequest {
                title: "Imported With Audio".into(),
                slug: "imported-with-audio".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                transcript_path,
                audio_path: Some(audio_path),
                summarization_profile_id: Some("deepgram-summary".into()),
                diarization_profile_id: Some("local-sidecar".into()),
                template_id: "default".into(),
                output_root_override: None,
            })
            .await
            .expect("import");

        let bundle = ArtifactLayout::new(temp_dir.path().join("output"))
            .load_session_bundle(result.note_path.parent().expect("session dir"))
            .expect("bundle");

        assert_eq!(bundle.session.status, SessionStatus::Finalized);
        assert_eq!(
            bundle.session.source,
            SessionSource::ImportedTranscriptWithAudio
        );
        assert_eq!(
            bundle.session.finalization.diarization.outcome,
            FinalizationStepOutcome::Applied
        );
        assert_eq!(
            bundle.session.finalization.summarization.outcome,
            FinalizationStepOutcome::Skipped
        );
        assert_eq!(bundle.transcript.len(), 1);
        assert_eq!(bundle.transcript[0].speaker_label.as_deref(), Some("Alex"));
    }

    #[tokio::test]
    async fn import_without_audio_skips_diarization_even_when_selected() {
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let transcript_path = temp_dir.path().join("sample.srt");
        std::fs::write(
            &transcript_path,
            "1\n00:00:00,000 --> 00:00:01,000\nHello\n",
        )
        .expect("transcript");

        let service = DaemonService::from_config_path(&config_path).expect("service");
        let (result, _) = service
            .import_session(ImportSessionRequest {
                title: "Imported Without Audio".into(),
                slug: "imported-without-audio".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                transcript_path,
                audio_path: None,
                summarization_profile_id: Some("deepgram-summary".into()),
                diarization_profile_id: Some("local-sidecar".into()),
                template_id: "default".into(),
                output_root_override: None,
            })
            .await
            .expect("import");

        let bundle = ArtifactLayout::new(temp_dir.path().join("output"))
            .load_session_bundle(result.note_path.parent().expect("session dir"))
            .expect("bundle");

        assert_eq!(bundle.session.status, SessionStatus::Finalized);
        assert_eq!(
            bundle.session.finalization.diarization.outcome,
            FinalizationStepOutcome::Skipped
        );
        assert!(bundle
            .session
            .finalization
            .diarization
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("no audio available")));
        assert!(bundle
            .transcript
            .iter()
            .all(|event| event.speaker_label.is_none()));
    }

    #[tokio::test]
    async fn save_and_delete_session_preset_updates_managed_file() {
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let saved = service
            .save_session_preset(SaveSessionPresetRequest {
                preset: SessionPreset {
                    id: "daily-default".into(),
                    name: "Daily Default".into(),
                    setup: SessionSetup {
                        transcription_profile_id: "local-whisper".into(),
                        summarization_profile_id: Some("deepgram-summary".into()),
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
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, helper_path) = write_config(temp_dir.path());
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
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
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let (stopped, _) = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        assert_eq!(stopped.status, SessionStatus::Finalized);
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        let session_dir = stopped.note_path.parent().expect("session dir");
        let bundle = ArtifactLayout::new(temp_dir.path().join("output"))
            .load_session_bundle(session_dir)
            .expect("bundle");
        let transcript_lines = bundle
            .transcript
            .iter()
            .map(|event| event.text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            transcript_lines,
            vec!["final transcript line one", "final transcript line two"]
        );
        assert!(!bundle.note_markdown.contains("## Summary"));
        assert!(!session_dir.join("audio/captured.transcript.txt").exists());
        assert!(!session_dir
            .join("artifacts/live/checkpoints/checkpoint-002000.transcript.txt")
            .exists());

        let last_used_setup = service
            .open_index()
            .expect("index")
            .load_last_used_setup()
            .expect("load last used")
            .expect("last used setup");
        assert_eq!(last_used_setup.transcription_profile_id, "local-whisper");
        assert_eq!(last_used_setup.summarization_profile_id, None);
    }

    #[tokio::test]
    async fn stop_session_sets_post_processing_status_while_pending() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let helper_path = write_delayed_stop_helper(temp_dir.path());
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Live Pending Stop".into(),
                slug: "live-pending-stop".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

        let stop_service = service.clone();
        let stop_task =
            tokio::spawn(async move { stop_service.stop_session(started.session_id).await });
        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let status = service.status_snapshot().await;
        assert_eq!(status.active_session_id, None);
        assert_eq!(
            status
                .post_processing
                .as_ref()
                .map(|status| status.session_id),
            Some(started.session_id)
        );

        let stop_result = stop_task.await.expect("join").expect("stop");
        assert_eq!(stop_result.0.status, SessionStatus::Finalized);
        assert!(service.status_snapshot().await.post_processing.is_none());
        std::env::remove_var("MUESLI_CAPTURE_HELPER");
    }

    #[tokio::test]
    async fn start_session_rejects_while_post_processing_is_active() {
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let service = DaemonService::from_config_path(&config_path).expect("service");
        let session_id = uuid::Uuid::new_v4();
        *service.inner.post_processing.lock().await = Some(PostProcessingStatus {
            session_id,
            stage: Some(FinalizationStage::Summarizing),
            percent: Some(92),
        });

        let error = service
            .start_session(StartSessionRequest {
                title: "Blocked".into(),
                slug: "blocked".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect_err("start should fail while post-processing");

        assert!(error
            .to_string()
            .contains("prior session is still being post-processed"));
    }

    #[tokio::test]
    async fn shutdown_request_is_rejected_while_live_session_is_running() {
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let service = DaemonService::from_config_path(&config_path).expect("service");
        let join_handle = tokio::spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_secs(60)).await;
            Err(anyhow!("fixture should have been aborted"))
        });

        *service.inner.live_session.lock().await = Some(ActiveSession {
            session_id: uuid::Uuid::new_v4(),
            snapshot: Arc::new(AsyncMutex::new(LiveSessionSnapshot {
                audio_meter: AudioMeterState {
                    system_peak: 0.0,
                    microphone_peak: 0.0,
                },
            })),
            stop_tx: None,
            join_handle,
        });

        let (response, _) = service.handle_request(DaemonRequest::Shutdown).await;
        match response {
            DaemonResponse::Error { message } => {
                assert!(message.contains("live session is running"));
            }
            other => panic!("unexpected response: {other:?}"),
        }

        let active = service.inner.live_session.lock().await.take();
        if let Some(active) = active {
            active.join_handle.abort();
        }
    }

    #[tokio::test]
    async fn serve_exits_and_removes_socket_after_shutdown_request() {
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let service = DaemonService::from_config_path(&config_path).expect("service");
        let socket_path = service.inner.socket_path.clone();
        let serve_task = tokio::spawn({
            let service = service.clone();
            async move { service.serve().await }
        });

        let mut client = connect_client_with_retry(&socket_path).await;
        let (response, _) = client
            .send_request(DaemonRequest::Shutdown)
            .await
            .expect("shutdown request");
        assert!(matches!(response, DaemonResponse::ShutdownAccepted));

        serve_task.await.expect("serve join").expect("serve result");
        assert!(
            !socket_path.exists(),
            "socket should be removed on shutdown"
        );
    }

    #[tokio::test]
    async fn status_snapshot_reaps_finished_live_session() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let helper_path = write_self_stopping_helper(temp_dir.path());
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Auto Stop".into(),
                slug: "auto-stop".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        let status = service.status_snapshot().await;
        assert_eq!(status.active_session_id, None);
        assert!(status.post_processing.is_none());

        let detail = service
            .get_session_detail(started.session_id)
            .await
            .expect("session detail");
        assert!(matches!(
            detail.session.status,
            SessionStatus::Finalized | SessionStatus::Failed(_)
        ));

        std::env::remove_var("MUESLI_CAPTURE_HELPER");
    }

    #[tokio::test]
    async fn start_session_reaps_finished_live_session_before_admitting_new_capture() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let helper_path = write_self_stopping_helper(temp_dir.path());
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        service
            .start_session(StartSessionRequest {
                title: "First Auto Stop".into(),
                slug: "first-auto-stop".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("first start");

        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

        let (second, _) = service
            .start_session(StartSessionRequest {
                title: "Second Auto Stop".into(),
                slug: "second-auto-stop".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 5, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("second start");

        assert_ne!(second.session_id, uuid::Uuid::nil());
        std::env::remove_var("MUESLI_CAPTURE_HELPER");
    }

    #[tokio::test]
    async fn live_session_reads_jsonl_transcript_artifacts() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, helper_path) =
            write_config_with_transcriber_args(temp_dir.path(), &["--fixtures", "jsonl"]);
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Live Jsonl".into(),
                slug: "live-jsonl".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: Some("deepgram-summary".into()),
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let (stopped, _) = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        let session_dir = stopped.note_path.parent().expect("session dir");
        let bundle = ArtifactLayout::new(temp_dir.path().join("output"))
            .load_session_bundle(session_dir)
            .expect("bundle");

        assert_eq!(stopped.status, SessionStatus::Finalized);
        assert_eq!(bundle.transcript.len(), 2);
        assert_eq!(bundle.transcript[0].text, "final jsonl line one");
        assert_eq!(bundle.transcript[1].text, "final jsonl line two");
        assert_eq!(bundle.transcript[0].speaker_label.as_deref(), Some("Alex"));
        assert_eq!(bundle.transcript[1].speaker_label.as_deref(), Some("Sam"));
        assert!(!session_dir.join("audio/captured.transcript.jsonl").exists());
        assert!(!session_dir
            .join("artifacts/live/checkpoints/checkpoint-002000.transcript.jsonl")
            .exists());
    }

    #[tokio::test]
    async fn stop_session_without_audio_finalizes_with_empty_transcript() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) =
            write_config_with_transcriber_args(temp_dir.path(), &["--fixtures"]);
        let empty_helper = write_empty_helper(temp_dir.path());
        std::env::set_var("MUESLI_CAPTURE_HELPER", &empty_helper);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "No Audio".into(),
                slug: "no-audio".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: Some("deepgram-summary".into()),
                    diarization_profile_id: Some("local-sidecar".into()),
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let (stopped, _) = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        let bundle = ArtifactLayout::new(temp_dir.path().join("output"))
            .load_session_bundle(stopped.note_path.parent().expect("session dir"))
            .expect("bundle");

        assert_eq!(stopped.status, SessionStatus::Finalized);
        assert!(bundle.transcript.is_empty());
        assert!(!bundle
            .session
            .artifact_dir
            .join("audio/captured.wav")
            .exists());
        assert_eq!(
            bundle.session.finalization.diarization.outcome,
            FinalizationStepOutcome::Skipped
        );
        assert_eq!(
            bundle.session.finalization.summarization.outcome,
            FinalizationStepOutcome::Skipped
        );
    }

    #[tokio::test]
    async fn whisper_cpu_device_injects_no_gpu_flag() {
        let temp_dir = tempdir().expect("tempdir");
        let args_log = temp_dir.path().join("args.log");
        let whisper_path = write_fake_whisper_cli(
            temp_dir.path(),
            &format!(
                r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "{}"
output_prefix="${{MUESLI_OUTPUT_PREFIX:-${{OSS_MEETING_TUI_OUTPUT_PREFIX:?}}}}"
printf 'cpu transcript line\n' > "${{output_prefix}}.txt"
"#,
                args_log.display()
            ),
        );
        let model_path = temp_dir.path().join("model.bin");
        let audio_path = temp_dir.path().join("audio.wav");
        std::fs::write(&model_path, "model").expect("model");
        std::fs::write(&audio_path, "wav").expect("audio");
        let selection = sample_whisper_selection(whisper_path, model_path, "cpu");

        let transcript = transcribe_audio_window(
            &selection,
            &audio_path,
            0,
            1_000,
            TranscriptSource::PostProcessed,
            TranscriptState::Final,
            None,
        )
        .await
        .expect("transcription");

        let args = std::fs::read_to_string(&args_log).expect("args log");
        assert!(args.contains("--no-gpu"));
        assert_eq!(transcript[0].text, "cpu transcript line");
    }

    #[test]
    fn smart_mix_preserves_single_active_source_amplitude() {
        let mut mixer = CaptureMixer::default();
        let system = constant_samples(40, 12_000);
        let silence = constant_samples(40, 0);

        mixer
            .apply_chunk(&capture_chunk(CaptureSourceKind::SystemAudio, 0, &system))
            .expect("system chunk");
        mixer
            .apply_chunk(&capture_chunk(CaptureSourceKind::Microphone, 0, &silence))
            .expect("microphone chunk");

        assert_eq!(mixer.window_samples(0, 40), system);
    }

    #[test]
    fn smart_mix_does_not_average_delayed_duplicate_sources() {
        let mut mixer = CaptureMixer::default();
        let system = constant_samples(60, 12_000);
        let microphone = constant_samples(40, 12_000);

        mixer
            .apply_chunk(&capture_chunk(CaptureSourceKind::SystemAudio, 0, &system))
            .expect("system chunk");
        mixer
            .apply_chunk(&capture_chunk(
                CaptureSourceKind::Microphone,
                20,
                &microphone,
            ))
            .expect("microphone chunk");

        let mixed = mixer.window_samples(0, 60);
        assert_eq!(mixed, system);
    }

    #[test]
    fn smart_mix_crossfades_once_after_hold_window() {
        let mut mixer = CaptureMixer::default();
        let frame_samples = ms_to_sample_index(SMART_MIX_FRAME_MS);
        let crossfade_samples = ms_to_sample_index(SMART_MIX_CROSSFADE_MS);
        let switch_frame_start = frame_samples * 11;
        let system = vec![10_000; frame_samples * 13];
        let microphone = vec![20_000; frame_samples * 12];

        mixer
            .apply_chunk(&capture_chunk(CaptureSourceKind::SystemAudio, 0, &system))
            .expect("system chunk");
        mixer
            .apply_chunk(&capture_chunk(
                CaptureSourceKind::Microphone,
                SMART_MIX_FRAME_MS,
                &microphone,
            ))
            .expect("microphone chunk");

        let mixed = mixer.window_samples(0, 260);
        assert!(mixed[..switch_frame_start]
            .iter()
            .all(|sample| *sample == 10_000));
        assert!(mixed[switch_frame_start + crossfade_samples..]
            .iter()
            .all(|sample| *sample == 20_000));

        let crossfade = &mixed[switch_frame_start..switch_frame_start + crossfade_samples];
        assert_eq!(crossfade.first().copied(), Some(10_000));
        assert!(crossfade
            .last()
            .copied()
            .is_some_and(|sample| sample > 19_500));
        assert!(crossfade.windows(2).all(|pair| pair[0] <= pair[1]));
    }

    #[test]
    fn source_wav_writes_requested_track_only() {
        let temp_dir = tempdir().expect("tempdir");
        let path = temp_dir.path().join("captured-system.wav");
        let mut mixer = CaptureMixer::default();
        let system = constant_samples(40, 8_000);
        let microphone = constant_samples(40, 15_000);

        mixer
            .apply_chunk(&capture_chunk(CaptureSourceKind::SystemAudio, 0, &system))
            .expect("system chunk");
        mixer
            .apply_chunk(&capture_chunk(
                CaptureSourceKind::Microphone,
                0,
                &microphone,
            ))
            .expect("microphone chunk");
        mixer
            .write_source_wav(CaptureSourceKind::SystemAudio, &path, 0, 40)
            .expect("source wav");

        assert_eq!(read_wav_samples(&path), system);
    }

    #[tokio::test]
    async fn whisper_language_flag_is_passed_when_present() {
        let temp_dir = tempdir().expect("tempdir");
        let args_log = temp_dir.path().join("args.log");
        let whisper_path = write_fake_whisper_cli(
            temp_dir.path(),
            &format!(
                r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "{}"
output_prefix="${{MUESLI_OUTPUT_PREFIX:-${{OSS_MEETING_TUI_OUTPUT_PREFIX:?}}}}"
printf 'language transcript line\n' > "${{output_prefix}}.txt"
"#,
                args_log.display()
            ),
        );
        let model_path = temp_dir.path().join("model.bin");
        let audio_path = temp_dir.path().join("audio.wav");
        std::fs::write(&model_path, "model").expect("model");
        std::fs::write(&audio_path, "wav").expect("audio");
        let mut selection = sample_whisper_selection(whisper_path, model_path, "auto");
        selection.language = Some("en".into());

        let transcript = transcribe_audio_window(
            &selection,
            &audio_path,
            0,
            1_000,
            TranscriptSource::PostProcessed,
            TranscriptState::Final,
            None,
        )
        .await
        .expect("transcription");

        let args = std::fs::read_to_string(&args_log).expect("args log");
        let arg_lines = args.lines().collect::<Vec<_>>();
        assert!(arg_lines.windows(2).any(|pair| pair == ["-l", "en"]));
        assert_eq!(transcript[0].text, "language transcript line");
    }

    #[tokio::test]
    async fn whisper_language_flag_is_omitted_when_not_set() {
        let temp_dir = tempdir().expect("tempdir");
        let args_log = temp_dir.path().join("args.log");
        let whisper_path = write_fake_whisper_cli(
            temp_dir.path(),
            &format!(
                r#"#!/bin/sh
set -eu
printf '%s\n' "$@" > "{}"
output_prefix="${{MUESLI_OUTPUT_PREFIX:-${{OSS_MEETING_TUI_OUTPUT_PREFIX:?}}}}"
printf 'default language transcript line\n' > "${{output_prefix}}.txt"
"#,
                args_log.display()
            ),
        );
        let model_path = temp_dir.path().join("model.bin");
        let audio_path = temp_dir.path().join("audio.wav");
        std::fs::write(&model_path, "model").expect("model");
        std::fs::write(&audio_path, "wav").expect("audio");
        let selection = sample_whisper_selection(whisper_path, model_path, "auto");

        let transcript = transcribe_audio_window(
            &selection,
            &audio_path,
            0,
            1_000,
            TranscriptSource::PostProcessed,
            TranscriptState::Final,
            None,
        )
        .await
        .expect("transcription");

        let args = std::fs::read_to_string(&args_log).expect("args log");
        assert!(!args
            .lines()
            .any(|line| line == "-l" || line == "--language"));
        assert_eq!(transcript[0].text, "default language transcript line");
    }

    #[tokio::test]
    async fn whisper_gpu_failure_retries_once_on_cpu_and_emits_warning() {
        let temp_dir = tempdir().expect("tempdir");
        let args_log = temp_dir.path().join("args.log");
        let whisper_path = write_fake_whisper_cli(
            temp_dir.path(),
            &format!(
                r#"#!/bin/sh
set -eu
printf '%s\n' "$@" >> "{}"
output_prefix="${{MUESLI_OUTPUT_PREFIX:-${{OSS_MEETING_TUI_OUTPUT_PREFIX:?}}}}"
for arg in "$@"; do
  if [ "$arg" = "--no-gpu" ]; then
    printf 'fallback transcript line\n' > "${{output_prefix}}.txt"
    exit 0
  fi
done
printf '%s\n' 'ggml_metal_buffer_init: failed to allocate buffer' >&2
exit 139
"#,
                args_log.display()
            ),
        );
        let model_path = temp_dir.path().join("model.bin");
        let audio_path = temp_dir.path().join("audio.wav");
        std::fs::write(&model_path, "model").expect("model");
        std::fs::write(&audio_path, "wav").expect("audio");
        let selection = sample_whisper_selection(whisper_path, model_path, "auto");
        let (event_tx, mut event_rx) = broadcast::channel(8);

        let transcript = transcribe_audio_window(
            &selection,
            &audio_path,
            0,
            1_000,
            TranscriptSource::PostProcessed,
            TranscriptState::Final,
            Some(TranscriptionNoticeTarget {
                session_id: uuid::Uuid::new_v4(),
                event_tx,
            }),
        )
        .await
        .expect("transcription");

        let args = std::fs::read_to_string(&args_log).expect("args log");
        assert_eq!(args.lines().filter(|line| *line == "--threads").count(), 2);
        assert!(args.contains("--no-gpu"));
        assert_eq!(transcript[0].text, "fallback transcript line");
        let warning = event_rx.try_recv().expect("warning event");
        assert!(matches!(
            warning,
            DaemonEvent::Failure {
                message,
                ..
            } if message.contains("retrying on CPU")
        ));
    }

    #[tokio::test]
    async fn live_session_emits_transcribing_before_summarizing() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, helper_path) = write_config(temp_dir.path());
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Live Progress".into(),
                slug: "live-progress".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: Some("deepgram-summary".into()),
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let mut event_rx = service.inner.event_tx.subscribe();
        let _ = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        let mut stages = Vec::new();
        let mut saw_capture_stopped = false;
        let mut saw_finalizing_status = false;
        while let Ok(event) = event_rx.try_recv() {
            match event {
                DaemonEvent::CaptureStateChanged {
                    state: CaptureLifecycleState::Stopped,
                    ..
                } => saw_capture_stopped = true,
                DaemonEvent::SessionStatusUpdated {
                    status: SessionStatus::Finalizing,
                    ..
                } => saw_finalizing_status = true,
                DaemonEvent::FinalizationProgress { stage, .. } => stages.push(stage),
                _ => {}
            }
        }

        let transcribing_index = stages
            .iter()
            .position(|stage| *stage == FinalizationStage::Transcribing)
            .expect("transcribing stage");
        let summarizing_index = stages
            .iter()
            .position(|stage| *stage == FinalizationStage::Summarizing)
            .expect("summarizing stage");
        let exporting_index = stages
            .iter()
            .position(|stage| *stage == FinalizationStage::Exporting)
            .expect("exporting stage");
        assert!(saw_capture_stopped);
        assert!(saw_finalizing_status);
        assert!(transcribing_index < summarizing_index);
        assert!(summarizing_index < exporting_index);
    }

    #[tokio::test]
    async fn live_session_preserves_dominant_source_in_captured_wav() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let helper_path = write_capture_fixture_helper(
            temp_dir.path(),
            &[
                FixtureChunkSpec {
                    source: CaptureSourceKind::SystemAudio,
                    start_ms: 0,
                    samples: constant_samples(60, 12_000),
                },
                FixtureChunkSpec {
                    source: CaptureSourceKind::Microphone,
                    start_ms: 20,
                    samples: constant_samples(40, 12_000),
                },
            ],
        );
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Dominant Mix".into(),
                slug: "dominant-mix".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(50)).await;

        let (stopped, _) = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        let session_dir = stopped.note_path.parent().expect("session dir");
        let captured = read_wav_samples(&session_dir.join("audio/captured.wav"));

        assert_eq!(stopped.status, SessionStatus::Finalized);
        assert_eq!(captured, constant_samples(60, 12_000));
    }

    #[test]
    fn artifact_backed_render_preserves_dominant_source() {
        let temp_dir = tempdir().expect("tempdir");
        let audio_dir = temp_dir.path().join("audio");
        let system = vec![12_000; 2_880];
        let mut microphone = vec![0; 2_880];
        microphone[960..].fill(12_000);

        std::fs::create_dir_all(&audio_dir).expect("audio dir");
        write_pcm_wav(&audio_dir.join("source-system.wav"), 48_000, &system)
            .expect("system source wav");
        write_pcm_wav(
            &audio_dir.join("source-microphone.wav"),
            48_000,
            &microphone,
        )
        .expect("microphone source wav");
        write_source_manifest(&audio_dir, system.len() as u64, microphone.len() as u64);

        let rendered = finalize_artifact_backed_capture(&audio_dir, true)
            .expect("artifact-backed capture")
            .expect("capture output");
        let captured = read_wav_samples(&rendered.audio_path);

        assert_eq!(rendered.duration_ms, 60);
        assert_eq!(captured, constant_samples(60, 12_000));
        assert!(audio_dir.join("captured-system.wav").exists());
        assert!(audio_dir.join("captured-microphone.wav").exists());
    }

    #[tokio::test]
    async fn artifact_backed_live_session_finalizes_from_source_files() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let helper_path = write_artifact_backed_helper(temp_dir.path());
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Artifact Backed".into(),
                slug: "artifact-backed".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 18, 19, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        let audio_dir = started.artifact_dir.join("audio");
        let system = vec![9_000; 48_000];
        std::fs::create_dir_all(&audio_dir).expect("audio dir");
        write_pcm_wav(&audio_dir.join("source-system.wav"), 48_000, &system)
            .expect("system source wav");
        write_source_manifest(&audio_dir, system.len() as u64, 0);

        let (stopped, _) = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        let captured = read_wav_samples(
            &stopped
                .note_path
                .parent()
                .expect("session dir")
                .join("audio/captured.wav"),
        );
        assert_eq!(stopped.status, SessionStatus::Finalized);
        assert_eq!(captured.len(), 16_000);
        assert!(captured.iter().all(|sample| *sample == 9_000));
    }

    #[tokio::test]
    async fn live_session_diarization_failure_falls_back_and_still_finalizes() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, helper_path) = write_config_with_sidecar_args(temp_dir.path(), &["fail"]);
        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");

        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Live With Diarization Failure".into(),
                slug: "live-with-diarization-failure".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: Some("deepgram-summary".into()),
                    diarization_profile_id: Some("local-sidecar".into()),
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let (stopped, _) = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        let bundle = ArtifactLayout::new(temp_dir.path().join("output"))
            .load_session_bundle(stopped.note_path.parent().expect("session dir"))
            .expect("bundle");

        assert_eq!(stopped.status, SessionStatus::Finalized);
        assert_eq!(
            bundle.session.finalization.diarization.outcome,
            FinalizationStepOutcome::Failed
        );
        assert!(bundle
            .session
            .finalization
            .diarization
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("sidecar failed")));
        assert!(bundle
            .transcript
            .iter()
            .all(|event| event.speaker_label.is_none()));
    }

    #[tokio::test]
    async fn sidecar_verification_mentions_external_manual_install_boundary() {
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let missing_sidecar = temp_dir.path().join("missing-sidecar.sh");
        let original_sidecar = temp_dir.path().join("fake-sidecar.sh");
        let updated = std::fs::read_to_string(&config_path)
            .expect("config")
            .replace(
                &original_sidecar.display().to_string(),
                &missing_sidecar.display().to_string(),
            );
        std::fs::write(&config_path, updated).expect("rewrite config");

        let service = DaemonService::from_config_path(&config_path).expect("service");
        let config = service.inner.config.lock().await.clone();
        let verification = service
            .verify_selection_inner(
                &config,
                SelectionKind::DiarizationProfile,
                "local-sidecar",
                LocalRuntimeVerificationMode::Basic,
            )
            .await;

        assert!(!verification.ok);
        assert!(verification.detail.contains("Muesli does not bundle it"));
    }

    #[tokio::test]
    async fn live_session_transcription_failure_marks_session_failed_and_clears_post_processing() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, helper_path) = write_config(temp_dir.path());
        let failing_whisper = temp_dir.path().join("failing-whisper.sh");
        std::fs::write(
            &failing_whisper,
            "#!/bin/sh\necho 'simulated transcription crash' >&2\nexit 1\n",
        )
        .expect("failing whisper");
        let mut permissions = std::fs::metadata(&failing_whisper)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&failing_whisper, permissions).expect("chmod");

        let original_whisper = temp_dir.path().join("fake-transcriber.sh");
        let updated = std::fs::read_to_string(&config_path)
            .expect("config")
            .replace(
                &original_whisper.display().to_string(),
                &failing_whisper.display().to_string(),
            );
        assert!(updated.contains(&failing_whisper.display().to_string()));
        std::fs::write(&config_path, updated).expect("rewrite config");

        std::env::set_var("MUESLI_CAPTURE_HELPER", &helper_path);
        let service = DaemonService::from_config_path(&config_path).expect("service");
        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Live Transcription Failure".into(),
                slug: "live-transcription-failure".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        tokio::time::sleep(tokio::time::Duration::from_millis(150)).await;

        let (stopped, _) = service
            .stop_session(started.session_id)
            .await
            .expect("stop should persist failed session instead of erroring");
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        assert!(matches!(stopped.status, SessionStatus::Failed(_)));
        let status = service.status_snapshot().await;
        assert!(status.active_session_id.is_none());
        assert!(status.post_processing.is_none());

        let detail = service
            .get_session_detail(started.session_id)
            .await
            .expect("session detail");
        assert!(matches!(detail.session.status, SessionStatus::Failed(_)));
    }

    #[tokio::test]
    async fn start_session_rejects_concurrent_start_race() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let slow_probe_helper = temp_dir.path().join("slow-probe-helper.sh");
        std::fs::write(
            &slow_probe_helper,
            r#"#!/bin/sh
set -eu
IFS= read -r first
case "$first" in
  *probe*)
    sleep 0.25
    printf '%s\n' '{"type":"probed","probe":{"backend_id":"fixture","platform":"Test","helper_binary_name":"slow-probe-helper.sh","supported":true,"helper_available":true,"live_capture":true,"transport":"streaming-chunks","supports_system_audio":true,"supports_microphone":true,"system_audio_access":"granted","microphone_access":"granted","detail":"slow probe ready"}}'
    exit 0
    ;;
esac
printf '%s\n' '{"type":"ready","backend_id":"fixture","detail":"slow probe ready"}'
while IFS= read -r line; do
  case "$line" in
    *stop-capture*)
      printf '%s\n' '{"type":"stopped"}'
      exit 0
      ;;
  esac
done
"#,
        )
        .expect("slow probe helper");
        let mut permissions = std::fs::metadata(&slow_probe_helper)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&slow_probe_helper, permissions).expect("chmod");

        std::env::set_var("MUESLI_CAPTURE_HELPER", &slow_probe_helper);
        let service = DaemonService::from_config_path(&config_path).expect("service");
        let make_request = |slug: &str| StartSessionRequest {
            title: format!("Race {slug}"),
            slug: slug.into(),
            started_at: Utc
                .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                .single()
                .expect("time"),
            setup: SessionSetup {
                transcription_profile_id: "local-whisper".into(),
                summarization_profile_id: None,
                diarization_profile_id: None,
                template_id: "default".into(),
                capture: CapturePlan::default(),
            },
            preset_id: None,
            output_root_override: None,
        };

        let (first, second) = tokio::join!(
            service.start_session(make_request("one")),
            service.start_session(make_request("two")),
        );

        let (started, failed) = match (first, second) {
            (Ok((started, _)), Err(error)) | (Err(error), Ok((started, _))) => (started, error),
            (Ok(_), Ok(_)) => panic!("concurrent start_session calls must not both succeed"),
            (Err(e1), Err(e2)) => panic!("expected one start to succeed, got {e1} and {e2}"),
        };
        assert!(
            failed.to_string().contains("already starting")
                || failed.to_string().contains("already running"),
            "unexpected error: {failed}"
        );

        let _ = service
            .stop_session(started.session_id)
            .await
            .expect("stop");
        std::env::remove_var("MUESLI_CAPTURE_HELPER");
    }

    #[tokio::test]
    async fn live_session_unexpected_helper_crash_marks_session_failed() {
        let _env_lock = capture_helper_env_lock().lock().await;
        let temp_dir = tempdir().expect("tempdir");
        let (config_path, _helper_path) = write_config(temp_dir.path());
        let crashing_helper = temp_dir.path().join("crashing-helper.sh");
        std::fs::write(
            &crashing_helper,
            r#"#!/bin/sh
set -eu
IFS= read -r first
case "$first" in
  *probe*)
    printf '%s\n' '{"type":"probed","probe":{"backend_id":"fixture","platform":"Test","helper_binary_name":"crashing-helper.sh","supported":true,"helper_available":true,"live_capture":true,"transport":"streaming-chunks","supports_system_audio":true,"supports_microphone":true,"system_audio_access":"granted","microphone_access":"granted","detail":"crashing probe ready"}}'
    exit 0
    ;;
esac
printf '%s\n' '{"type":"ready","backend_id":"fixture","detail":"crashing helper started"}'
exit 42
"#,
        )
        .expect("crashing helper");
        let mut permissions = std::fs::metadata(&crashing_helper)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&crashing_helper, permissions).expect("chmod");

        std::env::set_var("MUESLI_CAPTURE_HELPER", &crashing_helper);
        let service = DaemonService::from_config_path(&config_path).expect("service");
        let (started, _) = service
            .start_session(StartSessionRequest {
                title: "Crash Test".into(),
                slug: "crash-test".into(),
                started_at: Utc
                    .with_ymd_and_hms(2026, 3, 16, 21, 0, 0)
                    .single()
                    .expect("time"),
                setup: SessionSetup {
                    transcription_profile_id: "local-whisper".into(),
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    capture: CapturePlan::default(),
                },
                preset_id: None,
                output_root_override: None,
            })
            .await
            .expect("start");

        for _ in 0..40 {
            let status = service.status_snapshot().await;
            if status.active_session_id.is_none() {
                break;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(25)).await;
        }
        std::env::remove_var("MUESLI_CAPTURE_HELPER");

        let status = service.status_snapshot().await;
        assert!(status.active_session_id.is_none());
        assert!(status.post_processing.is_none());

        let detail = service
            .get_session_detail(started.session_id)
            .await
            .expect("detail");
        assert!(
            matches!(detail.session.status, SessionStatus::Failed(ref msg) if msg.contains("exited unexpectedly")),
            "expected failed session after helper crash, got {:?}",
            detail.session.status
        );
    }

    #[test]
    fn artifact_backed_render_aligns_tracks_by_first_callback_seconds() {
        let temp_dir = tempdir().expect("tempdir");
        let audio_dir = temp_dir.path().join("audio");
        // 100ms of system audio at 48kHz starting at t=10.0s (4800 samples)
        let system = vec![8_000_i16; 4_800];
        // 100ms of loud mic audio at 48kHz starting 50ms later at t=10.05s (4800 samples)
        let microphone = vec![16_000_i16; 4_800];

        std::fs::create_dir_all(&audio_dir).expect("audio dir");
        write_pcm_wav(&audio_dir.join("source-system.wav"), 48_000, &system)
            .expect("system source wav");
        write_pcm_wav(
            &audio_dir.join("source-microphone.wav"),
            48_000,
            &microphone,
        )
        .expect("microphone source wav");
        let manifest = serde_json::json!({
            "system_audio": {
                "enabled": true,
                "recorded": true,
                "sample_rate_hz": 48_000,
                "channels": 1,
                "total_timeline_frames": system.len(),
                "first_callback_seconds": 10.0,
                "last_callback_seconds": 10.1,
                "inserted_silence_frames": 0,
                "discontinuity_count": 0,
                "dropped_callback_count": 0
            },
            "microphone": {
                "enabled": true,
                "recorded": true,
                "sample_rate_hz": 48_000,
                "channels": 1,
                "total_timeline_frames": microphone.len(),
                "first_callback_seconds": 10.05,
                "last_callback_seconds": 10.15,
                "inserted_silence_frames": 0,
                "discontinuity_count": 0,
                "dropped_callback_count": 0
            }
        });
        std::fs::write(
            audio_dir.join("source-manifest.json"),
            serde_json::to_vec_pretty(&manifest).expect("manifest"),
        )
        .expect("write manifest");

        let rendered = finalize_artifact_backed_capture(&audio_dir, true)
            .expect("render")
            .expect("output");
        // Total duration should be 150ms (10.00 -> 10.15)
        assert_eq!(rendered.duration_ms, 150);

        let aligned_mic = read_wav_samples(&audio_dir.join("captured-microphone.wav"));
        // 50ms at 16kHz = 800 leading silent samples + 1600 audio samples = 2400 total
        assert_eq!(aligned_mic.len(), 2_400);
        assert!(aligned_mic[..800].iter().all(|sample| *sample == 0));
        assert!(aligned_mic[800..].iter().all(|sample| *sample == 16_000));
    }
}
