use crate::config::Config;
use crate::window::*;
use crate::window_model_tests::{toy_bundle, toy_bundle_alt, toy_bundle_with};
use serde_json::json;

const MIN: i64 = 60_000;
const T0: i64 = 1_800_000_000_000 - 1_800_000_000_000 % MIN;

struct Sim {
    w: Windows,
    c: Config,
    t: i64,
    nodes: Vec<u64>,
    steady: Option<f64>,
    events: Vec<WinEvent>,
}

fn flat(v: f64, n: usize) -> Vec<f64> {
    vec![v; n]
}

fn ramp(from: f64, per_min: f64, n: usize) -> Vec<f64> {
    (1..=n).map(|i| from + per_min * i as f64).collect()
}

impl Sim {
    fn single(extra: &str) -> Self {
        let c = Config::parse(&format!("{extra}\n[[rooms]]\nname = 'a'\nnodes = [5]\n")).unwrap();
        let mut s = Self { w: Windows::default(), c, t: T0, nodes: vec![5], steady: None, events: Vec::new() };
        s.w.observe(&s.c, 5, PI_HEATING_DEMAND, 0.0, s.t - 50 * MIN);
        s
    }

    fn house(extra: &str) -> Self {
        let c = Config::parse(&format!("{extra}\n[building]\nroof_rooms = ['schlafzimmer']\n[[rooms]]\nname = 'wohnzimmer'\nnodes = [5]\n[[rooms]]\nname = 'schlafzimmer'\nnodes = [6]\n[[rooms]]\nname = 'kueche'\nnodes = [8]\n")).unwrap();
        let mut w = Windows::default();
        w.set_model(toy_bundle(&[("wohnzimmer", 5, 1.0), ("schlafzimmer", 6, 0.3), ("kueche", 8, 1.0)], 3.0));
        Self { w, c, t: T0, nodes: vec![5, 6, 8], steady: Some(40.0), events: Vec::new() }
    }

    fn valve(&mut self, v: f64) {
        self.w.observe(&self.c, 5, PI_HEATING_DEMAND, v, self.t);
    }

    fn minute(&mut self, temps: &[f64]) {
        self.t += MIN;
        for (node, temp) in self.nodes.clone().into_iter().zip(temps) {
            self.w.observe(&self.c, node, LOCAL_TEMPERATURE, *temp, self.t);
            if let Some(valve) = self.steady {
                self.w.observe(&self.c, node, PI_HEATING_DEMAND, valve, self.t);
                self.w.observe(&self.c, node, OCCUPIED_SETPOINT, 21.0, self.t);
            }
        }
        let found = self.w.step(&self.c, self.t, |_| [5.0, 2.0, 0.0]);
        self.events.extend(found);
    }

    fn run(&mut self, temps: Vec<f64>) {
        for temp in temps {
            self.minute(&vec![temp; self.nodes.len()]);
        }
    }

    fn drops(&mut self, per_min: [f64; 3], n: usize) {
        for k in 1..=n {
            self.minute(&[20.0 - per_min[0] * k as f64, 20.0 - per_min[1] * k as f64, 20.0 - per_min[2] * k as f64]);
        }
    }

    fn kinds(&self) -> Vec<&'static str> {
        self.events.iter().map(|e| e.kind).filter(|k| !k.starts_with("window_shadow")).collect()
    }

    fn of(&self, kind: &str) -> Vec<&WinEvent> {
        self.events.iter().filter(|e| e.kind == kind).collect()
    }

    fn open(&self) -> Vec<String> {
        let mut rooms: Vec<String> = self.w.open_rooms().into_iter().collect();
        rooms.sort();
        rooms
    }

    fn warm(extra: &str) -> Self {
        let mut s = Self::house(extra);
        s.run(flat(20.0, 30));
        s
    }
}

#[test]
fn a_house_alarm_opens_the_contributing_rooms_and_the_hold_times_out() {
    let mut s = Sim::warm("");
    assert!(s.events.is_empty());
    s.drops([0.3, 0.0, 0.3], 6);
    assert_eq!(s.kinds(), vec!["window_open", "window_open"], "{:?}", s.events);
    assert_eq!(s.open(), vec!["kueche", "wohnzimmer"]);
    let d = &s.of("window_open")[0].detail;
    assert_eq!((d["detector"].as_str(), d["source"].as_str(), d["bundle"].as_str()), (Some("v3"), Some("auto"), Some("toy")));
    assert!(d["house"].as_f64().unwrap() > d["threshold"].as_f64().unwrap() && d["threshold"] == 3.0);
    assert_eq!(d["rooms"], json!(["wohnzimmer", "kueche"]));
    assert!(d["z"]["wohnzimmer"].as_f64().unwrap() >= 1.0 && d["z"]["schlafzimmer"].as_f64().unwrap().abs() < 1e-9);
    let opened = s.t;
    for k in 7..=25 {
        s.minute(&[20.0 - 0.3 * k as f64, 20.0, 20.0 - 0.3 * k as f64]);
    }
    assert_eq!((s.open().len(), s.t - opened), (2, 19 * MIN), "still held after 19 min");
    s.minute(&[12.0, 20.0, 12.0]);
    assert_eq!(s.t - opened, 20 * MIN);
    let closes = s.of("window_close");
    assert_eq!(closes.len(), 2, "{:?}", s.events);
    assert!(closes.iter().all(|e| e.detail["reason"] == "timeout" && e.detail["open_minutes"].as_f64().unwrap() >= 20.0));
    assert!(s.open().is_empty());
}

