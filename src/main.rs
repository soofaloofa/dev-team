#![allow(dead_code)] // modules expose library-style APIs beyond what the CLI uses today
mod adaptive;
mod agents;
mod argv;
mod artifact_tools;
mod artifacts;
mod audit_cmd;
mod autoskill;
mod backend;
mod browser;
mod builtin_skills;
mod channel;
mod chime;
mod cli;
mod computer_use;
mod config;
mod config_cmd;
mod config_layers;
mod connections;
mod connectors;
mod consolidate;
mod context;
mod crewlog_emit;
mod crewlog_proj;
mod crews;
mod cron;
mod ctl;
mod decisions;
mod deny_rules;
mod devfleet;
mod embeddings;
mod engine;
mod essential;
mod extension_cmd;
mod failures;
mod filemode;
mod filesearch;
mod fleet;
mod gh_pr;
mod gitcoord;
mod governance;
mod heartbeat;
mod hooks;
mod httpgw;
mod improve;
mod irq;
mod knowledge;
mod ledger_tools;
mod lesson_sweep;
mod lifecycle;
mod log_cmd;
mod mcp;
mod mcp_client;
mod memcfg;
mod memcli;
mod messaging;
mod metrics;
mod models;
mod monitor;
mod notify;
mod onboarding_import;
mod ops;
mod opsmc;
mod optimizer;
mod paths;
mod plugin_import;
mod plugins;
mod radar;
mod redact;
mod remote;
mod runs;
mod runtime;
mod sandbox;
mod service;
mod session_cmds;
mod session_search;
mod session_tools;
mod side;
mod steering;
mod storage_cmd;
mod store;
mod summary;
mod taskq;
mod taskrunner;
mod tools;
mod types;
mod usage;
mod vecmem;
mod workflows;
mod worktree;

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
