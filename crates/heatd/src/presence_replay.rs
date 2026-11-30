use crate::config::Config;
use crate::presfilter::{Decision, Filter, Model, Posterior};
use crate::rules::{in_sleep_hours, Occupancy, Presence, Sample, Tracker, Transition};
use crate::storage::{Motion, Power, StateRow};
use std::path::Path;

const MIN: i64 = 60_000;
const DEVICE: &str = "pixel-watch";
const GRACE_MS: i64 = 20 * MIN;
const LOCAL_OFFSET_MS: i64 = 60 * MIN;
const LOOKBACK_MS: i64 = 72 * 60 * MIN;

struct Row {
    kind: char,
    t: i64,
    ts: i64,
    away: bool,
    motion: Option<Motion>,
    power: Option<Power>,
    bedtime: Option<bool>,
}

fn utc(text: &str) -> i64 {
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M").unwrap().and_utc().timestamp_millis()
}

fn clock(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms).unwrap().format("%m-%d %H:%M").to_string()
}

fn field<T: serde::de::DeserializeOwned>(text: &str) -> Option<T> {
    (!text.is_empty()).then(|| serde_json::from_str(&format!("\"{text}\"")).unwrap())
}

fn env_utc(name: &str) -> Option<i64> {
    std::env::var(name).ok().map(|v| utc(&format!("2026-{}", v.replace(' ', "T"))))
}

fn rows(dir: &Path) -> Vec<Row> {
    let text = std::fs::read_to_string(dir.join("rows.csv")).expect("rows.csv");
    let mut out: Vec<Row> = text
        .lines()
        .skip(1)
        .map(|line| {
            let c: Vec<&str> = line.split(',').collect();
            Row { kind: c[0].chars().next().unwrap(), t: c[1].parse().unwrap(), ts: c[2].parse().unwrap(), away: c[3] == "1", motion: field(c[4]), power: field(c[5]), bedtime: c.get(6).and_then(|b| (!b.is_empty()).then_some(*b == "1")) }
        })
        .collect();
    if let Some(every) = std::env::var("HEATD_PRESENCE_SIGHT_EVERY").ok().and_then(|v| v.parse::<i64>().ok()) {
        let mut last = i64::MIN;
        out.retain(|r| {
            if r.kind != 'P' {
                return true;
            }
            let keep = r.t - last > MIN || (r.t / MIN) % every == 0;
            last = r.t;
            keep
        });
    }
    if let Some(cut) = env_utc("HEATD_PRESENCE_CUT") {
        out.retain(|r| r.t <= cut);
    }
    if let Some(at) = env_utc("HEATD_PRESENCE_RESTART") {
        out.push(Row { kind: 'R', t: at, ts: 0, away: false, motion: None, power: None, bedtime: None });
        out.sort_by_key(|r| r.t);
    }
    out
}

fn truth(dir: &Path) -> Vec<(i64, i64)> {
    let text = std::fs::read_to_string(dir.join("truth.csv")).expect("truth.csv");
    text.lines()
        .skip(1)
        .map(|l| {
            let (a, b) = l.split_once(',').unwrap();
            (a.parse().unwrap(), b.parse().unwrap())
        })
        .collect()
}

fn feed(tracker: &mut Tracker, row: &Row, guard: f64) -> Vec<(String, Transition)> {
    tracker.ingest(DEVICE, Sample { ts: row.ts, received_ms: row.t, away: row.away, motion: row.motion, power: row.power, heartbeat: Some(false) }, guard)
}

fn warm(tracker: &mut Tracker, history: &[&Row], now_ms: i64, guard: f64) {
    let rows: Vec<StateRow> = history.iter().map(|r| StateRow { device: DEVICE.into(), ts: r.ts, received_ms: r.t, away: r.away, motion: r.motion, power: r.power, bedtime: r.bedtime }).collect();
    tracker.warm(&rows, now_ms, guard);
}

#[derive(Clone, Copy)]
struct Tick {
    t: i64,
    state: bool,
    occupancy: bool,
    filter_away: Option<bool>,
    filter_asleep: Option<bool>,
    old_sleep: bool,
    truth_sleep: bool,
    posterior: Option<Posterior>,
}