#[test]
fn a_closed_window_is_not_rearmed_for_thirty_minutes() {
    let mut s = Sim::warm("");
    s.drops([0.3, 0.0, 0.3], 80);
    let opens: Vec<i64> = s.events.iter().enumerate().filter(|(_, e)| e.kind == "window_open" && e.room == "wohnzimmer").map(|(i, _)| i as i64).collect();
    assert_eq!(opens.len(), 2, "open, hold 20 min, rearm 30 min, open again: {:?}", s.kinds());
    assert!(s.of("window_suppressed").iter().any(|e| e.detail["reason"] == "rearm"));
}

#[test]
fn only_rooms_above_the_room_level_get_frost_and_the_attic_never_does() {
    let mut s = Sim::warm("");
    s.drops([0.4, 0.0, 0.05], 8);
    assert_eq!(s.open(), vec!["wohnzimmer"], "{:?}", s.events);
    let mut s = Sim::warm("");
    s.drops([0.3, 0.3, 0.3], 6);
    assert_eq!(s.open(), vec!["kueche", "wohnzimmer"], "the roof room contributes score but is not opened");
    let mut s = Sim::warm("[window]\nroom_z = 100.0");
    s.drops([0.4, 0.0, 0.05], 8);
    assert_eq!(s.open(), vec!["kueche", "wohnzimmer"], "no room above the level: every ground floor thermostat room");
}

#[test]
fn vetoes_keep_single_rooms_closed() {
    let mut s = Sim::warm("");
    s.w.note_decrease("wohnzimmer", s.t);
    s.drops([0.3, 0.0, 0.3], 6);
    assert_eq!(s.open(), vec!["kueche"]);
    assert!(s.of("window_suppressed").iter().any(|e| e.room == "wohnzimmer" && e.detail["reason"] == "setpoint"));
    let mut s = Sim::warm("");
    s.w.set_context([("wohnzimmer".to_string(), RoomCtx { hold: true, away: false, away_fresh: false })]);
    s.drops([0.3, 0.0, 0.3], 6);
    assert_eq!(s.open(), vec!["kueche"]);
    assert!(s.of("window_suppressed").iter().any(|e| e.detail["reason"] == "manual_hold"));
    let mut s = Sim::warm("");
    s.w.set_context(["wohnzimmer", "kueche"].map(|r| (r.to_string(), RoomCtx { hold: false, away: true, away_fresh: true })));
    s.drops([0.3, 0.0, 0.3], 6);
    assert!(s.open().is_empty() && s.of("window_open").is_empty());
    assert_eq!(s.of("window_suppressed").len(), 2);
}

#[test]
fn suppressed_window_alarms_still_block_boosts() {
    let mut s = Sim::warm("");
    s.w.note_decrease("wohnzimmer", s.t);
    s.drops([0.3, 0.0, 0.3], 6);
    assert!(s.w.open_ago_min("wohnzimmer", s.t).is_some_and(|a| a < 1.0));
    assert!(s.w.open_ago_min("kueche", s.t).is_some_and(|a| a < 1.0));
    for ctx in [RoomCtx { hold: true, away: false, away_fresh: false }, RoomCtx { hold: false, away: true, away_fresh: true }] {
        let mut s = Sim::warm("");
        s.w.set_context(["wohnzimmer", "kueche"].map(|r| (r.to_string(), ctx.clone())));
        s.drops([0.3, 0.0, 0.3], 6);
        assert!(s.open().is_empty() && s.w.open_ago_min("wohnzimmer", s.t).is_some(), "{ctx:?}");
    }
    let quiet = Sim::warm("");
    assert_eq!(quiet.w.open_ago_min("wohnzimmer", quiet.t), None);
}

