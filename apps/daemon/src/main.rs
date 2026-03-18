use clap::{Parser, Subcommand};
use meeting_config::AppConfig;
use meeting_ipc::IpcConfig;
use meeting_provider_api::detect_secret_store;
use museli_daemon::DaemonService;
use std::path::PathBuf;

#[derive(Debug, Parser)]
#[command(
    name = "museli-daemon",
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
            println!("museli-daemon phase 5 orchestration is wired.");
            println!("config path: {}", config_path.display());
            println!(
                "default socket path: {}",
                IpcConfig::default().socket_path.display()
            );
            println!(
                "default output root: {}",
                AppConfig::default_output_root().display()
            );
            let secret_store = detect_secret_store();
            println!(
                "secret store: backend={:?} available={}",
                secret_store.backend, secret_store.available
            );
            println!("secret store detail: {}", secret_store.detail);
            if config_path.exists() {
                let service = DaemonService::from_config_path(&config_path)?;
                let probe = service.capture_probe_snapshot().await;
                println!(
                    "capture probe: platform={} supported={} helper_available={}",
                    probe.platform, probe.supported, probe.helper_available
                );
                println!(
                    "capture permissions: system-audio={:?} microphone={:?}",
                    probe.system_audio_access, probe.microphone_access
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
