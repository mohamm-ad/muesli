mod setup;

use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Local, Utc};
use clap::{Parser, Subcommand, ValueEnum};
use crossterm::{
    cursor::Show,
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use meeting_capture_core::CapturePermissionState;
use meeting_config::AppConfig;
use meeting_domain::{
    CapturePlan, ProviderKind, ProviderSelection, SessionSetup, SessionSource, SessionStatus,
    SummaryTemplate, TranscriptState,
};
use meeting_ipc::{
    CaptureLifecycleState, DaemonClient, DaemonEvent, DaemonRequest, DaemonResponse,
    ImportSessionRequest, RerunSummaryRequest, SaveSessionPresetRequest, SelectionKind,
    SelectionVerificationResult, SessionDetail, SessionPresetMutationResult, SessionSummary,
    SetupOptions, StartSessionRequest, StartSessionResult,
};
use muesli::{render_dashboard, render_startup_welcome, DashboardState, DrawerItem, DrawerState};
use ratatui::{backend::CrosstermBackend, Terminal};
use setup::{
    collect_readiness_report, print_readiness_report, run_setup_wizard, run_template_setup_wizard,
    ReadinessLevel, SetupEntryReason,
};
use std::env;
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use uuid::Uuid;

#[cfg(test)]
use chrono::TimeZone;
#[cfg(test)]
use meeting_capture_core::CaptureTransport;

#[derive(Debug, Parser)]
#[command(
    name = "muesli",
    about = "Artifact-first control plane for local and cloud-assisted meeting sessions"
)]
struct Cli {
    #[arg(long)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    Doctor,
    Setup,
    Dashboard,
    Sessions,
    Session {
        session_id: Uuid,
    },
    ImportSession {
        #[arg(long)]
        title: String,
        #[arg(long)]
        slug: Option<String>,
        #[arg(long, value_parser = parse_datetime_arg)]
        started_at: Option<DateTime<Utc>>,
        #[arg(long)]
        transcript_path: PathBuf,
        #[arg(long)]
        audio_path: Option<PathBuf>,
        #[arg(long, alias = "profile-name")]
        summarization_profile_id: Option<String>,
        #[arg(long)]
        diarization_profile_id: Option<String>,
        #[arg(long, alias = "template-id")]
        template_id: Option<String>,
        #[arg(long)]
        output_root_override: Option<PathBuf>,
    },
    RerunSummary {
        #[arg(long)]
        session_id: Uuid,
        #[arg(long, alias = "profile-name")]
        summarization_profile_id: Option<String>,
        #[arg(long, alias = "template-id")]
        template_id: Option<String>,
    },
    VerifySelection {
        #[arg(long)]
        kind: SelectionKindArg,
        #[arg(long)]
        selection_id: String,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SelectionKindArg {
    TranscriptionProfile,
    SummarizationProfile,
    DiarizationProfile,
    Template,
    SessionPreset,
}

impl From<SelectionKindArg> for SelectionKind {
    fn from(value: SelectionKindArg) -> Self {
        match value {
            SelectionKindArg::TranscriptionProfile => SelectionKind::TranscriptionProfile,
            SelectionKindArg::SummarizationProfile => SelectionKind::SummarizationProfile,
            SelectionKindArg::DiarizationProfile => SelectionKind::DiarizationProfile,
            SelectionKindArg::Template => SelectionKind::Template,
            SelectionKindArg::SessionPreset => SelectionKind::SessionPreset,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrawerKind {
    Presets,
    PresetBuilder,
    Transcription,
    Summarization,
    Diarization,
    Template,
    History,
    Search,
    Shortcuts,
    SavePreset,
}

#[derive(Debug, Clone)]
struct DrawerEntry {
    id: String,
    label: String,
    detail: String,
}

struct DashboardApp {
    config_path: PathBuf,
    status: meeting_ipc::DaemonStatus,
    setup_options: SetupOptions,
    current_setup: SessionSetup,
    current_preset_id: Option<String>,
    active_session_id: Option<Uuid>,
    active_session: Option<SessionDetail>,
    focused_session: Option<SessionDetail>,
    recent_sessions: Vec<SessionSummary>,
    drawer: Option<DrawerKind>,
    drawer_index: usize,
    drawer_open_step: u16,
    search_query: String,
    preset_builder_setup: SessionSetup,
    preset_builder_name: String,
    preset_builder_make_default: bool,
    save_preset_name: String,
    save_make_default: bool,
    status_message: String,
    pulse_on: bool,
    capture_state: Option<CaptureLifecycleState>,
    checkpoint_count: usize,
    last_checkpoint_path: Option<PathBuf>,
    finalization_stage: Option<meeting_ipc::FinalizationStage>,
    finalization_percent: Option<u8>,
    latest_issue: Option<String>,
    pending_stop: Option<PendingStopRequest>,
    pending_action: Option<DashboardPendingAction>,
    tick_count: u64,
}

struct DashboardSubscription {
    config_path: PathBuf,
    client: Option<DaemonClient>,
}

struct PendingStopRequest {
    task: JoinHandle<Result<meeting_ipc::OperationResult>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DashboardPendingAction {
    CreateTemplate,
}

pub(crate) type AppTerminal = Terminal<CrosstermBackend<Stdout>>;

#[tokio::main]
async fn main() -> Result<()> {
    run(Cli::parse()).await
}

async fn run(cli: Cli) -> Result<()> {
    let config_path = cli
        .config
        .unwrap_or_else(meeting_config::AppConfig::default_config_path);

    match cli.command.unwrap_or(Command::Dashboard) {
        Command::Doctor => doctor(&config_path).await,
        Command::Setup => run_setup_command(&config_path).await,
        Command::Dashboard => run_dashboard_command(&config_path).await,
        Command::Sessions => {
            let (_, mut client) = connect_or_start_daemon(&config_path).await?;
            let sessions =
                expect_sessions(client.send_request(DaemonRequest::ListSessions).await?.0)?;

            println!("Sessions");
            if sessions.is_empty() {
                println!("- none");
            } else {
                for session in sessions {
                    println!("- {}", format_session_summary(&session));
                }
            }
            Ok(())
        }
        Command::Session { session_id } => {
            let (_, mut client) = connect_or_start_daemon(&config_path).await?;
            let detail = expect_session_detail(
                client
                    .send_request(DaemonRequest::GetSession { session_id })
                    .await?
                    .0,
            )?;
            print_session_detail(&detail);
            Ok(())
        }
        Command::ImportSession {
            title,
            slug,
            started_at,
            transcript_path,
            audio_path,
            summarization_profile_id,
            diarization_profile_id,
            template_id,
            output_root_override,
        } => {
            let (config, mut client) = connect_or_start_daemon(&config_path).await?;
            let request = ImportSessionRequest {
                title: title.clone(),
                slug: slug.unwrap_or_else(|| slugify(&title)),
                started_at: started_at.unwrap_or_else(Utc::now),
                transcript_path,
                audio_path,
                summarization_profile_id: summarization_profile_id
                    .or_else(|| config.default_summarization_profile.clone()),
                diarization_profile_id: diarization_profile_id
                    .or_else(|| config.default_diarization_profile.clone()),
                template_id: template_id.unwrap_or_else(|| config.default_template.clone()),
                output_root_override,
            };

            let (response, events) = client
                .send_request(DaemonRequest::ImportSession { request })
                .await?;
            print_events(&events);
            let result = expect_operation_result(response, OperationKind::Import)?;
            println!("Import complete");
            println!("Session: {}", result.session_id);
            println!("Status: {}", status_label(&result.status));
            println!("Note: {}", result.note_path.display());
            Ok(())
        }
        Command::RerunSummary {
            session_id,
            summarization_profile_id,
            template_id,
        } => {
            let (config, mut client) = connect_or_start_daemon(&config_path).await?;
            let request = RerunSummaryRequest {
                session_id,
                summarization_profile_id: summarization_profile_id
                    .or_else(|| config.default_summarization_profile.clone())
                    .ok_or_else(|| anyhow!("no default summarization profile is configured"))?,
                template_id: template_id.unwrap_or_else(|| config.default_template.clone()),
            };

            let (response, events) = client
                .send_request(DaemonRequest::RerunSummary { request })
                .await?;
            print_events(&events);
            let result = expect_operation_result(response, OperationKind::Rerun)?;
            println!("Rerun complete");
            println!("Session: {}", result.session_id);
            println!("Status: {}", status_label(&result.status));
            println!("Note: {}", result.note_path.display());
            Ok(())
        }
        Command::VerifySelection { kind, selection_id } => {
            let (_, mut client) = connect_or_start_daemon(&config_path).await?;
            let (response, events) = client
                .send_request(DaemonRequest::VerifySelection {
                    request: meeting_ipc::VerifySelectionRequest {
                        kind: kind.into(),
                        selection_id,
                    },
                })
                .await?;
            print_events(&events);
            let result = expect_selection_verification(response)?;
            println!("Selection verification");
            println!("Kind: {}", selection_kind_label(result.kind));
            println!("Selection: {}", result.selection_id);
            println!("OK: {}", result.ok);
            println!("Detail: {}", result.detail);
            Ok(())
        }
    }
}

async fn run_setup_command(config_path: &Path) -> Result<()> {
    let mut terminal = init_terminal()?;
    let _guard = TerminalGuard;
    show_startup_welcome(&mut terminal)?;

    if let Some(outcome) =
        run_setup_wizard(&mut terminal, config_path, SetupEntryReason::Explicit).await?
    {
        try_reload_running_daemon(&outcome.config_path).await;
        if outcome.launch_dashboard {
            run_dashboard_with_terminal(&mut terminal, &outcome.config_path).await?;
        }
    }
    Ok(())
}

async fn try_reload_running_daemon(config_path: &Path) {
    let Ok(config) = AppConfig::load_from_path(config_path).map(AppConfig::apply_env_overrides)
    else {
        return;
    };
    let socket_path = config.resolved_socket_path();
    if let Ok(mut client) = DaemonClient::connect(&socket_path).await {
        let _ = client.send_request(DaemonRequest::ReloadConfig).await;
    }
}

async fn run_dashboard_command(config_path: &Path) -> Result<()> {
    let mut terminal = init_terminal()?;
    let _guard = TerminalGuard;
    show_startup_welcome(&mut terminal)?;
    run_dashboard_with_terminal(&mut terminal, config_path).await
}

async fn run_dashboard_with_terminal(terminal: &mut AppTerminal, config_path: &Path) -> Result<()> {
    let mut active_config_path = config_path.to_path_buf();
    let readiness = collect_readiness_report(&active_config_path).await?;
    if readiness.overall == ReadinessLevel::Blocked {
        let reason = if !active_config_path.exists() {
            SetupEntryReason::MissingConfig
        } else {
            SetupEntryReason::Blocked(readiness.headline.clone())
        };
        match run_setup_wizard(terminal, &active_config_path, reason).await? {
            Some(outcome) if outcome.launch_dashboard => {
                active_config_path = outcome.config_path;
                try_reload_running_daemon(&active_config_path).await;
            }
            Some(outcome) => {
                try_reload_running_daemon(&outcome.config_path).await;
                return Ok(());
            }
            None => return Ok(()),
        }
    }

    let (_, mut client) = connect_or_start_daemon(&active_config_path).await?;
    let mut app = DashboardApp::bootstrap(&active_config_path, &mut client).await?;
    let mut subscription = DashboardSubscription::connect(&active_config_path).await?;
    let tick_rate = Duration::from_millis(180);
    let mut last_tick = Instant::now();

    loop {
        terminal.draw(|frame| render_dashboard(frame, &app.render_state()))?;

        let timeout = tick_rate.saturating_sub(last_tick.elapsed());
        if event::poll(timeout)? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    match app.handle_key(key, &mut client).await {
                        Ok(true) => break,
                        Ok(false) => {}
                        Err(error) => app.record_error(error),
                    }
                }
                if let Some(action) = app.take_pending_action() {
                    if let Err(error) =
                        handle_dashboard_action(action, &mut app, terminal, &mut client).await
                    {
                        app.record_error(error);
                    }
                }
            }
        }

        if last_tick.elapsed() >= tick_rate {
            if let Err(error) = app.tick(&mut client, &mut subscription).await {
                app.record_error(error);
            }
            last_tick = Instant::now();
        }
    }

    drop(subscription);
    let _ = client.send_request(DaemonRequest::Shutdown).await;

    Ok(())
}

async fn handle_dashboard_action(
    action: DashboardPendingAction,
    app: &mut DashboardApp,
    terminal: &mut AppTerminal,
    client: &mut DaemonClient,
) -> Result<()> {
    match action {
        DashboardPendingAction::CreateTemplate => {
            let base_template = app
                .current_template()
                .cloned()
                .or_else(|| app.setup_options.templates.values().next().cloned())
                .ok_or_else(|| anyhow!("no template is available to seed the editor"))?;

            match run_template_setup_wizard(terminal, &app.config_path, base_template).await? {
                Some(outcome) => {
                    expect_config_reloaded(
                        client.send_request(DaemonRequest::ReloadConfig).await?.0,
                    )?;
                    app.sync_status_snapshot(expect_status(
                        client.send_request(DaemonRequest::GetStatus).await?.0,
                    )?);
                    app.refresh_setup_options(client).await?;
                    if let Some(template_id) = outcome.template_id {
                        app.current_setup.template_id = template_id.clone();
                        app.sync_current_preset();
                        app.status_message = format!(
                            "Created notes template `{}` and returned to the dashboard.",
                            template_label(&app.setup_options, &template_id)
                        );
                    } else {
                        app.status_message = "Returned to the dashboard.".into();
                    }
                }
                None => {
                    app.status_message =
                        "Notes template creation was cancelled. Returned to the dashboard.".into();
                }
            }
            clear_pending_input()?;
        }
    }

    Ok(())
}

impl DashboardSubscription {
    async fn connect(config_path: &Path) -> Result<Self> {
        let mut subscription = Self {
            config_path: config_path.to_path_buf(),
            client: None,
        };
        subscription.ensure_connected().await?;
        Ok(subscription)
    }

    async fn ensure_connected(&mut self) -> Result<()> {
        if self.client.is_none() {
            let (_, mut client) = connect_or_start_daemon(&self.config_path).await?;
            client.subscribe(None).await?;
            self.client = Some(client);
        }
        Ok(())
    }

    async fn poll_events(&mut self) -> Result<Vec<DaemonEvent>> {
        self.ensure_connected().await?;
        let mut events = Vec::new();

        loop {
            let next = {
                let Some(client) = self.client.as_mut() else {
                    break;
                };
                tokio::time::timeout(Duration::from_millis(1), client.read_event()).await
            };

            match next {
                Ok(Ok(event)) => events.push(event),
                Ok(Err(error)) if error.to_string().contains("connection closed") => {
                    self.client = None;
                    break;
                }
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => break,
            }
        }

        Ok(events)
    }
}

fn init_terminal() -> Result<AppTerminal> {
    enable_raw_mode().context("failed to enable raw mode")?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen).context("failed to enter alternate screen")?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).context("failed to initialize terminal")?;
    terminal.hide_cursor().context("failed to hide cursor")?;
    Ok(terminal)
}

fn show_startup_welcome(terminal: &mut AppTerminal) -> Result<()> {
    clear_pending_input()?;
    let start = Instant::now();
    let total_duration = Duration::from_millis(2_600);
    let reveal_step_ms = 10_u128;

    loop {
        let elapsed = start.elapsed();
        let reveal_chars = ((elapsed.as_millis() / reveal_step_ms) as usize).max(1);
        let loader_step = (elapsed.as_millis() / 180) as usize;
        let show_hint = elapsed >= Duration::from_millis(1_450);
        terminal
            .draw(|frame| render_startup_welcome(frame, reveal_chars, loader_step, show_hint))?;

        if elapsed >= total_duration {
            break;
        }

        if event::poll(Duration::from_millis(16))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    break;
                }
            }
        }
    }

    Ok(())
}

fn clear_pending_input() -> Result<()> {
    while event::poll(Duration::from_millis(0))? {
        let _ = event::read()?;
    }
    Ok(())
}

struct TerminalGuard;

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, Show, LeaveAlternateScreen);
    }
}

