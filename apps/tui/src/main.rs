use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use meeting_config::AppConfig;
use meeting_domain::SessionStatus;
use meeting_ipc::{
    DaemonClient, DaemonEvent, DaemonRequest, DaemonResponse, ImportSessionRequest,
    RerunSummaryRequest, SessionDetail, SessionSummary,
};
use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use tokio::time::{sleep, Duration, Instant};
use uuid::Uuid;

#[derive(Debug, Parser)]
#[command(
    name = "meeting-tui",
    about = "Artifact-first control plane for local meeting sessions"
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
        #[arg(long)]
        profile_name: Option<String>,
        #[arg(long)]
        template_id: Option<String>,
        #[arg(long)]
        output_root_override: Option<PathBuf>,
    },
    RerunSummary {
        #[arg(long)]
        session_id: Uuid,
        #[arg(long)]
        profile_name: Option<String>,
        #[arg(long)]
        template_id: Option<String>,
    },
    VerifyProfile {
        #[arg(long)]
        profile_name: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    run(Cli::parse()).await
}

async fn run(cli: Cli) -> Result<()> {
    let config_path = cli
        .config
        .unwrap_or_else(meeting_config::AppConfig::default_config_path);

    match cli.command.unwrap_or(Command::Dashboard) {
        Command::Doctor => doctor(&config_path),
        Command::Dashboard => {
            let (config, mut client) = connect_or_start_daemon(&config_path).await?;
            let status = expect_status(client.send_request(DaemonRequest::GetStatus).await?.0)?;
            let sessions =
                expect_sessions(client.send_request(DaemonRequest::ListSessions).await?.0)?;

            println!("Dashboard");
            println!("Config: {}", config_path.display());
            println!("Socket: {}", status.socket_path.display());
            println!("Busy: {}", status.busy);
            println!("Active profile: {}", config.active_profile);
            println!("Recent sessions:");
            if sessions.is_empty() {
                println!("- none");
            } else {
                for session in sessions.iter().take(5) {
                    println!("- {}", format_session_summary(session));
                }
            }
            Ok(())
        }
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
            profile_name,
            template_id,
            output_root_override,
        } => {
            let (config, mut client) = connect_or_start_daemon(&config_path).await?;
            let selected_profile = resolve_profile_name(&config, profile_name)?;
            let selected_template = resolve_template_id(&config, &selected_profile, template_id)?;
            let request = ImportSessionRequest {
                title: title.clone(),
                slug: slug.unwrap_or_else(|| slugify(&title)),
                started_at: started_at.unwrap_or_else(Utc::now),
                transcript_path,
                audio_path,
                profile_name: selected_profile,
                template_id: selected_template,
                output_root_override,
            };

            let (response, events) = client
                .send_request(DaemonRequest::ImportSession { request })
                .await?;
            print_events(&events);
            let result = expect_import_result(response)?;
            println!("Import complete");
            println!("Session: {}", result.session_id);
            println!("Status: {}", status_label(&result.status));
            println!("Note: {}", result.note_path.display());
            Ok(())
        }
        Command::RerunSummary {
            session_id,
            profile_name,
            template_id,
        } => {
            let (config, mut client) = connect_or_start_daemon(&config_path).await?;
            let selected_profile = resolve_profile_name(&config, profile_name)?;
            let selected_template = resolve_template_id(&config, &selected_profile, template_id)?;
            let request = RerunSummaryRequest {
                session_id,
                profile_name: selected_profile,
                template_id: selected_template,
            };

            let (response, events) = client
                .send_request(DaemonRequest::RerunSummary { request })
                .await?;
            print_events(&events);
            let result = expect_rerun_result(response)?;
            println!("Rerun complete");
            println!("Session: {}", result.session_id);
            println!("Status: {}", status_label(&result.status));
            println!("Note: {}", result.note_path.display());
            Ok(())
        }
        Command::VerifyProfile { profile_name } => {
            let (config, mut client) = connect_or_start_daemon(&config_path).await?;
            let selected_profile = resolve_profile_name(&config, profile_name)?;
            let (response, events) = client
                .send_request(DaemonRequest::VerifyProfile {
                    profile_name: selected_profile,
                })
                .await?;
            print_events(&events);
            let result = expect_profile_verification(response)?;
            println!("Profile verification");
            println!("Profile: {}", result.profile_name);
            println!("OK: {}", result.ok);
            println!("Detail: {}", result.detail);
            Ok(())
        }
    }
}

