//! On-disk layout. Home = `$DEV_TEAM_HOME` or `~/.dev-team`.
use std::path::PathBuf;

pub fn home() -> PathBuf {
    if let Ok(p) = std::env::var("DEV_TEAM_HOME") {
        return PathBuf::from(p);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".dev-team")
}
pub fn config_file() -> PathBuf {
    home().join("config.toml")
}
pub fn sessions_dir() -> PathBuf {
    home().join("sessions")
} // <id>.jsonl + <id>.meta.json
pub fn memory_dir() -> PathBuf {
    home().join("memory")
} // memory.jsonl
pub fn lessons_file() -> PathBuf {
    home().join("lessons.jsonl")
}
pub fn agents_dir() -> PathBuf {
    home().join("agents")
} // <name>.json
pub fn skills_dir() -> PathBuf {
    home().join("skills")
} // <name>/SKILL.md
pub fn cron_file() -> PathBuf {
    home().join("cron.json")
}
pub fn tasks_dir() -> PathBuf {
    home().join("tasks")
} // <id>.json checkpoints
pub fn audit_log() -> PathBuf {
    home().join("audit.jsonl")
}