impl DashboardApp {
    async fn bootstrap(config_path: &Path, client: &mut DaemonClient) -> Result<Self> {
        let status = expect_status(client.send_request(DaemonRequest::GetStatus).await?.0)?;
        let setup_options =
            expect_setup_options(client.send_request(DaemonRequest::GetSetupOptions).await?.0)?;
        let recent_sessions =
            expect_sessions(client.send_request(DaemonRequest::ListSessions).await?.0)?;
        let (current_setup, current_preset_id) = initial_setup(&setup_options);
        let current_session_id = status.active_session_id.or(status
            .post_processing
            .as_ref()
            .map(|status| status.session_id));
        let active_session = if let Some(session_id) = current_session_id {
            Some(fetch_session_detail(client, session_id).await?)
        } else {
            None
        };
        let capture_state = if status.active_session_id.is_some() {
            Some(CaptureLifecycleState::Recording)
        } else if status.post_processing.is_some() {
            Some(CaptureLifecycleState::Stopped)
        } else {
            None
        };
        let (finalization_stage, finalization_percent, status_message) =
            if let Some(post_processing) = status.post_processing.as_ref() {
                (
                    post_processing.stage.clone(),
                    post_processing.percent,
                    post_processing_status_message(post_processing),
                )
            } else {
                (
                    None,
                    None,
                    "Ready. Press `r` to start recording or `?` for keys.".into(),
                )
            };

        Ok(Self {
            config_path: config_path.to_path_buf(),
            active_session_id: status.active_session_id,
            active_session,
            capture_state,
            checkpoint_count: 0,
            current_preset_id,
            current_setup: current_setup.clone(),
            drawer: None,
            drawer_index: 0,
            drawer_open_step: 0,
            focused_session: None,
            last_checkpoint_path: None,
            finalization_stage,
            finalization_percent,
            latest_issue: None,
            pulse_on: false,
            preset_builder_setup: current_setup.clone(),
            preset_builder_name: current_setup_name(&setup_options, &current_setup),
            preset_builder_make_default: false,
            recent_sessions,
            save_make_default: false,
            save_preset_name: String::new(),
            search_query: String::new(),
            setup_options,
            status,
            status_message,
            pending_stop: None,
            pending_action: None,
            tick_count: 0,
        })
    }

    fn current_session_id(&self) -> Option<Uuid> {
        self.active_session_id.or(self
            .status
            .post_processing
            .as_ref()
            .map(|status| status.session_id))
    }

    fn is_live_recording(&self) -> bool {
        self.active_session_id.is_some()
            && matches!(
                self.capture_state,
                Some(CaptureLifecycleState::Starting | CaptureLifecycleState::Recording)
            )
    }

    fn is_post_processing(&self) -> bool {
        self.status.post_processing.is_some()
    }

    fn sync_status_snapshot(&mut self, status: meeting_ipc::DaemonStatus) {
        self.status = status;
        self.active_session_id = self.status.active_session_id;
        if let Some(post_processing) = self.status.post_processing.as_ref() {
            self.finalization_stage = post_processing.stage.clone();
            self.finalization_percent = post_processing.percent;
            if !self.is_live_recording() {
                self.capture_state
                    .get_or_insert(CaptureLifecycleState::Stopped);
            }
            self.status_message = post_processing_status_message(post_processing);
        } else if self.active_session_id.is_none() && self.pending_stop.is_none() {
            self.finalization_stage = None;
            self.finalization_percent = None;
            self.capture_state = None;
        }
    }

    async fn tick(
        &mut self,
        client: &mut DaemonClient,
        subscription: &mut DashboardSubscription,
    ) -> Result<()> {
        self.tick_count = self.tick_count.saturating_add(1);
        self.pulse_on = !self.pulse_on;
        if self.drawer.is_some() {
            self.drawer_open_step = self.drawer_open_step.saturating_add(1);
        }

        for event in subscription.poll_events().await? {
            self.apply_event(event, client).await?;
        }

        self.poll_pending_stop(client).await?;

        if self.tick_count % 12 == 0 {
            self.sync_status_snapshot(expect_status(
                client.send_request(DaemonRequest::GetStatus).await?.0,
            )?);
        }

        if self.tick_count % 18 == 0 {
            self.recent_sessions =
                expect_sessions(client.send_request(DaemonRequest::ListSessions).await?.0)?;
            if let Some(session_id) = self.current_session_id() {
                if self.active_session.as_ref().map(|detail| detail.session.id) != Some(session_id)
                {
                    self.active_session = Some(fetch_session_detail(client, session_id).await?);
                }
            } else if self.pending_stop.is_none() {
                self.active_session = None;
                self.capture_state = None;
            }
        }

        Ok(())
    }

    async fn poll_pending_stop(&mut self, client: &mut DaemonClient) -> Result<()> {
        let Some(pending_stop) = self.pending_stop.as_ref() else {
            return Ok(());
        };
        if !pending_stop.task.is_finished() {
            return Ok(());
        }

        let pending_stop = self
            .pending_stop
            .take()
            .expect("pending stop should exist when task is finished");
        match pending_stop.task.await {
            Ok(Ok(result)) => {
                self.sync_status_snapshot(expect_status(
                    client.send_request(DaemonRequest::GetStatus).await?.0,
                )?);
                self.capture_state = Some(CaptureLifecycleState::Stopped);
                self.active_session_id = None;
                self.active_session = None;
                self.checkpoint_count = 0;
                self.last_checkpoint_path = None;
                self.finalization_stage = None;
                self.finalization_percent = None;
                self.status.post_processing = None;
                self.status.active_session_id = None;
                self.focused_session = Some(fetch_session_detail(client, result.session_id).await?);
                self.recent_sessions =
                    expect_sessions(client.send_request(DaemonRequest::ListSessions).await?.0)?;
                match result.status {
                    SessionStatus::Failed(reason) => {
                        let summary = single_line_message(&reason);
                        self.latest_issue = Some(summary.clone());
                        self.status_message = format!("Session failed: {summary}");
                    }
                    _ => {
                        self.latest_issue = None;
                        self.status_message = "Finalized. Note saved.".into();
                    }
                }
            }
            Ok(Err(error)) => {
                self.finalization_stage = None;
                self.finalization_percent = None;
                self.status_message = format!("Stop failed: {}", single_line_message(&error));
                self.sync_status_snapshot(expect_status(
                    client.send_request(DaemonRequest::GetStatus).await?.0,
                )?);
                self.active_session = if let Some(session_id) = self.current_session_id() {
                    Some(fetch_session_detail(client, session_id).await?)
                } else {
                    None
                };
            }
            Err(error) => {
                self.finalization_stage = None;
                self.finalization_percent = None;
                self.status_message = format!("Stop failed: {}", single_line_message(&error));
                self.sync_status_snapshot(expect_status(
                    client.send_request(DaemonRequest::GetStatus).await?.0,
                )?);
                self.active_session = if let Some(session_id) = self.current_session_id() {
                    Some(fetch_session_detail(client, session_id).await?)
                } else {
                    None
                };
            }
        }

        Ok(())
    }

    async fn apply_event(&mut self, event: DaemonEvent, client: &mut DaemonClient) -> Result<()> {
        match event {
            DaemonEvent::SessionStatusUpdated {
                session_id, status, ..
            } => {
                if self.current_session_id() == Some(session_id) {
                    if let Some(detail) = self.active_session.as_mut() {
                        detail.session.status = status.clone();
                    }
                    if !matches!(status, SessionStatus::Recording | SessionStatus::Finalizing) {
                        self.status_message = match status {
                            SessionStatus::Finalized => "Finalized. Note saved.".into(),
                            SessionStatus::Failed(_) => "Session failed.".into(),
                            _ => format!("Session {}.", status_label(&status)),
                        };
                    } else if matches!(status, SessionStatus::Finalizing) {
                        self.status_message = "Capture stopped. Starting post-processing.".into();
                    }
                }
            }
            DaemonEvent::CaptureStateChanged {
                session_id, state, ..
            } => {
                if self.current_session_id() == Some(session_id) {
                    self.capture_state = Some(state.clone());
                    self.status_message = match state {
                        CaptureLifecycleState::Starting => "Arming live session.".into(),
                        CaptureLifecycleState::Recording => "Recording live session.".into(),
                        CaptureLifecycleState::Stopping => "Stopping capture.".into(),
                        CaptureLifecycleState::Stopped => {
                            self.status.post_processing.get_or_insert(
                                meeting_ipc::PostProcessingStatus {
                                    session_id,
                                    stage: None,
                                    percent: None,
                                },
                            );
                            "Capture stopped. Starting post-processing.".into()
                        }
                    };
                }
            }
            DaemonEvent::TranscriptDelta { session_id, events } => {
                if self.current_session_id() == Some(session_id) {
                    if self.active_session.is_none() {
                        self.active_session = Some(fetch_session_detail(client, session_id).await?);
                    }
                    let detail = self
                        .active_session
                        .as_mut()
                        .expect("active session should be loaded");
                    if events.iter().all(|event| {
                        event.state == TranscriptState::Final
                            && event.source != meeting_domain::TranscriptSource::Live
                    }) {
                        detail.transcript = events;
                    } else {
                        for event in events {
                            detail.transcript = meeting_domain::merge_transcript_event(
                                detail.transcript.clone(),
                                event,
                            );
                        }
                    }
                }
            }
            DaemonEvent::AudioLevel {
                session_id,
                system_peak,
                microphone_peak,
                ..
            } => {
                if self.current_session_id() == Some(session_id) {
                    if self.active_session.is_none() {
                        self.active_session = Some(fetch_session_detail(client, session_id).await?);
                    }
                    let detail = self
                        .active_session
                        .as_mut()
                        .expect("active session should be loaded");
                    detail.audio_meter = Some(meeting_ipc::AudioMeterState {
                        system_peak,
                        microphone_peak,
                    });
                }
            }
            DaemonEvent::CheckpointPersisted {
                session_id,
                transcript_path,
            } => {
                if self.current_session_id() == Some(session_id) {
                    self.checkpoint_count = self.checkpoint_count.saturating_add(1);
                    self.last_checkpoint_path = Some(transcript_path.clone());
                    self.status_message = format!("Saved checkpoint {}.", self.checkpoint_count);
                }
            }
            DaemonEvent::NoteExported {
                session_id,
                note_path: _,
            } => {
                if self.current_session_id() == Some(session_id)
                    || self
                        .focused_session
                        .as_ref()
                        .map(|detail| detail.session.id)
                        == Some(session_id)
                {
                    self.status_message = "Finalized. Note saved.".into();
                }
            }
            DaemonEvent::Failure {
                session_id,
                message,
            } => {
                if session_id.is_none() || session_id == self.current_session_id() {
                    let message = single_line_message(&message);
                    self.latest_issue = Some(message.clone());
                    self.status_message = format!("Attention: {message}");
                }
            }
            DaemonEvent::FinalizationProgress {
                session_id,
                stage,
                percent,
            } => {
                if self.current_session_id() == Some(session_id) {
                    self.status.post_processing = Some(meeting_ipc::PostProcessingStatus {
                        session_id,
                        stage: Some(stage.clone()),
                        percent: Some(percent),
                    });
                    self.finalization_stage = Some(stage.clone());
                    self.finalization_percent = Some(percent);
                    self.status_message = post_processing_status_message(
                        self.status
                            .post_processing
                            .as_ref()
                            .expect("post-processing status should exist"),
                    );
                }
            }
            DaemonEvent::SelectionVerification { .. } => {}
        }

        Ok(())
    }

    async fn handle_key(&mut self, key: KeyEvent, client: &mut DaemonClient) -> Result<bool> {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Ok(true);
        }

        match self.drawer {
            Some(DrawerKind::PresetBuilder) => {
                return self.handle_preset_builder_input(key, client).await
            }
            Some(DrawerKind::SavePreset) => {
                return self.handle_save_preset_input(key, client).await
            }
            Some(DrawerKind::Search) => {
                if self.handle_search_input(key, client).await? {
                    return Ok(true);
                }
                return Ok(false);
            }
            _ => {}
        }

        match key.code {
            KeyCode::Char('q') => {
                if self.drawer.is_some() {
                    self.close_drawer();
                    return Ok(false);
                }
                return Ok(true);
            }
            KeyCode::Esc => {
                self.close_drawer();
            }
            KeyCode::Char('r') => {
                self.start_or_stop(client).await?;
            }
            KeyCode::Char('p') => self.open_drawer(DrawerKind::Presets),
            KeyCode::Char('t') => self.open_drawer(DrawerKind::Transcription),
            KeyCode::Char('s') => self.open_drawer(DrawerKind::Summarization),
            KeyCode::Char('d') => self.open_drawer(DrawerKind::Diarization),
            KeyCode::Char('m') => self.open_drawer(DrawerKind::Template),
            KeyCode::Char('h') => self.open_drawer(DrawerKind::History),
            KeyCode::Char('l') => {
                self.focused_session = None;
                self.close_drawer();
                self.status_message = self
                    .status
                    .post_processing
                    .as_ref()
                    .map(post_processing_status_message)
                    .unwrap_or_else(|| "Returned to live dashboard.".into());
            }
            KeyCode::Char('/') => {
                self.search_query.clear();
                self.open_drawer(DrawerKind::Search);
            }
            KeyCode::Char('?') | KeyCode::F(1) => self.open_drawer(DrawerKind::Shortcuts),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Enter => {
                self.confirm_selection(client).await?;
            }
            KeyCode::Char('a') if self.drawer == Some(DrawerKind::Presets) => {
                self.begin_save_preset(false);
            }
            KeyCode::Char('A') if self.drawer == Some(DrawerKind::Presets) => {
                self.begin_save_preset(true);
            }
            KeyCode::Char('x') if self.drawer == Some(DrawerKind::Presets) => {
                self.delete_selected_preset(client).await?;
            }
            KeyCode::Char('!') if self.drawer == Some(DrawerKind::Presets) => {
                self.mark_selected_preset_default(client).await?;
            }
            KeyCode::Char(' ') if self.drawer == Some(DrawerKind::Presets) => {
                self.toggle_selected_capture_source();
            }
            _ => {}
        }

