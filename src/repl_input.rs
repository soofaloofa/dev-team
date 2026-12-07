//! Single owner of stdin for the interactive REPL.
//!
//! The chat loop must read lines while a turn runs (steer / queue / stop) and the approval prompt
//! needs a line too. Two blocking readers would race, so one thread reads stdin and routes each
//! line: to a waiting approval prompt first, otherwise to the REPL channel. Without a started hub
//! (headless, tests) [`prompt_line`] falls back to a one-off blocking read.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use tokio::sync::{mpsc, oneshot};

static ACTIVE: AtomicBool = AtomicBool::new(false);

fn taker() -> &'static Mutex<Option<oneshot::Sender<Option<String>>>> {
    static T: OnceLock<Mutex<Option<oneshot::Sender<Option<String>>>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(None))
}

/// Start the stdin reader thread (idempotent per process: a second call returns a closed channel).
pub fn start() -> mpsc::UnboundedReceiver<Option<String>> {
    let (tx, rx) = mpsc::unbounded_channel();
    if ACTIVE.swap(true, Ordering::SeqCst) {
        return rx;
    }
    std::thread::spawn(move || loop {
        let mut s = String::new();
        let line = match std::io::stdin().read_line(&mut s) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(s.trim_end_matches(['\n', '\r']).to_string()),
        };
        let eof = line.is_none();
        let waiting = taker().lock().ok().and_then(|mut t| t.take());
        match waiting {
            Some(w) => {
                let _ = w.send(line);
            }
            None => {
                if tx.send(line).is_err() {
                    break;
                }
            }
        }
        if eof {
            break;
        }
    });
    rx
}

/// Read one line for a prompt (approvals). `None` on EOF. Routed around the REPL channel when the
/// hub runs.
pub async fn prompt_line() -> Option<String> {
    if ACTIVE.load(Ordering::SeqCst) {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut t) = taker().lock() {
            *t = Some(tx);
        }
        return rx.await.ok().flatten();
    }
    tokio::task::spawn_blocking(|| {
        let mut s = String::new();
        match std::io::stdin().read_line(&mut s) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(s),
        }
    })
    .await
    .ok()
    .flatten()
}

/// How a line typed while a turn is running is handled.
#[derive(Debug, PartialEq, Eq)]
pub enum BusyInput {
    Steer(String),
    Queue(String),
    Stop,
    QueueList,
    /// A slash command other than the busy-time ones: run it as a command once the turn ends,
    /// never as a model prompt.
    Defer(String),
    Empty,
}

pub fn classify_busy(line: &str) -> BusyInput {
    let t = line.trim();
    if t.is_empty() {
        return BusyInput::Empty;
    }
    if let Some(r) = t.strip_prefix('!') {
        return BusyInput::Steer(r.trim().to_string());
    }
    if let Some(rest) = t.strip_prefix('/') {
        let (cmd, arg) = rest
            .split_once(char::is_whitespace)
            .map(|(c, a)| (c, a.trim()))
            .unwrap_or((rest, ""));
        match cmd {
            "stop" | "cancel" => return BusyInput::Stop,
            "steer" if !arg.is_empty() => return BusyInput::Steer(arg.into()),
            "queue" if arg.is_empty() => return BusyInput::QueueList,
            "queue" => return BusyInput::Queue(arg.into()),
            _ => return BusyInput::Defer(t.to_string()),
        }
    }
    BusyInput::Queue(t.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn busy_lines_classify() {
        assert_eq!(
            classify_busy("!use tabs"),
            BusyInput::Steer("use tabs".into())
        );
        assert_eq!(
            classify_busy("/steer go left"),
            BusyInput::Steer("go left".into())
        );
        assert_eq!(
            classify_busy("/queue later"),
            BusyInput::Queue("later".into())
        );
        assert_eq!(classify_busy("/queue"), BusyInput::QueueList);
        assert_eq!(classify_busy("/stop"), BusyInput::Stop);
        // Other slash commands wait for the turn to end and then run as commands.
        for c in ["/quit", "/memory x", "/sessions", "/usage", "/learn a b"] {
            assert_eq!(classify_busy(c), BusyInput::Defer(c.into()));
        }
        assert_eq!(classify_busy("/steer"), BusyInput::Defer("/steer".into()));
        assert_eq!(classify_busy("hello"), BusyInput::Queue("hello".into()));
        assert_eq!(classify_busy("  "), BusyInput::Empty);
    }
}
