#![allow(dead_code)] // modules expose library-style APIs beyond what the CLI uses today
mod adaptive;
mod agents;
mod argv;
mod audit_cmd;
mod backend;
mod chime;
mod cli;
mod config;
mod config_cmd;
mod config_layers;
mod connections;
mod consolidate;
mod context;
mod cron;
mod ctl;
mod engine;
mod extension_cmd;
mod filemode;
mod filesearch;
mod governance;
mod hooks;
mod ledger_tools;
mod lifecycle;
mod mcp;
mod mcp_client;
mod models;
mod onboarding_import;
mod ops;
mod paths;
mod plugin_import;
mod plugins;
mod redact;
mod runs;
mod runtime;
mod sandbox;
mod session_cmds;
mod session_search;
mod session_tools;
mod side;
mod steering;
mod storage_cmd;
mod store;
mod summary;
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
        .with_writer(redact::RedactingStderr)
        .init();
    // Data home 0700 on every start; narrow older leftovers in the background (best effort).
    let _ = filemode::ensure_home();
    std::thread::spawn(|| {
        filemode::sweep_home();
    });
    if let Err(e) = cli::run(cli::Cli::parse()).await {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}
