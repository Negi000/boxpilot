mod cli;
mod config;
mod daemon;
mod doctor;
mod protocol;

use anyhow::Result;

fn main() -> Result<()> {
    cli::run_entrypoint()
}
