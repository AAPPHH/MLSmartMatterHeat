use crate::config::Config;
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

fn rows(dir: &Path) -> Vec<Row> {
    let text = std::fs::read_to_string(dir.join("rows.csv")).expect("rows.csv");
    text.lines()
        .skip(1)
        .map(|line| {
            let c: Vec<&str> = line.split(',').collect();
            Row { kind: c[0].chars().next().unwrap(), t: c[1].parse().unwrap(), ts: c[2].parse().unwrap(), away: c[3] == "1", motion: field(c[4]), power: field(c[5]) }
        })
        .collect()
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
    let rows: Vec<StateRow> = history.iter().map(|r| StateRow { device: DEVICE.into(), ts: r.ts, received_ms: r.t, away: r.away, motion: r.motion, power: r.power }).collect();
    tracker.warm(&rows, now_ms, guard);
}

#[derive(Clone, Copy)]
struct Tick {
    t: i64,
    state: bool,
    occupancy: bool,
}

type Events = Vec<(i64, &'static str, i64)>;

fn note(events: &mut Events, t: i64, out: Vec<(String, Transition)>) {
    for (_, transition) in out {
        match transition {
            Transition::Left { since } => events.push((t, "leave", since)),
            Transition::Arrived => events.push((t, "arrive", t)),
        }
    }
}

fn simulate(dir: &Path, config: &Config, from: i64, to: i64) -> (Vec<Tick>, Events) {
    let input = rows(dir);
    let guard = config.away_guard_minutes;
    let silence = config.presence.heartbeat_silence_minutes;
    let phone_start = input.iter().find(|r| r.kind == 'P').map_or(i64::MAX, |r| r.t);
    let mut tracker = Tracker::default();
    let mut status: Option<(i64, bool, Option<Motion>, Option<Power>)> = None;
    let mut contact = 0;
    let (mut ticks, mut events) = (Vec::new(), Vec::new());
    let mut next = 0;
    let mut delivered: Vec<&Row> = Vec::new();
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
                    contact = contact.max(row.t);
                    if status.is_none_or(|s| row.ts >= s.0) {
                        status = Some((row.ts, row.away, row.motion, row.power));
                    }
                }
                'P' => {
                    let up = tracker.phone_probe(row.t, Some(1), GRACE_MS);
                    note(&mut events, row.t, up.arrived.map(|a| (String::from("phone"), a)).into_iter().collect());
                }
                _ => {
                    tracker = Tracker::default();
                    let mut history: Vec<&Row> = delivered.iter().copied().filter(|r| r.ts >= row.t - LOOKBACK_MS).collect();
                    history.sort_by_key(|r| (r.ts, r.t));
                    warm(&mut tracker, &history, row.t, guard);
                }
            }
        }
        if t >= phone_start {
            let up = tracker.phone_probe(t, None, GRACE_MS);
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
        ticks.push(Tick { t, state: away, occupancy: presence.occupancy(config) == Occupancy::Away });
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

#[test]
#[ignore]
fn replay_presence_inputs() {
    let dir = std::path::PathBuf::from(std::env::var("HEATD_PRESENCE_DUMP").expect("HEATD_PRESENCE_DUMP"));
    let config = Config::parse(&std::fs::read_to_string(dir.join("config.toml")).unwrap()).unwrap();
    let from = utc(&std::env::var("HEATD_PRESENCE_FROM").expect("HEATD_PRESENCE_FROM"));
    let to = utc(&std::env::var("HEATD_PRESENCE_TO").expect("HEATD_PRESENCE_TO"));
    let (ticks, events) = simulate(&dir, &config, from, to);
    let absences = truth(&dir);
    println!("absence\tleave_known_min\tarrive_known_min\tstate_covered_min\toccupancy_away_min\ttruth_min");
    for (s, e) in &absences {
        let inside: Vec<&Tick> = ticks.iter().filter(|k| k.t >= *s && k.t <= *e).collect();
        let leave = inside.iter().find(|k| k.state).map(|k| (k.t - s) / MIN);
        let arrive = inside.last().filter(|k| k.state).and_then(|_| ticks.iter().find(|k| k.t > *e && !k.state)).map(|k| (k.t - e) / MIN);
        let fmt = |v: Option<i64>| v.map_or("-".to_string(), |m| m.to_string());
        println!("{}\t{}\t{}\t{}\t{}\t{}", clock(*s), fmt(leave), fmt(arrive), inside.iter().filter(|k| k.state).count(), inside.iter().filter(|k| k.occupancy).count(), inside.len());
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
