#![allow(dead_code)] // modules expose library-style APIs beyond what the CLI uses today
mod adaptive;
mod agent_spec;
mod agent_tools;
mod agents;
mod argv;
mod artifact_export;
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
mod cli_extra;
mod cmdbar;
mod computer_use;
mod config;
mod config_cmd;
mod config_layers;
mod config_registry;
mod connections;
mod connections_catalog;
mod connectors;
mod consolidate;
mod context;
mod crewcat;
mod crewlog_emit;
mod crewlog_proj;
mod crewlog_tools;
mod crews;
mod cron;
mod cron_probe;
mod ctl;
mod ctxfile;
mod decide_hooks;
mod decisions;
mod delivery;
mod deny_rules;
mod denyrules;
mod devfleet;
mod doctor_creds;
mod doctor_extra;
mod embeddings;
mod engine;
mod essential;
mod extension_cmd;
mod failures;
mod filemode;
mod files_cmd;
mod filesearch;
mod fleet;
mod forge;
mod gh_pr;
mod gitcoord;
mod governance;
mod gwctl;
mod heartbeat;
mod hookcfg;
mod hooks;
mod httpgw;
mod improve;
mod irq;
mod knowledge;
mod ledger_tools;
mod lesson_sweep;
mod lifecycle;
mod log_cmd;
mod maintenance;
mod mcp_admin;
mod mcp_apps;
mod mcp_client;
mod membackup;
mod memcfg;
mod memcli;
mod memlayers;
mod memrecall;
mod memverbs;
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
mod platform;
mod plugin_activate;
mod plugin_convert;
mod plugin_import;
mod plugins;
mod policy_dist;
mod radar;
mod redact;
mod remote;
mod repl_input;
mod runs;
mod runtime;
mod sandbox;
mod secrets;
mod service;
mod session_cmds;
mod session_search;
mod session_tools;
mod side;
mod spawn_opts;
mod steering;
mod steering_cmd;
mod storage_cmd;
mod store;
mod summary;
mod task_cmd;
mod task_refine;
mod taskq;
mod taskrunner;
mod tool_search;
mod toolinput;
mod tools;
mod trace;
mod trust;
mod types;
mod usage;
mod vecmem;
mod webtools;
mod work_ledger;
mod workflow_chat;
mod workflows;
mod worktree;

use clap::Parser;

#[tokio::main]
async fn main() {
    // Bash children of a member or channel session carry this variable. The CLI would reach every
    // tool the session's blocklist hides, so no copy, link, script or `cargo run` of it may work.
    if std::env::var("DEV_TEAM_BLOCKED_TOOLS").is_ok_and(|v| !v.trim().is_empty()) {
        eprintln!("dev-team: the command line is not available inside a member or channel session");
        std::process::exit(126);
    }
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("DEV_TEAM_LOG")
                .unwrap_or_else(|_| cli::verbosity_filter().into()),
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
