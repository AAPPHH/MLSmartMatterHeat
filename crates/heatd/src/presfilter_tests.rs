use crate::config::FilterSection;
use crate::presfilter::{Filter, Model, Shadow, MIN};
use crate::storage::{Motion, Power};

const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

pub fn model_json() -> String {
    let table = |rows: &[(&str, [f64; 3])]| rows.iter().map(|(k, v)| format!("\"{k}\": {v:?}")).collect::<Vec<_>>().join(", ");
    let day = format!("[{}]", vec!["[0.8, 0.15, 0.05]"; 24].join(", "));
    format!(
        r#"{{"version": 1, "features": [], "lookback_h": 36.0, "temper": 1.0, "exit_logit": -4.0,
        "trans": {{"0": {{"1": [-6.0, 0, 0, 0, 0, 0], "2": [-6.5, 0, 0, 0, 0, 0]}}, "1": {{"0": [-5.5, 0, 0, 0, 0, 0], "2": [-9.0, 0, 0, 0, 0, 0]}}, "2": {{"0": [-5.0, 0, 0, 0, 0, 0], "1": [-9.0, 0, 0, 0, 0, 0]}}}},
        "prior": [{day}, {day}],
        "emit": {{"away": {{{}}}, "bedtime": {{{}}}, "motion": {{{}}}, "power": {{{}}}}},
        "silence": {{"edges": [0, 30, 120], "p": [[0.4, 0.4, 0.05], [0.1, 0.2, 0.2], [0.05, 0.1, 0.3]]}},
        "contact": {{"edges": [0, 10, 20, 30, 120], "lr": [0.2, 0.5, 1.0, 3.0, 30.0]}},
        "phone": {{"eps_seen": 0.001, "hold_min": 20.0, "damp_min": 60.0}}, "cost": {{"false_away": 2.0, "miss_away": 1.0, "false_sleep": 3.0, "miss_sleep": 1.0, "sleep_margin": 0.5}}, "log_every_min": 15.0}}"#,
        table(&[("0", [0.95, 0.95, 0.1]), ("1", [0.05, 0.05, 0.9])]),
        table(&[("0", [0.9, 0.05, 0.9]), ("1", [0.05, 0.9, 0.05]), ("n", [0.05, 0.05, 0.05])]),
        table(&[("still", [0.3, 0.6, 0.6]), ("moving", [0.6, 0.3, 0.3]), ("mixed", [0.05, 0.05, 0.05]), ("n", [0.05, 0.05, 0.05])]),
        table(&[("normal", [0.5, 0.2, 0.4]), ("doze", [0.4, 0.7, 0.5]), ("offbody", [0.05, 0.05, 0.05]), ("n", [0.05, 0.05, 0.05])]),
    )
}

fn filter() -> Filter {
    Filter::new(Model::parse(&model_json()).unwrap()).with_fixed_offset(0)
}

fn row(f: &mut Filter, ts: i64, recv: i64, away: bool, bedtime: bool) {
    f.watch(ts, recv, away, Some(bedtime), Some(Motion::Still), Some(Power::Doze));
}

#[test]
fn phone_absence_with_fresh_home_watch_rows_never_decides_away() {
    let mut f = filter();
    f.phone(0);
    let cost = f.model().cost.clone();
    for minute in (0..48 * 60).step_by(10) {
        row(&mut f, minute * MIN, minute * MIN, false, false);
        assert!(!f.posterior(minute * MIN).decide(&cost, None).away, "minute {minute}");
    }
}

#[test]
fn phone_absence_with_watch_silence_is_evidence_but_one_sighting_ends_it() {
    let mut f = filter();
    f.phone(0);
    for m in 0..60 {
        row(&mut f, m * MIN, m * MIN, false, false);
    }
    let cost = f.model().cost.clone();
    let later = f.posterior(60 * MIN + 300 * MIN);
    assert!(later.p[2] > later.p[0] && later.decide(&cost, None).away);
    f.phone(60 * MIN + 301 * MIN);
    let back = f.posterior(60 * MIN + 301 * MIN);
    assert!(back.p[2] < 0.01 && !back.decide(&cost, None).away);
}

