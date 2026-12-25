mod cli;
mod config;
mod daemon;
mod doctor;
mod protocol;
mod proxy;
mod tunnel;

use anyhow::Result;

fn main() -> Result<()> {
    cli::run_entrypoint()
}
