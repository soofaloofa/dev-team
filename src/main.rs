#![allow(dead_code)] // modules expose library-style APIs beyond what the CLI uses today
mod agents;
mod backend;
mod cli;
mod config;
mod config_cmd;
mod config_layers;
mod context;
mod cron;
mod ctl;
mod engine;
mod mcp;
mod models;
mod ops;
mod paths;
mod store;
mod taskrunner;
mod tools;
mod types;
mod usage;

use clap::Parser;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("DEV_TEAM_LOG")
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    if let Err(e) = cli::run(cli::Cli::parse()).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