#[test]
fn a_stale_sleep_row_fades_and_a_fresh_one_holds() {
    let mut f = filter();
    f.phone(0);
    row(&mut f, 0, 0, false, true);
    let cost = f.model().cost.clone();
    assert!(f.posterior(10 * MIN).decide(&cost, None).asleep);
    let stale = f.posterior(9 * HOUR);
    assert!(!stale.decide(&cost, None).asleep && stale.p[1] < 0.3, "{stale:?}");
}

#[test]
fn delivery_order_does_not_change_the_posterior() {
    let rows: Vec<(i64, bool)> = (0..8).map(|i| (i * 10 * MIN, i % 3 == 0)).collect();
    let mut late = filter();
    let mut live = filter();
    rows.iter().rev().for_each(|(ts, bed)| row(&mut late, *ts, 100 * MIN, false, *bed));
    rows.iter().for_each(|(ts, bed)| row(&mut live, *ts, 100 * MIN, false, *bed));
    assert_eq!(late.posterior(120 * MIN).p, live.posterior(120 * MIN).p);
}

fn absence_then_return(f: &mut Filter, every: i64) -> Vec<bool> {
    f.phone(0);
    row(f, 0, 0, false, false);
    let cost = f.model().cost.clone();
    assert!(f.posterior(300 * MIN).decide(&cost, None).away);
    for m in 100..290 {
        row(f, m * MIN, 300 * MIN, true, false);
    }
    (300..420).map(|m| {
        if (m - 300) % every == 0 {
            f.phone(m * MIN);
        }
        f.posterior(m * MIN).decide(&cost, None).away
    }).collect()
}

#[test]
fn a_buffered_batch_after_a_silent_absence_gives_one_continuous_away_span() {
    let flips = absence_then_return(&mut filter(), 1);
    assert!(flips.iter().all(|a| !*a));
}

#[test]
fn sparse_sightings_inside_the_grace_keep_the_return_home_without_pairs() {
    for every in [5, 15, 19] {
        let flips = absence_then_return(&mut filter(), every);
        assert!(flips.iter().all(|a| !*a), "cadence {every}: {flips:?}");
    }
}

#[test]
fn a_long_trip_stays_away_and_does_not_decay_back_home() {
    let mut f = filter();
    for m in 0..600 {
        f.phone(m * MIN);
        if m % 10 == 0 {
            row(&mut f, m * MIN, m * MIN, false, false);
        }
    }
    let cost = f.model().cost.clone();
    for hours in [10, 20, 36, 40, 60, 100] {
        let post = f.posterior(600 * MIN + hours * HOUR);
        assert!(post.decide(&cost, None).away, "hours {hours} {post:?}");
    }
}

#[test]
fn restart_rebuilds_the_phone_from_events_like_live_sightings() {
    let mut live = filter();
    for m in 0..=600 {
        live.phone(m * MIN);
    }
    let mut rebuilt = filter();
    rebuilt.phone_events(&[(0, true), (620 * MIN, false)], 700 * MIN);
    for m in (0..600).step_by(10) {
        row(&mut live, m * MIN, m * MIN, false, false);
        row(&mut rebuilt, m * MIN, m * MIN, false, false);
    }
    for at in [610, 700, 1500] {
        let (a, b) = (live.posterior(at * MIN), rebuilt.posterior(at * MIN));
        assert!(a.p.iter().zip(b.p).all(|(x, y)| (x - y).abs() < 1e-9), "{at} {a:?} {b:?}");
    }
}

#[test]
fn restart_without_sightings_is_not_evidence_of_absence() {
    let mut f = filter();
    for m in 0..30 {
        row(&mut f, m * MIN, m * MIN, false, false);
    }
    let cost = f.model().cost.clone();
    assert!(!f.posterior(30 * MIN + 100 * MIN).decide(&cost, None).away);
}