        Ok(false)
    }

    async fn handle_search_input(
        &mut self,
        key: KeyEvent,
        client: &mut DaemonClient,
    ) -> Result<bool> {
        match key.code {
            KeyCode::Esc => self.close_drawer(),
            KeyCode::F(1) => self.open_drawer(DrawerKind::Shortcuts),
            KeyCode::Backspace => {
                self.search_query.pop();
                self.clamp_drawer_index();
            }
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Enter => self.confirm_selection(client).await?,
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.search_query.push(c);
                self.clamp_drawer_index();
            }
            _ => {}
        }
        Ok(false)
    }

    async fn handle_save_preset_input(
        &mut self,
        key: KeyEvent,
        client: &mut DaemonClient,
    ) -> Result<bool> {
        match key.code {
            KeyCode::Esc => self.close_drawer(),
            KeyCode::F(1) => self.open_drawer(DrawerKind::Shortcuts),
            KeyCode::Backspace => {
                self.save_preset_name.pop();
            }
            KeyCode::Tab => {
                self.save_make_default = !self.save_make_default;
            }
            KeyCode::Enter => {
                self.save_preset(client).await?;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.save_preset_name.push(c);
            }
            _ => {}
        }
        Ok(false)
    }

    async fn handle_preset_builder_input(
        &mut self,
        key: KeyEvent,
        client: &mut DaemonClient,
    ) -> Result<bool> {
        match key.code {
            KeyCode::Esc => self.close_drawer(),
            KeyCode::F(1) => self.open_drawer(DrawerKind::Shortcuts),
            KeyCode::Char('?') if self.drawer_index != 0 => self.open_drawer(DrawerKind::Shortcuts),
            KeyCode::Backspace if self.drawer_index == 0 => {
                self.preset_builder_name.pop();
            }
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::Char('k') if self.drawer_index != 0 => self.move_selection(-1),
            KeyCode::Char('j') if self.drawer_index != 0 => self.move_selection(1),
            KeyCode::Left => self.adjust_preset_builder_field(-1),
            KeyCode::Right => self.adjust_preset_builder_field(1),
            KeyCode::Char(' ') if self.drawer_index == 0 => {
                self.preset_builder_name.push(' ');
            }
            KeyCode::Char(' ') => self.adjust_preset_builder_field(1),
            KeyCode::Enter => {
                self.save_preset_builder(client).await?;
            }
            KeyCode::Char(c)
                if self.drawer_index == 0 && !key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.preset_builder_name.push(c);
            }
            _ => {}
        }
        Ok(false)
    }

    fn begin_save_preset(&mut self, make_default: bool) {
        self.save_make_default = make_default;
        self.save_preset_name = self
            .current_preset_id
            .clone()
            .map(|id| id.replace('-', " "))
            .unwrap_or_else(|| current_setup_name(&self.setup_options, &self.current_setup));
        self.open_drawer(DrawerKind::SavePreset);
    }

    fn begin_preset_builder(&mut self) {
        self.preset_builder_setup = self.current_setup.clone();
        self.preset_builder_name = self
            .current_preset_id
            .as_ref()
            .and_then(|preset_id| self.setup_options.session_presets.get(preset_id))
            .map(|preset| preset.name.clone())
            .unwrap_or_else(|| current_setup_name(&self.setup_options, &self.current_setup));
        self.preset_builder_make_default = false;
        self.open_drawer(DrawerKind::PresetBuilder);
    }

    fn adjust_preset_builder_field(&mut self, direction: isize) {
        match self.drawer_index {
            0 => {}
            1 => {
                self.preset_builder_make_default = !self.preset_builder_make_default;
            }
            2 => {
                let ids = self
                    .setup_options
                    .transcription_profiles
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                if let Some(next) = cycle_choice(
                    &ids,
                    &self.preset_builder_setup.transcription_profile_id,
                    direction,
                ) {
                    self.preset_builder_setup.transcription_profile_id = next;
                }
            }
            3 => {
                let ids = self
                    .summarization_entries()
                    .into_iter()
                    .map(|entry| entry.id)
                    .collect::<Vec<_>>();
                let current = self
                    .preset_builder_setup
                    .summarization_profile_id
                    .clone()
                    .unwrap_or_else(|| "__none__".into());
                if let Some(next) = cycle_choice(&ids, &current, direction) {
                    self.preset_builder_setup.summarization_profile_id =
                        (next != "__none__").then_some(next);
                }
            }
            4 => {
                let ids = self
                    .diarization_entries()
                    .into_iter()
                    .map(|entry| entry.id)
                    .collect::<Vec<_>>();
                let current = self
                    .preset_builder_setup
                    .diarization_profile_id
                    .clone()
                    .unwrap_or_else(|| "__none__".into());
                if let Some(next) = cycle_choice(&ids, &current, direction) {
                    self.preset_builder_setup.diarization_profile_id =
                        (next != "__none__").then_some(next);
                }
            }
            5 => {
                let ids = self
                    .setup_options
                    .templates
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>();
                if let Some(next) =
                    cycle_choice(&ids, &self.preset_builder_setup.template_id, direction)
                {
                    self.preset_builder_setup.template_id = next;
                }
            }
            6 => {
                if self.preset_builder_setup.capture.include_system_audio
                    && !self.preset_builder_setup.capture.include_microphone
                {
                    self.status_message = "At least one capture source must stay enabled.".into();
                } else {
                    self.preset_builder_setup.capture.include_system_audio =
                        !self.preset_builder_setup.capture.include_system_audio;
                }
            }
            7 => {
                if self.preset_builder_setup.capture.include_microphone
                    && !self.preset_builder_setup.capture.include_system_audio
                {
                    self.status_message = "At least one capture source must stay enabled.".into();
                } else {
                    self.preset_builder_setup.capture.include_microphone =
                        !self.preset_builder_setup.capture.include_microphone;
                }
            }
            _ => {}
        }
    }

    async fn save_preset_builder(&mut self, client: &mut DaemonClient) -> Result<()> {
        let name = self.preset_builder_name.trim();
        if name.is_empty() {
            return Err(anyhow!("preset name cannot be empty"));
        }
        if !self.preset_builder_setup.capture.include_system_audio
            && !self.preset_builder_setup.capture.include_microphone
        {
            return Err(anyhow!("at least one capture source must be enabled"));
        }

        let preset_id = unique_preset_id(slugify(name), &self.setup_options);
        let preset = meeting_domain::SessionPreset {
            id: preset_id.clone(),
            name: name.to_string(),
            setup: self.preset_builder_setup.clone(),
        };
        let (response, _) = client
            .send_request(DaemonRequest::SaveSessionPreset {
                request: SaveSessionPresetRequest {
                    preset,
                    make_default: self.preset_builder_make_default,
                },
            })
            .await?;
        let result = expect_preset_mutation(response, PresetMutationKind::Saved)?;
        self.refresh_setup_options(client).await?;
        self.current_setup = self.preset_builder_setup.clone();
        self.current_preset_id = Some(result.preset_id.clone());
        self.status_message = if self.preset_builder_make_default {
            format!("Saved preset `{}` and made it default.", result.preset_id)
        } else {
            format!("Saved preset `{}`.", result.preset_id)
        };
        self.preset_builder_name.clear();
        self.preset_builder_make_default = false;
        self.close_drawer();
        Ok(())
    }

    async fn start_or_stop(&mut self, client: &mut DaemonClient) -> Result<()> {
        if self.pending_stop.is_some() {
            self.status_message = "Stop is already in progress.".into();
            return Ok(());
        }
        if self.status.post_processing.is_some() {
            self.status_message =
                "Post-processing is still running. Wait for export to finish.".into();
            return Ok(());
        }

        if let Some(session_id) = self.active_session_id {
            let config_path = self.config_path.clone();
            self.pending_stop = Some(PendingStopRequest {
                task: tokio::spawn(async move {
                    let (_, mut stop_client) = connect_or_start_daemon(&config_path).await?;
                    let (response, _) = stop_client
                        .send_request(DaemonRequest::StopSession { session_id })
                        .await?;
                    expect_operation_result(response, OperationKind::Stop)
                }),
            });
            self.capture_state = Some(CaptureLifecycleState::Stopping);
            self.status.post_processing = Some(meeting_ipc::PostProcessingStatus {
                session_id,
                stage: None,
                percent: None,
            });
            self.finalization_stage = None;
            self.finalization_percent = None;
            self.latest_issue = None;
            self.status_message = "Stopping capture.".into();
            return Ok(());
        }

        let started_at = Utc::now();
        let (title, slug) = live_session_title_and_slug(started_at);
        let request = StartSessionRequest {
            title: title.clone(),
            slug,
            started_at,
            setup: self.current_setup.clone(),
            preset_id: self.current_preset_id.clone(),
            output_root_override: None,
        };
        let (response, events) = client
            .send_request(DaemonRequest::StartSession { request })
            .await?;
        let _ = events;
        let result = expect_start_result(response)?;
        self.active_session_id = Some(result.session_id);
        self.status.active_session_id = Some(result.session_id);
        self.status.post_processing = None;
        self.capture_state = Some(CaptureLifecycleState::Starting);
        self.checkpoint_count = 0;
        self.last_checkpoint_path = None;
        self.finalization_stage = None;
        self.finalization_percent = None;
        self.latest_issue = None;
        self.focused_session = None;
        self.active_session = Some(fetch_session_detail(client, result.session_id).await?);
        self.recent_sessions =
            expect_sessions(client.send_request(DaemonRequest::ListSessions).await?.0)?;
        self.status_message = format!(
            "Recording with {}.",
            current_setup_name(&self.setup_options, &self.current_setup)
        );
        Ok(())
    }

    fn open_drawer(&mut self, drawer: DrawerKind) {
        self.drawer = Some(drawer);
        self.drawer_open_step = 0;
        self.drawer_index = self.current_drawer_index(drawer);
        if drawer != DrawerKind::Search && drawer != DrawerKind::SavePreset {
            self.clamp_drawer_index();
        }
    }

    fn close_drawer(&mut self) {
        self.drawer = None;
        self.drawer_open_step = 0;
    }

    fn take_pending_action(&mut self) -> Option<DashboardPendingAction> {
        self.pending_action.take()
    }

    fn record_error(&mut self, error: anyhow::Error) {
        let message = error.to_string();
        self.latest_issue = Some(message.clone());
        self.status_message = format!("Action failed: {message}");
    }

    fn current_drawer_index(&self, drawer: DrawerKind) -> usize {
        match drawer {
            DrawerKind::Presets => {
                let entries = self.preset_entries();
                self.current_preset_id
                    .as_ref()
                    .and_then(|preset_id| entries.iter().position(|entry| entry.id == *preset_id))
                    .or_else(|| {
                        if self.uses_default_setup() {
                            entries
                                .iter()
                                .position(|entry| entry.id == default_setup_entry_id())
                        } else {
                            None
                        }
                    })
                    .unwrap_or(0)
            }
            DrawerKind::Transcription => self
                .selection_entries(SelectionKind::TranscriptionProfile)
                .iter()
                .position(|entry| entry.id == self.current_setup.transcription_profile_id)
                .unwrap_or(0),
            DrawerKind::Summarization => self
                .summarization_entries()
                .iter()
                .position(|entry| {
                    self.current_setup
                        .summarization_profile_id
                        .as_deref()
                        .unwrap_or("__none__")
                        == entry.id
                })
                .unwrap_or(0),
            DrawerKind::Diarization => self
                .diarization_entries()
                .iter()
                .position(|entry| {
                    self.current_setup
                        .diarization_profile_id
                        .as_deref()
                        .unwrap_or("__none__")
                        == entry.id
                })
                .unwrap_or(0),
            DrawerKind::Template => self
                .template_entries()
                .iter()
                .position(|entry| entry.id == self.current_setup.template_id)
                .unwrap_or(0),
            DrawerKind::PresetBuilder => 0,
            _ => 0,
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.drawer_entries().len();
        if len == 0 {
            self.drawer_index = 0;
            return;
        }

        let next = self.drawer_index as isize + delta;
        self.drawer_index = next.clamp(0, len.saturating_sub(1) as isize) as usize;
    }

    fn clamp_drawer_index(&mut self) {
        let len = self.drawer_entries().len();
        if len == 0 {
            self.drawer_index = 0;
        } else if self.drawer_index >= len {
            self.drawer_index = len - 1;
        }
    }

    async fn confirm_selection(&mut self, client: &mut DaemonClient) -> Result<()> {
        match self.drawer {
            Some(DrawerKind::Presets) => {
                if let Some(entry) = self.drawer_entries().get(self.drawer_index) {
                    if entry.id == capture_system_toggle_id()
                        || entry.id == capture_microphone_toggle_id()
                    {
                        self.toggle_selected_capture_source();
                        return Ok(());
                    }
                    if entry.id == create_preset_entry_id() {
                        self.begin_preset_builder();
                        return Ok(());
                    }
                    if entry.id == default_setup_entry_id() {
                        self.current_setup = default_setup(&self.setup_options)
                            .ok_or_else(|| anyhow!("default setup is unavailable"))?;
                        self.current_preset_id =
                            matching_preset_id(&self.setup_options, &self.current_setup);
                        self.status_message = "Default setup armed for the next session.".into();
                    } else {
                        let preset = self
                            .setup_options
                            .session_presets
                            .get(&entry.id)
                            .ok_or_else(|| anyhow!("unknown preset {}", entry.id))?;
                        self.current_setup = preset.setup.clone();
                        self.current_preset_id = Some(entry.id.clone());
                        self.status_message =
                            format!("Preset `{}` armed for the next session.", entry.label);
                    }
                    self.close_drawer();
                }
            }
            Some(DrawerKind::Transcription) => {
                if let Some(entry) = self.drawer_entries().get(self.drawer_index) {
                    self.current_setup.transcription_profile_id = entry.id.clone();
                    self.sync_current_preset();
                    self.status_message = format!(
                        "Transcription set to `{}`. Summary, speaker labels, notes, and capture stay armed.",
                        entry.label
                    );
                    self.close_drawer();
                }
            }
            Some(DrawerKind::Summarization) => {
                if let Some(entry) = self.drawer_entries().get(self.drawer_index) {
                    self.current_setup.summarization_profile_id = if entry.id == "__none__" {
                        None
                    } else {
                        Some(entry.id.clone())
                    };
                    self.sync_current_preset();
                    self.status_message = if let Some(summarization_profile_id) =
                        self.current_setup.summarization_profile_id.as_ref()
                    {
                        format!("Summarization set to `{}`.", summarization_profile_id)
                    } else {
                        "Summarization disabled. Muesli will save the raw transcript only.".into()
                    };
                    self.close_drawer();
                }
            }
            Some(DrawerKind::Diarization) => {
                if let Some(entry) = self.drawer_entries().get(self.drawer_index) {
                    self.current_setup.diarization_profile_id = if entry.id == "__none__" {
                        None
                    } else {
                        Some(entry.id.clone())
                    };
                    self.sync_current_preset();
                    self.status_message = if let Some(diarization_profile_id) =
                        self.current_setup.diarization_profile_id.as_ref()
                    {
                        format!("Diarization set to `{}`.", diarization_profile_id)
                    } else {
                        "Diarization disabled.".into()
                    };
                    self.close_drawer();
                }
            }
            Some(DrawerKind::Template) => {
                if let Some(entry) = self.drawer_entries().get(self.drawer_index) {
                    if entry.id == create_template_entry_id() {
                        self.pending_action = Some(DashboardPendingAction::CreateTemplate);
                        self.close_drawer();
                        self.status_message = "Opening notes template editor...".into();
                        return Ok(());
                    }
                    self.current_setup.template_id = entry.id.clone();
                    self.sync_current_preset();
                    self.status_message = format!("Template set to `{}`.", entry.id);
                    self.close_drawer();
                }
            }
            Some(DrawerKind::History) | Some(DrawerKind::Search) => {
                if let Some(entry) = self.drawer_entries().get(self.drawer_index) {
                    let session_id = Uuid::parse_str(&entry.id)
                        .with_context(|| format!("invalid session id {}", entry.id))?;
                    self.focused_session = Some(fetch_session_detail(client, session_id).await?);
                    self.status_message = format!("Loaded session history for `{}`.", entry.label);
                    self.close_drawer();
                }
            }
            Some(DrawerKind::Shortcuts) => self.close_drawer(),
            Some(DrawerKind::PresetBuilder) => {
                self.save_preset_builder(client).await?;
            }
            Some(DrawerKind::SavePreset) | None => {}
        }

        Ok(())
    }

    async fn save_preset(&mut self, client: &mut DaemonClient) -> Result<()> {
        let name = self.save_preset_name.trim();
        if name.is_empty() {
            return Err(anyhow!("preset name cannot be empty"));
        }

        let preset_id = unique_preset_id(slugify(name), &self.setup_options);
        let preset = meeting_domain::SessionPreset {
            id: preset_id.clone(),
            name: name.to_string(),
            setup: self.current_setup.clone(),
        };
        let (response, _) = client
            .send_request(DaemonRequest::SaveSessionPreset {
                request: SaveSessionPresetRequest {
                    preset,
                    make_default: self.save_make_default,
                },
            })
            .await?;
        let result = expect_preset_mutation(response, PresetMutationKind::Saved)?;
        self.refresh_setup_options(client).await?;
        self.current_preset_id = Some(result.preset_id.clone());
        self.status_message = if self.save_make_default {
            format!("Saved preset `{}` and made it default.", result.preset_id)
        } else {
            format!("Saved preset `{}`.", result.preset_id)
        };
        self.save_preset_name.clear();
        self.save_make_default = false;
        self.close_drawer();
        Ok(())
    }

    async fn delete_selected_preset(&mut self, client: &mut DaemonClient) -> Result<()> {
        let entry = self
            .drawer_entries()
            .get(self.drawer_index)
            .cloned()
            .ok_or_else(|| anyhow!("no preset selected"))?;
        if is_non_saved_preset_entry(&entry.id) {
            self.status_message = "Only saved presets can be deleted.".into();
            return Ok(());
        }
        let (response, _) = client
            .send_request(DaemonRequest::DeleteSessionPreset {
                preset_id: entry.id.clone(),
            })
            .await?;
        let result = expect_preset_mutation(response, PresetMutationKind::Deleted)?;
        self.refresh_setup_options(client).await?;
        self.sync_current_preset();
        self.clamp_drawer_index();
        self.status_message = format!("Deleted preset `{}`.", result.preset_id);
        Ok(())
    }

    async fn mark_selected_preset_default(&mut self, client: &mut DaemonClient) -> Result<()> {
        let entry = self
            .drawer_entries()
            .get(self.drawer_index)
            .cloned()
            .ok_or_else(|| anyhow!("no preset selected"))?;
        if is_non_saved_preset_entry(&entry.id) {
            self.status_message = "Only saved presets can be marked default.".into();
            return Ok(());
        }
        let preset = self
            .setup_options
            .session_presets
            .get(&entry.id)
            .cloned()
            .ok_or_else(|| anyhow!("unknown preset {}", entry.id))?;
        let (response, _) = client
            .send_request(DaemonRequest::SaveSessionPreset {
                request: SaveSessionPresetRequest {
                    preset,
                    make_default: true,
                },
            })
            .await?;
        let result = expect_preset_mutation(response, PresetMutationKind::Saved)?;
        self.refresh_setup_options(client).await?;
        self.status_message = format!("Preset `{}` is now the default.", result.preset_id);
        Ok(())
    }

    async fn refresh_setup_options(&mut self, client: &mut DaemonClient) -> Result<()> {
        self.setup_options =
            expect_setup_options(client.send_request(DaemonRequest::GetSetupOptions).await?.0)?;
        self.status.default_session_preset =
            self.setup_options.defaults.default_session_preset.clone();
        Ok(())
    }

    fn sync_current_preset(&mut self) {
        self.current_preset_id = matching_preset_id(&self.setup_options, &self.current_setup);
    }

    fn uses_default_setup(&self) -> bool {
        default_setup(&self.setup_options)
            .as_ref()
            .is_some_and(|setup| setup == &self.current_setup)
    }

    fn current_preset_label(&self) -> String {
        if let Some(preset_id) = self.current_preset_id.as_ref() {
            return self
                .setup_options
                .session_presets
                .get(preset_id)
                .map(|preset| preset.name.clone())
                .unwrap_or_else(|| preset_id.clone());
        }
        if self.uses_default_setup() {
            return "Default setup".into();
        }
        "Custom mix".into()
    }

    fn current_template(&self) -> Option<&SummaryTemplate> {
        self.setup_options
            .templates
            .get(&self.current_setup.template_id)
    }

    fn ordered_saved_presets(&self) -> Vec<&meeting_domain::SessionPreset> {
        let default_preset_id = self
            .setup_options
            .defaults
            .default_session_preset
            .as_deref();
        let mut presets = self
            .setup_options
            .session_presets
            .values()
            .collect::<Vec<_>>();
        presets.sort_by(|left, right| {
            let left_rank = if Some(left.id.as_str()) == default_preset_id {
                0_u8
            } else {
                1_u8
            };
            let right_rank = if Some(right.id.as_str()) == default_preset_id {
                0_u8
            } else {
                1_u8
            };
            left_rank
                .cmp(&right_rank)
                .then_with(|| left.name.cmp(&right.name))
                .then_with(|| left.id.cmp(&right.id))
        });
        presets
    }

    fn synthetic_default_preset_entry(&self) -> Option<DrawerEntry> {
        if self.setup_options.defaults.default_session_preset.is_some() {
            return None;
        }
        let setup = default_setup(&self.setup_options)?;
        if matching_preset_id(&self.setup_options, &setup).is_some() {
            return None;
        }
        Some(DrawerEntry {
            id: default_setup_entry_id().into(),
            label: "Default setup".into(),
            detail: describe_setup(&self.setup_options, &setup),
        })
    }

    fn toggle_selected_capture_source(&mut self) {
        let Some(entry) = self.drawer_entries().get(self.drawer_index).cloned() else {
            return;
        };
        match entry.id.as_str() {
            id if id == capture_system_toggle_id() => {
                if self.current_setup.capture.include_system_audio
                    && !self.current_setup.capture.include_microphone
                {
                    self.status_message = "At least one capture source must stay enabled.".into();
                    return;
                }
                self.current_setup.capture.include_system_audio =
                    !self.current_setup.capture.include_system_audio;
                self.sync_current_preset();
                self.status_message = if self.current_setup.capture.include_system_audio {
                    "System audio capture enabled.".into()
                } else {
                    "System audio capture disabled.".into()
                };
            }
            id if id == capture_microphone_toggle_id() => {
                if self.current_setup.capture.include_microphone
                    && !self.current_setup.capture.include_system_audio
                {
                    self.status_message = "At least one capture source must stay enabled.".into();
                    return;
                }
                self.current_setup.capture.include_microphone =
                    !self.current_setup.capture.include_microphone;
                self.sync_current_preset();
                self.status_message = if self.current_setup.capture.include_microphone {
                    "Microphone capture enabled.".into()
                } else {
                    "Microphone capture disabled.".into()
                };
            }
            _ => {}
        }
    }

    fn drawer_entries(&self) -> Vec<DrawerEntry> {
        match self.drawer {
            Some(DrawerKind::Presets) => self.preset_entries(),
            Some(DrawerKind::PresetBuilder) => self.preset_builder_entries(),
            Some(DrawerKind::Transcription) => {
                self.selection_entries(SelectionKind::TranscriptionProfile)
            }
            Some(DrawerKind::Summarization) => self.summarization_entries(),
            Some(DrawerKind::Diarization) => self.diarization_entries(),
            Some(DrawerKind::Template) => self.template_entries(),
            Some(DrawerKind::History) => self.history_entries(None),
            Some(DrawerKind::Search) => self.history_entries(Some(self.search_query.as_str())),
            Some(DrawerKind::Shortcuts) => shortcut_entries(),
            Some(DrawerKind::SavePreset) | None => Vec::new(),
        }
    }

    fn preset_entries(&self) -> Vec<DrawerEntry> {
        let mut entries = vec![
            DrawerEntry {
                id: capture_system_toggle_id().into(),
                label: format!(
                    "system audio: {}",
                    if self.current_setup.capture.include_system_audio {
                        "on"
                    } else {
                        "off"
                    }
                ),
                detail: "Toggle captured system audio for the next session.".into(),
            },
            DrawerEntry {
                id: capture_microphone_toggle_id().into(),
                label: format!(
                    "microphone: {}",
                    if self.current_setup.capture.include_microphone {
                        "on"
                    } else {
                        "off"
                    }
                ),
                detail: "Toggle captured microphone input for the next session.".into(),
            },
            DrawerEntry {
                id: create_preset_entry_id().into(),
                label: "Create new preset".into(),
                detail:
                    "Open the preset builder, adjust the saved setup, and return to the dashboard."
                        .into(),
            },
        ];
        if let Some(default_entry) = self.synthetic_default_preset_entry() {
            entries.push(default_entry);
        }
        entries.extend(
            self.ordered_saved_presets()
                .into_iter()
                .map(|preset| DrawerEntry {
                    id: preset.id.clone(),
                    label: preset.name.clone(),
                    detail: describe_setup(&self.setup_options, &preset.setup),
                }),
        );
        entries
    }

    fn preset_builder_entries(&self) -> Vec<DrawerEntry> {
        vec![
            DrawerEntry {
                id: "preset-name".into(),
                label: format!("Preset name: {}", self.preset_builder_name),
                detail: "Type a short reusable label for this preset.".into(),
            },
            DrawerEntry {
                id: "preset-default".into(),
                label: format!("Make default: {}", on_off(self.preset_builder_make_default)),
                detail: "If enabled, Muesli opens with this preset armed.".into(),
            },
            DrawerEntry {
                id: "preset-transcription".into(),
                label: format!(
                    "Transcription: {}",
                    transcription_summary(
                        &self.setup_options,
                        &self.preset_builder_setup.transcription_profile_id
                    )
                ),
                detail:
                    "Pick the speech-to-text profile saved inside this preset. Add more via `muesli setup`."
                        .into(),
            },
            DrawerEntry {
                id: "preset-summary".into(),
                label: format!(
                    "Summary: {}",
                    self.preset_builder_setup
                        .summarization_profile_id
                        .as_ref()
                        .map(|selection_id| summarization_summary(&self.setup_options, selection_id))
                        .unwrap_or_else(|| "disabled (raw transcript only)".into())
                ),
                detail: "Choose transcript-only output or a configured summarization profile."
                    .into(),
            },
            DrawerEntry {
                id: "preset-diarization".into(),
                label: format!(
                    "Speaker labels: {}",
                    self.preset_builder_setup
                        .diarization_profile_id
                        .as_ref()
                        .map(|selection_id| diarization_summary(&self.setup_options, selection_id))
                        .unwrap_or_else(|| "disabled".into())
                ),
                detail: "Choose whether this preset keeps speaker labeling on or off.".into(),
            },
            DrawerEntry {
                id: "preset-template".into(),
                label: format!(
                    "Template: {}",
                    template_label(&self.setup_options, &self.preset_builder_setup.template_id)
                ),
                detail: "Select the notes template stored with this preset.".into(),
            },
            DrawerEntry {
                id: "preset-system-audio".into(),
                label: format!(
                    "System audio: {}",
                    on_off(self.preset_builder_setup.capture.include_system_audio)
                ),
                detail: "Toggle captured system audio for this preset.".into(),
            },
            DrawerEntry {
                id: "preset-microphone".into(),
                label: format!(
                    "Microphone: {}",
                    on_off(self.preset_builder_setup.capture.include_microphone)
                ),
                detail: "Toggle microphone capture for this preset.".into(),
            },
        ]
    }

    fn template_entries(&self) -> Vec<DrawerEntry> {
        let mut entries = vec![DrawerEntry {
            id: create_template_entry_id().into(),
            label: "Create new notes template".into(),
            detail:
                "Open the notes template editor, save the new template, and return to the dashboard."
                    .into(),
        }];
        entries.extend(
            self.setup_options
                .templates
                .iter()
                .map(|(id, template)| DrawerEntry {
                    id: id.clone(),
                    label: template.name.clone(),
                    detail: format!("{id}  {}", summarize_template_for_drawer(template)),
                }),
        );
        entries
    }

    fn selection_entries(&self, kind: SelectionKind) -> Vec<DrawerEntry> {
        match kind {
            SelectionKind::TranscriptionProfile => self
                .setup_options
                .transcription_profiles
                .iter()
                .map(|(id, selection)| DrawerEntry {
                    id: id.clone(),
                    label: transcription_profile_name(selection),
                    detail: transcription_profile_detail(selection),
                })
                .collect(),
            SelectionKind::SummarizationProfile => self
                .setup_options
                .summarization_profiles
                .iter()
                .map(|(id, selection)| DrawerEntry {
                    id: id.clone(),
                    label: id.clone(),
                    detail: describe_provider_selection(selection),
                })
                .collect(),
            SelectionKind::DiarizationProfile => self
                .setup_options
                .diarization_profiles
                .iter()
                .map(|(id, selection)| DrawerEntry {
                    id: id.clone(),
                    label: id.clone(),
                    detail: describe_provider_selection(selection),
                })
                .collect(),
            SelectionKind::Template => self
                .setup_options
                .templates
                .iter()
                .map(|(id, template)| DrawerEntry {
                    id: id.clone(),
                    label: template.name.clone(),
                    detail: format!("{id}  {}", summarize_template_for_drawer(template)),
                })
                .collect(),
            SelectionKind::SessionPreset => self.preset_entries(),
        }
    }

    fn diarization_entries(&self) -> Vec<DrawerEntry> {
        let mut entries = vec![DrawerEntry {
            id: "__none__".into(),
            label: "disabled".into(),
            detail: "No speaker labels; transcript stays as-is".into(),
        }];
        entries.extend(
            self.setup_options
                .diarization_profiles
                .iter()
                .map(|(id, selection)| DrawerEntry {
                    id: id.clone(),
                    label: diarization_profile_name(selection),
                    detail: diarization_profile_detail(selection),
                }),
        );
        entries
    }

    fn summarization_entries(&self) -> Vec<DrawerEntry> {
        let mut entries = vec![DrawerEntry {
            id: "__none__".into(),
            label: "disabled".into(),
            detail: "Raw transcript only; no summarization step".into(),
        }];
        entries.extend(
            self.setup_options
                .summarization_profiles
                .iter()
                .map(|(id, selection)| DrawerEntry {
                    id: id.clone(),
                    label: summarization_profile_name(selection),
                    detail: summarization_profile_detail(selection),
                }),
        );
        entries
    }

    fn history_entries(&self, query: Option<&str>) -> Vec<DrawerEntry> {
        let query = query.unwrap_or("").trim().to_ascii_lowercase();
        self.recent_sessions
            .iter()
            .filter(|session| {
                if query.is_empty() {
                    true
                } else {
                    session.title.to_ascii_lowercase().contains(&query)
                        || session.slug.to_ascii_lowercase().contains(&query)
                        || session.profile_name.to_ascii_lowercase().contains(&query)
                }
            })
            .map(|session| DrawerEntry {
                id: session.id.to_string(),
                label: session.title.clone(),
                detail: format_session_summary(session),
            })
            .collect()
    }

    fn render_state(&self) -> DashboardState {
        let status_line = self.status_message.clone();

        let (recording_badge, recording_badge_color) = if self.is_live_recording() {
            if self.pulse_on {
                ("REC ●".into(), ratatui::style::Color::LightRed)
            } else {
                ("REC ○".into(), ratatui::style::Color::LightRed)
            }
        } else if self.is_post_processing() {
            (
                format!("POST {}", post_processing_spinner(self.tick_count)),
                ratatui::style::Color::Yellow,
            )
        } else {
            ("READY".into(), ratatui::style::Color::Cyan)
        };

        let (panel_title, panel_lines) = if let Some(detail) = self.focused_session.as_ref() {
            (
                format!("Session History • {}", detail.session.title),
                display_transcript_lines(detail),
            )
        } else if let Some(detail) = self.active_session.as_ref() {
            (
                format!("Session Activity • {}", detail.session.title),
                self.render_activity_lines(detail),
            )
        } else {
            (
                "Session Activity".into(),
                vec![
                    "Ready for the next recording.".into(),
                    "Press `r` to start a live session.".into(),
                    "Final transcripts appear here after capture finishes.".into(),
                ],
            )
        };

        let drawer = self.drawer.map(|kind| self.render_drawer_state(kind));
        let footer_hint = match self.drawer {
            Some(DrawerKind::Presets) => {
                "Enter apply, create, or toggle   Space toggle source   a save   A save+default\nx delete   ! mark default   Esc close   l live   ? or F1 help".into()
            }
            Some(DrawerKind::PresetBuilder) => {
                "Up/Down select   Type name   Left/Right/Space adjust\nEnter save   Esc cancel   ? or F1 help".into()
            }
            Some(DrawerKind::SavePreset) => {
                "Type a name   Tab toggle default   Enter save\nEsc cancel   F1 help".into()
            }
            Some(DrawerKind::Search) => {
                "Type to filter   Up/Down select   Enter load session\nEsc close   F1 help".into()
            }
            _ => {
                "r start or stop   p presets   t transcription   s summary   d speaker labels   m notes\nh history   / search   l live   Esc close   ? or F1 help   q quit".into()
            }
        };

        DashboardState {
            config_label: self
                .config_path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("config.toml")
                .to_string(),
            status_line,
            recording_badge,
            recording_badge_color,
            left_title: "Presets".into(),
            preset_lines: self.render_preset_lines(),
            recent_session_lines: self.render_recent_session_lines(),
            panel_title,
            panel_lines,
            setup_title: if self.is_post_processing() {
                "Post-Processing Queue".into()
            } else {
                "Ready for Next Recording".into()
            },
            setup_lines: self.render_setup_lines(),
            verification_lines: self.render_verification_lines(),
            system_peak: self
                .active_session
                .as_ref()
                .and_then(|detail| detail.audio_meter.as_ref())
                .map(|meter| meter.system_peak)
                .unwrap_or(0.0),
            microphone_peak: self
                .active_session
                .as_ref()
                .and_then(|detail| detail.audio_meter.as_ref())
                .map(|meter| meter.microphone_peak)
                .unwrap_or(0.0),
            footer_hint,
            drawer,
        }
    }

    fn render_activity_lines(&self, detail: &SessionDetail) -> Vec<String> {
        let mut lines = Vec::new();
        if detail.session.provider_profile.transcription.provider == ProviderKind::WhisperCpp {
            lines.push("~ Live transcript hidden for local Whisper.".into());
            lines.push("~ Final transcript is generated from saved audio after stop.".into());
            lines.push(String::new());
        }

        lines.push(format!(
            "> Elapsed: {}",
            session_elapsed_label(detail.session.started_at, detail.session.ended_at)
        ));
        lines.push(format!(
            "> Capture: {}",
            self.capture_state
                .as_ref()
                .map(capture_state_label)
                .unwrap_or("idle")
        ));
        if self.active_session_id.is_some() {
            if local_live_transcript_enabled(&detail.session.provider_profile.transcription) {
                lines.push(format!("> Checkpoints: {}", self.checkpoint_count));
            } else {
                lines.push("> Checkpoints: off (experimental live transcript disabled)".into());
            }
        }
        if let Some(post_processing) = self.status.post_processing.as_ref() {
            let percent = post_processing.percent.unwrap_or(0);
            let stage = post_processing
                .stage
                .as_ref()
                .or(self.finalization_stage.as_ref());
            if let Some(stage) = stage {
                lines.push(format!(
                    "> Post-processing: {} {} {}%",
                    post_processing_spinner(self.tick_count),
                    finalization_stage_label(stage),
                    percent
                ));
            } else {
                lines.push(format!(
                    "> Post-processing: {} waiting for saved-audio processing",
                    post_processing_spinner(self.tick_count)
                ));
            }
        } else if let Some(stage) = self.finalization_stage.as_ref() {
            let percent = self.finalization_percent.unwrap_or(0);
            lines.push(format!(
                "> Finalizing: {} {}%",
                finalization_stage_label(stage),
                percent
            ));
        } else if matches!(self.capture_state, Some(CaptureLifecycleState::Stopping)) {
            lines.push("> Finalizing: waiting for saved-audio processing".into());
        }
        if let Some(issue) = self.latest_issue.as_ref() {
            lines.push(String::new());
            lines.push(format!("! Latest warning: {issue}"));
        }
        lines
    }

    fn render_drawer_state(&self, kind: DrawerKind) -> DrawerState {
        match kind {
            DrawerKind::SavePreset => DrawerState {
                title: "Save Session Preset".into(),
                subtitle: format!(
                    "Preset name: {}{}",
                    self.save_preset_name,
                    if self.save_make_default {
                        "  [default]"
                    } else {
                        ""
                    }
                ),
                cursor_offset: Some(
                    ("Preset name: ".chars().count() + self.save_preset_name.chars().count())
                        as u16,
                ),
                items: vec![DrawerItem {
                    label: "Ready for next recording".into(),
                    detail: describe_setup(&self.setup_options, &self.current_setup),
                    selected: true,
                }],
                footer_hint: "Type a name   Tab toggle default   Enter save   Esc cancel   F1 help"
                    .into(),
                open_step: self.drawer_open_step,
            },
            DrawerKind::Search => DrawerState {
                title: "Search Session History".into(),
                subtitle: format!("Query: {}", self.search_query),
                cursor_offset: Some(
                    ("Query: ".chars().count() + self.search_query.chars().count()) as u16,
                ),
                items: self.render_drawer_items(),
                footer_hint: "Type to filter   Enter load session   Esc close   F1 help".into(),
                open_step: self.drawer_open_step,
            },
            DrawerKind::Shortcuts => DrawerState {
                title: "Shortcuts".into(),
                subtitle:
                    "Hotkeys for recording and overrides, plus how to reopen setup from the shell."
                        .into(),
                cursor_offset: None,
                items: self.render_drawer_items(),
                footer_hint: "Esc close   l live   q quit".into(),
                open_step: self.drawer_open_step,
            },
            DrawerKind::Presets => DrawerState {
                title: "Session Presets".into(),
                subtitle:
                    "Top rows toggle capture sources. Create a new preset or pick the default setup and saved presets below."
                        .into(),
                cursor_offset: None,
                items: self.render_drawer_items(),
                footer_hint:
                    "Enter apply, create, or toggle   Space toggle source   a save   A save+default   x delete   ! mark default"
                        .into(),
                open_step: self.drawer_open_step,
            },
            DrawerKind::PresetBuilder => DrawerState {
                title: "Create Session Preset".into(),
                subtitle: format!("Preset name: {}", self.preset_builder_name),
                cursor_offset: (self.drawer_index == 0).then_some(
                    ("Preset name: ".chars().count() + self.preset_builder_name.chars().count())
                        as u16,
                ),
                items: self.render_drawer_items(),
                footer_hint:
                    "Up/Down select   Type name   Left/Right/Space adjust   Enter save   Esc cancel"
                        .into(),
                open_step: self.drawer_open_step,
            },
            DrawerKind::Transcription => DrawerState {
                title: "Transcription Profiles".into(),
                subtitle: if self.setup_options.transcription_profiles.len() <= 1 {
                    "Choose the live transcription engine and model. This overrides only transcription; add more models with `muesli setup`."
                        .into()
                } else {
                    "Choose the live transcription engine and model. This overrides only transcription; summary, speaker labels, notes, and capture stay as-is."
                        .into()
                },
                cursor_offset: None,
                items: self.render_drawer_items(),
                footer_hint: if self.setup_options.transcription_profiles.len() <= 1 {
                    "Enter apply override   add more models via `muesli setup`   Esc close   l live"
                        .into()
                } else {
                    "Enter apply override   other settings stay armed   Esc close   l live".into()
                },
                open_step: self.drawer_open_step,
            },
            DrawerKind::Summarization => DrawerState {
                title: "Summarization Profiles".into(),
                subtitle: "Choose raw transcript only, a local Ollama model, or a cloud summarizer.".into(),
                cursor_offset: None,
                items: self.render_drawer_items(),
                footer_hint: "Enter apply   Esc close   l live".into(),
                open_step: self.drawer_open_step,
            },
            DrawerKind::Diarization => DrawerState {
                title: "Diarization Profiles".into(),
                subtitle: "Choose no speaker labels, a local Pyannote sidecar, or cloud diarization.".into(),
                cursor_offset: None,
                items: self.render_drawer_items(),
                footer_hint: "Enter apply   Esc close   l live".into(),
                open_step: self.drawer_open_step,
            },
            DrawerKind::Template => DrawerState {
                title: "Templates".into(),
                subtitle:
                    "Choose the output structure for generated notes or create a new notes template."
                        .into(),
                cursor_offset: None,
                items: self.render_drawer_items(),
                footer_hint: "Enter apply or create   Esc close   l live".into(),
                open_step: self.drawer_open_step,
            },
            DrawerKind::History => DrawerState {
                title: "Session History".into(),
                subtitle: "Load a prior session transcript into the center pane.".into(),
                cursor_offset: None,
                items: self.render_drawer_items(),
                footer_hint: "Enter load session   / search   Esc close   l live".into(),
                open_step: self.drawer_open_step,
            },
        }
    }

    fn render_drawer_items(&self) -> Vec<DrawerItem> {
        self.drawer_entries()
            .into_iter()
            .enumerate()
            .map(|(index, entry)| DrawerItem {
                label: entry.label,
                detail: entry.detail,
                selected: index == self.drawer_index,
            })
            .collect()
    }

    fn render_preset_lines(&self) -> Vec<String> {
        let default_setup = default_setup(&self.setup_options);
        let mut rows = Vec::new();
        if let Some(setup) = default_setup.as_ref() {
            if self.synthetic_default_preset_entry().is_some() {
                rows.push((
                    default_setup_entry_id().to_string(),
                    "Default setup".to_string(),
                    setup.clone(),
                    true,
                ));
            }
        }
        rows.extend(self.ordered_saved_presets().into_iter().map(|preset| {
            (
                preset.id.clone(),
                preset.name.clone(),
                preset.setup.clone(),
                self.status.default_session_preset.as_deref() == Some(preset.id.as_str()),
            )
        }));

        if rows.is_empty() {
            return vec![
                "No saved presets yet".into(),
                "Press `p`, then choose `Create new preset`.".into(),
                "You can still use `a` or `A` for the quick-save shortcuts.".into(),
            ];
        }

        rows.into_iter()
            .take(6)
            .map(|(preset_id, preset_name, preset_setup, is_default)| {
                let marker = if self.current_preset_id.as_deref() == Some(preset_id.as_str())
                    || (preset_id == default_setup_entry_id()
                        && default_setup
                            .as_ref()
                            .is_some_and(|setup| setup == &self.current_setup))
                {
                    "▶"
                } else if is_default {
                    "★"
                } else {
                    "·"
                };
                format!(
                    "{marker} {}  {}",
                    preset_name,
                    compact_setup(&self.setup_options, &preset_setup)
                )
            })
            .collect()
    }

    fn render_recent_session_lines(&self) -> Vec<String> {
        if self.recent_sessions.is_empty() {
            return vec!["No sessions yet".into()];
        }

        self.recent_sessions
            .iter()
            .take(8)
            .map(|session| {
                let marker = if self
                    .focused_session
                    .as_ref()
                    .map(|detail| detail.session.id == session.id)
                    .unwrap_or(false)
                {
                    "▶"
                } else if self.current_session_id() == Some(session.id) {
                    "●"
                } else {
                    "·"
                };
                format!(
                    "{marker} {} [{}]",
                    session.title,
                    status_compact(&session.status)
                )
            })
            .collect()
    }

    fn render_setup_lines(&self) -> Vec<String> {
        let mut lines = if let Some(post_processing) = self.status.post_processing.as_ref() {
            let mut lines = vec![
                "Post-processing is still running.".into(),
                "Next recording is unavailable until export finishes.".into(),
            ];
            if let Some(stage) = post_processing.stage.as_ref() {
                lines.push(format!(
                    "Current step: {} {}%",
                    finalization_stage_label(stage),
                    post_processing.percent.unwrap_or(0)
                ));
            } else {
                lines.push("Current step: waiting for saved-audio processing".into());
            }
            lines.push(String::new());
            lines
        } else {
            vec!["Armed for the next recording.".into()]
        };
        lines.extend([
            format!("Preset: {}", self.current_preset_label()),
            format!(
                "Transcription: {}",
                transcription_summary(
                    &self.setup_options,
                    &self.current_setup.transcription_profile_id
                )
            ),
            format!(
                "Summary: {}",
                self.current_setup
                    .summarization_profile_id
                    .as_ref()
                    .map(|selection_id| summarization_summary(&self.setup_options, selection_id))
                    .unwrap_or_else(|| "disabled (raw transcript only)".into())
            ),
            format!(
                "Speaker labels: {}",
                self.current_setup
                    .diarization_profile_id
                    .as_ref()
                    .map(|selection_id| diarization_summary(&self.setup_options, selection_id))
                    .unwrap_or_else(|| "disabled".into())
            ),
            format!(
                "Template: {}",
                template_label(&self.setup_options, &self.current_setup.template_id)
            ),
            format!(
                "Capture: system={} microphone={}",
                on_off(self.current_setup.capture.include_system_audio),
                on_off(self.current_setup.capture.include_microphone)
            ),
        ]);

        if self.is_live_recording() {
            lines.push(format!("Chk: {}", self.checkpoint_count));
        }

        if let Some(detail) = self
            .focused_session
            .as_ref()
            .or(self.active_session.as_ref())
        {
            lines.push(String::new());
            lines.push(format!("Status: {}", status_label(&detail.session.status)));
            lines.push(format!("Source: {}", source_label(&detail.session.source)));
        }

        lines
    }

    fn render_verification_lines(&self) -> Vec<String> {
        let probe = &self.setup_options.capture_probe;
        let mut lines = vec![format!(
            "Capture {} {} helper={}",
            if probe.supported && probe.helper_available {
                "OK"
            } else {
                "WARN"
            },
            probe.platform,
            if probe.helper_available {
                "ready"
            } else {
                "missing"
            }
        )];
        lines.push(format!(
            "System {} {}",
            capture_permission_tag(probe.system_audio_access),
            capture_permission_detail(probe.system_audio_access)
        ));
        lines.push(format!(
            "Microphone {} {}",
            capture_permission_tag(probe.microphone_access),
            capture_permission_detail(probe.microphone_access)
        ));
        lines.push(render_verification_line(
            "Tx",
            verification_for(
                &self.setup_options,
                SelectionKind::TranscriptionProfile,
                &self.current_setup.transcription_profile_id,
            ),
        ));
        if let Some(selection_id) = self.current_setup.summarization_profile_id.as_ref() {
            lines.push(render_verification_line(
                "Sum",
                verification_for(
                    &self.setup_options,
                    SelectionKind::SummarizationProfile,
                    selection_id,
                ),
            ));
        } else {
            lines.push("Sum OK   disabled (raw transcript only)".into());
        }
        if let Some(selection_id) = self.current_setup.diarization_profile_id.as_ref() {
            lines.push(render_verification_line(
                "Dia",
                verification_for(
                    &self.setup_options,
                    SelectionKind::DiarizationProfile,
                    selection_id,
                ),
            ));
        } else {
            lines.push("Dia OK   disabled".into());
        }
        lines.push(render_verification_line(
            "Tpl",
            verification_for(
                &self.setup_options,
                SelectionKind::Template,
                &self.current_setup.template_id,
            ),
        ));
        lines
    }
}

