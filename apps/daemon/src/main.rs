use clap::{Parser, Subcommand};
use meeting_config::AppConfig;
use meeting_ipc::IpcConfig;

#[derive(Debug, Parser)]
#[command(
    name = "meeting-daemon",
    about = "Background orchestration process scaffold"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    Doctor,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();

    match cli.command.unwrap_or(Command::Doctor) {
        Command::Doctor => {
            println!("meeting-daemon foundation is wired.");
            println!(
                "default socket path: {}",
                IpcConfig::default().socket_path.display()
            );
            println!(
                "default output root: {}",
                AppConfig::default_output_root().display()
            );
        }
    }

    Ok(())
}