#[test]
fn the_filter_is_off_by_default_and_a_bad_model_path_stays_off() {
    assert!(Shadow::default().step(DAY, None).is_none());
    let mut off = Shadow::load(&FilterSection { enabled: false, model_path: "x".into() }, None);
    assert!(off.step(DAY, None).is_none());
    let mut broken = Shadow::load(&FilterSection { enabled: true, model_path: "does/not/exist.json".into() }, None);
    assert!(broken.step(DAY, None).is_none());
}

#[test]
fn a_model_with_missing_tables_is_rejected() {
    assert!(Model::parse("{}").is_err());
    let mut doc: serde_json::Value = serde_json::from_str(&model_json()).unwrap();
    assert!(Model::parse(&doc.to_string()).is_ok());
    let mut broken = doc.clone();
    broken["emit"]["power"].as_object_mut().unwrap().remove("doze");
    assert!(Model::parse(&broken.to_string()).is_err());
    let mut broken = doc.clone();
    broken["trans"]["0"]["7"] = broken["trans"]["0"]["1"].clone();
    assert!(Model::parse(&broken.to_string()).is_err());
    doc["emit"].as_object_mut().unwrap().remove("power");
    assert!(Model::parse(&doc.to_string()).is_err());
}

#[test]
fn shadow_logs_on_change_and_on_cadence_only() {
    let mut s = Shadow::with_model(Model::parse(&model_json()).unwrap());
    s.phone(0);
    s.watch(0, 0, false, Some(false), Some(Motion::Moving), Some(Power::Normal));
    let first = s.step(MIN, Some((false, false))).unwrap();
    assert_eq!(first.kind, crate::lake::kind::PRESENCE_POSTERIOR);
    assert!(s.step(2 * MIN, None).is_none());
    assert!(s.step(20 * MIN, None).is_some());
}

#[test]
fn a_model_outside_its_ranges_is_rejected() {
    let doc: serde_json::Value = serde_json::from_str(&model_json()).unwrap();
    for (path, value) in [("/lookback_h", 0.0), ("/lookback_h", 5000.0), ("/phone/eps_seen", 0.0), ("/phone/hold_min", -1.0), ("/cost/false_away", -2.0), ("/log_every_min", 0.0), ("/temper", 0.0)] {
        let mut bad = doc.clone();
        *bad.pointer_mut(path).unwrap() = serde_json::json!(value);
        assert!(Model::parse(&bad.to_string()).is_err(), "{path}");
    }
}

#[test]
fn a_watch_that_stopped_delivering_while_the_phone_was_home_makes_phone_absence_no_evidence() {
    let mut f = filter();
    f.phone(0);
    for m in 0..30 {
        row(&mut f, m * MIN, m * MIN, false, false);
    }
    for m in 30..600 {
        f.phone(m * MIN);
    }
    let cost = f.model().cost.clone();
    for minute in (600..600 + 12 * 60).step_by(10) {
        let post = f.posterior(minute * MIN);
        assert!(!post.decide(&cost, None).away, "minute {minute} {post:?}");
    }
}

#[test]
fn a_watch_that_was_alive_when_the_phone_vanished_still_detects_the_absence() {
    let mut f = filter();
    for m in 0..600 {
        f.phone(m * MIN);
        if m % 10 == 0 {
            row(&mut f, m * MIN, m * MIN, false, false);
        }
    }
    let cost = f.model().cost.clone();
    assert!(f.posterior(600 * MIN + 400 * MIN).decide(&cost, None).away);
}

#[test]
fn the_sleep_decision_has_hysteresis_from_one_cost_margin() {
    use crate::presfilter::{Decision, Posterior};
    let cost = filter().model().cost.clone();
    let post = Posterior { p: [0.25, 0.75, 0.0], silence_min: Some(1.0), phone_age_min: None };
    assert!(!post.decide(&cost, None).asleep);
    assert!(post.decide(&cost, Some(Decision { away: false, asleep: true })).asleep);
}