async fn doctor(config_path: &Path) -> Result<()> {
    let report = collect_readiness_report(config_path).await?;
    print_readiness_report(&report);
    Ok(())
}

async fn connect_or_start_daemon(config_path: &Path) -> Result<(AppConfig, DaemonClient)> {
    connect_or_start_daemon_with(
        config_path,
        |path| async move { spawn_external_daemon(&path) },
    )
    .await
}

async fn connect_or_start_daemon_with<Starter, Fut>(
    config_path: &Path,
    starter: Starter,
) -> Result<(AppConfig, DaemonClient)>
where
    Starter: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<DaemonStartup>>,
{
    connect_or_start_daemon_with_timeout(config_path, starter, Duration::from_secs(5)).await
}

async fn connect_or_start_daemon_with_timeout<Starter, Fut>(
    config_path: &Path,
    starter: Starter,
    startup_timeout: Duration,
) -> Result<(AppConfig, DaemonClient)>
where
    Starter: FnOnce(PathBuf) -> Fut,
    Fut: std::future::Future<Output = Result<DaemonStartup>>,
{
    let config = AppConfig::load_from_path(config_path)
        .with_context(|| format!("failed to load {}", config_path.display()))?
        .apply_env_overrides();
    let socket_path = config.resolved_socket_path();

    match DaemonClient::connect(&socket_path).await {
        Ok(mut client) => {
            validate_daemon_connection(&mut client, &socket_path).await?;
            Ok((config, client))
        }
        Err(_) => {
            let startup = starter(config_path.to_path_buf()).await?;
            let deadline = Instant::now() + startup_timeout;

            loop {
                match DaemonClient::connect(&socket_path).await {
                    Ok(mut client) => {
                        validate_daemon_connection(&mut client, &socket_path).await?;
                        cleanup_daemon_startup_log(startup.stderr_log_path.as_deref());
                        return Ok((config, client));
                    }
                    Err(error) if Instant::now() < deadline => {
                        let _ = error;
                        sleep(Duration::from_millis(100)).await;
                    }
                    Err(error) => {
                        let stderr_snippet = startup
                            .stderr_log_path
                            .as_deref()
                            .and_then(read_daemon_startup_log);
                        cleanup_daemon_startup_log(startup.stderr_log_path.as_deref());

                        let mut message = format!(
                            "failed to connect to daemon at {} after startup: {error}",
                            socket_path.display()
                        );
                        if let Some(stderr_snippet) = stderr_snippet {
                            message.push_str("\ndaemon stderr:\n");
                            message.push_str(&stderr_snippet);
                        }
                        return Err(anyhow!("{message}"));
                    }
                }
            }
        }
    }
}

