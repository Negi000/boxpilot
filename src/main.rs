mod doctor;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "boxpilot",
    version,
    about = "Rootless process supervisor & single-port reverse proxy for restricted Linux sandboxes and VPS"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect OS, cgroup v2 quotas, sandbox capabilities, and listening TCP ports
    Doctor {
        /// Output diagnostics as pretty JSON
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Doctor { json } => {
            let report = doctor::collect_report();
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", doctor::format_report(&report));
            }
        }
    }

    Ok(())
}
