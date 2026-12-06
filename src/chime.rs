//! Optional turn-complete chime: a terminal bell when a turn hands control back to the person.
//! Policy (from the dashboard spec, adapted to a terminal): chime when the turn finished and the
//! person is next, or when the turn stopped for them (error / needs input); stay quiet for
//! automation-started runs unless they stop for the person; stay quiet when work remains.
//! Off by default (`chime = true` or `DEV_TEAM_CHIME=1`).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Routine finish: the conversation handed control back.
    Turn,
    /// Stopped for the person: an error, a question or an approval.
    Attention,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TurnEnd {
    /// A turn ended but automated work (children, queue) remains.
    pub continuing: bool,
    /// The turn stopped waiting on the person (question, approval).
    pub needs_input: bool,
    /// The turn ended in a terminal error.
    pub errored: bool,
    /// The run was started by automation (cron, subagent), not typed by the person.
    pub automation: bool,
}

/// Decide whether (and which) chime to request.
pub fn decide(t: TurnEnd) -> Option<Kind> {
    let stops_for_person = t.needs_input || t.errored;
    if stops_for_person {
        return Some(Kind::Attention);
    }
    if t.continuing || t.automation {
        return None;
    }
    Some(Kind::Turn)
}

/// Bytes to write: BEL once for a routine finish, twice for attention.
pub fn bell(kind: Kind) -> &'static str {
    match kind {
        Kind::Turn => "\x07",
        Kind::Attention => "\x07\x07",
    }
}

/// Ring on stderr if enabled and stderr is a terminal (never pollutes piped output).
pub fn ring(enabled: bool, t: TurnEnd) {
    use std::io::{IsTerminal, Write};
    if !enabled {
        return;
    }
    let Some(k) = decide(t) else { return };
    let mut e = std::io::stderr();
    if e.is_terminal() {
        let _ = e.write_all(bell(k).as_bytes());
        let _ = e.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn policy() {
        assert_eq!(decide(TurnEnd::default()), Some(Kind::Turn));
        assert_eq!(
            decide(TurnEnd {
                continuing: true,
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            decide(TurnEnd {
                automation: true,
                ..Default::default()
            }),
            None
        );
        // automation that stops for the person still chimes, as attention
        assert_eq!(
            decide(TurnEnd {
                automation: true,
                errored: true,
                ..Default::default()
            }),
            Some(Kind::Attention)
        );
        assert_eq!(
            decide(TurnEnd {
                continuing: true,
                needs_input: true,
                ..Default::default()
            }),
            Some(Kind::Attention)
        );
        assert_eq!(bell(Kind::Turn), "\x07");
        assert_eq!(bell(Kind::Attention).len(), 2);
    }
}