async fn validate_daemon_connection(client: &mut DaemonClient, socket_path: &Path) -> Result<()> {
    match client.send_request(DaemonRequest::GetStatus).await {
        Ok((response, _)) => {
            let _ = expect_status(response)?;
            Ok(())
        }
        Err(error) => {
            let message = error.to_string();
            if message.contains("protocol version mismatch") {
                return Err(anyhow!(stale_daemon_message(socket_path, &message)));
            }
            Err(error).with_context(|| {
                format!(
                    "failed to validate daemon connection at {}",
                    socket_path.display()
                )
            })
        }
    }
}

fn stale_daemon_message(socket_path: &Path, detail: &str) -> String {
    format!(
        "stale daemon detected at {}: {detail}\nstop the existing muesli-daemon process and relaunch Muesli",
        socket_path.display()
    )
}

#[derive(Debug, Default)]
struct DaemonStartup {
    stderr_log_path: Option<PathBuf>,
}

fn spawn_external_daemon(config_path: &Path) -> Result<DaemonStartup> {
    let daemon_binary = daemon_binary_path();
    spawn_external_daemon_with_binary(config_path, &daemon_binary)
}

fn spawn_external_daemon_with_binary(
    config_path: &Path,
    daemon_binary: &Path,
) -> Result<DaemonStartup> {
    let stderr_log_path =
        std::env::temp_dir().join(format!("muesli-daemon-startup-{}.log", Uuid::new_v4()));
    let stderr_log = std::fs::File::create(&stderr_log_path).with_context(|| {
        format!(
            "failed to create daemon stderr log {}",
            stderr_log_path.display()
        )
    })?;

    let spawn_result = ProcessCommand::new(daemon_binary)
        .arg("--config")
        .arg(config_path)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(stderr_log))
        .spawn();

    match spawn_result {
        Ok(_) => Ok(DaemonStartup {
            stderr_log_path: Some(stderr_log_path),
        }),
        Err(error) => {
            let _ = std::fs::remove_file(&stderr_log_path);
            Err(error).with_context(|| {
                format!("failed to start daemon binary {}", daemon_binary.display())
            })
        }
    }
}

fn daemon_binary_path() -> PathBuf {
    if let Some(path) = env::var_os("MUESLI_DAEMON_BIN") {
        return PathBuf::from(path);
    }

    if let Some(path) = env::var_os("MEETING_DAEMON_BIN") {
        return PathBuf::from(path);
    }

    if let Ok(current_exe) = env::current_exe() {
        if let Some(found) = daemon_binary_candidates(&current_exe)
            .into_iter()
            .find(|candidate| candidate.exists())
        {
            return found;
        }
    }

    PathBuf::from("muesli-daemon")
}

fn daemon_binary_candidates(current_exe: &Path) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(parent) = current_exe.parent() {
        candidates.push(parent.join("muesli-daemon"));
        if let Some(grandparent) = parent.parent() {
            candidates.push(grandparent.join("muesli-daemon"));
        }
    }
    candidates
}