fn supply_incident(extra: &str) -> Sim {
    let mut s = Sim::single(extra);
    s.w.set_model(toy_bundle(&[("a", 5, 1.0)], 3.0));
    s.steady = Some(100.0);
    s.run(flat(19.0, 5));
    s.run(ramp(19.0, -0.0155, 120));
    s
}

#[test]
fn a_boiler_supply_outage_vetoes_the_alarm() {
    let mut s = supply_incident("");
    assert!(s.w.no_supply_rooms().contains("a"));
    s.run(ramp(17.14, -0.2, 25));
    assert!(s.of("window_open").is_empty(), "{:?}", s.events);
    let mut off = supply_incident("[supply]
enabled = false");
    off.run(ramp(17.14, -0.2, 25));
    assert!(!off.of("window_open").is_empty(), "the same drop without the outage is an alarm");
}

#[test]
fn no_bundle_or_disabled_means_no_detection_and_heating_is_unaffected() {
    let mut s = Sim::warm("");
    s.w = Windows::default();
    s.drops([0.3, 0.0, 0.3], 30);
    assert!(s.kinds().is_empty() && s.open().is_empty());
    assert!(s.events.iter().all(|e| e.kind == "window_shadow_drop1k"));
    assert_eq!(s.w.view("wohnzimmer", s.t)["state"], "closed");
    let mut off = Sim::warm("[window]\nenabled = false");
    off.drops([0.3, 0.0, 0.3], 30);
    assert!(off.events.is_empty());
}

#[test]
fn a_watch_answer_that_says_closed_ends_an_auto_window_but_open_changes_nothing() {
    let mut s = Sim::warm("");
    s.drops([0.3, 0.0, 0.3], 6);
    let prompt = s.w.prompt(&s.c.window, s.t).unwrap();
    assert_eq!((prompt["question"].as_str(), prompt["room"].as_str().is_some_and(|r| r == "wohnzimmer" || r == "kueche")), (Some("open"), true));
    let id = prompt["id"].as_str().unwrap().to_string();
    assert!(s.w.label("wohnzimmer", s.t, true, Some(&id), Some("l1"), s.t).is_none());
    assert_eq!(s.open().len(), 2);
    let e = s.w.label("wohnzimmer", s.t, false, Some(&id), Some("l2"), s.t).unwrap();
    assert_eq!((e.kind, e.detail["reason"].clone()), ("window_close", json!("label")));
    assert_eq!(s.open(), vec!["kueche"]);
    assert!(s.w.label("wohnzimmer", s.t, false, Some(&id), Some("l3"), s.t).is_none());
}

#[test]
fn a_closed_episode_is_reported_after_the_label_grace_with_the_score() {
    let mut s = Sim::warm("");
    s.drops([0.3, 0.0, 0.3], 6);
    s.w.manual("kueche", false, s.t);
    s.w.manual("wohnzimmer", false, s.t);
    assert!(s.of("window_episode").is_empty());
    s.run(flat(18.5, 26));
    let episodes = s.of("window_episode");
    assert_eq!(episodes.len(), 2, "{:?}", s.kinds());
    let d = &episodes[0].detail;
    assert_eq!((d["detector"].as_str(), d["source"].as_str(), d["end_reason"].as_str(), d["label"].as_str()), (Some("v3"), Some("auto"), Some("manual"), Some("none")));
    assert!(d["house"].as_f64().unwrap() > 3.0);
}

#[test]
fn manual_override_opens_and_closes_regardless_of_temperature() {
    let mut s = Sim::single("");
    s.run(flat(21.0, 5));
    let e = s.w.manual("a", true, s.t).unwrap();
    assert_eq!((e.kind, e.detail["source"].clone()), ("window_open", json!("manual")));
    assert!(s.w.manual("a", true, s.t).is_none());
    s.run(ramp(21.0, 0.3, 30));
    assert_eq!(s.w.view("a", s.t)["state"], "open");
    assert_eq!(s.w.view("a", s.t)["source"], "manual");
    let e = s.w.manual("a", false, s.t).unwrap();
    assert_eq!((e.kind, e.detail["reason"].clone()), ("window_close", json!("manual")));
    assert!(s.w.manual("a", false, s.t).is_none());
    assert!(s.w.open_rooms().is_empty());
}

#[test]
fn manual_open_times_out() {
    let mut s = Sim::single("[window]\nmanual_max_min = 30.0");
    s.run(flat(21.0, 5));
    s.w.manual("a", true, s.t);
    s.run(flat(21.0, 29));
    assert_eq!(s.w.view("a", s.t)["state"], "open");
    s.run(flat(21.0, 2));
    assert_eq!(s.w.view("a", s.t)["state"], "closed");
    assert_eq!(s.of("window_close")[0].detail["reason"], "manual_timeout");
}

#[test]
fn metrics_expose_state_and_evidence_per_room() {
    let mut s = Sim::warm("");
    s.drops([0.3, 0.0, 0.3], 6);
    let m = s.w.metrics();
    assert!(m.contains("heatd_window_state{room=\"wohnzimmer\"} 1") && m.contains("heatd_window_auto_opens_total{room=\"kueche\"} 1") && m.contains("heatd_window_z{room=\"wohnzimmer\"} 1.") && m.contains("heatd_window_house_score "), "{m}");
    assert_eq!(s.w.view("wohnzimmer", s.t)["model"], "toy");
}

#[test]
fn restart_replays_the_lake_so_the_stream_is_warm_again() {
    let dir = tempfile::tempdir().unwrap();
    let sink = crate::lake::Sink::open(crate::lake::LakeConfig::new(dir.path())).unwrap();
    let now_ms = crate::lake::now_us() / 1000 / MIN * MIN;
    let row = |min_ago: i64, attribute: u32, v: i64| crate::lake::AttributeReport { ts: (now_ms - min_ago * MIN) * 1000, node: 5, cluster: 513, attribute, dtype: "int".into(), v_i64: Some(v), source: "poll".into(), fw: "1".into(), ..Default::default() };
    for min_ago in 0..60 {
        for (attribute, v) in [(0, 2000), (8, 40), (18, 2100)] {
            sink.append(row(min_ago, attribute, v)).unwrap();
        }
    }
    sink.flush().unwrap();
    let mut s = Sim::single("");
    s.w = Windows::default();
    s.w.set_model(toy_bundle(&[("a", 5, 1.0)], 3.0));
    assert_eq!(s.w.rebuild(&s.c, dir.path(), now_ms), 180);
    assert!(s.w.view("a", now_ms)["z"].is_null() && s.w.open_rooms().is_empty() && s.events.is_empty());
    s.t = now_ms;
    s.steady = Some(40.0);
    s.run(flat(20.0, 1));
    assert!(s.w.view("a", s.t)["z"].is_null(), "no weather yet in the replayed history");
    s.run(flat(20.0, 20));
    assert!(s.w.view("a", s.t)["z"].as_f64().is_some(), "{}", s.w.view("a", s.t));
}

fn incident() -> Sim {
    let mut s = Sim::single("");
    s.run(flat(19.0, 5));
    s.valve(100.0);
    s.run(ramp(19.0, -0.0155, 120));
    s
}

fn supply_events(s: &Sim) -> Vec<&WinEvent> {
    s.events.iter().filter(|e| e.kind == "supply").collect()
}

#[test]
fn valve_wide_open_without_temperature_rise_is_no_supply() {
    let s = incident();
    let ev = supply_events(&s);
    assert_eq!(ev.len(), 1, "{:?}", s.events);
    assert_eq!(ev[0].detail["state"], "start");
    assert!(s.w.no_supply_rooms().contains("a"));
    assert_eq!(s.w.view("a", s.t)["no_supply_since"].as_i64(), ev[0].detail["since_ms"].as_i64());
}

#[test]
fn rising_radiator_with_wide_open_valve_is_normal_heating() {
    let mut s = Sim::single("");
    s.run(flat(19.0, 5));
    s.valve(100.0);
    s.run(ramp(19.0, 0.03, 120));
    assert!(supply_events(&s).is_empty());
}

#[test]
fn no_supply_ends_when_the_radiator_heats_up_again() {
    let mut s = incident();
    s.run(ramp(17.1, 0.1, 20));
    let ev = supply_events(&s);
    assert_eq!(ev.len(), 2, "{:?}", s.events);
    assert_eq!(ev[1].detail["state"], "end");
    assert!(ev[1].detail["duration_min"].as_f64().unwrap() > 100.0);
    assert!(s.w.no_supply_rooms().is_empty());
}

#[test]
fn learned_supply_window_is_the_median_of_episodes() {
    use chrono::{Local, TimeZone};
    let ms = |d: u32, h: u32, m: u32| Local.with_ymd_and_hms(2026, 10, d, h, m, 0).unwrap().timestamp_millis();
    let eps = vec![(ms(20, 23, 40), ms(21, 6, 40)), (ms(21, 23, 45), ms(22, 6, 45)), (ms(22, 23, 50), ms(23, 6, 50))];
    let v = supply_window(&eps);
    assert_eq!((v["from"].as_str(), v["to"].as_str()), (Some("23:45"), Some("06:45")));
    assert!(v["label"].as_str().unwrap().contains("Kessel liefert nicht: ~23:45-06:45"));
    assert!(supply_window(&eps[..1]).is_null());
}

#[test]
fn a_flat_stale_temperature_never_starts_no_supply() {
    let mut s = Sim::single("");
    s.run(flat(19.0, 5));
    s.valve(100.0);
    s.run(flat(19.0, 10));
    for _ in 0..120 {
        s.t += MIN;
        let found = s.w.step(&s.c, s.t, |_| [f64::NAN; 3]);
        s.events.extend(found);
    }
    assert!(supply_events(&s).is_empty() && s.w.no_supply_rooms().is_empty(), "{:?}", s.events);
    s.run(flat(17.0, 4));
    assert!(s.kinds().is_empty(), "{:?}", s.events);
}

#[test]
fn stale_node_data_never_triggers_a_pi_reset() {
    let s = Sim::single("");
    let mut w = Windows::default();
    let t = s.t;
    w.observe(&s.c, 5, LOCAL_TEMPERATURE, 22.0, t);
    w.observe(&s.c, 5, PI_HEATING_DEMAND, 100.0, t);
    assert!(w.overshoot_due(&s.c.supply, 5, 20.0, t, 900_000).is_none());
    assert!(w.overshoot_due(&s.c.supply, 5, 20.0, t + 16 * MIN, 36_000_000).is_some());
    let mut w = Windows::default();
    w.observe(&s.c, 5, LOCAL_TEMPERATURE, 22.0, t);
    w.observe(&s.c, 5, PI_HEATING_DEMAND, 100.0, t);
    w.overshoot_due(&s.c.supply, 5, 20.0, t, 900_000);
    assert!(w.overshoot_due(&s.c.supply, 5, 20.0, t + 16 * MIN, 900_000).is_none());
    assert!(w.local_temp(5, t + 16 * MIN, 900_000).is_none() && w.local_temp(5, t + MIN, 900_000) == Some(22.0));
}

fn channel_sim(thresholds: &[(&str, f64)]) -> Sim {
    let mut s = Sim::house("");
    s.w.set_model(toy_bundle_with(&[("wohnzimmer", 5, 1.0), ("schlafzimmer", 6, 0.3), ("kueche", 8, 1.0)], thresholds));
    s.run(flat(20.0, 30));
    s
}

fn alt_sim(extra: &str, thresholds: &[(&str, f64)], alt: &[(&str, f64)]) -> Sim {
    let mut s = Sim::house(extra);
    s.w.set_model(toy_bundle_alt(&[("wohnzimmer", 5, 1.0), ("schlafzimmer", 6, 0.3), ("kueche", 8, 1.0)], thresholds, alt));
    s.run(flat(20.0, 30));
    s
}

fn alt_events(s: &Sim, state: &str) -> Vec<String> {
    s.of("window_shadow").iter().filter(|e| e.detail["detector"] == "v3_alt" && e.detail["state"] == state).map(|e| e.room.clone()).collect()
}

#[test]
fn the_alternative_v3_detector_is_off_unless_enabled() {
    let mut s = alt_sim("", &[("house", 100.0), ("wohnzimmer", 50.0)], &[("wohnzimmer", 3.0)]);
    s.drops([0.3, 0.0, 0.0], 12);
    assert!(s.of("window_shadow").is_empty() && s.open().is_empty(), "{:?}", s.events);
    assert_eq!(s.w.view("wohnzimmer", s.t)["shadow_v3"], json!({"open": false, "since_ts": null, "opens": 0}));
}

#[test]
fn the_alternative_v3_detector_opens_in_shadow_with_its_own_thresholds_and_never_touches_the_live_state() {
    let mut s = alt_sim("[window.shadow]\nenabled = true", &[("house", 100.0), ("wohnzimmer", 50.0)], &[("wohnzimmer", 3.0)]);
    s.drops([0.3, 0.0, 0.0], 12);
    assert_eq!(alt_events(&s, "open"), vec!["wohnzimmer"], "{:?}", s.events);
    assert!(s.open().is_empty() && s.of("window_open").is_empty());
    let d = &s.of("window_shadow")[0].detail;
    assert_eq!((d["channel"].as_str(), d["threshold"].as_f64(), d["live_threshold"].as_f64(), d["bundle"].as_str()), (Some("wohnzimmer"), Some(3.0), Some(50.0), Some("toy")));
    assert_eq!(s.w.view("wohnzimmer", s.t)["shadow_v3"]["open"], json!(true));
    let opened = s.t;
    for _ in 0..30 {
        s.minute(&[5.0, 20.0, 20.0]);
    }
    assert_eq!(alt_events(&s, "close"), vec!["wohnzimmer"]);
    assert!(s.of("window_shadow").iter().any(|e| e.detail["state"] == "close" && e.detail["open_minutes"].as_f64().unwrap() >= 20.0 && s.t - opened >= 20 * MIN));
}

#[test]
fn a_stricter_alternative_threshold_stays_silent_while_live_opens() {
    let mut s = alt_sim("[window.shadow]\nenabled = true", &[("house", 100.0), ("wohnzimmer", 3.0)], &[("wohnzimmer", 50.0)]);
    s.drops([0.3, 0.0, 0.0], 12);
    assert_eq!(s.open(), vec!["wohnzimmer"]);
    assert!(alt_events(&s, "open").is_empty(), "{:?}", s.events);
}

#[test]
fn the_alternative_room_level_picks_its_own_rooms_for_a_house_alarm() {
    let mut s = alt_sim("[window.shadow]\nenabled = true\nroom_z = 100.0", &[("house", 3.0)], &[]);
    s.drops([0.4, 0.0, 0.05], 8);
    assert_eq!(s.open(), vec!["wohnzimmer"]);
    assert_eq!(alt_events(&s, "open"), vec!["wohnzimmer", "kueche"]);
}

#[test]
fn a_room_channel_alarm_opens_only_that_room_with_its_reason_in_event_and_prompt() {
    let mut s = channel_sim(&[("house", 100.0), ("wohnzimmer", 3.0)]);
    s.drops([0.3, 0.0, 0.0], 12);
    assert_eq!(s.open(), vec!["wohnzimmer"], "{:?}", s.events);
    let opens = s.of("window_open");
    assert_eq!(opens.len(), 1);
    let d = &opens[0].detail;
    assert_eq!((d["channel"].as_str(), d["threshold"].as_f64(), d["rooms"].clone()), (Some("wohnzimmer"), Some(3.0), json!(["wohnzimmer"])));
    let reason = d["reason"].as_str().unwrap();
    assert!(reason.starts_with("wohnzimmer ") && reason.contains("K below forecast") && reason.contains("% open"), "{reason}");
    let prompt = s.w.prompt(&s.c.window, s.t).unwrap();
    assert_eq!((prompt["room"].as_str(), prompt["reason"].as_str()), (Some("wohnzimmer"), Some(reason)));
}

#[test]
fn a_house_alarm_gives_every_opened_room_its_own_reason_and_the_top_room_the_prompt() {
    let mut s = Sim::warm("");
    s.drops([0.3, 0.0, 0.3], 6);
    let opens = s.of("window_open");
    assert_eq!(opens.len(), 2);
    assert!(opens.iter().all(|e| e.detail["channel"] == "house" && e.detail["reason"].as_str().unwrap().starts_with("house score ") && e.detail["reason"].as_str().unwrap().contains(e.room.as_str())));
    let prompt = s.w.prompt(&s.c.window, s.t).unwrap();
    assert!(opens.iter().any(|e| e.detail["reason"] == prompt["reason"]));
}

#[test]
fn a_room_alarm_respects_the_vetoes_of_that_room() {
    let mut s = channel_sim(&[("house", 100.0), ("wohnzimmer", 3.0)]);
    s.w.note_decrease("wohnzimmer", s.t);
    s.drops([0.3, 0.0, 0.0], 12);
    assert!(s.open().is_empty() && s.of("window_suppressed").iter().any(|e| e.room == "wohnzimmer" && e.detail["reason"] == "setpoint"), "{:?}", s.events);
}

#[test]
fn open_ago_covers_the_house_channel_close_and_a_restored_event() {
    let mut s = Sim::warm("");
    assert_eq!(s.w.open_ago_min("kueche", s.t), None);
    s.drops([0.3, 0.0, 0.3], 6);
    assert_eq!(s.w.open_ago_min("kueche", s.t), Some(0.0));
    assert_eq!(s.w.open_ago_min("schlafzimmer", s.t), None);
    for k in 7..=26 {
        s.minute(&[20.0 - 0.3 * k as f64, 20.0, 20.0 - 0.3 * k as f64]);
    }
    assert!(s.open().is_empty());
    let closed = s.t;
    assert_eq!(s.w.open_ago_min("kueche", closed + 30 * MIN), Some(30.0));
    s.w.note_open("schlafzimmer", closed - 10 * MIN);
    assert_eq!(s.w.open_ago_min("schlafzimmer", closed), Some(10.0));
    s.w.note_open("schlafzimmer", closed - 50 * MIN);
    assert_eq!(s.w.open_ago_min("schlafzimmer", closed), Some(10.0));
}

#[test]
fn the_alternative_v3_detector_obeys_the_hold_away_setpoint_and_rearm_gates() {
    let cfg = "[window.shadow]\nenabled = true";
    let thr = [("house", 100.0), ("wohnzimmer", 50.0)];
    let alt = [("wohnzimmer", 3.0)];
    for ctx in [RoomCtx { hold: true, away: false, away_fresh: false }, RoomCtx { hold: false, away: true, away_fresh: true }] {
        let mut s = alt_sim(cfg, &thr, &alt);
        s.w.set_context([("wohnzimmer".to_string(), ctx.clone())]);
        s.drops([0.3, 0.0, 0.0], 12);
        assert!(alt_events(&s, "open").is_empty(), "{ctx:?} {:?}", s.events);
    }
    let mut s = alt_sim(cfg, &thr, &alt);
    s.w.note_decrease("wohnzimmer", s.t);
    s.drops([0.3, 0.0, 0.0], 12);
    assert!(alt_events(&s, "open").is_empty(), "{:?}", s.events);
    let mut s = alt_sim(cfg, &thr, &alt);
    s.drops([0.3, 0.0, 0.0], 80);
    assert_eq!(alt_events(&s, "open").len(), 2, "{:?}", s.events);
    assert_eq!(alt_events(&s, "close").len(), 1, "{:?}", s.events);
}

#[test]
fn the_alternative_room_level_defaults_to_the_live_one() {
    let mut s = alt_sim("[window.shadow]
enabled = true", &[("house", 3.0)], &[]);
    s.drops([0.4, 0.0, 0.05], 8);
    assert_eq!(s.open(), vec!["wohnzimmer"]);
    assert_eq!(alt_events(&s, "open"), vec!["wohnzimmer"]);
}

#[test]
fn the_alternative_v3_detector_leaves_every_live_event_and_open_room_identical() {
    let live: &[(&str, f64)] = &[("house", 3.0), ("wohnzimmer", 3.0), ("kueche", 50.0)];
    let alt: &[(&str, f64)] = &[("house", 1.0), ("wohnzimmer", 50.0), ("kueche", 1.0)];
    let run = |extra: &str| {
        let mut s = alt_sim(extra, live, alt);
        let mut trace = Vec::new();
        for pattern in [[0.3, 0.0, 0.2], [0.0, 0.0, 0.0], [0.0, 0.2, 0.3]] {
            s.drops(pattern, 10);
            for _ in 0..70 {
                s.minute(&[20.0, 20.0, 20.0]);
                let mut view = s.w.view("wohnzimmer", s.t);
                view.as_object_mut().unwrap().remove("shadow_v3");
                trace.push((s.open(), view));
            }
        }
        let events: Vec<_> = s.events.iter().filter(|e| e.kind != "window_shadow" || e.detail["detector"] != "v3_alt").map(|e| (e.kind, e.room.clone(), e.detail.clone())).collect();
        (events, trace, alt_events(&s, "open").len())
    };
    let (off_events, off_trace, off_alt) = run("");
    let (on_events, on_trace, on_alt) = run("[window.shadow]\nenabled = true\nroom_z = 1.5");
    assert!(off_events.iter().any(|e| e.0 == "window_open"));
    assert_eq!(off_alt, 0);
    assert!(on_alt > 0);
    assert_eq!(off_events, on_events);
    assert_eq!(off_trace, on_trace);
}

fn drop1k_events(s: &Sim, state: &str) -> Vec<(String, f64)> {
    s.of("window_shadow_drop1k").iter().filter(|e| e.detail["state"] == state).map(|e| (e.room.clone(), e.detail["open_minutes"].as_f64().unwrap_or(0.0))).collect()
}

#[test]
fn drop1k_opens_on_a_one_kelvin_drop_and_ignores_a_smaller_one() {
    let mut s = alt_sim("", &[("house", 100.0), ("wohnzimmer", 100.0), ("kueche", 100.0)], &[]);
    s.drops([0.12, 0.0, 0.0], 12);
    let view = s.w.view("wohnzimmer", s.t)["shadow_drop1k"].clone();
    assert_eq!((view["open"].clone(), view["opens"].clone(), view["close_after_min"].clone(), view["scored"].clone()), (json!(true), json!(1), json!(20.0), json!(false)));
    assert!(view["since_ts"].as_i64().is_some());
    assert_eq!(drop1k_events(&s, "open").into_iter().map(|e| e.0).collect::<Vec<_>>(), vec!["wohnzimmer"]);
    let mut small = alt_sim("", &[("house", 100.0), ("wohnzimmer", 100.0), ("kueche", 100.0)], &[]);
    small.drops([0.08, 0.0, 0.0], 10);
    assert!(drop1k_events(&small, "open").is_empty());
    assert_eq!(small.w.view("wohnzimmer", small.t)["shadow_drop1k"]["open"], json!(false));
}

#[test]
fn drop1k_closes_after_the_per_room_duration() {
    let mut s = alt_sim("", &[("house", 100.0), ("wohnzimmer", 100.0), ("kueche", 100.0)], &[]);
    s.drops([0.12, 0.0, 0.12], 12);
    for _ in 0..40 {
        s.minute(&[18.5, 20.0, 18.5]);
    }
    let closes = drop1k_events(&s, "close");
    let minutes = |room: &str| closes.iter().find(|c| c.0 == room).map(|c| c.1).unwrap();
    assert!((12.0..13.0).contains(&minutes("kueche")) && (20.0..21.0).contains(&minutes("wohnzimmer")), "{closes:?}");
    assert_eq!(s.w.view("kueche", s.t)["shadow_drop1k"]["open"], json!(false));
}

#[test]
fn drop1k_marks_rooms_with_an_air_sensor_as_scored() {
    let s = alt_sim("[[devices]]\nnode = 20\nkind = 'air'\nrole = 'air'\nroom = 'kueche'\n[[devices]]\nnode = 21\nkind = 'climate'\nrole = 'sink'\nroom = 'schlafzimmer'\n", &[], &[]);
    let scored = |room: &str| s.w.view(room, s.t)["shadow_drop1k"]["scored"].clone();
    assert_eq!((scored("kueche"), scored("schlafzimmer"), scored("wohnzimmer")), (json!(true), json!(true), json!(false)));
}

fn drop1k_opens_after(raw_drop: f64) -> usize {
    let mut s = alt_sim("", &[("house", 100.0)], &[]);
    for k in 1..=10 {
        s.minute(&[20.0 - raw_drop * k as f64 / 10.0, 20.0, 20.0]);
    }
    drop1k_events(&s, "open").len()
}

#[test]
fn drop1k_threshold_includes_the_outdoor_decay_term() {
    assert_eq!((drop1k_opens_after(1.10), drop1k_opens_after(1.20)), (0, 1));
}

#[test]
fn drop1k_carries_in_the_pre_drop_level_reported_long_before() {
    let mut s = alt_sim("", &[("house", 100.0)], &[]);
    s.nodes = vec![5];
    s.steady = None;
    for (gap, temp) in [(12, 19.5), (6, 19.0), (6, 18.8)] {
        for _ in 0..gap - 1 {
            s.t += MIN;
            let found = s.w.step(&s.c, s.t, |_| [5.0, 2.0, 0.0]);
            s.events.extend(found);
        }
        s.minute(&[temp]);
    }
    assert_eq!(drop1k_events(&s, "open").len(), 1, "{:?}", s.events);
}

#[test]
fn drop1k_view_close_after_is_null_before_the_first_step() {
    let s = Sim::single("");
    assert_eq!(s.w.view("a", s.t)["shadow_drop1k"]["close_after_min"], json!(null));
}

#[test]
fn drop1k_never_changes_the_live_window_state() {
    let run = |extra: &str| {
        let mut s = alt_sim(extra, &[("house", 3.0)], &[]);
        for pattern in [[0.3, 0.0, 0.2], [0.0, 0.0, 0.0], [0.0, 0.2, 0.3]] {
            s.drops(pattern, 10);
            for _ in 0..70 {
                s.minute(&[20.0, 20.0, 20.0]);
            }
        }
        let mut views: Vec<_> = ["wohnzimmer", "schlafzimmer", "kueche"].iter().map(|r| s.w.view(r, s.t)).collect();
        views.iter_mut().for_each(|v| drop(v.as_object_mut().unwrap().remove("shadow_drop1k")));
        let events: Vec<_> = s.events.iter().filter(|e| e.kind != "window_shadow_drop1k").map(|e| (e.kind, e.room.clone(), e.detail.clone())).collect();
        (events, views, s.open(), drop1k_events(&s, "open").len())
    };
    let (off_events, off_views, off_open, off_n) = run("[window.drop1k]\nenabled = false");
    let (on_events, on_views, on_open, on_n) = run("");
    assert!(off_events.iter().any(|e| e.0 == "window_open"));
    assert_eq!((off_n, on_n > 0), (0, true));
    assert_eq!((off_events, off_views, off_open), (on_events, on_views, on_open));
}

#[test]
fn setback_off_rooms_log_a_suppressed_alarm_and_never_open() {
    let mut s = Sim::warm("[window]\nsetback_off = ['wohnzimmer']\n");
    s.drops([0.3, 0.0, 0.3], 12);
    assert_eq!(s.open(), vec!["kueche"], "{:?}", s.events);
    let sup = s.of("window_suppressed");
    assert_eq!(sup.len(), 1, "{:?}", s.events);
    assert_eq!((sup[0].room.as_str(), sup[0].detail["reason"].as_str()), ("wohnzimmer", Some("setback_off")));
    assert!(s.w.open_ago_min("wohnzimmer", s.t).is_none());
}
