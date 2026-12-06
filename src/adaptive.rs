//! Adaptive concurrency: a resizable [`ConcurrencyGate`] plus an AIMD [`AdaptivePolicy`] that
//! halves the effective cap when admitted work keeps failing and earns it back one step per clean
//! window (port of KiroCrew `adaptive-concurrency.md`, execution track only).
//!
//! The user's ceiling (`DEV_TEAM_MAX_SUBAGENTS`, default 4) is never written. The cap starts AT
//! the ceiling, so a healthy host never sees a difference. Nothing is killed to fit a smaller
//! cap; in-flight work simply finishes and new work waits.
use crate::ctl::ErrKind;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;
use tokio::sync::Notify;

pub const DEFAULT_CEILING: usize = 4;

// ---- gate ------------------------------------------------------------------------------------

/// Counting gate whose capacity can change while permits are outstanding. Shrinking never revokes
/// a held permit; it only delays new admissions until `in_use` falls below the new cap.
pub struct ConcurrencyGate {
    cap: AtomicUsize,
    in_use: AtomicUsize,
    notify: Notify,
}

pub struct GatePermit {
    gate: Arc<ConcurrencyGate>,
}

impl Drop for GatePermit {
    fn drop(&mut self) {
        self.gate.in_use.fetch_sub(1, Ordering::SeqCst);
        self.gate.notify.notify_waiters();
    }
}

impl ConcurrencyGate {
    pub fn new(cap: usize) -> Arc<Self> {
        Arc::new(Self {
            cap: AtomicUsize::new(cap.max(1)),
            in_use: AtomicUsize::new(0),
            notify: Notify::new(),
        })
    }
    pub fn cap(&self) -> usize {
        self.cap.load(Ordering::SeqCst)
    }
    pub fn in_use(&self) -> usize {
        self.in_use.load(Ordering::SeqCst)
    }
    pub fn set_cap(&self, cap: usize) {
        self.cap.store(cap.max(1), Ordering::SeqCst);
        self.notify.notify_waiters();
    }
    fn try_take(self: &Arc<Self>) -> Option<GatePermit> {
        let mut cur = self.in_use.load(Ordering::SeqCst);
        loop {
            if cur >= self.cap() {
                return None;
            }
            match self
                .in_use
                .compare_exchange(cur, cur + 1, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return Some(GatePermit { gate: self.clone() }),
                Err(v) => cur = v,
            }
        }
    }
    /// Wait for a slot.
    pub async fn acquire(self: &Arc<Self>) -> GatePermit {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(p) = self.try_take() {
                return p;
            }
            notified.await;
        }
    }
}

// ---- policy ----------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PolicyParams {
    pub ceiling: usize,
    pub floor: usize,
    /// Minimum seconds between two decreases.
    pub decrease_cooldown: f64,
    /// Clean seconds required since the last pressure and the last increase before `+1`.
    pub increase_clean: f64,
    /// Successful completions needed per `+1` (capped at the current cap: one wave).
    pub increase_successes: usize,
    /// Seconds with no demand and no pressure before an idle `+1` toward the ceiling.
    pub idle_recovery: f64,
    /// Fixed mode pins the cap at the ceiling.
    pub fixed: bool,
}

impl PolicyParams {
    pub fn new(ceiling: usize) -> Self {
        Self {
            ceiling: ceiling.max(1),
            floor: 1,
            decrease_cooldown: 30.0,
            increase_clean: 30.0,
            increase_successes: 20,
            idle_recovery: 60.0,
            fixed: false,
        }
    }
}

/// One observation window, supplied by the controller.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    /// Monotonic seconds.
    pub now: f64,
    pub running: usize,
    pub queued: usize,
    /// Provider throttle / overload errors in the window.
    pub throttles: usize,
    /// Attributable timeouts in the window.
    pub timeouts: usize,
    /// Attributable (congestion) failures, including timeouts and throttles that ended a run.
    pub failures: usize,
    pub successes: usize,
    /// Lifetime success counter (monotonic), used to count work since the last cap change.
    pub completions: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Signal {
    Throttle,
    Timeouts,
    CompletionRate,
}

/// Distinct work signals firing in a sample. Nothing is sufficient alone to cut the cap.
pub fn classify(s: &Sample) -> Vec<Signal> {
    let mut v = Vec::new();
    if s.throttles >= 1 {
        v.push(Signal::Throttle);
    }
    let finished = s.successes + s.failures;
    if s.timeouts >= 1 && finished > 0 && (s.timeouts as f64 / finished as f64) >= 0.2 {
        v.push(Signal::Timeouts);
    }
    if finished >= 5 && (s.successes as f64 / finished as f64) < 0.5 {
        v.push(Signal::CompletionRate);
    }
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Hold,
    Increase,
    Decrease,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub action: Action,
    pub cap: usize,
    pub reason: String,
}

