use crate::config::StaleSection;
use crate::node_health::*;
use crate::status::{NodeStatus, SubState};
use serde_json::{json, Value};
use crate::capture::tests::{state_with, string_column};
use crate::http::AppState;
use matter_controller::{AttributeReport, MockController};
use std::sync::Arc;

const MIN: i64 = 60_000_000;
const CONFIG: &str = "[node_health]
silent_min = 1
unreachable_min = 3
min_gap_s = 10
backoff_start_s = 20
backoff_max_min = 1
reset_gap_min = 5
verify_min = 2
alert_retries = 2
";
const ROOMS: &str = "[[rooms]]
name = 'b'
nodes = [6]
";
const FAST: &str = "unreachable_backoff_max_min = 1
restart_grace_s = 0
";

struct Rig {
    state: AppState,
    mock: Arc<MockController>,
    dir: tempfile::TempDir,
    t0: i64,
}

fn rig() -> Rig {
    rig_with(FAST)
}

fn rig_with(extra: &str) -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockController::new(1));
    mock.add_node(5, 19.0, 19.0);
    mock.add_node(6, 19.0, 19.0);
    let state = state_with(dir.path(), mock.clone(), &format!("{CONFIG}{extra}
{ROOMS}"));
    state.status.register_nodes([5, 6]);
    Rig { t0: state.status.started_us(), state, mock, dir }
}

impl Rig {
    fn health(&self, node: u64) -> Health {
        self.state.status.node_snapshot(node).unwrap().health.state
    }

    fn report(&self, node: u64, at_us: i64) {
        self.state.status.node_report(node, at_us);
        self.state.status.subscription_report(node, at_us);
    }

    fn device(&self, node: u64, value: f64, at_us: i64) {
        crate::rules::on_report(&self.state, &AttributeReport { node, endpoint: 1, attribute: "occupied_heating_setpoint".into(), value }, true, at_us / 1000);
    }

    fn push(&self, node: u64, value: f64, at_us: i64) {
        crate::rules::on_report(&self.state, &AttributeReport { node, endpoint: 1, attribute: "occupied_heating_setpoint".into(), value }, false, at_us / 1000);
    }

    fn events(&self) -> Vec<Value> {
        self.state.sink.flush().unwrap();
        string_column(self.dir.path(), "events", "kind").into_iter().zip(string_column(self.dir.path(), "events", "detail")).filter(|(k, _)| k == "node_health").map(|(_, d)| serde_json::from_str(&d).unwrap()).collect()
    }

    fn links(&self) -> Vec<String> {
        self.events().iter().filter(|e| e["aspect"] == "link").map(|e| format!("{}>{}", e["from"].as_str().unwrap(), e["to"].as_str().unwrap())).collect()
    }
}

#[test]
fn classification_follows_the_silence_and_subscription_thresholds() {
    let cfg = NodeHealthSection::default();
    let mut n = NodeStatus { last_report_us: Some(100 * MIN), last_subscription_us: Some(100 * MIN), ..Default::default() };
    let at = |n: &NodeStatus, minutes: i64| classify(&cfg, n, 0, (100 + minutes) * MIN);
    assert_eq!([0, 9, 10, 29, 30, 100].map(|m| at(&n, m)), [Health::Ok, Health::Ok, Health::Silent, Health::Silent, Health::Unreachable, Health::Unreachable]);
    n.state = SubState::Lost;
    assert_eq!((at(&n, 1), at(&n, 11)), (Health::Degraded, Health::Silent));
    n.state = SubState::Subscribed;
    n.last_report_us = Some(159 * MIN);
    n.last_subscription_us = Some(100 * MIN);
    assert_eq!((at(&n, 59), at(&n, 61)), (Health::Ok, Health::Ok));
    assert_eq!(classify(&cfg, &NodeStatus::default(), 0, 11 * MIN), Health::Silent);
}

#[test]
fn backoff_doubles_between_attempts_and_is_capped() {
    let cfg = NodeHealthSection::default();
    let stale = StaleSection::default();
    let secs: Vec<i64> = (0..7).map(|a| gap_us(&cfg, &stale, Health::Silent, a) / 1_000_000).collect();
    assert_eq!(secs, vec![60, 120, 240, 480, 600, 600, 600]);
    assert_eq!((gap_us(&cfg, &stale, Health::Degraded, 0) / 1_000_000, gap_us(&cfg, &stale, Health::Degraded, 3) / 1_000_000), (600, 900));
}

#[tokio::test]
async fn a_silent_node_walks_the_ladder_with_backoff_restarts_the_session_once_and_recovers() {
    let r = rig();
    let s = 1_000_000;
    r.report(5, r.t0);
    r.report(6, r.t0);
    r.mock.set_node_silent(5, true);
    step(&r.state, r.t0 + 30 * s).await;
    assert_eq!((r.health(5), r.mock.resubscribes().len()), (Health::Ok, 0));
    r.report(6, r.t0 + 60 * s);
    step(&r.state, r.t0 + 61 * s).await;
    assert_eq!((r.health(5), r.health(6)), (Health::Silent, Health::Ok));
    assert!(r.mock.resubscribes().is_empty());
    let mut attempts = Vec::new();
    for t in (62..400).step_by(2) {
        r.report(6, r.t0 + t * s);
        let before = r.mock.resubscribes().len() + r.mock.restarts();
        step(&r.state, r.t0 + t * s).await;
        if r.mock.resubscribes().len() + r.mock.restarts() > before {
            attempts.push(t);
        }
    }
    assert_eq!(r.mock.resubscribes(), vec![5; r.mock.resubscribes().len()]);
    assert_eq!(r.mock.restarts(), 1);
    let gaps: Vec<i64> = attempts.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(gaps.windows(2).all(|g| g[1] >= g[0]), "gaps must not shrink: {gaps:?}");
    assert!(gaps.iter().all(|g| *g >= 10) && attempts[0] >= 71 && gaps.iter().all(|g| *g <= 62), "{attempts:?} {gaps:?}");
    assert_eq!(r.health(5), Health::Unreachable);
    let view = r.state.status.node_health_view(5, r.t0 + 400 * s).unwrap();
    assert_eq!(view["state"], "unreachable");
    assert!(view["attempts"].as_u64().unwrap() >= 4 && view["last_action"].is_string() && view["last_attempt_age_s"].is_number());
    let alerts = alerts(&r.state);
    assert_eq!(alerts.len(), 1);
    assert!(alerts[0]["id"].as_str().unwrap().starts_with("node_unreachable:5@") && alerts[0]["text"].as_str().unwrap().contains("Node 5"));
    r.mock.set_node_silent(5, false);
    r.report(5, r.t0 + 402 * s);
    step(&r.state, r.t0 + 403 * s).await;
    assert_eq!(r.health(5), Health::Ok);
    assert!(r.state.status.node_snapshot(5).unwrap().health.attempts >= 4);
    for t in (404..600).step_by(30) {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert_eq!(r.state.status.node_snapshot(5).unwrap().health.attempts, 0);
    assert!(alerts_empty(&r.state));
    assert_eq!(r.links(), vec!["ok>silent", "silent>unreachable", "unreachable>ok"]);
    let last = r.events().into_iter().rfind(|e| e["to"] == "ok").unwrap();
    assert!(last["episode_s"].as_i64().unwrap() >= 300 && last["attempts"].as_u64().unwrap() >= 4);
}

fn alerts_empty(state: &AppState) -> bool {
    alerts(state).is_empty()
}

#[tokio::test]
async fn a_node_silent_from_the_start_is_detected_after_silent_min_of_uptime() {
    let r = rig();
    let s = 1_000_000;
    r.report(6, r.t0);
    step(&r.state, r.t0 + 50 * s).await;
    assert_eq!(r.health(5), Health::Ok);
    r.report(6, r.t0 + 61 * s);
    step(&r.state, r.t0 + 62 * s).await;
    assert_eq!(r.health(5), Health::Silent);
    let first = &r.events()[0];
    assert_eq!((first["from"].as_str(), first["to"].as_str()), (Some("ok"), Some("silent")));
    assert!(first["silent_s"].as_i64().unwrap() >= 60);
    r.report(6, r.t0 + 120 * s);
    r.report(5, r.t0 + 121 * s);
    step(&r.state, r.t0 + 122 * s).await;
    assert_eq!(r.links(), vec!["ok>silent", "silent>ok"]);
}

#[tokio::test]
async fn a_lost_subscription_with_answering_polls_is_degraded_and_resubscribed_once_per_gap() {
    let r = rig();
    let s = 1_000_000;
    r.report(5, r.t0);
    r.state.status.subscription(5, SubState::Lost, r.t0);
    for t in [1, 20, 40] {
        r.state.status.node_report(5, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert_eq!(r.health(5), Health::Degraded);
    assert_eq!(r.mock.resubscribes(), vec![5]);
    assert!(r.mock.restarts() == 0);
    r.state.status.subscription(5, SubState::Subscribed, r.t0 + 50 * s);
    r.report(5, r.t0 + 50 * s);
    step(&r.state, r.t0 + 51 * s).await;
    assert_eq!(r.links(), vec!["ok>degraded", "degraded>ok"]);
}

#[tokio::test]
async fn a_setpoint_the_device_does_not_report_is_written_again_with_backoff_and_counted() {
    let r = rig();
    let s = 1_000_000;
    let ms = r.t0 / 1000;
    r.state.commanded.lock().unwrap().test_sent(5, 21.0, 19.0, ms);
    r.device(5, 19.0, r.t0 + s);
    for t in [1, 30, 100] {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert!(r.mock.setpoint_writes().is_empty());
    let view = r.state.status.node_health_view(5, r.t0 + 100 * s).unwrap();
    assert_eq!(view["setpoint"]["mismatch"], true);
    r.report(5, r.t0 + 125 * s);
    step(&r.state, r.t0 + 125 * s).await;
    assert_eq!(r.mock.setpoint_writes(), vec![(5, 21.0)]);
    r.device(5, 21.0, r.t0 + 126 * s);
    r.report(5, r.t0 + 130 * s);
    r.report(6, r.t0 + 130 * s);
    step(&r.state, r.t0 + 130 * s).await;
    let view = r.state.status.node_health_view(5, r.t0 + 130 * s).unwrap();
    assert_eq!((view["setpoint"]["mismatch"].clone(), view["setpoint"]["rewrites_total"].clone()), (false.into(), 1.into()));
    let rewrites: Vec<Value> = r.events().into_iter().filter(|e| e["action"] == "rewrite").collect();
    assert_eq!((rewrites.len(), rewrites[0]["target"].clone(), rewrites[0]["device"].clone()), (1, 21.0.into(), 19.0.into()));
    assert!(alerts_empty(&r.state));
}

#[tokio::test]
async fn a_setpoint_that_never_sticks_raises_an_alert_after_the_retries_and_clears_when_it_does() {
    let r = rig();
    let s = 1_000_000;
    r.state.commanded.lock().unwrap().test_sent(5, 21.0, 19.0, r.t0 / 1000);
    r.mock.set_writes_dropped(5, true);
    for t in (1..700).step_by(5) {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        r.device(5, 19.0, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    let writes = r.mock.setpoint_writes().len();
    assert_eq!(writes, 2);
    let alerts = alerts(&r.state);
    assert_eq!(alerts.len(), 1);
    let text = alerts[0]["text"].as_str().unwrap();
    assert!(alerts[0]["id"].as_str().unwrap().starts_with("setpoint_not_applied:5@") && text.contains("21.0") && text.contains("19.0"), "{text}");
    assert!(r.events().iter().any(|e| e["aspect"] == "setpoint" && e["alert"] == true));
    assert_eq!(r.mock.setpoint_writes().len(), writes);
    r.mock.set_writes_dropped(5, false);
    for t in (700..1000).step_by(5) {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        r.device(5, 21.0, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert!(alerts_empty(&r.state));
    assert_eq!(r.mock.setpoint_writes().len(), writes);
    assert!(r.events().iter().any(|e| e["aspect"] == "setpoint" && e["alert"] == false));
}

#[tokio::test]
async fn consecutive_failed_writes_alert_and_a_successful_write_clears_it() {
    let r = rig();
    let s = 1_000_000;
    r.report(5, r.t0);
    r.state.status.setpoint_write(5, Some("no write status after 90s".into()));
    step(&r.state, r.t0 + s).await;
    assert!(alerts_empty(&r.state));
    r.state.status.setpoint_write(5, Some("no write status after 90s".into()));
    step(&r.state, r.t0 + 2 * s).await;
    assert_eq!(alerts(&r.state).len(), 1);
    let view = r.state.status.node_health_view(5, r.t0 + 2 * s).unwrap();
    assert_eq!((view["setpoint"]["failures_total"].clone(), view["setpoint"]["last_error"].clone()), (2.into(), "no write status after 90s".into()));
    r.state.status.setpoint_write(5, None);
    step(&r.state, r.t0 + 3 * s).await;
    assert!(alerts_empty(&r.state));
}

#[test]
fn the_report_section_summarises_transitions_per_node() {
    let link = |from: &str, to: &str, episode: i64| json!({"aspect": "link", "from": from, "to": to, "silent_s": 700, "episode_s": episode, "attempts": 3}).to_string();
    let rewrite = json!({"aspect": "setpoint", "action": "rewrite", "target": 21.0, "device": 19.0, "rewrites": 1}).to_string();
    let events = vec![(1_000_000, Some("6".to_string()), Some(link("ok", "silent", 0))), (2_000_000, Some("6".to_string()), Some(link("silent", "ok", 1500))), (3_000_000, Some("5".to_string()), Some(rewrite))];
    let text = report_section(&events);
    assert!(text.contains("| 6 | 2 | silent | 25 min | 0 | 0 |"), "{text}");
    assert!(text.contains("| 5 | 0 | ok |") && text.contains("Node 6: ok -> silent") && text.contains("Sollwert 21.0 nicht uebernommen"), "{text}");
    assert!(report_section(&[]).starts_with("Keine Stoerungen"));
}

#[tokio::test]
async fn an_unreachable_node_is_restarted_once_per_episode_then_only_resubscribed_with_growing_gaps() {
    let r = rig_with("");
    let s = 1_000_000;
    r.report(5, r.t0);
    r.mock.set_node_silent(5, true);
    let mut attempts = Vec::new();
    for t in (1..6 * 3600).step_by(10) {
        r.report(6, r.t0 + t * s);
        let before = r.mock.resubscribes().len();
        step(&r.state, r.t0 + t * s).await;
        if r.mock.resubscribes().len() > before {
            attempts.push(t);
        }
    }
    assert_eq!(r.mock.restarts(), 1);
    assert_eq!(r.mock.resubscribes(), vec![5; r.mock.resubscribes().len()]);
    let gaps: Vec<i64> = attempts.windows(2).map(|w| w[1] - w[0]).collect();
    assert!(attempts.len() <= 16 && *gaps.last().unwrap() >= 3600, "{attempts:?}");
    r.mock.set_node_silent(5, false);
    for t in (0..300).step_by(30) {
        r.report(5, r.t0 + (6 * 3600 + t) * s);
        step(&r.state, r.t0 + (6 * 3600 + t) * s + s).await;
    }
    assert_eq!(r.health(5), Health::Ok);
    r.mock.set_node_silent(5, true);
    for t in (1..600).step_by(10) {
        let at = r.t0 + (6 * 3600 + 300 + t) * s;
        r.report(6, at);
        step(&r.state, at).await;
    }
    assert_eq!(r.mock.restarts(), 2);
}

#[tokio::test]
async fn a_new_episode_waits_the_min_gap_before_its_first_resubscribe() {
    let r = rig();
    let s = 1_000_000;
    r.report(5, r.t0);
    r.report(6, r.t0);
    for t in (1..130).step_by(1) {
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert_eq!(r.health(5), Health::Silent);
    let first = r.mock.resubscribes().len();
    assert!(first >= 1);
    r.report(5, r.t0 + 130 * s);
    step(&r.state, r.t0 + 131 * s).await;
    assert_eq!(r.health(5), Health::Ok);
    let mut entered = None;
    for t in 132..400 {
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
        if entered.is_none() && r.health(5) == Health::Silent {
            entered = Some(t);
        }
        if let Some(e) = entered {
            let late = r.mock.resubscribes().len() - first;
            assert!(t - e >= 10 || late == 0, "resubscribed {} s after entering silent", t - e);
        }
    }
    assert!(entered.is_some() && r.mock.resubscribes().len() > first);
}

#[tokio::test]
async fn nodes_wait_out_the_grace_after_a_session_restart() {
    let r = rig_with("restart_grace_s = 120");
    let s = 1_000_000;
    r.report(5, r.t0);
    r.report(6, r.t0);
    r.mock.set_node_silent(5, true);
    let mut restart_at = None;
    for t in 1..300 {
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
        if restart_at.is_none() && r.mock.restarts() == 1 {
            restart_at = Some(t);
            r.state.status.subscription(6, SubState::Lost, r.t0 + t * s);
        }
        if let Some(at) = restart_at.filter(|at| t > *at && t < at + 120) {
            assert!(!r.mock.resubscribes().contains(&6) && r.mock.restarts() == 1, "ladder ran {} s after the restart", t - at);
        }
    }
    assert!(restart_at.is_some());
}

#[tokio::test]
async fn a_device_within_the_control_deadband_or_at_its_acknowledged_value_is_not_rewritten() {
    let r = rig();
    let s = 1_000_000;
    r.state.commanded.lock().unwrap().test_sent(5, 20.0, 18.0, r.t0 / 1000);
    r.device(5, 19.8, r.t0 + s);
    r.state.commanded.lock().unwrap().test_sent(6, 21.0, 19.0, r.t0 / 1000);
    r.device(6, 20.0, r.t0 + s);
    for t in (1..400).step_by(5) {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert!(r.mock.setpoint_writes().is_empty(), "{:?}", r.mock.setpoint_writes());
    assert!(alerts_empty(&r.state));
}

#[tokio::test]
async fn a_late_priming_report_with_the_old_value_after_a_rewrite_is_no_manual_change() {
    let r = rig();
    let s = 1_000_000;
    r.state.commanded.lock().unwrap().test_sent(5, 21.0, 19.0, r.t0 / 1000);
    r.device(5, 19.0, r.t0 + s);
    r.mock.set_writes_dropped(5, true);
    for t in (1..140).step_by(5) {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert_eq!(r.mock.setpoint_writes().len(), 1);
    r.push(5, 19.0, r.t0 + 600 * s);
    assert!(r.state.commanded.lock().unwrap().hold(5).is_none());
    r.push(5, 17.0, r.t0 + 700 * s);
    assert!(r.state.commanded.lock().unwrap().hold(5).is_some());
}

#[test]
fn a_rewrite_claim_fails_when_a_newer_control_write_replaced_the_target() {
    let mut commands = crate::rules::Commands::default();
    commands.test_sent(5, 21.0, 19.0, 1000);
    commands.test_sent(5, 22.0, 19.0, 2000);
    assert!(commands.claim_rewrite(5, 21.0, 1000, 19.0, 3000).is_none());
    let prior = commands.claim_rewrite(5, 22.0, 2000, 19.0, 3000).unwrap();
    commands.test_sent(5, 23.0, 19.0, 4000);
    commands.release_rewrite(5, 3000, prior);
    assert_eq!(commands.target(5), Some(23.0));
}

#[tokio::test]
async fn the_setpoint_alert_survives_silence_and_failed_writes_clear_when_the_device_matches() {
    let r = rig();
    let s = 1_000_000;
    r.state.commanded.lock().unwrap().test_sent(5, 21.0, 19.0, r.t0 / 1000);
    r.mock.set_writes_dropped(5, true);
    for t in (1..700).step_by(5) {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        r.device(5, 19.0, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert!(alerts(&r.state).iter().any(|a| a["id"].as_str().unwrap().starts_with("setpoint_not_applied:5@")));
    for t in (700..1200).step_by(5) {
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert_eq!(r.health(5), Health::Unreachable);
    let ids: Vec<String> = alerts(&r.state).iter().map(|a| a["id"].as_str().unwrap().split(':').next().unwrap().to_string()).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&"setpoint_not_applied".to_string()) && ids.contains(&"node_unreachable".to_string()));
    r.state.commanded.lock().unwrap().test_sent(6, 20.0, 19.0, (r.t0 + 1300 * s) / 1000);
    r.state.status.setpoint_write(6, Some("no write status".into()));
    r.device(6, 20.0, r.t0 + 1301 * s);
    r.report(6, r.t0 + 1301 * s);
    step(&r.state, r.t0 + 1302 * s).await;
    assert_eq!(r.state.status.node_snapshot(6).unwrap().health.set.consecutive_failures, 0);
}

#[test]
fn the_first_alert_is_the_oldest_active_one_so_a_new_alert_does_not_displace_it() {
    let r = rig();
    let set = |node: u64, since_ms: i64| {
        r.state.status.update_health(node, |rec| {
            rec.state = Health::Unreachable;
            rec.since_us = since_ms * 1000;
        })
    };
    set(6, 1000);
    let first = alerts(&r.state)[0]["id"].clone();
    assert!(first.as_str().unwrap().starts_with("node_unreachable:6@1000"));
    set(5, 2000);
    let both = alerts(&r.state);
    assert_eq!((both.len(), both[0]["id"].clone()), (2, first.clone()));
    r.state.status.update_health(5, |rec| rec.state = Health::Ok);
    assert_eq!(alerts(&r.state)[0]["id"], first);
}

fn quad() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockController::new(1));
    for n in 5..=8 { mock.add_node(n, 19.0, 19.0); }
    let state = state_with(dir.path(), mock.clone(), "[[rooms]]\nname = 'b'\nnodes = [6, 7, 8]\n");
    state.status.register_nodes([5, 6, 7, 8]);
    Rig { t0: state.status.started_us(), state, mock, dir }
}

async fn day(r: &Rig, periods: &[(u64, Option<i64>)]) -> (Vec<usize>, usize) {
    let s = 1_000_000;
    for n in 5..=8 { r.report(n, r.t0); }
    for t in (30..86_400).step_by(30) {
        for n in 5..=8 {
            let p = periods.iter().find(|(x, _)| *x == n).map_or(Some(240), |(_, p)| *p);
            if p.is_some_and(|p| t % p == 0) { r.report(n, r.t0 + t * s); }
        }
        step(&r.state, r.t0 + t * s).await;
    }
    let subs = r.mock.resubscribes();
    ((5..=8).map(|n| subs.iter().filter(|x| **x == n).count()).collect(), r.mock.restarts())
}

#[tokio::test]
async fn a_day_with_a_dead_node_and_flapping_nodes_stays_within_the_resubscribe_and_restart_caps() {
    let r = quad();
    let (subs, restarts) = day(&r, &[(5, Some(25 * 60)), (7, Some(45 * 60)), (8, None)]).await;
    eprintln!("SIM mixed subs={subs:?} restarts={restarts}");
    assert!(restarts <= 2, "{restarts}");
    assert!(subs.iter().all(|c| *c <= 24) && subs[1] == 0, "{subs:?}");
}

#[tokio::test]
async fn a_dead_node_alone_costs_one_restart_and_a_few_resubscribes_a_day() {
    let r = quad();
    let (subs, restarts) = day(&r, &[(5, None)]).await;
    eprintln!("SIM dead subs={subs:?} restarts={restarts}");
    assert_eq!((restarts, subs[1..].to_vec()), (1, vec![0, 0, 0]));
    assert!(subs[0] <= 24, "{subs:?}");
}

#[tokio::test]
async fn a_node_flapping_every_25_minutes_never_restarts_the_session_and_resubscribes_within_the_cap() {
    let r = quad();
    let (subs, restarts) = day(&r, &[(5, Some(25 * 60))]).await;
    eprintln!("SIM flap25 subs={subs:?} restarts={restarts}");
    assert_eq!(restarts, 0);
    assert!(subs[0] <= 24 && subs[1..] == [0, 0, 0], "{subs:?}");
}

#[tokio::test]
async fn a_node_flapping_every_45_minutes_restarts_the_session_at_most_once_a_day() {
    let r = quad();
    let (subs, restarts) = day(&r, &[(5, Some(45 * 60))]).await;
    eprintln!("SIM flap45 subs={subs:?} restarts={restarts}");
    assert_eq!(restarts, 1);
    assert!(subs[0] <= 24 && subs[1..] == [0, 0, 0], "{subs:?}");
}

#[tokio::test]
async fn the_rolling_day_caps_limit_restarts_and_resubscribes_across_nodes() {
    let r = rig_with(&format!("{FAST}max_restarts = 9
max_restarts_per_day = 2
max_resubscribes_per_day = 3
"));
    let s = 1_000_000;
    r.mock.set_node_silent(5, true);
    r.mock.set_node_silent(6, true);
    for t in (30..20_000).step_by(30) {
        step(&r.state, r.t0 + t * s).await;
    }
    let subs = r.mock.resubscribes();
    assert_eq!((r.mock.restarts(), subs.iter().filter(|n| **n == 5).count(), subs.iter().filter(|n| **n == 6).count()), (2, 3, 3));
    for t in (86_400..86_400 + 3_600).step_by(30) {
        step(&r.state, r.t0 + t * s).await;
    }
    assert!(r.mock.restarts() > 2 && r.mock.resubscribes().len() > 6);
}

#[tokio::test]
async fn a_short_ok_blip_keeps_the_episode_counters_and_a_stable_ok_resets_them() {
    let r = rig();
    let s = 1_000_000;
    r.report(5, r.t0);
    r.mock.set_node_silent(5, true);
    for t in (1..400).step_by(5) {
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    let before = r.state.status.node_snapshot(5).unwrap().health;
    assert!(before.restarts == 1 && before.attempts >= 4);
    r.report(5, r.t0 + 401 * s);
    step(&r.state, r.t0 + 402 * s).await;
    let blip = r.state.status.node_snapshot(5).unwrap().health;
    assert_eq!((blip.state, blip.restarts, blip.attempts), (Health::Ok, 1, before.attempts));
    for t in (430..620).step_by(30) {
        r.report(5, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert_eq!(r.state.status.node_snapshot(5).unwrap().health.attempts, 0);
}

#[tokio::test]
async fn a_manual_change_back_to_the_pre_rewrite_value_an_hour_later_is_held_and_not_overwritten() {
    let r = rig();
    let s = 1_000_000;
    r.state.commanded.lock().unwrap().test_sent(5, 21.0, 19.0, r.t0 / 1000);
    r.device(5, 19.0, r.t0 + s);
    for t in (1..140).step_by(5) {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    let writes = r.mock.setpoint_writes();
    assert_eq!(writes, vec![(5, 21.0)]);
    r.push(5, 21.0, r.t0 + 150 * s);
    assert!(r.state.commanded.lock().unwrap().hold(5).is_none());
    r.push(5, 19.0, r.t0 + 3600 * s);
    assert!(r.state.commanded.lock().unwrap().hold(5).is_some());
    for t in (3600..4800).step_by(5) {
        r.report(5, r.t0 + t * s);
        r.report(6, r.t0 + t * s);
        step(&r.state, r.t0 + t * s).await;
    }
    assert_eq!(r.mock.setpoint_writes(), writes);
}

impl Rig {
    fn valve(&self, node: u64, value: f64, at_us: i64) {
        self.report(node, at_us);
        crate::rules::on_report(&self.state, &AttributeReport { node, endpoint: 1, attribute: "pi_heating_demand".into(), value }, false, at_us / 1000);
    }

    fn adaptation(&self) -> Vec<Value> {
        self.events().into_iter().filter(|e| e["aspect"] == "adaptation").collect()
    }
}

#[tokio::test]
async fn a_valve_demand_above_100_on_two_reports_starts_an_alerted_episode_that_ends_with_the_first_valid_report() {
    let r = rig();
    let s = 1_000_000;
    r.valve(5, 134.0, r.t0 + s);
    assert!(alerts_empty(&r.state) && r.adaptation().is_empty());
    r.valve(5, 134.0, r.t0 + 2 * s);
    let found = alerts(&r.state);
    assert_eq!(found.len(), 1);
    let text = found[0]["text"].as_str().unwrap();
    assert!(found[0]["id"].as_str().unwrap().starts_with("valve_not_adapted:5@") && found[0]["title"] == "Heizung: Thermostat", "{found:?}");
    assert!(text.starts_with("a (Node 5): Das Thermostat zeigt „Ad“") && text.contains("+ und − gleichzeitig 3 Sekunden"), "{text}");
    r.valve(5, 134.0, r.t0 + 3 * s);
    assert_eq!(r.adaptation().len(), 1);
    let view = r.state.status.node_health_view(5, r.t0 + 3 * s).unwrap();
    assert_eq!((view["adaptation"]["state"].clone(), view["adaptation"]["nudged"].clone()), ("not_adapted".into(), false.into()));
    assert!(r.state.status.metrics(r.t0 + 3 * s).contains("heatd_node_not_adapted{node=\"5\"} 1"));
    r.valve(5, 100.0, r.t0 + 4 * s);
    assert!(alerts_empty(&r.state));
    let events = r.adaptation();
    assert_eq!((events[0]["state"].clone(), events[1]["state"].clone(), events.len()), ("not_adapted".into(), "adapted".into(), 2));
    assert_eq!(events[1]["episode_s"], 2);
    r.valve(5, 134.0, r.t0 + 5 * s);
    r.valve(5, 20.0, r.t0 + 6 * s);
    r.valve(5, 134.0, r.t0 + 7 * s);
    assert!(alerts_empty(&r.state));
}

#[tokio::test]
async fn one_nudge_per_episode_lowers_then_restores_the_setpoint_as_maintenance() {
    let r = rig();
    let s = 1_000_000;
    r.state.commanded.lock().unwrap().test_sent(5, 21.0, 19.0, 1);
    r.valve(5, 134.0, r.t0);
    r.valve(5, 134.0, r.t0 + s);
    let since = r.t0 + s;
    for (t, writes) in [(60, 0), (119, 0), (121, 1), (150, 1), (239, 1), (241, 2), (400, 2), (900, 2)] {
        r.report(5, since + t * s);
        step(&r.state, since + t * s).await;
        if t == 121 {
            r.push(5, 20.5, since + t * s + s);
        }
        if t == 241 {
            r.push(5, 21.0, since + t * s + s);
        }
        assert_eq!(r.mock.setpoint_writes().len(), writes, "t={t}");
    }
    assert_eq!(r.mock.setpoint_writes(), vec![(5, 20.5), (5, 21.0)]);
    let commands = r.state.commanded.lock().unwrap();
    assert!(!commands.holding(&[5]) && commands.budget.used("a", since / 1000 + 400_000) == 0 && commands.target(5) == Some(21.0));
    drop(commands);
    assert!(alerts(&r.state).iter().all(|a| !a["id"].as_str().unwrap().starts_with("setpoint_not_applied")));
    r.valve(5, 40.0, since + 300 * s);
    let nudges: Vec<Value> = r.adaptation().into_iter().filter(|e| e["action"] == "adapt_nudge").collect();
    assert_eq!(nudges.iter().map(|e| e["stage"].as_str().unwrap()).collect::<Vec<_>>(), ["lower", "restore"]);
    assert!(nudges.iter().all(|e| e["budget"] == "exempt_maintenance" && e["error"].is_null()));
    let ended = r.adaptation().into_iter().find(|e| e["state"] == "adapted").unwrap();
    assert_eq!((ended["nudged"].clone(), ended["recovered_after_nudge"].clone()), (true.into(), true.into()));
    assert!((178..=179).contains(&ended["after_nudge_s"].as_i64().unwrap()));
}

#[tokio::test]
async fn an_episode_that_ends_before_the_delay_is_never_nudged_and_a_disabled_nudge_stays_silent() {
    let r = rig();
    let s = 1_000_000;
    r.state.commanded.lock().unwrap().test_sent(5, 21.0, 19.0, 1);
    r.valve(5, 134.0, r.t0);
    r.valve(5, 134.0, r.t0 + s);
    r.valve(5, 30.0, r.t0 + 60 * s);
    r.report(5, r.t0 + 300 * s);
    step(&r.state, r.t0 + 300 * s).await;
    assert!(r.mock.setpoint_writes().is_empty());
    let off = rig_with("adapt_nudge = false\n");
    off.state.commanded.lock().unwrap().test_sent(5, 21.0, 19.0, 1);
    off.valve(5, 134.0, off.t0);
    off.valve(5, 134.0, off.t0 + s);
    off.report(5, off.t0 + 600 * s);
    step(&off.state, off.t0 + 600 * s).await;
    assert!(off.mock.setpoint_writes().is_empty() && alerts(&off.state).iter().filter(|a| a["id"].as_str().unwrap().starts_with("valve_not_adapted")).count() == 1);
}

#[test]
fn a_demand_above_100_never_reaches_the_window_model_state() {
    let r = rig();
    let ms = 1_700_000_000_000;
    let min = 60_000;
    let report = |value: f64, attribute: &str, at: i64| crate::rules::on_report(&r.state, &AttributeReport { node: 5, endpoint: 1, attribute: attribute.into(), value }, false, at);
    report(22.0, "local_temperature", ms);
    report(60.0, "pi_heating_demand", ms);
    let (supply, stale) = (&r.state.config.supply, r.state.config.stale.after_ms());
    assert!(r.state.windows.lock().unwrap().overshoot_due(supply, 5, 19.0, ms, stale).is_none());
    report(134.0, "pi_heating_demand", ms + 10 * min);
    report(22.0, "local_temperature", ms + 10 * min);
    report(22.0, "local_temperature", ms + 16 * min);
    assert!(r.state.windows.lock().unwrap().overshoot_due(supply, 5, 19.0, ms + 16 * min, stale).is_none());
}

impl Rig {
    fn feed(&self, node: u64, temperature: f64, demand: f64, setpoint: f64, at_us: i64) {
        self.report(node, at_us);
        for (attribute, value) in [("local_temperature", temperature), ("pi_heating_demand", demand), ("occupied_heating_setpoint", setpoint)] {
            crate::rules::on_report(&self.state, &AttributeReport { node, endpoint: 1, attribute: attribute.into(), value }, true, at_us / 1000);
        }
    }

    async fn hold(&self, temperature: f64, demand: f64, setpoint: f64, from_min: i64, to_min: i64) {
        for k in from_min * 2..=to_min * 2 {
            let at = self.t0 + k * MIN / 2;
            self.feed(5, temperature, demand, setpoint, at);
            step(&self.state, at).await;
        }
    }

    fn nudging() -> Rig {
        rig_with(&format!("{FAST}frozen_nudge = true
"))
    }

    fn frozen_events(&self) -> Vec<Value> {
        self.events().into_iter().filter(|e| e["aspect"] == "frozen").collect()
    }

    fn frozen_alerts(&self) -> Vec<Value> {
        alerts(&self.state).into_iter().filter(|a| a["id"].as_str().unwrap().starts_with("thermostat_frozen")).collect()
    }
}

#[tokio::test]
async fn heating_requested_while_temperature_and_valve_stay_unchanged_fires_after_the_window_nudges_once_and_alerts() {
    let r = Rig::nudging();
    r.state.commanded.lock().unwrap().test_sent(5, 22.0, 19.0, 1);
    r.hold(20.0, 1.0, 22.0, 0, 59).await;
    assert!(r.frozen_events().is_empty() && r.frozen_alerts().is_empty() && r.mock.setpoint_writes().is_empty());
    r.hold(20.0, 1.0, 22.0, 60, 90).await;
    let events = r.frozen_events();
    assert_eq!(events[0]["state"], "frozen");
    assert!(events[0]["unchanged_s"].as_i64().unwrap() >= 3600);
    assert_eq!(r.mock.setpoint_writes(), vec![(5, 21.5), (5, 22.0)]);
    let nudges: Vec<&Value> = events.iter().filter(|e| e["action"] == "frozen_nudge").collect();
    assert!(nudges.len() == 2 && nudges.iter().all(|e| e["budget"] == "exempt_maintenance") && nudges[0]["stage"] == "lower" && nudges[1]["stage"] == "restore");
    let found = r.frozen_alerts();
    assert_eq!(found.len(), 1);
    let text = found[0]["text"].as_str().unwrap();
    assert!(text.starts_with("a (Node 5): Thermostat reagiert nicht (vermutlich E1)") && text.contains("Ventilstift"), "{text}");
    let view = r.state.status.node_health_view(5, r.t0 + 90 * MIN).unwrap();
    assert_eq!((view["frozen"]["state"].clone(), view["frozen"]["episodes_total"].clone()), ("frozen".into(), 1.into()));
}

#[tokio::test]
async fn frost_window_setpoints_satisfied_rooms_and_unadapted_valves_never_count_as_frozen() {
    let r = rig();
    r.state.commanded.lock().unwrap().test_sent(5, 22.0, 19.0, 1);
    for (temperature, demand, setpoint) in [(20.0, 1.0, 7.5), (20.0, 1.0, 20.0), (20.0, 0.0, 20.4), (20.0, 134.0, 22.0), (20.0, 30.0, 22.0)] {
        r.hold(temperature, demand, setpoint, 0, 120).await;
        r.feed(5, 21.0, 40.0, 19.0, r.t0 + 121 * MIN);
        assert!(r.frozen_events().is_empty() && r.frozen_alerts().is_empty(), "{temperature} {demand} {setpoint}");
    }
}

#[tokio::test]
async fn a_frozen_episode_ends_when_the_valve_moves_or_the_temperature_changes_and_the_setpoint_is_restored() {
    let r = Rig::nudging();
    r.state.commanded.lock().unwrap().test_sent(5, 22.0, 19.0, 1);
    r.hold(20.0, 1.0, 22.0, 0, 65).await;
    assert_eq!(r.frozen_alerts().len(), 1);
    r.feed(5, 20.0, 45.0, 21.5, r.t0 + 66 * MIN);
    assert!(r.frozen_alerts().is_empty());
    let events = r.frozen_events();
    let ended = events.iter().find(|e| e["state"] == "recovered").unwrap();
    assert!(ended["recovered_after_nudge"] == true && ended["nudged"] == true);
    r.hold(20.0, 45.0, 22.0, 67, 70).await;
    assert_eq!(r.mock.setpoint_writes(), vec![(5, 21.5), (5, 22.0)]);
    let again = Rig::nudging();
    again.state.commanded.lock().unwrap().test_sent(5, 22.0, 19.0, 1);
    again.hold(20.0, 1.0, 22.0, 0, 65).await;
    again.feed(5, 20.5, 1.0, 21.5, again.t0 + 66 * MIN);
    assert!(again.frozen_alerts().is_empty());
    assert_eq!(again.frozen_events().iter().filter(|e| e["state"] == "recovered").count(), 1);
}

#[tokio::test]
async fn a_silent_node_or_disabled_detection_never_reports_a_frozen_thermostat() {
    let r = rig_with("frozen = false\n");
    r.state.commanded.lock().unwrap().test_sent(5, 22.0, 19.0, 1);
    r.hold(20.0, 1.0, 22.0, 0, 90).await;
    assert!(r.frozen_events().is_empty() && r.mock.setpoint_writes().is_empty());
    let silent = rig();
    silent.feed(5, 20.0, 1.0, 22.0, silent.t0);
    step(&silent.state, silent.t0 + 90 * MIN).await;
    assert!(silent.frozen_events().is_empty() && silent.frozen_alerts().is_empty());
}

#[tokio::test]
async fn a_setpoint_dip_while_values_stay_frozen_keeps_one_episode_one_nudge_and_one_alert() {
    let r = Rig::nudging();
    r.state.commanded.lock().unwrap().test_sent(5, 22.0, 19.0, 1);
    r.hold(20.0, 1.0, 22.0, 0, 65).await;
    r.hold(20.0, 1.0, 18.0, 66, 70).await;
    r.hold(20.0, 1.0, 22.0, 71, 140).await;
    let events = r.frozen_events();
    assert_eq!(events.iter().filter(|e| e["state"] == "frozen").count(), 1);
    assert!(events.iter().all(|e| e["state"] != "recovered"));
    assert_eq!(events.iter().filter(|e| e["stage"] == "lower").count(), 1);
    assert_eq!(r.frozen_alerts().len(), 1);
}

impl Rig {
    async fn tick_to(&self, from_min: i64, to_min: i64) {
        for k in from_min * 2..=to_min * 2 {
            let at = self.t0 + k * MIN / 2;
            self.report(5, at);
            step(&self.state, at).await;
        }
    }

    fn values(&self, temperature: f64, demand: f64, setpoint: f64, at_min: i64) {
        self.feed(5, temperature, demand, setpoint, self.t0 + at_min * MIN);
    }
}

#[tokio::test]
async fn a_setpoint_raise_without_any_reaction_starts_an_episode_with_an_immediate_alert_and_no_nudge() {
    let r = rig();
    r.values(20.0, 0.0, 18.0, 0);
    r.values(20.0, 0.0, 22.0, 1);
    r.tick_to(1, 30).await;
    assert!(r.frozen_events().is_empty() && r.frozen_alerts().is_empty());
    r.tick_to(31, 33).await;
    let events = r.frozen_events();
    assert_eq!((events[0]["state"].clone(), events[0]["reason"].clone()), ("frozen".into(), "no_response_to_step".into()));
    assert_eq!(r.frozen_alerts().len(), 1);
    assert!(r.mock.setpoint_writes().is_empty());
    assert_eq!(r.state.status.node_health_view(5, r.t0 + 33 * MIN).unwrap()["frozen"]["reason"], "no_response_to_step");
}

#[tokio::test]
async fn a_setpoint_raise_that_moves_the_valve_or_the_temperature_never_fires() {
    for (temperature, demand) in [(20.0, 40.0), (20.5, 0.0)] {
        let r = rig();
        r.values(20.0, 0.0, 18.0, 0);
        r.values(20.0, 0.0, 22.0, 1);
        r.tick_to(1, 10).await;
        r.values(temperature, demand, 22.0, 11);
        r.tick_to(11, 60).await;
        assert!(r.frozen_events().is_empty() && r.frozen_alerts().is_empty(), "{temperature} {demand}");
    }
}

#[tokio::test]
async fn a_lowering_fires_only_while_the_valve_stays_open_and_never_when_it_drops_to_zero_or_was_closed() {
    let r = rig();
    r.values(20.0, 12.0, 22.0, 0);
    r.values(20.0, 12.0, 18.0, 1);
    r.tick_to(1, 10).await;
    r.values(20.0, 0.0, 18.0, 11);
    r.tick_to(11, 60).await;
    assert!(r.frozen_events().is_empty());
    let closed = rig();
    closed.values(20.0, 0.0, 22.0, 0);
    closed.values(20.0, 0.0, 18.0, 1);
    closed.tick_to(1, 60).await;
    assert!(closed.frozen_events().is_empty());
    let stuck = rig();
    stuck.values(20.0, 12.0, 22.0, 0);
    stuck.values(20.0, 12.0, 18.0, 1);
    stuck.tick_to(1, 33).await;
    assert_eq!(stuck.frozen_events()[0]["reason"], "no_response_to_step");
}

#[tokio::test]
async fn small_steps_satisfied_rooms_and_a_silent_link_never_start_a_step_episode() {
    let small = rig();
    small.values(20.0, 0.0, 20.5, 0);
    small.values(20.0, 0.0, 21.5, 1);
    small.tick_to(1, 60).await;
    let satisfied = rig();
    satisfied.values(20.0, 0.0, 18.0, 0);
    satisfied.values(20.0, 0.0, 20.0, 1);
    satisfied.tick_to(1, 60).await;
    let silent = rig();
    silent.values(20.0, 0.0, 18.0, 0);
    silent.values(20.0, 0.0, 22.0, 1);
    step(&silent.state, silent.t0 + 40 * MIN).await;
    silent.report(5, silent.t0 + 41 * MIN);
    step(&silent.state, silent.t0 + 41 * MIN).await;
    assert!([&small, &satisfied, &silent].iter().all(|r| r.frozen_events().is_empty() && r.frozen_alerts().is_empty()));
}

#[tokio::test]
async fn a_step_episode_ends_when_the_values_move_again() {
    let r = rig();
    r.values(20.0, 0.0, 18.0, 0);
    r.values(20.0, 0.0, 22.0, 1);
    r.tick_to(1, 40).await;
    assert_eq!(r.frozen_alerts().len(), 1);
    r.values(20.0, 35.0, 22.0, 41);
    assert!(r.frozen_alerts().is_empty());
    assert_eq!(r.frozen_events().iter().filter(|e| e["state"] == "recovered").count(), 1);
}

#[tokio::test]
async fn a_restart_keeps_the_pending_step_and_the_open_episode_from_the_lake() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(MockController::new(1));
    mock.add_node(5, 19.0, 19.0);
    mock.add_node(6, 19.0, 19.0);
    let config = format!("{CONFIG}{FAST}
{ROOMS}");
    let first = state_with(dir.path(), mock.clone(), &config);
    first.status.register_nodes([5, 6]);
    let now_ms = crate::lake::now_us() / 1000;
    let min = 60_000;
    let report = |attribute: &str, value: f64, at: i64| {
        first.sink.append(crate::lake::AttributeReport { ts: at * 1000, node: 5, endpoint: 1, cluster: 513, attribute: match attribute { "t" => 0, "d" => 8, _ => 18 }, dtype: "int".into(), v_i64: Some(if attribute == "d" { value as i64 } else { (value * 100.0) as i64 }), source: "subscription".into(), fw: "1".into(), ..Default::default() }).unwrap();
    };
    for (t, setpoint) in [(-20, 1800.0), (-10, 2200.0), (0, 2200.0)] {
        report("t", 20.0, now_ms + t * min);
        report("d", 0.0, now_ms + t * min);
        report("s", setpoint / 100.0, now_ms + t * min);
    }
    first.sink.append(crate::lake::Event::now(crate::lake::kind::NODE_HEALTH, "heatd").with_node(6).with_detail(json!({"aspect": "frozen", "state": "frozen"}))).unwrap();
    first.sink.flush().unwrap();
    drop(first);
    let fresh = state_with(dir.path(), mock, &config);
    fresh.status.register_nodes([5, 6]);
    assert_eq!(restore(&fresh, now_ms + 5_000).unwrap(), 1);
    let (pending, open) = (fresh.status.node_health_view(5, now_ms * 1000).unwrap(), fresh.status.node_health_view(6, now_ms * 1000).unwrap());
    assert_eq!((pending["frozen"]["state"].clone(), open["frozen"]["state"].clone()), ("ok".into(), "frozen".into()));
    assert!(pending["frozen"]["step_age_s"].as_f64().unwrap() >= 590.0);
    let at = now_ms * 1000 + 25 * MIN;
    fresh.status.node_report(5, at);
    step(&fresh, at).await;
    assert_eq!(fresh.status.node_health_view(5, at).unwrap()["frozen"]["reason"], "no_response_to_step");
}
