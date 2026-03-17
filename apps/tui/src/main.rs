use clap::Parser;
use meeting_config::AppConfig;
use meeting_ipc::IpcConfig;

#[derive(Debug, Parser)]
#[command(name = "meeting-tui", about = "Terminal UI scaffold")]
struct Cli {
    #[arg(long)]
    doctor: bool,
}

fn main() -> anyhow::Result<()> {
    let _cli = Cli::parse();

    println!("meeting-tui foundation is wired.");
    println!(
        "default output root: {}",
        AppConfig::default_output_root().display()
    );
    println!(
        "default socket path: {}",
        IpcConfig::default().socket_path.display()
    );
    println!("interactive rendering scaffold lives in apps/tui/src/lib.rs");

    Ok(())
}