/// Deterministic AIMD state machine (no clock, no I/O).
#[derive(Debug, Clone)]
pub struct AdaptivePolicy {
    pub params: PolicyParams,
    cap: usize,
    last_decrease: Option<f64>,
    last_pressure: Option<f64>,
    last_increase: Option<f64>,
    last_demand: f64,
    successes_since_change: usize,
    last_successes_seen: usize,
}

impl AdaptivePolicy {
    pub fn new(params: PolicyParams) -> Self {
        let cap = params.ceiling;
        Self {
            params,
            cap,
            last_decrease: None,
            last_pressure: None,
            last_increase: None,
            last_demand: 0.0,
            successes_since_change: 0,
            last_successes_seen: 0,
        }
    }
    pub fn cap(&self) -> usize {
        self.cap
    }
    /// A hot-reloaded ceiling: a cap sitting at the old ceiling follows it, others are clamped.
    pub fn set_ceiling(&mut self, ceiling: usize) {
        let ceiling = ceiling.max(1);
        if self.cap == self.params.ceiling {
            self.cap = ceiling;
        }
        self.params.ceiling = ceiling;
        self.cap = self.cap.clamp(self.params.floor.min(ceiling), ceiling);
    }

    pub fn step(&mut self, s: &Sample) -> Decision {
        let p = self.params.clone();
        if p.fixed {
            self.cap = p.ceiling;
            return self.decision(Action::Hold, "fixed");
        }
        // Successes are counted per window by the controller; track the delta since last change.
        if s.completions >= self.last_successes_seen {
            self.successes_since_change += s.completions - self.last_successes_seen;
        }
        self.last_successes_seen = s.completions;

        let signals = classify(s);
        let demand = s.running + s.queued;
        if demand > 0 || !signals.is_empty() {
            self.last_demand = s.now;
        }
        if !signals.is_empty() {
            self.last_pressure = Some(s.now);
        }

        // Decrease: corroborated pressure outside the cooldown.
        if signals.len() >= 2 {
            let cooled = self
                .last_decrease
                .map(|t| s.now - t >= p.decrease_cooldown)
                .unwrap_or(true);
            if !cooled || self.cap <= p.floor {
                return self.decision(Action::Hold, "pressure inside cooldown or at floor");
            }
            let healthy = s.running;
            let half = self.cap.div_ceil(2);
            let target = half
                .max(healthy)
                .clamp(p.floor, self.cap.saturating_sub(1).max(p.floor));
            self.cap = target;
            self.last_decrease = Some(s.now);
            self.successes_since_change = 0;
            self.last_successes_seen = s.completions;
            return self.decision(Action::Decrease, &format!("signals {signals:?}"));
        }
        if !signals.is_empty() {
            return self.decision(Action::Hold, "single soft signal");
        }
        if self.cap >= p.ceiling {
            return self.decision(Action::Hold, "at ceiling");
        }
        let since = |t: Option<f64>| t.map(|t| s.now - t).unwrap_or(f64::INFINITY);
        let clean = since(self.last_pressure) >= p.increase_clean
            && since(self.last_increase) >= p.increase_clean
            && since(self.last_decrease) >= p.increase_clean;
        // Congestion avoidance: one wave of successes at the current cap, with demand at the cap.
        if clean
            && demand >= self.cap
            && self.successes_since_change >= p.increase_successes.min(self.cap)
        {
            self.cap += 1;
            self.last_increase = Some(s.now);
            self.successes_since_change = 0;
            return self.decision(Action::Increase, "clean window");
        }
        // Idle recovery: no demand and no pressure for long enough.
        if demand == 0
            && s.now - self.last_demand >= p.idle_recovery
            && since(self.last_increase) >= p.increase_clean
        {
            self.cap += 1;
            self.last_increase = Some(s.now);
            return self.decision(Action::Increase, "idle recovery");
        }
        self.decision(Action::Hold, "clear")
    }

    fn decision(&self, action: Action, reason: &str) -> Decision {
        Decision {
            action,
            cap: self.cap,
            reason: reason.to_string(),
        }
    }
}

// ---- controller ------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Success,
    /// Congestion failure (throttle, overload, timeout, transient).
    Congestion(ErrKind),
    /// Failure that says nothing about capacity (auth, validation, cancel, ...): not counted.
    NonCongestion,
}

impl Outcome {
    pub fn from_kind(k: ErrKind) -> Self {
        match k {
            ErrKind::Throttle | ErrKind::Overload | ErrKind::Timeout | ErrKind::Transient => {
                Outcome::Congestion(k)
            }
            _ => Outcome::NonCongestion,
        }
    }
}

const WINDOW_SECS: f64 = 60.0;