fn read_daemon_startup_log(path: &Path) -> Option<String> {
    for _ in 0..20 {
        if let Ok(contents) = std::fs::read_to_string(path) {
            let mut lines = contents
                .lines()
                .map(str::trim_end)
                .filter(|line| !line.trim().is_empty())
                .collect::<Vec<_>>();
            if lines.is_empty() {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            if lines.len() > 20 {
                lines.drain(..lines.len() - 20);
            }
            return Some(lines.join("\n"));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

fn cleanup_daemon_startup_log(path: Option<&Path>) {
    if let Some(path) = path {
        let _ = std::fs::remove_file(path);
    }
}

async fn fetch_session_detail(
    client: &mut DaemonClient,
    session_id: Uuid,
) -> Result<SessionDetail> {
    expect_session_detail(
        client
            .send_request(DaemonRequest::GetSession { session_id })
            .await?
            .0,
    )
}

fn parse_datetime_arg(input: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(input)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| error.to_string())
}

fn initial_setup(options: &SetupOptions) -> (SessionSetup, Option<String>) {
    if let Some(setup) = options.last_used_setup.clone() {
        return (setup.clone(), matching_preset_id(options, &setup));
    }

    if let Some(preset_id) = options.defaults.default_session_preset.as_ref() {
        if let Some(preset) = options.session_presets.get(preset_id) {
            return (preset.setup.clone(), Some(preset_id.clone()));
        }
    }

    let defaults = SessionSetup {
        transcription_profile_id: options.defaults.default_transcription_profile.clone(),
        summarization_profile_id: options.defaults.default_summarization_profile.clone(),
        diarization_profile_id: options.defaults.default_diarization_profile.clone(),
        template_id: options.defaults.default_template.clone(),
        capture: CapturePlan::default(),
    };
    if matching_preset_id(options, &defaults).is_some()
        || options
            .transcription_profiles
            .contains_key(&defaults.transcription_profile_id)
    {
        let preset_id = matching_preset_id(options, &defaults);
        return (defaults, preset_id);
    }

    if let Some(setup) = options.recommended_local_setup.clone() {
        return (setup.clone(), matching_preset_id(options, &setup));
    }

    let fallback = SessionSetup {
        transcription_profile_id: options
            .transcription_profiles
            .keys()
            .next()
            .cloned()
            .unwrap_or_default(),
        summarization_profile_id: options.summarization_profiles.keys().next().cloned(),
        diarization_profile_id: options.diarization_profiles.keys().next().cloned(),
        template_id: options.templates.keys().next().cloned().unwrap_or_default(),
        capture: CapturePlan::default(),
    };
    let preset_id = matching_preset_id(options, &fallback);
    (fallback, preset_id)
}

fn matching_preset_id(options: &SetupOptions, setup: &SessionSetup) -> Option<String> {
    options
        .session_presets
        .iter()
        .find(|(_, preset)| preset.setup == *setup)
        .map(|(preset_id, _)| preset_id.clone())
}

fn default_setup(options: &SetupOptions) -> Option<SessionSetup> {
    if let Some(default_preset_id) = options.defaults.default_session_preset.as_ref() {
        return options
            .session_presets
            .get(default_preset_id)
            .map(|preset| preset.setup.clone());
    }

    if !options
        .transcription_profiles
        .contains_key(&options.defaults.default_transcription_profile)
        || !options
            .templates
            .contains_key(&options.defaults.default_template)
    {
        return None;
    }
    if options
        .defaults
        .default_summarization_profile
        .as_ref()
        .is_some_and(|selection_id| !options.summarization_profiles.contains_key(selection_id))
    {
        return None;
    }
    if options
        .defaults
        .default_diarization_profile
        .as_ref()
        .is_some_and(|selection_id| !options.diarization_profiles.contains_key(selection_id))
    {
        return None;
    }

    Some(SessionSetup {
        transcription_profile_id: options.defaults.default_transcription_profile.clone(),
        summarization_profile_id: options.defaults.default_summarization_profile.clone(),
        diarization_profile_id: options.defaults.default_diarization_profile.clone(),
        template_id: options.defaults.default_template.clone(),
        capture: CapturePlan::default(),
    })
}

fn current_setup_name(options: &SetupOptions, setup: &SessionSetup) -> String {
    format!(
        "{} + {}",
        transcription_summary(options, &setup.transcription_profile_id),
        setup
            .summarization_profile_id
            .as_ref()
            .map(|selection_id| summarization_summary(options, selection_id))
            .unwrap_or_else(|| "Transcript only".into())
    )
}

fn compact_setup(options: &SetupOptions, setup: &SessionSetup) -> String {
    format!(
        "{} / {} / {} / {} / sys:{} mic:{}",
        transcription_summary(options, &setup.transcription_profile_id),
        setup
            .summarization_profile_id
            .as_ref()
            .map(|selection_id| summarization_summary(options, selection_id))
            .unwrap_or_else(|| "Transcript only".into()),
        setup
            .diarization_profile_id
            .as_ref()
            .map(|selection_id| diarization_summary(options, selection_id))
            .unwrap_or_else(|| "Speaker labels off".into()),
        template_label(options, &setup.template_id),
        on_off(setup.capture.include_system_audio),
        on_off(setup.capture.include_microphone),
    )
}

fn describe_setup(options: &SetupOptions, setup: &SessionSetup) -> String {
    format!(
        "Transcription={}  Summary={}  Speaker labels={}  Notes={}  System={}  Mic={}",
        transcription_summary(options, &setup.transcription_profile_id),
        setup
            .summarization_profile_id
            .as_ref()
            .map(|selection_id| summarization_summary(options, selection_id))
            .unwrap_or_else(|| "disabled (raw transcript only)".into()),
        setup
            .diarization_profile_id
            .as_ref()
            .map(|selection_id| diarization_summary(options, selection_id))
            .unwrap_or_else(|| "disabled".into()),
        template_label(options, &setup.template_id),
        on_off(setup.capture.include_system_audio),
        on_off(setup.capture.include_microphone),
    )
}

fn capture_system_toggle_id() -> &'static str {
    "__capture_system_audio__"
}

fn capture_microphone_toggle_id() -> &'static str {
    "__capture_microphone__"
}

fn default_setup_entry_id() -> &'static str {
    "__default_setup__"
}

fn create_preset_entry_id() -> &'static str {
    "__create_preset__"
}

fn create_template_entry_id() -> &'static str {
    "__create_template__"
}

fn is_non_saved_preset_entry(entry_id: &str) -> bool {
    entry_id == capture_system_toggle_id()
        || entry_id == capture_microphone_toggle_id()
        || entry_id == create_preset_entry_id()
        || entry_id == default_setup_entry_id()
}

fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

fn template_label(options: &SetupOptions, template_id: &str) -> String {
    options
        .templates
        .get(template_id)
        .map(|template| template.name.clone())
        .unwrap_or_else(|| template_id.to_string())
}

fn summarize_template_for_drawer(template: &SummaryTemplate) -> String {
    let compact = template
        .output_instructions
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    if compact.chars().count() > 54 {
        format!("{}...", compact.chars().take(51).collect::<String>())
    } else {
        compact
    }
}

fn describe_provider_selection(selection: &ProviderSelection) -> String {
    format!(
        "{} / {}",
        provider_kind_label(&selection.provider),
        selection.model
    )
}

fn transcription_summary(options: &SetupOptions, selection_id: &str) -> String {
    options
        .transcription_profiles
        .get(selection_id)
        .map(transcription_profile_name)
        .unwrap_or_else(|| selection_id.to_string())
}

fn summarization_summary(options: &SetupOptions, selection_id: &str) -> String {
    options
        .summarization_profiles
        .get(selection_id)
        .map(summarization_profile_name)
        .unwrap_or_else(|| selection_id.to_string())
}

fn diarization_summary(options: &SetupOptions, selection_id: &str) -> String {
    options
        .diarization_profiles
        .get(selection_id)
        .map(diarization_profile_name)
        .unwrap_or_else(|| selection_id.to_string())
}

fn whisper_model_name(model: &str) -> String {
    if model.contains("large-v3-turbo") {
        "Whisper Large v3 Turbo".into()
    } else if model.contains("large-v3") {
        "Whisper Large v3".into()
    } else {
        format!("Whisper ({model})")
    }
}

fn transcription_profile_name(selection: &ProviderSelection) -> String {
    match selection.provider {
        ProviderKind::WhisperCpp => whisper_model_name(&selection.model),
        ProviderKind::Nemo => "Parakeet NeMo".into(),
        _ => describe_provider_selection(selection),
    }
}

fn transcription_profile_detail(selection: &ProviderSelection) -> String {
    match selection.provider {
        ProviderKind::WhisperCpp => format!(
            "Local whisper.cpp transcription with model `{}`",
            selection.model
        ),
        ProviderKind::Nemo => format!(
            "Local NVIDIA NeMo / Parakeet transcription with `{}`",
            selection.model
        ),
        _ => describe_provider_selection(selection),
    }
}

fn summarization_profile_name(selection: &ProviderSelection) -> String {
    match selection.provider {
        ProviderKind::Ollama => format!("Ollama (local) / {}", selection.model),
        ProviderKind::OpenAi => format!("OpenAI / {}", selection.model),
        ProviderKind::Google => format!("Google / Gemini / {}", selection.model),
        ProviderKind::Anthropic => format!("Anthropic / {}", selection.model),
        _ => describe_provider_selection(selection),
    }
}

fn summarization_profile_detail(selection: &ProviderSelection) -> String {
    match selection.provider {
        ProviderKind::Ollama => {
            format!(
                "Local model `{}` via Ollama; transcript stays on-device",
                selection.model
            )
        }
        ProviderKind::OpenAi | ProviderKind::Google | ProviderKind::Anthropic => {
            format!(
                "Cloud summary with {} / {}",
                provider_kind_label(&selection.provider),
                selection.model
            )
        }
        _ => describe_provider_selection(selection),
    }
}

fn diarization_profile_name(selection: &ProviderSelection) -> String {
    match selection.provider {
        ProviderKind::LocalSidecar => "Pyannote sidecar".into(),
        ProviderKind::Deepgram => "Deepgram".into(),
        _ => describe_provider_selection(selection),
    }
}

fn diarization_profile_detail(selection: &ProviderSelection) -> String {
    match selection.provider {
        ProviderKind::LocalSidecar => {
            format!("Local post-call speaker labels with {}", selection.model)
        }
        ProviderKind::Deepgram => {
            format!("Cloud speaker labels with deepgram / {}", selection.model)
        }
        _ => describe_provider_selection(selection),
    }
}

fn display_transcript_lines(detail: &SessionDetail) -> Vec<String> {
    if detail.transcript.is_empty() {
        return vec!["No transcript captured yet.".into()];
    }

    detail
        .transcript
        .iter()
        .rev()
        .take(14)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|event| {
            let prefix = if event.state == TranscriptState::Partial {
                "~"
            } else {
                ">"
            };
            let speaker = event.speaker_label.as_deref().unwrap_or("Speaker");
            format!("{prefix} {speaker}: {}", event.text)
        })
        .collect()
}

fn unique_preset_id(base: String, options: &SetupOptions) -> String {
    let base = if base.is_empty() {
        "session-preset".into()
    } else {
        base
    };
    if !options.session_presets.contains_key(&base) {
        return base;
    }

    let mut counter = 2u32;
    loop {
        let candidate = format!("{base}-{counter}");
        if !options.session_presets.contains_key(&candidate) {
            return candidate;
        }
        counter += 1;
    }
}

fn cycle_choice(options: &[String], current: &str, direction: isize) -> Option<String> {
    if options.is_empty() {
        return None;
    }
    let index = options
        .iter()
        .position(|option| option == current)
        .unwrap_or(0);
    let next = if direction >= 0 {
        (index + 1) % options.len()
    } else if index == 0 {
        options.len() - 1
    } else {
        index - 1
    };
    Some(options[next].clone())
}

fn verification_for<'a>(
    options: &'a SetupOptions,
    kind: SelectionKind,
    selection_id: &str,
) -> Option<&'a SelectionVerificationResult> {
    options
        .verification_results
        .iter()
        .find(|result| result.kind == kind && result.selection_id == selection_id)
}

fn render_verification_line(
    prefix: &str,
    verification: Option<&SelectionVerificationResult>,
) -> String {
    match verification {
        Some(result) if result.ok => format!("{prefix} OK   {}", result.detail),
        Some(result) => format!("{prefix} WARN {}", result.detail),
        None => format!("{prefix} WARN verification unavailable"),
    }
}

fn capture_permission_tag(state: CapturePermissionState) -> &'static str {
    match state {
        CapturePermissionState::Granted | CapturePermissionState::NotRequired => "OK",
        CapturePermissionState::Denied
        | CapturePermissionState::NotDetermined
        | CapturePermissionState::Unsupported => "WARN",
    }
}

fn capture_permission_detail(state: CapturePermissionState) -> &'static str {
    match state {
        CapturePermissionState::Granted => "granted",
        CapturePermissionState::Denied => "denied",
        CapturePermissionState::NotDetermined => "not determined",
        CapturePermissionState::NotRequired => "not required",
        CapturePermissionState::Unsupported => "unsupported",
    }
}

fn provider_kind_label(kind: &meeting_domain::ProviderKind) -> &'static str {
    match kind {
        meeting_domain::ProviderKind::OpenAi => "openai",
        meeting_domain::ProviderKind::Deepgram => "deepgram",
        meeting_domain::ProviderKind::Google => "google/gemini",
        meeting_domain::ProviderKind::Anthropic => "anthropic",
        meeting_domain::ProviderKind::Ollama => "ollama (local)",
        meeting_domain::ProviderKind::LocalSidecar => "pyannote sidecar",
        meeting_domain::ProviderKind::WhisperCpp => "whisper.cpp",
        meeting_domain::ProviderKind::Nemo => "nemo",
    }
}

fn shortcut_entries() -> Vec<DrawerEntry> {
    vec![
        ("r", "Start or stop the current live session"),
        (
            "p",
            "Open presets, capture-source controls, and the default setup",
        ),
        (
            "t",
            "Override only transcription; summary, notes, speaker labels, and capture stay armed",
        ),
        ("s", "Pick summary mode or provider"),
        ("d", "Pick speaker-label mode or provider"),
        ("m", "Pick the note template"),
        ("h", "Browse session history"),
        (
            "l",
            "Return to the live dashboard from history or any open drawer",
        ),
        ("/", "Search sessions"),
        ("?", "Show this help overlay"),
        ("F1", "Show this help overlay"),
        (
            "muesli setup",
            "Run from the shell to edit defaults, add more models, or seed another preset",
        ),
        ("Space", "Toggle the selected capture source inside presets"),
        ("Esc", "Close or cancel the current drawer"),
        ("Enter", "Confirm the highlighted selection"),
        ("q", "Quit the dashboard when no drawer is open"),
    ]
    .into_iter()
    .map(|(key, detail)| DrawerEntry {
        id: key.into(),
        label: key.into(),
        detail: detail.into(),
    })
    .collect()
}

fn format_session_summary(session: &SessionSummary) -> String {
    format!(
        "{} [{}] {} ({})",
        session.title,
        source_label(&session.source),
        status_compact(&session.status),
        session.profile_name
    )
}

fn print_session_detail(detail: &SessionDetail) {
    println!("Session Detail");
    println!("ID: {}", detail.session.id);
    println!("Title: {}", detail.session.title);
    println!("Status: {}", status_label(&detail.session.status));
    println!("Source: {}", source_label(&detail.session.source));
    println!("Note: {}", detail.note_path.display());
    println!("Transcript: {}", detail.transcript_path.display());
    if let Some(provenance) = detail.session.selection_provenance.as_ref() {
        println!(
            "Setup: tx={} sum={} dia={} tpl={}",
            provenance
                .transcription_profile_id
                .clone()
                .unwrap_or_else(|| "unknown".into()),
            provenance
                .summarization_profile_id
                .clone()
                .unwrap_or_else(|| "disabled".into()),
            provenance
                .diarization_profile_id
                .clone()
                .unwrap_or_else(|| "disabled".into()),
            provenance.template_id
        );
    }
    if let Some(audio_meter) = detail.audio_meter.as_ref() {
        println!(
            "Audio meter: system {:.0}% / mic {:.0}%",
            audio_meter.system_peak * 100.0,
            audio_meter.microphone_peak * 100.0
        );
    }
    println!("Transcript preview:");
    if detail.transcript.is_empty() {
        println!("- none");
    } else {
        for event in detail.transcript.iter().take(5) {
            let speaker = event.speaker_label.as_deref().unwrap_or("Unknown Speaker");
            println!("- {}: {}", speaker, event.text);
        }
    }
}

fn print_events(events: &[DaemonEvent]) {
    for event in events {
        match event {
            DaemonEvent::SessionStatusUpdated {
                session_id, status, ..
            } => println!("event: session {} -> {}", session_id, status_label(status)),
            DaemonEvent::CaptureStateChanged {
                session_id, state, ..
            } => println!("event: session {} capture {:?}", session_id, state),
            DaemonEvent::TranscriptDelta { session_id, events } => println!(
                "event: session {} transcript delta ({} events)",
                session_id,
                events.len()
            ),
            DaemonEvent::AudioLevel {
                session_id,
                system_peak,
                microphone_peak,
                ..
            } => println!(
                "event: session {} levels sys={:.0}% mic={:.0}%",
                session_id,
                system_peak * 100.0,
                microphone_peak * 100.0
            ),
            DaemonEvent::CheckpointPersisted {
                session_id,
                transcript_path,
            } => println!(
                "event: session {} checkpoint {}",
                session_id,
                transcript_path.display()
            ),
            DaemonEvent::FinalizationProgress {
                session_id,
                stage,
                percent,
            } => println!("event: session {} {:?} {}%", session_id, stage, percent),
            DaemonEvent::SelectionVerification { result } => println!(
                "event: selection {} {} ok={} ({})",
                selection_kind_label(result.kind.clone()),
                result.selection_id,
                result.ok,
                result.detail
            ),
            DaemonEvent::NoteExported {
                session_id,
                note_path,
            } => println!(
                "event: session {} note exported to {}",
                session_id,
                note_path.display()
            ),
            DaemonEvent::Failure {
                session_id,
                message,
            } => {
                if let Some(session_id) = session_id {
                    println!("event: session {} failed: {}", session_id, message);
                } else {
                    println!("event: failure: {}", message);
                }
            }
        }
    }
}

