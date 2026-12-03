use crate::config::StaleSection;
use crate::http::AppState;
use crate::lake::{self, kind, Event};
use crate::rules::Check;
use crate::status::{NodeStatus, SubState, DAY_US};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt::Write;
use std::time::Duration;
use tokio::task::JoinSet;

const SOURCE: &str = "heatd";
const MAX_DOUBLINGS: u32 = 16;
const REASON_STEP: &str = "no_response_to_step";
const RESTORE_EVENTS_MS: i64 = 24 * 3_600_000;

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct NodeHealthSection {
    pub enabled: bool,
    pub tick_s: f64,
    pub silent_min: f64,
    pub unreachable_min: f64,
    pub min_gap_s: f64,
    pub backoff_start_s: f64,
    pub backoff_max_min: f64,
    pub reset_gap_min: f64,
    pub max_restarts: u32,
    pub restart_grace_s: f64,
    pub unreachable_backoff_max_min: f64,
    pub verify_min: f64,
    pub tolerance_c: f64,
    pub alert_retries: u32,
    pub max_restarts_per_day: u32,
    pub max_resubscribes_per_day: u32,
    pub adapt_nudge: bool,
    pub adapt_nudge_delay_s: f64,
    pub adapt_restore_delay_s: f64,
    pub adapt_nudge_c: f64,
    pub adapt_success_min: f64,
    pub frozen: bool,
    pub frozen_gap_c: f64,
    pub frozen_demand_max: f64,
    pub frozen_min: f64,
    pub frozen_nudge: bool,
    pub frozen_step_c: f64,
    pub frozen_step_min: f64,
}

impl Default for NodeHealthSection {
    fn default() -> Self {
        Self { enabled: true, tick_s: 30.0, silent_min: 10.0, unreachable_min: 30.0, min_gap_s: 60.0, backoff_start_s: 120.0, backoff_max_min: 10.0, reset_gap_min: 30.0, max_restarts: 1, restart_grace_s: 180.0, unreachable_backoff_max_min: 240.0, verify_min: 10.0, tolerance_c: 0.3, alert_retries: 3, max_restarts_per_day: 2, max_resubscribes_per_day: 24, adapt_nudge: true, adapt_nudge_delay_s: 120.0, adapt_restore_delay_s: 120.0, adapt_nudge_c: 0.5, adapt_success_min: 10.0, frozen: true, frozen_gap_c: 1.0, frozen_demand_max: 5.0, frozen_min: 60.0, frozen_nudge: false, frozen_step_c: 2.0, frozen_step_min: 30.0 }
    }
}

fn min_us(minutes: f64) -> i64 {
    (minutes * 60e6) as i64
}

fn s_us(seconds: f64) -> i64 {
    (seconds * 1e6) as i64
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Health {
    #[default]
    Ok,
    Degraded,
    Silent,
    Unreachable,
}

impl Health {
    pub fn name(self) -> &'static str {
        match self {
            Health::Ok => "ok",
            Health::Degraded => "degraded",
            Health::Silent => "silent",
            Health::Unreachable => "unreachable",
        }
    }

    pub fn code(self) -> u8 {
        self as u8
    }
}

#[derive(Clone, Debug, Default)]
pub struct SetpointCheck {
    pub target: Option<f64>,
    pub device: Option<f64>,
    pub mismatch_since_us: Option<i64>,
    pub rewrites: u32,
    pub failed_rewrites: u32,
    pub rewrites_total: u64,
    pub failures_total: u64,
    pub consecutive_failures: u32,
    pub next_us: i64,
    pub last_error: Option<String>,
    pub alert_since_us: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct Adaptation {
    pub high_reports: u32,
    pub since_us: Option<i64>,
    pub nudged: bool,
    pub nudged_us: Option<i64>,
    pub restore_due_us: Option<i64>,
    pub nudges_total: u64,
    pub episodes_total: u64,
}

impl Adaptation {
    fn observe(&mut self, value: f64, now_us: i64, success_us: i64) -> Option<Value> {
        if crate::window::valve_valid(value) {
            self.high_reports = 0;
            let since = self.since_us.take()?;
            let after = self.nudged_us.map(|t| (now_us - t) / 1_000_000);
            return Some(json!({"aspect": "adaptation", "state": "adapted", "value": value, "episode_s": (now_us - since) / 1_000_000, "nudged": self.nudged, "after_nudge_s": after, "recovered_after_nudge": self.nudged_us.is_some_and(|t| now_us - t <= success_us)}));
        }
        self.high_reports += 1;
        if self.high_reports < 2 || self.since_us.is_some() {
            return None;
        }
        (self.since_us, self.nudged, self.nudged_us) = (Some(now_us), false, None);
        self.episodes_total += 1;
        Some(json!({"aspect": "adaptation", "state": "not_adapted", "value": value}))
    }