fn doctor(config_path: &Path) -> Result<()> {
    println!("meeting-tui phase 2 foundation is wired.");
    println!("config path: {}", config_path.display());
    println!(
        "default config path: {}",
        AppConfig::default_config_path().display()
    );

    if config_path.exists() {
        let config = AppConfig::load_from_path(config_path)
            .with_context(|| format!("failed to load {}", config_path.display()))?
            .apply_env_overrides();
        println!(
            "resolved socket path: {}",
            config.resolved_socket_path().display()
        );
        println!("resolved output root: {}", config.output_root.display());
        println!("active profile: {}", config.active_profile);
        println!("profiles: {}", config.profiles.len());
        println!("templates: {}", config.templates.len());
    } else {
        println!("config file does not exist yet.");
        println!("example config: examples/config.example.toml");
    }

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
    Fut: std::future::Future<Output = Result<()>>,
{
    let config = AppConfig::load_from_path(config_path)
        .with_context(|| format!("failed to load {}", config_path.display()))?
        .apply_env_overrides();
    let socket_path = config.resolved_socket_path();

    match DaemonClient::connect(&socket_path).await {
        Ok(client) => Ok((config, client)),
        Err(_) => {
            starter(config_path.to_path_buf()).await?;
            let deadline = Instant::now() + Duration::from_secs(5);

            loop {
                match DaemonClient::connect(&socket_path).await {
                    Ok(client) => return Ok((config, client)),
                    Err(error) if Instant::now() < deadline => {
                        let _ = error;
                        sleep(Duration::from_millis(100)).await;
                    }
                    Err(error) => {
                        return Err(anyhow!(
                            "failed to connect to daemon at {} after startup: {error}",
                            socket_path.display()
                        ));
                    }
                }
            }
        }
    }
}

fn spawn_external_daemon(config_path: &Path) -> Result<()> {
    let daemon_binary = daemon_binary_path();
    ProcessCommand::new(&daemon_binary)
        .arg("--config")
        .arg(config_path)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to start daemon binary {}", daemon_binary.display()))?;
    Ok(())
}

fn daemon_binary_path() -> PathBuf {
    if let Some(path) = env::var_os("MEETING_DAEMON_BIN") {
        return PathBuf::from(path);
    }

    if let Ok(current_exe) = env::current_exe() {
        let mut candidates = Vec::new();
        if let Some(parent) = current_exe.parent() {
            candidates.push(parent.join("meeting-daemon"));
            if let Some(grandparent) = parent.parent() {
                candidates.push(grandparent.join("meeting-daemon"));
            }
        }

        if let Some(found) = candidates.into_iter().find(|candidate| candidate.exists()) {
            return found;
        }
    }

    PathBuf::from("meeting-daemon")
}

fn parse_datetime_arg(input: &str) -> Result<DateTime<Utc>, String> {
    DateTime::parse_from_rfc3339(input)
        .map(|value| value.with_timezone(&Utc))
        .map_err(|error| error.to_string())
}

fn resolve_profile_name(config: &AppConfig, profile_name: Option<String>) -> Result<String> {
    let profile_name = profile_name.unwrap_or_else(|| config.active_profile.clone());
    if config.profiles.contains_key(&profile_name) {
        Ok(profile_name)
    } else {
        Err(anyhow!("unknown profile {profile_name}"))
    }
}

fn resolve_template_id(
    config: &AppConfig,
    profile_name: &str,
    template_id: Option<String>,
) -> Result<String> {
    if let Some(template_id) = template_id {
        if config.templates.contains_key(&template_id) {
            return Ok(template_id);
        }
        return Err(anyhow!("unknown template {template_id}"));
    }

    let profile = config
        .profiles
        .get(profile_name)
        .ok_or_else(|| anyhow!("unknown profile {profile_name}"))?;
    Ok(profile.template.id.clone())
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
            DaemonEvent::FinalizationProgress {
                session_id,
                stage,
                percent,
            } => println!("event: session {} {:?} {}%", session_id, stage, percent),
            DaemonEvent::ProfileVerification { result } => println!(
                "event: profile {} verification ok={} ({})",
                result.profile_name, result.ok, result.detail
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

fn expect_import_result(response: DaemonResponse) -> Result<meeting_ipc::OperationResult> {
    match response {
        DaemonResponse::ImportResult { result } => Ok(result),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn expect_rerun_result(response: DaemonResponse) -> Result<meeting_ipc::OperationResult> {
    match response {
        DaemonResponse::RerunResult { result } => Ok(result),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
    }
}

fn expect_profile_verification(
    response: DaemonResponse,
) -> Result<meeting_ipc::ProfileVerificationResult> {
    match response {
        DaemonResponse::ProfileVerification { result } => Ok(result),
        DaemonResponse::Error { message } => Err(anyhow!(message)),
        other => Err(anyhow!("unexpected response: {:?}", other)),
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

fn source_label(source: &meeting_domain::SessionSource) -> &'static str {
    match source {
        meeting_domain::SessionSource::LiveCapture => "live-capture",
        meeting_domain::SessionSource::ImportedTranscript => "imported-transcript",
        meeting_domain::SessionSource::ImportedTranscriptWithAudio => {
            "imported-transcript-with-audio"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meeting_daemon::DaemonService;
    use tempfile::tempdir;

    fn write_config(temp_dir: &Path) -> PathBuf {
        let config_path = temp_dir.join("config.toml");
        std::fs::write(
            &config_path,
            format!(
                "output_root = \"{}\"\ndatabase_path = \".oss-meeting-tui/index.db\"\nsocket_path = \".oss-meeting-tui/daemon.sock\"\nactive_profile = \"default\"\n\n[profiles.default]\nname = \"default\"\nverification = \"unchecked\"\n\n[profiles.default.transcription]\nprovider = \"open-ai\"\nmodel = \"gpt-4o-transcribe\"\n\n[profiles.default.transcription.credential]\nenvironment = {{ variable = \"OPENAI_API_KEY\" }}\n\n[profiles.default.summarization]\nprovider = \"open-ai\"\nmodel = \"gpt-5-mini\"\n\n[profiles.default.summarization.credential]\nenvironment = {{ variable = \"OPENAI_API_KEY\" }}\n\n[profiles.default.template]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n\n[templates.default]\nid = \"default\"\nname = \"Default\"\nsystem_prompt = \"Summarize faithfully.\"\noutput_instructions = \"Return summary, decisions, and action items.\"\n",
                temp_dir.join("output").display()
            ),
        )
        .expect("config");
        config_path
    }

    async fn start_in_process_daemon(config_path: &Path) -> Result<()> {
        let service = DaemonService::from_config_path(config_path)?;
        tokio::spawn(async move {
            let _ = service.serve().await;
        });
        Ok(())
    }

    #[tokio::test]
    async fn connect_or_start_helper_connects_after_startup() {
        let temp_dir = tempdir().expect("tempdir");
        let config_path = write_config(temp_dir.path());

        let (config, mut client) = connect_or_start_daemon_with(&config_path, |path| async move {
            start_in_process_daemon(&path).await
        })
        .await
        .expect("connects");

        let (response, _) = client
            .send_request(DaemonRequest::GetStatus)
            .await
            .expect("status request");
        let status = expect_status(response).expect("status response");

        assert_eq!(config.active_profile, "default");
        assert_eq!(status.config_path, config_path);
    }

    #[test]
    fn slugify_keeps_ascii_kebab_case() {
        assert_eq!(slugify("Weekly Sync / March"), "weekly-sync-march");
        assert_eq!(slugify("   "), "session");
    }
}
