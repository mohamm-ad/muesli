use clap::{Parser, Subcommand};
use meeting_config::AppConfig;
use meeting_daemon::DaemonService;
use meeting_ipc::IpcConfig;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "meeting-daemon",
    about = "Background orchestration process scaffold"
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
    Serve,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let config_path = cli
        .config
        .unwrap_or_else(meeting_config::AppConfig::default_config_path);

    match cli.command.unwrap_or(Command::Doctor) {
        Command::Doctor => {
            println!("meeting-daemon foundation is wired.");
            println!("config path: {}", config_path.display());
            println!(
                "default socket path: {}",
                IpcConfig::default().socket_path.display()
            );
            println!(
                "default output root: {}",
                AppConfig::default_output_root().display()
            );
            if config_path.exists() {
                let service = DaemonService::from_config_path(&config_path)?;
                let probe = service.capture_probe_snapshot().await;
                println!(
                    "capture probe: platform={} supported={} helper_available={}",
                    probe.platform, probe.supported, probe.helper_available
                );
                println!(
                    "capture permissions: screen={:?} microphone={:?}",
                    probe.screen_capture_access, probe.microphone_access
                );
                println!("capture detail: {}", probe.detail);
            }
        }
        Command::Serve => {
            DaemonService::from_config_path(&config_path)?
                .serve()
                .await?;
        }
    }

    Ok(())
}