fn expect_status(response: DaemonResponse) -> Result<meeting_ipc::DaemonStatus> {
    match response {
        DaemonResponse::Status { status } => Ok(status),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn expect_setup_options(response: DaemonResponse) -> Result<SetupOptions> {
    match response {
        DaemonResponse::SetupOptions { options } => Ok(options),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn expect_config_reloaded(response: DaemonResponse) -> Result<()> {
    match response {
        DaemonResponse::ConfigReloaded => Ok(()),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn expect_sessions(response: DaemonResponse) -> Result<Vec<SessionSummary>> {
    match response {
        DaemonResponse::Sessions { sessions } => Ok(sessions),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn expect_session_detail(response: DaemonResponse) -> Result<SessionDetail> {
    match response {
        DaemonResponse::SessionDetail { detail } => Ok(detail),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

enum OperationKind {
    Import,
    Stop,
    Rerun,
}

fn expect_operation_result(
    response: DaemonResponse,
    kind: OperationKind,
) -> Result<meeting_ipc::OperationResult> {
    match (kind, response) {
        (OperationKind::Import, DaemonResponse::ImportResult { result }) => Ok(result),
        (OperationKind::Stop, DaemonResponse::StopSessionResult { result }) => Ok(result),
        (OperationKind::Rerun, DaemonResponse::RerunResult { result }) => Ok(result),
        (_, DaemonResponse::Error { message }) => Err(anyhow!(message)),
        (_, other) => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn expect_start_result(response: DaemonResponse) -> Result<StartSessionResult> {
    match response {
        DaemonResponse::StartSessionResult { result } => Ok(result),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

enum PresetMutationKind {
    Saved,
    Deleted,
}

fn expect_preset_mutation(
    response: DaemonResponse,
    kind: PresetMutationKind,
) -> Result<SessionPresetMutationResult> {
    match (kind, response) {
        (PresetMutationKind::Saved, DaemonResponse::SessionPresetSaved { result }) => Ok(result),
        (PresetMutationKind::Deleted, DaemonResponse::SessionPresetDeleted { result }) => {
            Ok(result)
        }
        (_, DaemonResponse::Error { message }) => Err(anyhow!(message)),
        (_, other) => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn expect_selection_verification(response: DaemonResponse) -> Result<SelectionVerificationResult> {
    match response {
        DaemonResponse::SelectionVerification { result } => Ok(result),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn selection_kind_label(kind: SelectionKind) -> &'static str {
    match kind {
        SelectionKind::TranscriptionProfile => "transcription-profile",
        SelectionKind::SummarizationProfile => "summarization-profile",
        SelectionKind::DiarizationProfile => "diarization-profile",
        SelectionKind::Template => "template",
        SelectionKind::SessionPreset => "session-preset",
    }
}

fn status_label(status: &SessionStatus) -> String {
    match status {
        SessionStatus::Draft => "draft".into(),
        SessionStatus::Recording => "recording".into(),
        SessionStatus::Captured => "captured".into(),
        SessionStatus::Finalizing => "finalizing".into(),
        SessionStatus::Finalized => "finalized".into(),
        SessionStatus::Failed(reason) => format!("failed: {reason}"),
    }
}

fn status_compact(status: &str) -> &str {
    status.split(':').next().unwrap_or(status)
}

fn source_label(source: &SessionSource) -> &'static str {
    match source {
        SessionSource::LiveCapture => "live-capture",
        SessionSource::ImportedTranscript => "imported-transcript",
        SessionSource::ImportedTranscriptWithAudio => "imported-transcript-with-audio",
    }
}

fn capture_state_label(state: &CaptureLifecycleState) -> &'static str {
    match state {
        CaptureLifecycleState::Starting => "arming",
        CaptureLifecycleState::Recording => "recording",
        CaptureLifecycleState::Stopping => "stopping",
        CaptureLifecycleState::Stopped => "stopped",
    }
}

fn session_elapsed_label(started_at: DateTime<Utc>, ended_at: Option<DateTime<Utc>>) -> String {
    let end = ended_at.unwrap_or_else(Utc::now);
    let elapsed = (end - started_at).max(chrono::Duration::zero());
    let total_seconds = elapsed.num_seconds();
    let hours = total_seconds / 3600;
    let minutes = (total_seconds % 3600) / 60;
    let seconds = total_seconds % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

fn local_live_transcript_enabled(selection: &ProviderSelection) -> bool {
    match selection.provider {
        ProviderKind::WhisperCpp | ProviderKind::Nemo => experimental_live_transcript_enabled(),
        _ => true,
    }
}

fn experimental_live_transcript_enabled() -> bool {
    env_flag("MUESLI_EXPERIMENTAL_LIVE_TRANSCRIPT")
}

fn env_flag(name: &str) -> bool {
    env::var(name)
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

fn single_line_message(message: &impl std::fmt::Display) -> String {
    message
        .to_string()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn post_processing_spinner(tick: u64) -> &'static str {
    const FRAMES: [&str; 4] = ["|", "/", "-", "\\"];
    FRAMES[tick as usize % FRAMES.len()]
}

fn post_processing_status_message(status: &meeting_ipc::PostProcessingStatus) -> String {
    match status.stage.as_ref() {
        Some(stage) => format!(
            "Post-processing: {} {}%",
            finalization_stage_label(stage),
            status.percent.unwrap_or(0)
        ),
        None => "Post-processing: waiting for saved-audio processing".into(),
    }
}

fn finalization_stage_label(stage: &meeting_ipc::FinalizationStage) -> &'static str {
    match stage {
        meeting_ipc::FinalizationStage::Importing => "importing",
        meeting_ipc::FinalizationStage::Transcribing => "transcribing",
        meeting_ipc::FinalizationStage::Diarizing => "diarizing",
        meeting_ipc::FinalizationStage::Summarizing => "summarizing",
        meeting_ipc::FinalizationStage::Exporting => "exporting",
    }
}

fn slugify(title: &str) -> String {
    let mut slug = String::new();
    let mut last_was_separator = true;

    for character in title.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
            last_was_separator = false;
        } else if !last_was_separator {
            slug.push('-');
            last_was_separator = true;
        }
    }

    while slug.ends_with('-') {
        slug.pop();
    }

    if slug.is_empty() {
        "session".into()
    } else {
        slug
    }
}

fn live_session_title_and_slug(started_at: DateTime<Utc>) -> (String, String) {
    let title = format!(
        "Live Session {}",
        started_at.with_timezone(&Local).format("%Y-%m-%d %H:%M")
    );
    let slug = slugify(&title);
    (title, slug)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_capture_core::{CapturePermissionState, CaptureProbe};
    use meeting_domain::{
        CredentialReference, MeetingSession, ProviderKind, ProviderProfile, SessionPreset,
        SummaryTemplate, TranscriptEvent, VerificationStatus,
    };
    use std::os::unix::fs::PermissionsExt;
    use tempfile::tempdir;

    fn write_test_config(temp_dir: &Path) -> PathBuf {
        let config_path = temp_dir.join("config.toml");
        let model_path = temp_dir.join("model.bin");
        let socket_path = temp_dir.join("daemon.sock");
        std::fs::write(&model_path, "stub").expect("model");
        std::fs::write(
            &config_path,
            format!(
                "output_root = \"{}\"\ndatabase_path = \".muesli/index.db\"\nsocket_path = \"{}\"\ndefault_transcription_profile = \"local-whisper\"\ndefault_summarization_profile = \"anthropic-summary\"\ndefault_template = \"default\"\n\n[transcription_profiles.local-whisper]\nprovider = \"whisper-cpp\"\nmodel = \"whisper-large-v3-turbo\"\ncredential = \"not-required\"\n\n[transcription_profiles.local-whisper.runtime]\ncommand = \"/usr/local/bin/whisper-cli\"\nmodel_path = \"{}\"\n\n[summarization_profiles.anthropic-summary]\nprovider = \"anthropic\"\nmodel = \"claude-3-7-sonnet-latest\"\n\n[summarization_profiles.anthropic-summary.credential.environment]\nvariable = \"ANTHROPIC_API_KEY\"\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
                temp_dir.join("output").display(),
                socket_path.display(),
                model_path.display()
            ),
        )
        .expect("config");
        config_path
    }

    fn write_failing_daemon(temp_dir: &Path) -> PathBuf {
        let script_path = temp_dir.join("failing-daemon.sh");
        std::fs::write(
            &script_path,
            "#!/bin/sh\nset -eu\nprintf '%s\\n' 'fixture daemon startup failed' >&2\nexit 9\n",
        )
        .expect("script");
        let mut permissions = std::fs::metadata(&script_path)
            .expect("metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&script_path, permissions).expect("chmod");
        script_path
    }

    fn sample_provider_profile() -> ProviderProfile {
        ProviderProfile {
            name: "local-whisper + openai-summary".into(),
            transcription: ProviderSelection {
                provider: ProviderKind::WhisperCpp,
                model: "whisper-large-v3-turbo".into(),
                credential: CredentialReference::NotRequired,
                language: None,
                runtime: None,
            },
            diarization: None,
            summarization: Some(ProviderSelection {
                provider: ProviderKind::OpenAi,
                model: "gpt-5-mini".into(),
                credential: CredentialReference::Environment {
                    variable: "OPENAI_API_KEY".into(),
                },
                language: None,
                runtime: None,
            }),
            template: SummaryTemplate {
                id: "default".into(),
                name: "Default".into(),
                system_prompt: "Summarize faithfully.".into(),
                output_instructions: "Return summary.".into(),
            },
            verification: VerificationStatus::Unchecked,
        }
    }

    fn sample_capture_probe() -> CaptureProbe {
        CaptureProbe {
            backend_id: "macos".into(),
            platform: "macOS".into(),
            helper_binary_name: "muesli-capture-macos-helper".into(),
            supported: true,
            helper_available: true,
            live_capture: true,
            transport: CaptureTransport::ArtifactBacked,
            supports_system_audio: true,
            supports_microphone: true,
            system_audio_access: CapturePermissionState::Granted,
            microphone_access: CapturePermissionState::Granted,
            detail: "capture ready".into(),
        }
    }

    fn sample_setup_options() -> SetupOptions {
        SetupOptions {
            transcription_profiles: std::collections::BTreeMap::from([(
                "local-whisper".into(),
                ProviderSelection {
                    provider: ProviderKind::WhisperCpp,
                    model: "whisper-large-v3-turbo".into(),
                    credential: CredentialReference::NotRequired,
                    language: None,
                    runtime: None,
                },
            )]),
            summarization_profiles: std::collections::BTreeMap::from([(
                "openai-summary".into(),
                ProviderSelection {
                    provider: ProviderKind::OpenAi,
                    model: "gpt-5-mini".into(),
                    credential: CredentialReference::Environment {
                        variable: "OPENAI_API_KEY".into(),
                    },
                    language: None,
                    runtime: None,
                },
            )]),
            diarization_profiles: std::collections::BTreeMap::new(),
            templates: std::collections::BTreeMap::from([(
                "default".into(),
                SummaryTemplate {
                    id: "default".into(),
                    name: "Default".into(),
                    system_prompt: "Summarize faithfully.".into(),
                    output_instructions: "Return summary.".into(),
                },
            )]),
            session_presets: std::collections::BTreeMap::from([(
                "team-sync".into(),
                SessionPreset {
                    id: "team-sync".into(),
                    name: "Team Sync".into(),
                    setup: SessionSetup {
                        transcription_profile_id: "local-whisper".into(),
                        summarization_profile_id: None,
                        diarization_profile_id: None,
                        template_id: "default".into(),
                        capture: CapturePlan::default(),
                    },
                },
            )]),
            defaults: meeting_ipc::SetupDefaults {
                default_transcription_profile: "local-whisper".into(),
                default_summarization_profile: Some("openai-summary".into()),
                default_diarization_profile: None,
                default_template: "default".into(),
                default_session_preset: None,
            },
            last_used_setup: None,
            recommended_local_setup: None,
            capture_probe: sample_capture_probe(),
            verification_results: Vec::new(),
        }
    }

    fn sample_dashboard_app() -> DashboardApp {
        let setup_options = sample_setup_options();
        let current_setup = default_setup(&setup_options).expect("default setup");
        DashboardApp {
            config_path: PathBuf::from("/tmp/config.toml"),
            status: meeting_ipc::DaemonStatus {
                config_path: PathBuf::from("/tmp/config.toml"),
                socket_path: PathBuf::from("/tmp/socket.sock"),
                busy: false,
                active_session_id: None,
                post_processing: None,
                transcription_profile_ids: vec!["local-whisper".into()],
                summarization_profile_ids: vec!["openai-summary".into()],
                diarization_profile_ids: Vec::new(),
                template_ids: vec!["default".into()],
                default_session_preset: None,
            },
            current_setup: current_setup.clone(),
            current_preset_id: None,
            active_session_id: None,
            active_session: None,
            focused_session: None,
            recent_sessions: Vec::new(),
            drawer: None,
            drawer_index: 0,
            drawer_open_step: 0,
            preset_builder_setup: current_setup.clone(),
            preset_builder_name: current_setup_name(&setup_options, &current_setup),
            preset_builder_make_default: false,
            search_query: String::new(),
            save_preset_name: String::new(),
            save_make_default: false,
            status_message: "Ready".into(),
            pulse_on: false,
            capture_state: None,
            checkpoint_count: 0,
            last_checkpoint_path: None,
            finalization_stage: None,
            finalization_percent: None,
            latest_issue: None,
            pending_stop: None,
            pending_action: None,
            tick_count: 0,
            setup_options,
        }
    }

    #[test]
    fn initial_setup_prefers_last_used_setup() {
        let setup = SessionSetup {
            transcription_profile_id: "local-whisper".into(),
            summarization_profile_id: Some("openai-summary".into()),
            diarization_profile_id: None,
            template_id: "default".into(),
            capture: CapturePlan::default(),
        };
        let options = SetupOptions {
            transcription_profiles: std::collections::BTreeMap::new(),
            summarization_profiles: std::collections::BTreeMap::new(),
            diarization_profiles: std::collections::BTreeMap::new(),
            templates: std::collections::BTreeMap::new(),
            session_presets: std::collections::BTreeMap::new(),
            defaults: meeting_ipc::SetupDefaults {
                default_transcription_profile: "fallback-tx".into(),
                default_summarization_profile: Some("fallback-sum".into()),
                default_diarization_profile: None,
                default_template: "fallback-template".into(),
                default_session_preset: None,
            },
            last_used_setup: Some(setup.clone()),
            recommended_local_setup: None,
            capture_probe: CaptureProbe {
                backend_id: "macos".into(),
                platform: "macOS".into(),
                helper_binary_name: "muesli-capture-macos-helper".into(),
                supported: true,
                helper_available: true,
                live_capture: true,
                transport: CaptureTransport::ArtifactBacked,
                supports_system_audio: true,
                supports_microphone: true,
                system_audio_access: CapturePermissionState::Granted,
                microphone_access: CapturePermissionState::Granted,
                detail: "capture ready".into(),
            },
            verification_results: Vec::new(),
        };

        let (selected, preset_id) = initial_setup(&options);
        assert_eq!(selected, setup);
        assert!(preset_id.is_none());
    }

    #[test]
    fn describe_setup_marks_disabled_summary_clearly() {
        let setup = SessionSetup {
            transcription_profile_id: "local-whisper".into(),
            summarization_profile_id: None,
            diarization_profile_id: None,
            template_id: "default".into(),
            capture: CapturePlan::default(),
        };
        let options = SetupOptions {
            transcription_profiles: std::collections::BTreeMap::from([(
                "local-whisper".into(),
                ProviderSelection {
                    provider: ProviderKind::WhisperCpp,
                    model: "whisper-large-v3-turbo".into(),
                    credential: CredentialReference::NotRequired,
                    language: None,
                    runtime: None,
                },
            )]),
            summarization_profiles: std::collections::BTreeMap::new(),
            diarization_profiles: std::collections::BTreeMap::new(),
            templates: std::collections::BTreeMap::new(),
            session_presets: std::collections::BTreeMap::new(),
            defaults: meeting_ipc::SetupDefaults {
                default_transcription_profile: "local-whisper".into(),
                default_summarization_profile: None,
                default_diarization_profile: None,
                default_template: "default".into(),
                default_session_preset: None,
            },
            last_used_setup: None,
            recommended_local_setup: None,
            capture_probe: CaptureProbe {
                backend_id: "macos".into(),
                platform: "macOS".into(),
                helper_binary_name: "muesli-capture-macos-helper".into(),
                supported: true,
                helper_available: true,
                live_capture: true,
                transport: CaptureTransport::ArtifactBacked,
                supports_system_audio: true,
                supports_microphone: true,
                system_audio_access: CapturePermissionState::Granted,
                microphone_access: CapturePermissionState::Granted,
                detail: "capture ready".into(),
            },
            verification_results: Vec::new(),
        };

        let description = describe_setup(&options, &setup);
        assert!(description.contains("disabled (raw transcript only)"));
        assert!(description.contains("Whisper Large v3 Turbo"));
    }

    #[test]
    fn shortcut_entries_include_f1_help() {
        let entries = shortcut_entries();
        assert!(entries.iter().any(|entry| entry.id == "F1"));
    }

    #[test]
    fn shortcut_entries_include_setup_guidance() {
        let entries = shortcut_entries();
        assert!(entries.iter().any(|entry| entry.id == "muesli setup"));
    }

    #[test]
    fn slugify_keeps_ascii_kebab_case() {
        assert_eq!(slugify("Weekly Sync / March"), "weekly-sync-march");
        assert_eq!(slugify("   "), "session");
    }

    #[test]
    fn live_session_title_and_slug_follow_local_time() {
        let started_at = Utc
            .with_ymd_and_hms(2026, 3, 19, 23, 42, 0)
            .single()
            .expect("time");
        let (title, slug) = live_session_title_and_slug(started_at);
        let expected_title = format!(
            "Live Session {}",
            started_at.with_timezone(&Local).format("%Y-%m-%d %H:%M")
        );

        assert_eq!(title, expected_title);
        assert_eq!(slug, slugify(&expected_title));
    }

    #[test]
    fn display_transcript_lines_marks_partial_rows() {
        let detail = SessionDetail {
            session: MeetingSession::new(
                "Weekly Sync",
                "weekly-sync",
                Utc::now(),
                "",
                sample_provider_profile(),
            ),
            transcript: vec![TranscriptEvent {
                utterance_id: "utt-1".into(),
                start_ms: 0,
                end_ms: 100,
                text: "still streaming".into(),
                speaker_label: Some("Alex".into()),
                confidence: Some(0.5),
                source: meeting_domain::TranscriptSource::Live,
                state: TranscriptState::Partial,
            }],
            note_path: PathBuf::from("/tmp/note.md"),
            transcript_path: PathBuf::from("/tmp/transcript.jsonl"),
            audio_meter: None,
        };

        let rendered = display_transcript_lines(&detail);
        assert!(rendered[0].starts_with("~ Alex:"));
    }

    #[test]
    fn preset_entries_include_synthetic_default_when_default_is_unsaved() {
        let app = sample_dashboard_app();
        let entries = app.preset_entries();
        assert_eq!(app.current_drawer_index(DrawerKind::Presets), 3);
        assert!(entries
            .iter()
            .any(|entry| entry.id == create_preset_entry_id()));
        assert!(entries
            .iter()
            .any(|entry| entry.id == default_setup_entry_id()));
    }

    #[test]
    fn template_entries_include_create_action_row() {
        let app = sample_dashboard_app();
        let entries = app.template_entries();
        assert_eq!(entries[0].id, create_template_entry_id());
        assert!(entries.iter().any(|entry| entry.id == "default"));
    }

    #[test]
    fn preset_builder_seeds_current_setup_for_editing() {
        let mut app = sample_dashboard_app();
        app.begin_preset_builder();
        let entries = app.preset_builder_entries();

        assert_eq!(app.drawer, Some(DrawerKind::PresetBuilder));
        assert_eq!(
            entries[0].label,
            "Preset name: Whisper Large v3 Turbo + OpenAI / gpt-5-mini"
        );
        assert!(entries.iter().any(|entry| entry
            .label
            .starts_with("Transcription: Whisper Large v3 Turbo")));
    }

    #[test]
    fn render_setup_lines_name_the_unsaved_default_setup() {
        let app = sample_dashboard_app();
        let lines = app.render_setup_lines();
        assert!(lines.iter().any(|line| line == "Preset: Default setup"));
    }

    #[test]
    fn transcription_drawer_mentions_setup_when_only_one_profile_exists() {
        let app = sample_dashboard_app();
        let drawer = app.render_drawer_state(DrawerKind::Transcription);
        assert!(drawer.subtitle.contains("muesli setup"));
        assert!(drawer.footer_hint.contains("muesli setup"));
    }

    #[test]
    fn render_state_prefers_finalization_message_while_stopping() {
        let detail = SessionDetail {
            session: MeetingSession::new(
                "Weekly Sync",
                "weekly-sync",
                Utc::now(),
                "",
                sample_provider_profile(),
            ),
            transcript: Vec::new(),
            note_path: PathBuf::from("/tmp/note.md"),
            transcript_path: PathBuf::from("/tmp/transcript.jsonl"),
            audio_meter: None,
        };
        let session_id = detail.session.id;
        let current_setup = SessionSetup {
            transcription_profile_id: "local-whisper".into(),
            summarization_profile_id: None,
            diarization_profile_id: None,
            template_id: "default".into(),
            capture: CapturePlan::default(),
        };
        let app = DashboardApp {
            config_path: PathBuf::from("/tmp/config.toml"),
            status: meeting_ipc::DaemonStatus {
                config_path: PathBuf::from("/tmp/config.toml"),
                socket_path: PathBuf::from("/tmp/socket.sock"),
                busy: false,
                active_session_id: None,
                post_processing: Some(meeting_ipc::PostProcessingStatus {
                    session_id,
                    stage: Some(meeting_ipc::FinalizationStage::Summarizing),
                    percent: Some(92),
                }),
                transcription_profile_ids: Vec::new(),
                summarization_profile_ids: Vec::new(),
                diarization_profile_ids: Vec::new(),
                template_ids: Vec::new(),
                default_session_preset: None,
            },
            setup_options: SetupOptions {
                transcription_profiles: std::collections::BTreeMap::new(),
                summarization_profiles: std::collections::BTreeMap::new(),
                diarization_profiles: std::collections::BTreeMap::new(),
                templates: std::collections::BTreeMap::new(),
                session_presets: std::collections::BTreeMap::new(),
                defaults: meeting_ipc::SetupDefaults {
                    default_transcription_profile: "local-whisper".into(),
                    default_summarization_profile: None,
                    default_diarization_profile: None,
                    default_template: "default".into(),
                    default_session_preset: None,
                },
                last_used_setup: None,
                recommended_local_setup: None,
                capture_probe: CaptureProbe {
                    backend_id: "macos".into(),
                    platform: "macOS".into(),
                    helper_binary_name: "muesli-capture-macos-helper".into(),
                    supported: true,
                    helper_available: true,
                    live_capture: true,
                    transport: CaptureTransport::ArtifactBacked,
                    supports_system_audio: true,
                    supports_microphone: true,
                    system_audio_access: CapturePermissionState::Granted,
                    microphone_access: CapturePermissionState::Granted,
                    detail: "capture ready".into(),
                },
                verification_results: Vec::new(),
            },
            current_setup: current_setup.clone(),
            current_preset_id: None,
            active_session_id: Some(session_id),
            active_session: Some(detail),
            focused_session: None,
            recent_sessions: Vec::new(),
            drawer: None,
            drawer_index: 0,
            drawer_open_step: 0,
            preset_builder_setup: current_setup.clone(),
            preset_builder_name: "Whisper Large v3 Turbo + Transcript only".into(),
            preset_builder_make_default: false,
            search_query: String::new(),
            save_preset_name: String::new(),
            save_make_default: false,
            status_message: "Finalizing: summarizing 92%".into(),
            pulse_on: false,
            capture_state: Some(CaptureLifecycleState::Stopping),
            checkpoint_count: 0,
            last_checkpoint_path: None,
            finalization_stage: Some(meeting_ipc::FinalizationStage::Summarizing),
            finalization_percent: Some(92),
            latest_issue: None,
            pending_stop: None,
            pending_action: None,
            tick_count: 0,
        };

        assert_eq!(
            app.render_state().status_line,
            "Finalizing: summarizing 92%"
        );
        assert_eq!(
            app.render_state().panel_title,
            "Session Activity • Weekly Sync"
        );
        assert!(app.render_state().recording_badge.starts_with("POST"));
    }

    #[test]
    fn daemon_binary_candidates_include_packaged_bin_neighbor() {
        let candidates = daemon_binary_candidates(Path::new("/tmp/muesli/bin/muesli"));

        assert_eq!(
            candidates[0],
            PathBuf::from("/tmp/muesli/bin/muesli-daemon")
        );
        assert_eq!(candidates[1], PathBuf::from("/tmp/muesli/muesli-daemon"));
    }

    #[tokio::test]
    async fn startup_failure_surfaces_daemon_stderr() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_test_config(temp_dir.path());
        let daemon_binary = write_failing_daemon(temp_dir.path());

        let result = connect_or_start_daemon_with_timeout(
            &config_path,
            |path| async move { spawn_external_daemon_with_binary(&path, &daemon_binary) },
            Duration::from_millis(200),
        )
        .await;

        let error = result.expect_err("startup should fail");
        let message = error.to_string();
        assert!(message.contains("failed to connect to daemon"));
        assert!(message.contains("daemon stderr:"));
        assert!(message.contains("fixture daemon startup failed"));
    }

    #[test]
    fn stale_daemon_message_mentions_restart_steps() {
        let message = stale_daemon_message(
            Path::new("/tmp/muesli.sock"),
            "protocol version mismatch with daemon: expected 5, received 4",
        );

        assert!(message.contains("stale daemon detected at /tmp/muesli.sock"));
        assert!(message.contains("protocol version mismatch"));
        assert!(message.contains("stop the existing muesli-daemon process"));
    }

    #[tokio::test]
    async fn preset_builder_allows_typing_j_k_q_and_spaces_in_name() {
        let temp_dir = tempdir().expect("tempdir");
        let socket_path = temp_dir.path().join("dummy.sock");
        let _listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let mut client = DaemonClient::connect(&socket_path).await.expect("client");

        let mut app = sample_dashboard_app();
        app.begin_preset_builder();
        app.preset_builder_name.clear();

        for ch in ['j', 'k', ' ', 'q', 'u', 'i', 'c', 'k'] {
            let should_quit = app
                .handle_key(
                    KeyEvent::new(KeyCode::Char(ch), crossterm::event::KeyModifiers::NONE),
                    &mut client,
                )
                .await
                .expect("key should succeed");
            assert!(!should_quit);
        }

        assert_eq!(app.drawer, Some(DrawerKind::PresetBuilder));
        assert_eq!(app.drawer_index, 0);
        assert_eq!(app.preset_builder_name, "jk quick");

        // Moving down and using j/k on non-name rows still navigates.
        app.handle_key(
            KeyEvent::new(KeyCode::Down, crossterm::event::KeyModifiers::NONE),
            &mut client,
        )
        .await
        .expect("down");
        assert_eq!(app.drawer_index, 1);
        app.handle_key(
            KeyEvent::new(KeyCode::Char('j'), crossterm::event::KeyModifiers::NONE),
            &mut client,
        )
        .await
        .expect("j");
        assert_eq!(app.drawer_index, 2);
        app.handle_key(
            KeyEvent::new(KeyCode::Char('k'), crossterm::event::KeyModifiers::NONE),
            &mut client,
        )
        .await
        .expect("k");
        assert_eq!(app.drawer_index, 1);
    }

    #[tokio::test]
    async fn search_drawer_accepts_q_j_k_in_query_without_quitting() {
        let temp_dir = tempdir().expect("tempdir");
        let socket_path = temp_dir.path().join("dummy.sock");
        let _listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let mut client = DaemonClient::connect(&socket_path).await.expect("client");

        let mut app = sample_dashboard_app();
        app.open_drawer(DrawerKind::Search);

        for ch in ['q', '2', ' ', 'j', 'a', 'k', 'e'] {
            let should_quit = app
                .handle_key(
                    KeyEvent::new(KeyCode::Char(ch), crossterm::event::KeyModifiers::NONE),
                    &mut client,
                )
                .await
                .expect("key should succeed");
            assert!(!should_quit);
        }

        assert_eq!(app.drawer, Some(DrawerKind::Search));
        assert_eq!(app.search_query, "q2 jake");
    }

    #[tokio::test]
    async fn deleting_or_defaulting_non_saved_preset_rows_reports_status_without_error() {
        let temp_dir = tempdir().expect("tempdir");
        let socket_path = temp_dir.path().join("dummy.sock");
        let _listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let mut client = DaemonClient::connect(&socket_path).await.expect("client");

        let mut app = sample_dashboard_app();
        app.open_drawer(DrawerKind::Presets);
        for index in 0..=3 {
            app.drawer_index = index;
            app.delete_selected_preset(&mut client)
                .await
                .expect("non-saved preset delete should not error");
            assert_eq!(app.status_message, "Only saved presets can be deleted.");

            app.mark_selected_preset_default(&mut client)
                .await
                .expect("non-saved preset default should not error");
            assert_eq!(
                app.status_message,
                "Only saved presets can be marked default."
            );
        }
    }

    #[tokio::test]
    async fn ctrl_c_quits_from_text_drawers_and_f1_opens_shortcuts() {
        let temp_dir = tempdir().expect("tempdir");
        let socket_path = temp_dir.path().join("dummy.sock");
        let _listener = tokio::net::UnixListener::bind(&socket_path).expect("listener");
        let mut client = DaemonClient::connect(&socket_path).await.expect("client");

        let mut app = sample_dashboard_app();
        app.open_drawer(DrawerKind::Search);
        let should_quit = app
            .handle_key(
                KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE),
                &mut client,
            )
            .await
            .expect("f1");
        assert!(!should_quit);
        assert_eq!(app.drawer, Some(DrawerKind::Shortcuts));

        app.begin_save_preset(false);
        app.save_preset_name.clear();
        let should_quit = app
            .handle_key(
                KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
                &mut client,
            )
            .await
            .expect("ctrl+a");
        assert!(!should_quit);
        assert!(app.save_preset_name.is_empty());

        let should_quit = app
            .handle_key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &mut client,
            )
            .await
            .expect("ctrl+c");
        assert!(should_quit);
    }

    #[test]
    fn capture_toggles_keep_at_least_one_source_enabled() {
        let mut app = sample_dashboard_app();
        app.open_drawer(DrawerKind::Presets);
        app.drawer_index = 0; // system audio
        app.toggle_selected_capture_source();
        assert!(!app.current_setup.capture.include_system_audio);
        assert!(app.current_setup.capture.include_microphone);

        app.drawer_index = 1; // microphone
        app.toggle_selected_capture_source();
        assert!(app.current_setup.capture.include_microphone);
        assert_eq!(
            app.status_message,
            "At least one capture source must stay enabled."
        );

        app.begin_preset_builder();
        app.preset_builder_setup.capture.include_system_audio = false;
        app.preset_builder_setup.capture.include_microphone = true;
        app.drawer_index = 7; // microphone row
        app.adjust_preset_builder_field(1);
        assert!(app.preset_builder_setup.capture.include_microphone);
        assert_eq!(
            app.status_message,
            "At least one capture source must stay enabled."
        );
    }

    #[tokio::test]
    async fn poll_pending_stop_surfaces_failed_session_instead_of_finalized() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_test_config(temp_dir.path());
        let service = muesli_daemon::DaemonService::from_config_path(&config_path).expect("svc");
        let socket_path = service.status_snapshot().await.socket_path;
        let server_task = tokio::spawn(service.serve());

        let mut client = loop {
            match DaemonClient::connect(&socket_path).await {
                Ok(client) => break client,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };

        let transcript_path = temp_dir.path().join("sample.srt");
        std::fs::write(
            &transcript_path,
            "1\n00:00:00,000 --> 00:00:01,000\nAlex: Hello\n",
        )
        .expect("srt");
        let (import_resp, _) = client
            .send_request(DaemonRequest::ImportSession {
                request: ImportSessionRequest {
                    title: "Failed Stop Target".into(),
                    slug: "failed-stop-target".into(),
                    started_at: Utc::now(),
                    transcript_path,
                    audio_path: None,
                    summarization_profile_id: None,
                    diarization_profile_id: None,
                    template_id: "default".into(),
                    output_root_override: None,
                },
            })
            .await
            .expect("import");
        let imported =
            expect_operation_result(import_resp, OperationKind::Import).expect("import result");

        let mut app = DashboardApp::bootstrap(&config_path, &mut client)
            .await
            .expect("bootstrap");
        let failed_result = meeting_ipc::OperationResult {
            session_id: imported.session_id,
            note_path: imported.note_path,
            status: SessionStatus::Failed("whisper crashed".into()),
        };
        app.pending_stop = Some(PendingStopRequest {
            task: tokio::spawn(async move { Ok(failed_result) }),
        });
        while !app
            .pending_stop
            .as_ref()
            .expect("pending")
            .task
            .is_finished()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        app.poll_pending_stop(&mut client)
            .await
            .expect("poll pending stop");
        let _ = client.send_request(DaemonRequest::Shutdown).await;
        let _ = server_task.await;

        assert_eq!(app.latest_issue.as_deref(), Some("whisper crashed"));
        assert_eq!(app.status_message, "Session failed: whisper crashed");
    }
}