struct CtlState {
    policy: AdaptivePolicy,
    events: VecDeque<(f64, Outcome)>,
    total_successes: usize,
    running: usize,
    queued: usize,
}

/// Owns the gate and feeds the policy from run outcomes.
pub struct AdaptiveController {
    gate: Arc<ConcurrencyGate>,
    state: Mutex<CtlState>,
    epoch: Instant,
}

impl AdaptiveController {
    pub fn new(params: PolicyParams) -> Arc<Self> {
        let gate = ConcurrencyGate::new(params.ceiling);
        Arc::new(Self {
            gate,
            state: Mutex::new(CtlState {
                policy: AdaptivePolicy::new(params),
                events: VecDeque::new(),
                total_successes: 0,
                running: 0,
                queued: 0,
            }),
            epoch: Instant::now(),
        })
    }
    pub fn gate(&self) -> &Arc<ConcurrencyGate> {
        &self.gate
    }
    pub fn cap(&self) -> usize {
        self.gate.cap()
    }
    fn now(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64()
    }
    /// Demand bookkeeping for the progress/idle rules.
    pub fn set_demand(&self, running: usize, queued: usize) {
        let mut st = self.state.lock().unwrap();
        st.running = running;
        st.queued = queued;
    }
    pub fn record(&self, o: Outcome) -> Decision {
        let now = self.now();
        self.record_at(now, o)
    }
    /// Record an outcome at an explicit time (tests) and step the policy.
    pub fn record_at(&self, now: f64, o: Outcome) -> Decision {
        let mut st = self.state.lock().unwrap();
        if o == Outcome::Success {
            st.total_successes += 1;
        }
        if o != Outcome::NonCongestion {
            st.events.push_back((now, o));
        }
        let d = Self::step_locked(&mut st, now);
        self.gate.set_cap(d.cap);
        d
    }
    /// Re-evaluate with no new event (idle recovery, ceiling changes).
    pub fn tick_at(&self, now: f64) -> Decision {
        let mut st = self.state.lock().unwrap();
        let d = Self::step_locked(&mut st, now);
        self.gate.set_cap(d.cap);
        d
    }
    pub fn tick(&self) -> Decision {
        self.tick_at(self.now())
    }
    pub fn set_ceiling(&self, ceiling: usize) {
        let mut st = self.state.lock().unwrap();
        st.policy.set_ceiling(ceiling);
        self.gate.set_cap(st.policy.cap());
    }
    fn step_locked(st: &mut CtlState, now: f64) -> Decision {
        while st
            .events
            .front()
            .map(|(t, _)| now - t > WINDOW_SECS)
            .unwrap_or(false)
        {
            st.events.pop_front();
        }
        let mut s = Sample {
            now,
            running: st.running,
            queued: st.queued,
            ..Default::default()
        };
        for (_, o) in &st.events {
            match o {
                Outcome::Success => s.successes += 1,
                Outcome::Congestion(k) => {
                    s.failures += 1;
                    match k {
                        ErrKind::Throttle | ErrKind::Overload => s.throttles += 1,
                        ErrKind::Timeout => s.timeouts += 1,
                        _ => {}
                    }
                }
                Outcome::NonCongestion => {}
            }
        }
        s.completions = st.total_successes;
        st.policy.step(&s)
    }
}

static GLOBAL: OnceLock<Arc<AdaptiveController>> = OnceLock::new();

/// The process-wide controller. Ceiling from `DEV_TEAM_MAX_SUBAGENTS` (default 4);
/// `DEV_TEAM_ADAPTIVE=fixed` pins the cap at the ceiling.
pub fn global() -> &'static Arc<AdaptiveController> {
    GLOBAL.get_or_init(|| {
        let ceiling = std::env::var("DEV_TEAM_MAX_SUBAGENTS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|n| *n > 0)
            .unwrap_or(DEFAULT_CEILING);
        let mut p = PolicyParams::new(ceiling);
        p.fixed = std::env::var("DEV_TEAM_ADAPTIVE")
            .map(|v| v.eq_ignore_ascii_case("fixed"))
            .unwrap_or(false);
        AdaptiveController::new(p)
    })
}