const SLEEP_HOLD_MS: i64 = 120 * MIN;
const SLEEP_CAP_MS: i64 = 720 * MIN;

fn sleep_truth(input: &[Row]) -> Vec<(i64, i64)> {
    let mut rows: Vec<&Row> = input.iter().filter(|r| r.kind == 'W' && r.bedtime.is_some()).collect();
    rows.sort_by_key(|r| r.ts);
    let (mut out, mut start, mut last) = (Vec::new(), None::<i64>, 0);
    for r in rows {
        if let Some(s) = start.filter(|_| r.bedtime == Some(false) || r.ts - last > SLEEP_HOLD_MS) {
            out.push((s, r.ts.min(last + SLEEP_HOLD_MS).min(s + SLEEP_CAP_MS)));
            start = None;
        }
        if r.bedtime == Some(true) {
            start.get_or_insert(r.ts);
            last = r.ts;
        }
    }
    if let Some(s) = start {
        out.push((s, (last + SLEEP_HOLD_MS).min(s + SLEEP_CAP_MS)));
    }
    out
}

type Status = (i64, bool, Option<Motion>, Option<Power>, Option<bool>);

type Events = Vec<(i64, &'static str, i64)>;

fn note(events: &mut Events, t: i64, out: Vec<(String, Transition)>) {
    for (_, transition) in out {
        match transition {
            Transition::Left { since } => events.push((t, "leave", since)),
            Transition::Arrived => events.push((t, "arrive", t)),
        }
    }
}

fn simulate(dir: &Path, config: &Config, model: Option<&Model>, from: i64, to: i64) -> (Vec<Tick>, Events) {
    let input = rows(dir);
    let guard = config.away_guard_minutes;
    let silence = config.presence.heartbeat_silence_minutes;
    let phone_start = input.iter().find(|r| r.kind == 'P').map_or(i64::MAX, |r| r.t);
    let mut tracker = Tracker::default();
    let sleeps = sleep_truth(&input);
    let mut filter = model.map(|m| Filter::new(m.clone()).with_fixed_offset(LOCAL_OFFSET_MS / MIN));
    let mut status: Option<Status> = None;
    let mut contact = 0;
    let (mut ticks, mut events) = (Vec::new(), Vec::new());
    let mut next = 0;
    let mut prev: Option<Decision> = None;
    let mut delivered: Vec<&Row> = Vec::new();
    let mut phone_log: Vec<(i64, bool)> = Vec::new();
    let mut t = from;
    while t <= to {
        while next < input.len() && input[next].t <= t {
            let row = &input[next];
            next += 1;
            match row.kind {
                'W' => {
                    let out = feed(&mut tracker, row, guard);
                    note(&mut events, row.t, out);
                    delivered.push(row);
                    if let Some(f) = filter.as_mut() {
                        f.watch(row.ts, row.t, row.away, row.bedtime, row.motion, row.power);
                    }
                    contact = contact.max(row.t);
                    if status.is_none_or(|s| row.ts >= s.0) {
                        status = Some((row.ts, row.away, row.motion, row.power, row.bedtime));
                    }
                }
                'P' => {
                    let up = tracker.phone_probe(row.t, Some(1), GRACE_MS);
                    phone_log.extend(up.changed.map(|c| (row.t, c)));
                    note(&mut events, row.t, up.arrived.map(|a| (String::from("phone"), a)).into_iter().collect());
                    if let Some(f) = filter.as_mut() {
                        f.phone(row.t);
                    }
                }
                _ => {
                    if let Some(f) = filter.as_mut() {
                        *f = Filter::new(f.model().clone()).with_fixed_offset(LOCAL_OFFSET_MS / MIN);
                        let rows: Vec<StateRow> = delivered.iter().filter(|r| r.ts >= row.t - LOOKBACK_MS).map(|r| StateRow { device: DEVICE.into(), ts: r.ts, received_ms: r.t, away: r.away, motion: r.motion, power: r.power, bedtime: r.bedtime }).collect();
                        f.warm(&rows, row.t);
                        let seen: Vec<(i64, bool)> = phone_log.iter().copied().filter(|(at, _)| *at >= row.t - LOOKBACK_MS).collect();
                        f.phone_events(&seen, row.t);
                    }
                    tracker = Tracker::default();
                    let mut history: Vec<&Row> = delivered.iter().copied().filter(|r| r.ts >= row.t - LOOKBACK_MS).collect();
                    history.sort_by_key(|r| (r.ts, r.t));
                    warm(&mut tracker, &history, row.t, guard);
                }
            }
        }
        if t >= phone_start {
            let up = tracker.phone_probe(t, None, GRACE_MS);
            phone_log.extend(up.changed.map(|c| (t, c)));
            note(&mut events, t, up.arrived.map(|a| (String::from("phone"), a)).into_iter().collect());
        }
        let local = chrono::DateTime::from_timestamp_millis(t + LOCAL_OFFSET_MS).unwrap().naive_utc();
        let polled = tracker.poll(t, guard, (!in_sleep_hours(config, local)).then_some(silence));
        note(&mut events, t, polled);
        let phone_age = tracker.phone().vouch.then(|| tracker.phone().age_minutes(t)).flatten();
        let watch_age = (contact > 0).then(|| (t - contact) as f64 / MIN as f64);
        let away = status.is_some_and(|s| tracker.away(DEVICE, s.1));
        let presence = Presence {
            room: Some("flur".into()),
            prediction_age_minutes: Some(1.0),
            motion: status.and_then(|s| s.2),
            power: status.and_then(|s| s.3),
            away,
            contact_age_minutes: watch_age.into_iter().chain(phone_age).reduce(f64::min),
            source: "matcher",
            sleep: false,
            bedtime: false,
        };
        let posterior = filter.as_mut().map(|f| f.posterior(t));
        let decision: Option<Decision> = posterior.zip(model).map(|(p, m)| p.decide(&m.cost, prev));
        prev = decision;
        let old_sleep = status.is_some_and(|s| s.4 == Some(true));
        let truth_sleep = sleeps.iter().any(|(a, b)| t >= *a && t < *b);
        ticks.push(Tick { t, state: away, occupancy: presence.occupancy(config) == Occupancy::Away, filter_away: decision.map(|d| d.away), filter_asleep: decision.map(|d| d.asleep), old_sleep, truth_sleep, posterior });
        t += MIN;
    }
    (ticks, events)
}

fn spans(ticks: &[Tick], inside: impl Fn(i64) -> bool) -> Vec<(i64, i64)> {
    let mut out: Vec<(i64, i64)> = Vec::new();
    for tick in ticks.iter().filter(|k| k.state && !inside(k.t)) {
        match out.last_mut() {
            Some(last) if tick.t - last.1 <= MIN => last.1 = tick.t,
            _ => out.push((tick.t, tick.t)),
        }
    }
    out
}

fn runs(ticks: &[Tick], on: impl Fn(&Tick) -> bool) -> usize {
    ticks.windows(2).filter(|w| on(&w[0]) != on(&w[1])).count()
}

fn table(name: &str, ticks: &[Tick], absences: &[(i64, i64)], away: impl Fn(&Tick) -> bool) {
    println!("{name}\nabsence\tleave_known_min\tarrive_known_min\tcovered_min\ttruth_min");
    let (mut covered, mut total) = (0, 0);
    for (s, e) in absences.iter().filter(|(s, e)| ticks.first().is_some_and(|k| *e >= k.t) && ticks.last().is_some_and(|k| *s <= k.t)) {
        let inside: Vec<&Tick> = ticks.iter().filter(|k| k.t >= *s && k.t <= *e).collect();
        let leave = inside.iter().find(|k| away(k)).map(|k| (k.t - s) / MIN);
        let arrive = inside.last().filter(|k| away(k)).and_then(|_| ticks.iter().find(|k| k.t > *e && !away(k))).map(|k| (k.t - e) / MIN);
        let fmt = |v: Option<i64>| v.map_or("-".to_string(), |m| m.to_string());
        let c = inside.iter().filter(|k| away(k)).count();
        covered += c;
        total += inside.len();
        println!("{}\t{}\t{}\t{}\t{}", clock(*s), fmt(leave), fmt(arrive), c, inside.len());
    }
    let false_away = ticks.iter().filter(|k| away(k) && !absences.iter().any(|(s, e)| k.t >= *s && k.t <= *e)).count();
    if let Some(cut) = env_utc("HEATD_PRESENCE_CUT") {
        let after: Vec<&Tick> = ticks.iter().filter(|k| k.t > cut).collect();
        println!("after_cut {name} away_min {}/{}", after.iter().filter(|k| away(k)).count(), after.len());
    }
    println!("summary\t{name}\tcovered {covered}/{total}\tfalse_away_min {false_away}\tflips {}", runs(ticks, |k| away(k)));
}

#[test]
#[ignore]
fn replay_presence_inputs() {
    let dir = std::path::PathBuf::from(std::env::var("HEATD_PRESENCE_DUMP").expect("HEATD_PRESENCE_DUMP"));
    let config = Config::parse(&std::fs::read_to_string(dir.join("config.toml")).unwrap()).unwrap();
    let from = utc(&std::env::var("HEATD_PRESENCE_FROM").expect("HEATD_PRESENCE_FROM"));
    let to = utc(&std::env::var("HEATD_PRESENCE_TO").expect("HEATD_PRESENCE_TO"));
    let model = std::env::var("HEATD_PRESENCE_MODEL").ok().map(|p| Model::parse(&std::fs::read_to_string(p).unwrap()).unwrap());
    let (ticks, events) = simulate(&dir, &config, model.as_ref(), from, to);
    let absences = truth(&dir);
    table("presfix", &ticks, &absences, |k| k.state);
    table("presfix_occupancy", &ticks, &absences, |k| k.occupancy);
    if model.is_some() {
        table("filter", &ticks, &absences, |k| k.filter_away == Some(true));
        let stale = |f: &dyn Fn(&Tick) -> bool| ticks.iter().filter(|k| f(k) && !k.truth_sleep).count();
        let missed = |f: &dyn Fn(&Tick) -> bool| ticks.iter().filter(|k| !f(k) && k.truth_sleep).count();
        println!("sleep\tfalse_sleep_min\tmissed_sleep_min\tflips");
        println!("old_last_row\t{}\t{}\t{}", stale(&|k| k.old_sleep), missed(&|k| k.old_sleep), runs(&ticks, |k| k.old_sleep));
        println!("filter\t{}\t{}\t{}", stale(&|k| k.filter_asleep == Some(true)), missed(&|k| k.filter_asleep == Some(true)), runs(&ticks, |k| k.filter_asleep == Some(true)));
        for probe in std::env::var("HEATD_PRESENCE_PROBE").unwrap_or_default().split(';').filter(|p| !p.is_empty()) {
            let at = utc(&format!("2026-{}", probe.replace(' ', "T")));
            if let Some(k) = ticks.iter().find(|k| k.t == at) {
                let p = k.posterior.unwrap();
                println!("probe {probe} UTC\tp(awake,asleep,away)=({:.3},{:.3},{:.3})\tfilter away={:?} asleep={:?}\tpresfix state_away={} occupancy_away={} old_sleep={}\tsilence_min={:?} phone_age_min={:?}", p.p[0], p.p[1], p.p[2], k.filter_away, k.filter_asleep, k.state, k.occupancy, k.old_sleep, p.silence_min.map(|v| v.round()), p.phone_age_min.map(|v| v.round()));
            }
        }
        if let Ok(path) = std::env::var("HEATD_PRESENCE_TRACE") {
            let lines: Vec<String> = ticks.iter().filter_map(|k| k.posterior.map(|p| format!("{},{:.9},{:.9},{:.9}", k.t, p.p[0], p.p[1], p.p[2]))).collect();
            std::fs::write(path, lines.join("\n")).unwrap();
        }
    }
    let stale = spans(&ticks, |t| absences.iter().any(|(s, e)| t >= *s && t <= *e));
    println!("stale_away_spans (outside truth)");
    for (a, b) in &stale {
        println!("{}\t{}\t{:.1} h", clock(*a), clock(*b), (b - a + MIN) as f64 / (60.0 * MIN as f64));
    }
    println!("stale_total_h\t{:.1}", stale.iter().map(|(a, b)| (b - a + MIN) as f64).sum::<f64>() / (60.0 * MIN as f64));
    println!("events");
    for (t, name, since) in events {
        println!("{}\t{}\tsince {}", clock(t), name, clock(since));
    }
}