    fn view(&self, now_us: i64) -> Value {
        json!({"state": if self.since_us.is_some() { "not_adapted" } else { "adapted" }, "since_ts": self.since_us.map(|t| t / 1000), "since_age_s": age(now_us, self.since_us), "nudged": self.since_us.is_some() && self.nudged, "nudges_total": self.nudges_total, "episodes_total": self.episodes_total})
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Aspect {
    Adaptation,
    Frozen,
}

impl Aspect {
    fn name(self) -> &'static str {
        match self {
            Aspect::Adaptation => "adaptation",
            Aspect::Frozen => "frozen",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Step {
    pub at_us: i64,
    pub raise: bool,
    pub temperature: f64,
    pub demand: f64,
}

#[derive(Clone, Debug, Default)]
pub struct Frozen {
    pub temperature: Option<f64>,
    pub demand: Option<f64>,
    pub setpoint: Option<f64>,
    pub candidate_us: Option<i64>,
    pub step: Option<Step>,
    pub reason: Option<&'static str>,
    pub since_us: Option<i64>,
    pub nudged: bool,
    pub nudged_us: Option<i64>,
    pub restore_due_us: Option<i64>,
    pub nudges_total: u64,
    pub episodes_total: u64,
}

impl Frozen {
    fn requested(&self, cfg: &NodeHealthSection) -> bool {
        let need = if self.since_us.is_some() { (cfg.frozen_gap_c - cfg.adapt_nudge_c).max(0.1) } else { cfg.frozen_gap_c };
        let gap = self.setpoint.zip(self.temperature).map(|(s, t)| s - t);
        gap.is_some_and(|g| g >= need) && self.demand.is_some_and(|d| d <= cfg.frozen_demand_max)
    }

    fn observe(&mut self, cfg: &NodeHealthSection, attribute: &str, value: f64, now_us: i64) -> Option<Value> {
        let moving = attribute != crate::window::OCCUPIED_SETPOINT;
        let value = (attribute != crate::window::PI_HEATING_DEMAND || crate::window::valve_valid(value)).then_some(value);
        let slot = match attribute {
            crate::window::LOCAL_TEMPERATURE => &mut self.temperature,
            crate::window::PI_HEATING_DEMAND => &mut self.demand,
            _ => &mut self.setpoint,
        };
        let changed = moving && slot.is_some() && *slot != value;
        let previous = if moving { None } else { *slot };
        *slot = value;
        if moving {
            self.react(cfg);
        } else {
            self.arm(cfg, previous, value, now_us);
        }
        let requested = self.requested(cfg);
        if requested && !changed {
            self.candidate_us.get_or_insert(now_us);
            return None;
        }
        if !changed {
            if self.since_us.is_none() {
                self.candidate_us = None;
            }
            return None;
        }
        self.candidate_us = requested.then_some(now_us);
        self.reason = None;
        let since = self.since_us.take()?;
        Some(json!({"aspect": "frozen", "state": "recovered", "episode_s": (now_us - since) / 1_000_000, "nudged": self.nudged, "demand": self.demand, "recovered_after_nudge": self.nudged_us.is_some_and(|t| now_us - t <= min_us(cfg.adapt_success_min))}))
    }

    fn arm(&mut self, cfg: &NodeHealthSection, previous: Option<f64>, value: Option<f64>, now_us: i64) {
        let (Some(from), Some(to)) = (previous, value) else { return };
        let (Some(temperature), Some(demand)) = (self.temperature, self.demand) else { return };
        let raise = to > from;
        let expects = if raise { to - temperature >= cfg.frozen_gap_c && demand <= cfg.frozen_demand_max } else { to < temperature && demand > 0.0 };
        if self.since_us.is_none() && (to - from).abs() >= cfg.frozen_step_c && expects {
            self.step = Some(Step { at_us: now_us, raise, temperature, demand });
        }
    }

    fn react(&mut self, cfg: &NodeHealthSection) {
        let Some(step) = self.step else { return };
        let moved = self.temperature != Some(step.temperature);
        let answered = self.demand.is_some_and(|d| if step.raise { d > cfg.frozen_demand_max } else { d == 0.0 || d != step.demand });
        if moved || answered {
            self.step = None;
        }
    }

    fn start_step(&mut self, cfg: &NodeHealthSection, now_us: i64) -> Option<Value> {
        let step = self.step.filter(|s| self.since_us.is_none() && now_us - s.at_us >= min_us(cfg.frozen_step_min))?;
        let (setpoint, temperature) = self.setpoint.zip(self.temperature)?;
        if if step.raise { setpoint - temperature < cfg.frozen_gap_c } else { setpoint >= temperature } {
            self.step = None;
            return None;
        }
        self.step = None;
        (self.since_us, self.nudged, self.nudged_us, self.reason) = (Some(now_us), false, None, Some(REASON_STEP));
        self.episodes_total += 1;
        Some(json!({"aspect": "frozen", "state": "frozen", "reason": REASON_STEP, "temperature": self.temperature, "setpoint": self.setpoint, "demand": self.demand, "since_ms": now_us / 1000, "raise": step.raise, "step_s": (now_us - step.at_us) / 1_000_000}))
    }

    fn start(&mut self, cfg: &NodeHealthSection, now_us: i64) -> Option<Value> {
        self.start_step(cfg, now_us).or_else(|| self.start_unchanged(cfg, now_us))
    }

    fn start_unchanged(&mut self, cfg: &NodeHealthSection, now_us: i64) -> Option<Value> {
        let candidate = self.candidate_us?;
        if self.since_us.is_some() || now_us - candidate < min_us(cfg.frozen_min) || !self.requested(cfg) {
            return None;
        }
        (self.since_us, self.nudged, self.nudged_us, self.reason) = (Some(now_us), false, None, Some("unchanged"));
        self.episodes_total += 1;
        Some(json!({"aspect": "frozen", "state": "frozen", "reason": "unchanged", "since_ms": now_us / 1000, "temperature": self.temperature, "setpoint": self.setpoint, "demand": self.demand, "unchanged_s": (now_us - candidate) / 1_000_000}))
    }

    fn view(&self, now_us: i64) -> Value {
        json!({"state": if self.since_us.is_some() { "frozen" } else { "ok" }, "reason": self.reason, "step_age_s": age(now_us, self.step.map(|s| s.at_us)), "since_ts": self.since_us.map(|t| t / 1000), "since_age_s": age(now_us, self.since_us), "candidate_age_s": age(now_us, self.candidate_us), "nudged": self.since_us.is_some() && self.nudged, "nudges_total": self.nudges_total, "episodes_total": self.episodes_total})
    }
}

#[derive(Clone, Debug, Default)]
pub struct Record {
    pub state: Health,
    pub since_us: i64,
    pub episode_us: i64,
    pub entered_us: i64,
    pub ok_since_us: Option<i64>,
    pub resub_log: std::collections::VecDeque<i64>,
    pub attempts: u32,
    pub attempts_total: u64,
    pub transitions: u64,
    pub last_attempt_us: Option<i64>,
    pub restarts: u32,
    pub last_action: Option<&'static str>,
    pub last_error: Option<String>,
    pub set: SetpointCheck,
    pub adapt: Adaptation,
    pub frozen: Frozen,
}

fn age(now_us: i64, t: Option<i64>) -> Option<f64> {
    t.map(|t| ((now_us - t) as f64 / 1e6).max(0.0))
}

impl Record {
    pub fn at(started_us: i64) -> Self {
        Self { since_us: started_us, episode_us: started_us, entered_us: started_us, ..Default::default() }
    }

    pub fn setpoint_alert(&self) -> bool {
        self.set.alert_since_us.is_some()
    }

    pub fn view(&self, now_us: i64) -> Value {
        let s = &self.set;
        json!({
            "state": self.state.name(),
            "since_ts": self.since_us / 1000,
            "since_age_s": age(now_us, Some(self.since_us)),
            "attempts": self.attempts,
            "attempts_total": self.attempts_total,
            "last_attempt_age_s": age(now_us, self.last_attempt_us),
            "last_action": self.last_action,
            "last_error": self.last_error,
            "transitions": self.transitions,
            "adaptation": self.adapt.view(now_us),
            "frozen": self.frozen.view(now_us),
            "setpoint": {
                "mismatch": s.mismatch_since_us.is_some(),
                "mismatch_age_s": age(now_us, s.mismatch_since_us),
                "target": s.target,
                "device": s.device,
                "rewrites": s.rewrites,
                "rewrites_total": s.rewrites_total,
                "failures_total": s.failures_total,
                "consecutive_failures": s.consecutive_failures,
                "last_error": s.last_error,
                "alert": self.setpoint_alert(),
            },
        })
    }
}

pub fn classify(cfg: &NodeHealthSection, n: &NodeStatus, started_us: i64, now_us: i64) -> Health {
    let silent_for = now_us - n.last_report_us.unwrap_or(started_us);
    if silent_for >= min_us(cfg.unreachable_min) {
        Health::Unreachable
    } else if silent_for >= min_us(cfg.silent_min) {
        Health::Silent
    } else if n.state == SubState::Lost {
        Health::Degraded
    } else {
        Health::Ok
    }
}

pub fn gap_us(cfg: &NodeHealthSection, stale: &StaleSection, health: Health, attempts: u32) -> i64 {
    match (health, attempts) {
        (Health::Degraded, 0) => s_us(stale.resubscribe_after_s as f64),
        (Health::Degraded, _) => s_us(stale.resubscribe_gap_s as f64),
        (_, 0) => s_us(cfg.min_gap_s),
        (Health::Unreachable, _) => backoff_us(cfg, attempts, cfg.unreachable_backoff_max_min),
        _ => backoff_us(cfg, attempts, cfg.backoff_max_min),
    }
}

fn backoff_us(cfg: &NodeHealthSection, count: u32, max_min: f64) -> i64 {
    let grown = cfg.backoff_start_s * 2f64.powi(count.saturating_sub(1).min(MAX_DOUBLINGS) as i32);
    s_us(grown.clamp(cfg.min_gap_s, (max_min * 60.0).max(cfg.min_gap_s)))
}

fn settle_episode(state: &AppState, node: u64, now_us: i64) {
    let stable = min_us(state.config.node_health.unreachable_min);
    state.status.update_health(node, |r| {
        if r.state == Health::Ok && r.ok_since_us.is_some_and(|t| now_us - t >= stable) {
            (r.attempts, r.restarts, r.last_attempt_us, r.ok_since_us) = (0, 0, None, None);
        }
    });
}

fn emit(state: &AppState, node: u64, detail: Value) {
    if let Err(e) = state.sink.append(Event::now(kind::NODE_HEALTH, SOURCE).with_node(node).with_detail(detail)) {
        eprintln!("node health event: {e:#}");
    }
}

fn transition(state: &AppState, node: u64, snap: &NodeStatus, next: Health, started_us: i64, now_us: i64) {
    let silent_s = (now_us - snap.last_report_us.unwrap_or(started_us)) / 1_000_000;
    let change = state.status.update_health(node, |r| {
        if r.state == next {
            return None;
        }
        let from = r.state;
        if from == Health::Ok {
            r.entered_us = now_us;
            r.ok_since_us = None;
            if r.attempts == 0 {
                r.episode_us = now_us;
            }
        }
        r.state = next;
        r.since_us = now_us;
        r.transitions += 1;
        let episode_s = (now_us - r.episode_us) / 1_000_000;
        let attempts = r.attempts;
        if next == Health::Ok {
            r.ok_since_us = Some(now_us);
        }
        Some(json!({"aspect": "link", "from": from.name(), "to": next.name(), "silent_s": silent_s, "episode_s": episode_s, "attempts": attempts, "subscription": snap.state.name(), "last_action": r.last_action, "last_error": r.last_error}))
    });
    if let Some(detail) = change {
        eprintln!("node {node}: {}", detail["from"].as_str().zip(detail["to"].as_str()).map(|(a, b)| format!("{a} -> {b}")).unwrap_or_default());
        emit(state, node, detail);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Rung {
    Resubscribe,
    Restart,
}

impl Rung {
    fn name(self) -> &'static str {
        match self {
            Rung::Resubscribe => "resubscribe",
            Rung::Restart => "restart_session",
        }
    }
}

async fn recover(state: &AppState, node: u64, health: Health, now_us: i64) {
    if health == Health::Ok {
        return;
    }
    let (cfg, stale) = (&state.config.node_health, &state.config.stale);
    if state.status.restart_grace(now_us, s_us(cfg.restart_grace_s)) {
        return;
    }
    let (due, may_restart, capped) = state.status.update_health(node, |r| {
        while r.resub_log.front().is_some_and(|t| now_us - t >= DAY_US) {
            r.resub_log.pop_front();
        }
        let base = r.last_attempt_us.unwrap_or(r.since_us).max(r.entered_us);
        (now_us >= base + gap_us(cfg, stale, health, r.attempts), health == Health::Unreachable && r.restarts < cfg.max_restarts, r.resub_log.len() >= cfg.max_resubscribes_per_day as usize)
    });
    if !due {
        return;
    }
    let rung = if may_restart && state.status.claim_restart(now_us, min_us(cfg.reset_gap_min), cfg.max_restarts_per_day) {
        Rung::Restart
    } else if capped {
        return;
    } else {
        Rung::Resubscribe
    };
    let outcome = match rung {
        Rung::Resubscribe => state.controller.resubscribe(node).await,
        Rung::Restart => state.controller.restart_session().await,
    };
    let error = outcome.err().map(|e| e.to_string());
    state.status.update_health(node, |r| {
        r.attempts += 1;
        r.attempts_total += 1;
        r.last_attempt_us = Some(now_us);
        r.restarts += u32::from(rung == Rung::Restart);
        if rung == Rung::Resubscribe {
            r.resub_log.push_back(now_us);
        }
        r.last_action = Some(rung.name());
        r.last_error = error.clone();
    });
    match &error {
        Some(e) => eprintln!("node {node} {health:?}: {} failed: {e}", rung.name()),
        None => eprintln!("node {node} {health:?}: {}", rung.name()),
    }
}

fn alerting(s: &SetpointCheck, retries: u32) -> bool {
    s.consecutive_failures >= retries || s.failed_rewrites >= retries
}

fn settle_alert(r: &mut Record, retries: u32, now_us: i64) -> Option<Value> {
    let now = alerting(&r.set, retries);
    if now == r.set.alert_since_us.is_some() {
        return None;
    }
    r.set.alert_since_us = now.then_some(now_us);
    Some(json!({"aspect": "setpoint", "alert": now, "target": r.set.target, "device": r.set.device, "rewrites": r.set.rewrites, "consecutive_failures": r.set.consecutive_failures, "last_error": r.set.last_error}))
}

async fn verify(state: &AppState, node: u64, health: Health, now_us: i64) {
    let cfg = &state.config.node_health;
    let answering = health <= Health::Degraded && !state.failsafe.stopping();
    let tolerance = cfg.tolerance_c.max(state.config.setpoint_deadband);
    let (verify_us, retries) = (min_us(cfg.verify_min), cfg.alert_retries);
    let seen = answering.then(|| state.commanded.lock().unwrap().check(node, tolerance, now_us / 1000, verify_us / 1000));
    let (rewrite, change) = state.status.update_health(node, |r| {
        let s = &mut r.set;
        let mut mismatch = None;
        match seen {
            None | Some(Check::Pending) => {}
            Some(Check::Mismatch(target, device, written_ms)) => {
                if s.target != Some(target) {
                    (s.mismatch_since_us, s.rewrites, s.failed_rewrites) = (None, 0, 0);
                }
                (s.target, s.device) = (Some(target), Some(device));
                mismatch = Some((target, device, written_ms));
            }
            Some(check) => {
                (s.target, s.device, s.rewrites, s.failed_rewrites) = (None, None, 0, 0);
                if check == Check::Match {
                    s.consecutive_failures = 0;
                }
            }
        }
        match (mismatch, seen) {
            (Some(_), _) => {
                s.mismatch_since_us.get_or_insert(now_us);
            }
            (None, Some(Check::Pending)) => {}
            (None, _) => s.mismatch_since_us = None,
        }
        let due = mismatch.filter(|_| s.mismatch_since_us.is_some_and(|t| now_us - t >= verify_us) && now_us >= s.next_us);
        let mut rewrite = None;
        if due.is_some() {
            s.failed_rewrites = s.rewrites;
            if s.rewrites < retries {
                s.rewrites += 1;
                s.rewrites_total += 1;
                rewrite = due;
            }
        }
        let change = settle_alert(r, retries, now_us);
        (rewrite, change)
    });
    if let Some(detail) = change {
        emit(state, node, detail);
    }
    let Some((target, device, written_ms)) = rewrite else { return };
    let now_ms = now_us / 1000;
    let Some(prior) = state.commanded.lock().unwrap().claim_rewrite(node, target, written_ms, device, now_ms) else {
        state.status.update_health(node, |r| (r.set.rewrites, r.set.rewrites_total) = (r.set.rewrites.saturating_sub(1), r.set.rewrites_total.saturating_sub(1)));
        return;
    };
    let outcome = crate::rules::send_setpoint(state, node, target).await;
    let error = outcome.as_ref().err().map(|e| e.to_string());
    if error.is_some() {
        state.commanded.lock().unwrap().release_rewrite(node, now_ms, prior);
    }
    let (rewrites, change) = state.status.update_health(node, |r| {
        match &error {
            Some(e) => {
                r.set.failures_total += 1;
                r.set.consecutive_failures += 1;
                r.set.last_error = Some(e.clone());
            }
            None => r.set.consecutive_failures = 0,
        }
        r.set.next_us = now_us + backoff_us(&state.config.node_health, r.set.rewrites, state.config.node_health.backoff_max_min);
        (r.set.rewrites, settle_alert(r, retries, now_us))
    });
    eprintln!("node {node}: setpoint {target} not applied (device reports {device}), rewrite {rewrites}{}", error.as_ref().map(|e| format!(" failed: {e}")).unwrap_or_default());
    emit(state, node, json!({"aspect": "setpoint", "action": "rewrite", "target": target, "device": device, "rewrites": rewrites, "error": error, "budget": "exempt_verification"}));
    if let Some(detail) = change {
        emit(state, node, detail);
    }
}

pub fn observe_valve(state: &AppState, node: u64, value: f64, now_us: i64) {
    let success_us = min_us(state.config.node_health.adapt_success_min);
    if let Some(detail) = state.status.update_health(node, |r| r.adapt.observe(value, now_us, success_us)) {
        eprintln!("node {node}: valve {}", if detail["state"] == "adapted" { "adapted again" } else { "not adapted (demand outside 0..100)" });
        emit(state, node, detail);
    }
}

pub fn observe_frozen(state: &AppState, node: u64, attribute: &str, value: f64, now_us: i64) {
    let cfg = &state.config.node_health;
    if !cfg.frozen {
        return;
    }
    if let Some(detail) = state.status.update_health(node, |r| r.frozen.observe(cfg, attribute, value, now_us)) {
        eprintln!("node {node}: thermostat values moving again");
        emit(state, node, detail);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Nudge {
    Lower,
    Restore,
}

impl Nudge {
    fn name(self) -> &'static str {
        match self {
            Nudge::Lower => "lower",
            Nudge::Restore => "restore",
        }
    }
}

fn nudge_fields(r: &mut Record, aspect: Aspect) -> (&mut bool, &mut Option<i64>, &mut Option<i64>, &mut u64) {
    match aspect {
        Aspect::Adaptation => (&mut r.adapt.nudged, &mut r.adapt.nudged_us, &mut r.adapt.restore_due_us, &mut r.adapt.nudges_total),
        Aspect::Frozen => (&mut r.frozen.nudged, &mut r.frozen.nudged_us, &mut r.frozen.restore_due_us, &mut r.frozen.nudges_total),
    }
}

async fn nudge_write(state: &AppState, node: u64, aspect: Aspect, stage: Nudge, now_us: i64) {
    let cfg = &state.config.node_health;
    let now_ms = now_us / 1000;
    let Some(target) = state.commanded.lock().unwrap().target(node) else {
        if aspect == Aspect::Frozen && stage == Nudge::Lower {
            state.status.update_health(node, |r| r.frozen.nudged = true);
        }
        return;
    };
    let low = crate::rules::clamp_setpoint(&state.latest.all(), node, target - cfg.adapt_nudge_c, state.failsafe.max_c()).min(target);
    let value = if stage == Nudge::Lower { low } else { target };
    let previous = if stage == Nudge::Lower { target } else { low };
    let prior = state.commanded.lock().unwrap().begin_nudge(node, target, previous, (stage == Nudge::Lower).then_some(low), (stage == Nudge::Restore).then_some(low), now_ms);
    let error = crate::rules::send_setpoint(state, node, value).await.err().map(|e| e.to_string());
    if error.is_some() {
        state.commanded.lock().unwrap().rollback_sent(node, prior);
    }
    state.status.update_health(node, |r| {
        let (nudged, nudged_us, restore_due_us, total) = nudge_fields(r, aspect);
        match (stage, error.is_some()) {
            (Nudge::Lower, false) => (*nudged, *nudged_us, *restore_due_us, *total) = (true, Some(now_us), Some(now_us + s_us(cfg.adapt_restore_delay_s)), *total + 1),
            (Nudge::Lower, true) => *nudged = true,
            (Nudge::Restore, false) => *restore_due_us = None,
            (Nudge::Restore, true) => *restore_due_us = Some(now_us + s_us(cfg.adapt_restore_delay_s))
        }
    });
    eprintln!("node {node}: {}_nudge {} to {value}{}", aspect.name(), stage.name(), error.as_ref().map(|e| format!(" failed: {e}")).unwrap_or_default());
    emit(state, node, json!({"aspect": aspect.name(), "action": if aspect == Aspect::Frozen { "frozen_nudge" } else { "adapt_nudge" }, "stage": stage.name(), "target": target, "written": value, "error": error, "budget": "exempt_maintenance"}));
}

async fn adapt(state: &AppState, node: u64, health: Health, now_us: i64) {
    let cfg = &state.config.node_health;
    if !cfg.adapt_nudge || health > Health::Degraded || state.failsafe.stopping() {
        return;
    }
    let stage = state.status.update_health(node, |r| {
        let a = &r.adapt;
        match (a.restore_due_us, a.since_us) {
            (Some(due), _) if now_us >= due => Some(Nudge::Restore),
            (None, Some(since)) if !a.nudged && now_us >= since + s_us(cfg.adapt_nudge_delay_s) => Some(Nudge::Lower),
            _ => None,
        }
    });
    if let Some(stage) = stage {
        nudge_write(state, node, Aspect::Adaptation, stage, now_us).await;
    }
}

async fn frozen(state: &AppState, node: u64, health: Health, now_us: i64) {
    let cfg = &state.config.node_health;
    if !cfg.frozen {
        return;
    }
    if health > Health::Degraded {
        state.status.update_health(node, |r| {
            if r.frozen.since_us.is_none() {
                (r.frozen.step, r.frozen.candidate_us) = (None, None);
            }
        });
    }
    if health > Health::Degraded || state.failsafe.stopping() {
        return;
    }
    let ok = health == Health::Ok;
    let (started, stage) = state.status.update_health(node, |r| {
        if !ok && r.frozen.since_us.is_none() {
            r.frozen.candidate_us = None;
        }
        if (!ok || r.adapt.since_us.is_some()) && r.frozen.since_us.is_none() {
            r.frozen.step = None;
        }
        let started = if !ok || r.adapt.since_us.is_some() { None } else { r.frozen.start(cfg, now_us) };
        let f = &r.frozen;
        let stage = match (f.restore_due_us, f.since_us) {
            (Some(due), _) if now_us >= due => Some(Nudge::Restore),
            (None, Some(_)) if ok && cfg.frozen_nudge && !f.nudged => Some(Nudge::Lower),
            _ => None,
        };
        (started, stage)
    });
    if let Some(detail) = started {
        eprintln!("node {node}: thermostat frozen ({})", detail["reason"].as_str().unwrap_or("?"));
        emit(state, node, detail);
    }
    if let Some(stage) = stage {
        nudge_write(state, node, Aspect::Frozen, stage, now_us).await;
    }
}

async fn step_node(state: AppState, node: u64, now_us: i64) {
    let Some(snap) = state.status.node_snapshot(node) else { return };
    let started = state.status.started_us();
    let next = classify(&state.config.node_health, &snap, started, now_us);
    transition(&state, node, &snap, next, started, now_us);
    settle_episode(&state, node, now_us);
    recover(&state, node, next, now_us).await;
    verify(&state, node, next, now_us).await;
    adapt(&state, node, next, now_us).await;
    frozen(&state, node, next, now_us).await;
}

pub async fn step(state: &AppState, now_us: i64) {
    let mut set = JoinSet::new();
    state.config.all_nodes().into_iter().for_each(|node| {
        set.spawn(step_node(state.clone(), node, now_us));
    });
    while set.join_next().await.is_some() {}
}

pub fn spawn(state: AppState) {
    if !state.config.node_health.enabled {
        return;
    }
    let interval = Duration::from_secs_f64(state.config.node_health.tick_s.max(0.01));
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            step(&state, lake::now_us()).await;
        }
    });
}

fn label(state: &AppState, node: u64) -> String {
    state.config.rooms.iter().find(|r| r.nodes.contains(&node)).map_or_else(|| format!("Node {node}"), |r| format!("{} (Node {node})", r.name))
}

pub fn alerts(state: &AppState) -> Vec<Value> {
    let mut out: Vec<Value> = state.status.br_alert().into_iter().collect();
    for (node, n) in state.status.nodes_snapshot() {
        let r = &n.health;
        if r.state == Health::Unreachable {
            out.push(json!({"id": format!("node_unreachable:{node}@{}", r.since_us / 1000), "title": "Heizung: Thermostat", "text": format!("{} antwortet nicht. heatd versucht automatisch, die Verbindung wiederherzustellen.", label(state, node))}));
        }
        if let Some(since) = r.set.alert_since_us {
            let (target, device) = (r.set.target.unwrap_or(f64::NAN), r.set.device);
            let reported = device.map(|d| format!(" (meldet {d:.1} Grad)")).unwrap_or_default();
            out.push(json!({"id": format!("setpoint_not_applied:{node}@{}", since / 1000), "title": "Heizung: Thermostat", "text": format!("{}: Solltemperatur {target:.1} Grad wird nicht uebernommen{reported}. heatd schreibt sie erneut.", label(state, node))}));
        }
    }
    for (node, n) in state.status.nodes_snapshot() {
        if let Some(since) = n.health.adapt.since_us {
            out.push(json!({"id": format!("valve_not_adapted:{node}@{}", since / 1000), "title": "Heizung: Thermostat", "text": format!("{}: Das Thermostat zeigt „Ad“ und das Ventil steht ganz offen. Bitte + und − gleichzeitig 3 Sekunden drücken.", label(state, node))}));
        }
    }
    for (node, n) in state.status.nodes_snapshot() {
        let f = &n.health.frozen;
        if let Some(since) = f.since_us.filter(|_| f.nudged || !state.config.node_health.frozen_nudge) {
            out.push(json!({"id": format!("thermostat_frozen:{node}@{}", since / 1000), "title": "Heizung: Thermostat", "text": format!("{}: Thermostat reagiert nicht (vermutlich E1). Display prüfen: steht dort E1, eine Taste drücken. Kommt E1 wieder: Kopf abschrauben, prüfen ob der Ventilstift frei federt, wieder aufschrauben, + und − 3 s halten.", label(state, node))}));
        }
    }
    out.sort_by_key(|a| a["id"].as_str().and_then(|id| id.rsplit_once('@')).and_then(|(_, since)| since.parse::<i64>().ok()).unwrap_or(i64::MAX));
    out
}

pub fn report_section(events: &[(i64, Option<String>, Option<String>)]) -> String {
    if events.is_empty() {
        return "Keine Stoerungen, alle Thermostate durchgehend erreichbar, Sollwerte uebernommen.\n".into();
    }
    let mut out = String::from("| Node | Wechsel | schlechtester Zustand | Stoerzeit | Neuschreiben | Sollwert-Alarme |\n|---|---|---|---|---|---|\n");
    let parsed: Vec<(i64, String, Value)> = events.iter().map(|(us, node, detail)| (*us, node.clone().unwrap_or_default(), detail.as_deref().and_then(|d| serde_json::from_str(d).ok()).unwrap_or(Value::Null))).collect();
    let mut nodes: Vec<&String> = parsed.iter().map(|e| &e.1).collect();
    nodes.sort();
    nodes.dedup();
    for node in nodes {
        let own = || parsed.iter().filter(|e| &e.1 == node).map(|e| &e.2);
        let changes = own().filter(|d| d["aspect"] == "link").count();
        let worst = own().filter_map(|d| d["to"].as_str()).filter_map(|s| [Health::Degraded, Health::Silent, Health::Unreachable].into_iter().find(|h| h.name() == s)).max().map_or("ok", Health::name);
        let down_s: i64 = own().filter(|d| d["aspect"] == "link" && d["to"] == "ok").filter_map(|d| d["episode_s"].as_i64()).sum();
        let rewrites = own().filter(|d| d["action"] == "rewrite").count();
        let alarms = own().filter(|d| d["aspect"] == "setpoint" && d["alert"] == true).count();
        let _ = writeln!(out, "| {node} | {changes} | {worst} | {} | {rewrites} | {alarms} |", crate::report::dur(down_s as f64));
    }
    out.push('\n');
    for (us, node, detail) in parsed.iter().take(50) {
        let _ = writeln!(out, "- {} Node {node}: {}", crate::report::hhmm(*us), line(detail));
    }
    out
}

fn line(v: &Value) -> String {
    let text = |k: &str| v[k].as_str().unwrap_or("?").to_string();
    match v["aspect"].as_str() {
        Some("setpoint") if v["action"].is_string() => format!("Sollwert {} nicht uebernommen (Thermostat meldet {}), Neuschreiben {}", v["target"], v["device"], v["rewrites"]),
        Some("setpoint") => format!("Sollwert-Alarm {}", if v["alert"] == true { "an" } else { "aus" }),
        Some("adaptation") if v["action"].is_string() => format!("Adaptions-Anstoss ({}) auf {}", text("stage"), v["written"]),
        Some("adaptation") if v["state"] == "adapted" => format!("Ventil adaptiert nach {} s (Anstoss {})", v["episode_s"], if v["recovered_after_nudge"] == true { "wirksam" } else { "nicht wirksam" }),
        Some("frozen") if v["action"].is_string() => format!("Aufwach-Anstoss ({}) auf {}", text("stage"), v["written"]),
        Some("frozen") if v["state"] == "recovered" => format!("Thermostat wieder in Bewegung nach {} s (Anstoss {})", v["episode_s"], if v["recovered_after_nudge"] == true { "wirksam" } else { "nicht wirksam" }),
        Some("frozen") if v["reason"] == REASON_STEP => format!("Thermostat haengt (keine Reaktion auf Sollwertsprung seit {} s)", v["step_s"]),
        Some("frozen") => format!("Thermostat haengt (Messwert und Ventil seit {} s unveraendert, Heizen angefordert)", v["unchanged_s"]),
        Some("adaptation") => "Ventil nicht adaptiert (Anzeige Ad, Ventil ganz offen)".into(),
        _ => format!("{} -> {} (stumm seit {} s, Versuche {}, Stoerzeit {} s)", text("from"), text("to"), v["silent_s"], v["attempts"], v["episode_s"]),
    }
}

pub fn restore(state: &AppState, now_ms: i64) -> anyhow::Result<usize> {
    let cfg = &state.config.node_health;
    if !cfg.frozen {
        return Ok(0);
    }
    let root = state.sink.root();
    let replay_ms = min_us(cfg.frozen_min.max(cfg.frozen_step_min) * 2.0) / 1000;
    let nodes = state.config.all_nodes();
    let mut newest: std::collections::BTreeMap<u64, i64> = Default::default();
    for (ts, node, attribute, value) in crate::window::lake_history(root, now_ms - replay_ms, now_ms).into_iter().filter(|r| r.0 >= now_ms - replay_ms && nodes.contains(&r.1)) {
        newest.insert(node, ts);
        state.status.update_health(node, |r| drop(r.frozen.observe(cfg, attribute, value, ts * 1000)));
    }
    for node in &nodes {
        if newest.get(node).is_none_or(|t| now_ms - t >= min_us(cfg.silent_min) / 1000) {
            state.status.update_health(*node, |r| (r.frozen.step, r.frozen.candidate_us) = (None, None));
        }
    }
    let mut open: std::collections::BTreeMap<u64, i64> = Default::default();
    for r in crate::restore::records(root, lake::Table::Events, now_ms - RESTORE_EVENTS_MS, now_ms, &["kind", "detail"], &["node"], &[])? {
        let ([Some(k), Some(detail)], Some(node)) = (&r.text[..], r.num[0]) else { continue };
        let Some(d) = serde_json::from_str::<Value>(detail).ok().filter(|_| k == kind::NODE_HEALTH) else { continue };
        match (d["aspect"].as_str(), d["state"].as_str()) {
            (Some("frozen"), Some("frozen")) => open.insert(node as u64, d["since_ms"].as_i64().unwrap_or(r.ts)),
            (Some("frozen"), Some("recovered")) => open.remove(&(node as u64)),
            _ => None,
        };
    }
    for (node, since_ms) in &open {
        state.status.update_health(*node, |r| {
            (r.frozen.since_us, r.frozen.nudged, r.frozen.step, r.frozen.reason) = (Some(since_ms * 1000), true, None, Some("restored"));
            r.frozen.episodes_total += 1;
        });
    }
    Ok(open.len())
}