/// Classify a finished run result into an outcome and record it on the global controller.
pub fn observe<T>(r: &anyhow::Result<T>) {
    let o = match r {
        Ok(_) => Outcome::Success,
        Err(e) => Outcome::from_kind(crate::ctl::classify(e)),
    };
    global().record(o);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn thr() -> Outcome {
        Outcome::Congestion(ErrKind::Throttle)
    }
    fn tmo() -> Outcome {
        Outcome::Congestion(ErrKind::Timeout)
    }

    #[test]
    fn single_signal_holds() {
        let c = AdaptiveController::new(PolicyParams::new(8));
        let d = c.record_at(1.0, thr());
        assert_eq!(d.action, Action::Hold);
        assert_eq!(c.cap(), 8);
    }

    #[test]
    fn corroborated_pressure_halves_then_cooldown() {
        let c = AdaptiveController::new(PolicyParams::new(8));
        c.set_demand(8, 0);
        c.record_at(1.0, thr());
        let d = c.record_at(2.0, tmo());
        assert_eq!(d.action, Action::Decrease);
        // max(ceil(8/2), healthy_in_flight=8) clamped to cap-1 = 7: natural shrink can't free work.
        assert_eq!(d.cap, 7);
        c.set_demand(2, 0);
        // Inside the cooldown: no second cut.
        let d = c.record_at(5.0, thr());
        assert_eq!(d.action, Action::Hold);
        // After the cooldown, the cut honours the halving.
        let d = c.record_at(40.0, tmo());
        assert_eq!(d.action, Action::Decrease);
        assert_eq!(d.cap, 4);
        assert_eq!(c.gate().cap(), 4);
    }

    #[test]
    fn never_below_floor() {
        let mut p = PolicyParams::new(2);
        p.decrease_cooldown = 0.0;
        let c = AdaptiveController::new(p);
        for i in 0..10 {
            c.record_at(i as f64, thr());
            c.record_at(i as f64, tmo());
        }
        assert_eq!(c.cap(), 1);
    }

    #[test]
    fn recovers_one_step_per_clean_window() {
        let mut p = PolicyParams::new(4);
        p.decrease_cooldown = 0.0;
        let c = AdaptiveController::new(p);
        c.record_at(0.0, thr());
        c.record_at(0.0, tmo());
        let cut = c.cap();
        assert!(cut < 4);
        // Clean successes with demand at the cap, well past the clean window and the 60s event window.
        c.set_demand(cut, 2);
        let mut t = 200.0;
        let mut last = cut;
        for _ in 0..cut {
            let d = c.record_at(t, Outcome::Success);
            last = d.cap;
            t += 1.0;
        }
        assert_eq!(last, cut + 1, "exactly one step after a wave");
        // Not another step inside the same window.
        let d = c.record_at(t, Outcome::Success);
        assert_eq!(d.cap, cut + 1);
    }

    #[test]
    fn idle_recovery_toward_ceiling() {
        let mut p = PolicyParams::new(4);
        p.decrease_cooldown = 0.0;
        let c = AdaptiveController::new(p);
        c.record_at(0.0, thr());
        c.record_at(0.0, tmo());
        let cut = c.cap();
        c.set_demand(0, 0);
        let d = c.tick_at(500.0);
        assert_eq!(d.action, Action::Increase);
        assert_eq!(d.cap, cut + 1);
    }

    #[test]
    fn fixed_mode_pins_ceiling() {
        let mut p = PolicyParams::new(3);
        p.fixed = true;
        let c = AdaptiveController::new(p);
        c.record_at(0.0, thr());
        c.record_at(0.0, tmo());
        assert_eq!(c.cap(), 3);
    }

    #[test]
    fn non_congestion_is_ignored() {
        assert_eq!(Outcome::from_kind(ErrKind::Auth), Outcome::NonCongestion);
        assert_eq!(
            Outcome::from_kind(ErrKind::Cancelled),
            Outcome::NonCongestion
        );
        assert_eq!(Outcome::from_kind(ErrKind::Throttle), thr());
    }

    #[test]
    fn ceiling_follows_when_at_ceiling() {
        let c = AdaptiveController::new(PolicyParams::new(4));
        c.set_ceiling(6);
        assert_eq!(c.cap(), 6);
        c.set_ceiling(2);
        assert_eq!(c.cap(), 2);
    }

    #[tokio::test]
    async fn gate_blocks_and_resizes() {
        let g = ConcurrencyGate::new(1);
        let p1 = g.acquire().await;
        let g2 = g.clone();
        let h = tokio::spawn(async move {
            let _p = g2.acquire().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!h.is_finished());
        g.set_cap(2);
        tokio::time::timeout(std::time::Duration::from_secs(2), h)
            .await
            .unwrap()
            .unwrap();
        drop(p1);
        assert_eq!(g.in_use(), 0);
    }

    #[tokio::test]
    async fn shrink_does_not_revoke_held_permits() {
        let g = ConcurrencyGate::new(2);
        let a = g.acquire().await;
        let b = g.acquire().await;
        g.set_cap(1);
        assert_eq!(g.in_use(), 2);
        drop(a);
        // Still at the new cap: a new acquire waits until b is released.
        let g2 = g.clone();
        let h = tokio::spawn(async move { g2.acquire().await });
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        assert!(!h.is_finished());
        drop(b);
        let _p = tokio::time::timeout(std::time::Duration::from_secs(2), h)
            .await
            .unwrap()
            .unwrap();
    }
}
