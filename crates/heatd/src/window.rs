use crate::config::{Config, SupplySection, WindowSection};
use crate::lake::{self, Table};
use crate::devices::DeviceKind;
use crate::window_fusion::{thresholds, AirRoom, Chan, Inputs, Posterior, Reference, Signal, Tables};
use crate::window_model::{Channel, Detector, Scored};
use arrow::array::{Array, Float64Array, Int64Array, TimestampMicrosecondArray, UInt32Array, UInt64Array};
use chrono::{Local, TimeZone, Timelike};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::Arc;

const MIN_MS: i64 = 60_000;
const LATE_LABEL_MS: i64 = 300_000;
const KEEP_MS: i64 = 3 * 3_600_000;
const SUPPRESS_LOG_MS: i64 = 15 * MIN_MS;
const LEAD_MS: i64 = 15 * MIN_MS;
const COUPLE_SUPPORT: f64 = 0.5;
const THERMOSTAT_CLUSTER: u32 = 513;
pub const DETECTOR: &str = "v3";
pub const ALT_DETECTOR: &str = "v3_alt";
const DROP1K_DETECTOR: &str = "drop1k";
const DROP1K_CARRY_MIN: f64 = 90.0;

pub const LOCAL_TEMPERATURE: &str = "local_temperature";
pub const PI_HEATING_DEMAND: &str = "pi_heating_demand";

pub fn valve_valid(value: f64) -> bool {
    (0.0..=100.0).contains(&value)
}
pub const OCCUPIED_SETPOINT: &str = matter_controller::OCCUPIED_HEATING_SETPOINT.snake;

#[derive(Debug, Clone, Default)]
pub struct RoomCtx {
    pub hold: bool,
    pub away: bool,
    pub away_fresh: bool,
}

#[derive(Debug, Clone)]
pub struct LabelRec {
    pub label_id: Option<String>,
    pub prompt_id: Option<String>,
    pub room: String,
    pub ts: i64,
    pub open: bool,
    pub manual: bool,
    pub question: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub struct Episode {
    pub room: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub reason: &'static str,
    pub source: &'static str,
    pub score: Option<(f64, f64)>,
}

impl Episode {
    fn detail(&self, labels: &[LabelRec], grace_ms: i64) -> Value {
        let mine = |l: &&LabelRec| l.room == self.room && l.ts >= self.start_ms - LEAD_MS && l.ts <= self.end_ms + grace_ms;
        let seen = |l: &&LabelRec| if l.manual { l.open || l.ts <= self.start_ms } else { !(l.question == Some("closed") && !l.open) };
        let confirm = labels.iter().filter(mine).filter(seen).max_by_key(|l| l.ts).map_or("none", |l| if l.open { "yes" } else { "no" });
        let latency = labels.iter().filter(mine).filter(|l| l.manual && l.open && l.ts <= self.end_ms).min_by_key(|l| l.ts).map(|l| (self.start_ms - l.ts) as f64 / MIN_MS as f64);
        json!({
            "detector": DETECTOR,
            "room": self.room,
            "start_ms": self.start_ms,
            "end_ms": self.end_ms,
            "duration_min": (self.end_ms - self.start_ms) as f64 / MIN_MS as f64,
            "end_reason": self.reason,
            "source": self.source,
            "house": self.score.map(|s| s.0),
            "z": self.score.map(|s| s.1),
            "label": confirm,
            "latency_min": latency,
        })
    }
}

#[derive(Debug, Clone)]
struct Active {
    source: &'static str,
    first_ms: i64,
    since_ms: i64,
    score: Option<(f64, f64)>,
}

#[derive(Debug, Default)]
struct NodeWin {
    seen_ms: Option<i64>,
    gap_ms: Option<i64>,
    temp: Option<f64>,
    valve: Option<f64>,
    high_since: Option<i64>,
    over_since: Option<i64>,
}

#[derive(Debug, Clone)]
struct Pulse {
    chan: Chan,
    channel: String,
    reason: String,
    rooms: Vec<String>,
    z: BTreeMap<String, Option<f64>>,
    house: f64,
    threshold: f64,
    bundle: String,
    scored_ms: i64,
}

#[derive(Debug, Default)]
struct AltV3 {
    since: Option<i64>,
    closed: Option<i64>,
    opens: u64,
}

#[derive(Debug, Default)]
struct Drop1k {
    since: Option<i64>,
    last_open: Option<i64>,
    opens: u64,
    close_after_min: Option<f64>,
    scored: bool,
}

#[derive(Debug, Default)]
struct RoomWin {
    fusion: Posterior,
    air: AirRoom,
    pulse: Option<Pulse>,
    shadow_pulse: Option<Pulse>,
    shadow: Option<i64>,
    shadow_opens: u64,
    shadow_indep: Option<i64>,
    alt: AltV3,
    drop1k: Drop1k,
    reference: Reference,
    indep_ms: Option<i64>,
    active: Option<Active>,
    series: VecDeque<(i64, f64)>,
    floor_ms: i64,
    decrease_ms: Option<i64>,
    logged: HashMap<&'static str, i64>,
    last_close: Option<(&'static str, i64)>,
    last_open_ms: Option<i64>,
    auto_opens: u64,
    suppressed: u64,
    nodes_seen: usize,
    supply: Option<i64>,
    manual_label: Option<String>,
    z: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WinEvent {
    pub kind: &'static str,
    pub room: String,
    pub detail: Value,
}

#[derive(Debug, Clone)]
struct Prompt {
    id: String,
    room: String,
    question: &'static str,
    reason: Option<String>,
    created_ms: i64,
}

#[derive(Debug, Default)]
pub struct Windows {
    rooms: BTreeMap<String, RoomWin>,
    nodes: HashMap<u64, NodeWin>,
    episodes: Vec<(String, i64, i64)>,
    ctx: HashMap<String, RoomCtx>,
    finished: Vec<Episode>,
    labels: VecDeque<LabelRec>,
    prompt: Option<Prompt>,
    prompts: VecDeque<Prompt>,
    prompt_seq: u64,
    prompt_at: HashMap<String, i64>,
    prompt_times: VecDeque<i64>,
    det: Detector,
    last: Option<Scored>,
    tables: Arc<Tables>,
    fcfg: crate::config::WindowFusion,
    fcfg_set: bool,
    fusion_min: Option<i64>,
    #[cfg(test)]
    trace: Option<Vec<TraceRow>>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub struct TraceRow {
    pub ts_ms: i64,
    pub room: String,
    pub z: f64,
    pub valve: f64,
    pub co2: f64,
    pub rh: f64,
    pub temp: f64,
    pub gate: &'static str,
    pub own: f64,
    pub total: f64,
    pub ch: [f64; crate::window_fusion::CHANNELS],
    pub raw: [f64; crate::window_fusion::CHANNELS],
    pub obs: [f64; 9],
}

fn mins(m: f64) -> i64 {
    (m * MIN_MS as f64) as i64
}

fn raw_history(root: &Path, from_ms: i64, to_ms: i64) -> Vec<(i64, u64, &'static str, f64)> {
    let mut out = Vec::new();
    let day = |ms: i64| lake::date_of_us(ms * 1000);
    let mut date = day(from_ms);
    while date <= day(to_ms) {
        for (path, _) in lake::raw_files(root, Table::AttributeReports, Some(date)).unwrap_or_default() {
            let Ok(loaded) = lake::load_stream(&path) else { continue };
            for batch in loaded.batches {
                let (Some(ts), Some(node), Some(cluster), Some(attribute), Some(vi), Some(vf)) = (
                    batch.column_by_name("ts").and_then(|c| c.as_any().downcast_ref::<TimestampMicrosecondArray>()),
                    batch.column_by_name("node").and_then(|c| c.as_any().downcast_ref::<UInt64Array>()),
                    batch.column_by_name("cluster").and_then(|c| c.as_any().downcast_ref::<UInt32Array>()),
                    batch.column_by_name("attribute").and_then(|c| c.as_any().downcast_ref::<UInt32Array>()),
                    batch.column_by_name("v_i64").and_then(|c| c.as_any().downcast_ref::<Int64Array>()),
                    batch.column_by_name("v_f64").and_then(|c| c.as_any().downcast_ref::<Float64Array>()),
                ) else {
                    continue;
                };
                for i in 0..batch.num_rows() {
                    let value = if vf.is_valid(i) { vf.value(i) } else if vi.is_valid(i) { vi.value(i) as f64 } else { continue };
                    if let Some((name, v)) = history_attribute(cluster.value(i), attribute.value(i), value) {
                        out.push((ts.value(i) / 1000, node.value(i), name, v));
                    }
                }
            }
        }
        date += chrono::Duration::days(1);
    }
    out
}

fn history_attribute(cluster: u32, attribute: u32, value: f64) -> Option<(&'static str, f64)> {
    match (cluster, attribute) {
        (THERMOSTAT_CLUSTER, 0) => Some((LOCAL_TEMPERATURE, value / 100.0)),
        (THERMOSTAT_CLUSTER, 8) => Some((PI_HEATING_DEMAND, value)),
        (THERMOSTAT_CLUSTER, 18) => Some((OCCUPIED_SETPOINT, value / 100.0)),
        _ => None,
    }
}

fn parquet_history(root: &Path, from_ms: i64, to_ms: i64) -> anyhow::Result<Vec<(i64, u64, &'static str, f64)>> {
    let day = |ms: i64| lake::date_of_us(ms * 1000);
    let db = crate::report::open_lake(root, day(from_ms), day(to_ms))?;
    let mut stmt = db.conn.prepare("SELECT CAST(epoch_us(ts) / 1000 AS BIGINT), CAST(node AS UBIGINT), CAST(attribute AS UINTEGER), CAST(coalesce(v_f64, CAST(v_i64 AS DOUBLE)) AS DOUBLE) FROM attribute_reports WHERE cluster = 513 AND attribute IN (0, 8, 18) AND coalesce(v_f64, CAST(v_i64 AS DOUBLE)) IS NOT NULL AND epoch_us(ts) >= ?")?;
    let rows = stmt.query_map([from_ms * 1000], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, u64>(1)?, r.get::<_, u32>(2)?, r.get::<_, f64>(3)?)))?;
    Ok(rows.flatten().filter_map(|(ts, node, attribute, v)| history_attribute(THERMOSTAT_CLUSTER, attribute, v).map(|(n, v)| (ts, node, n, v))).collect())
}

pub fn lake_history(root: &Path, from_ms: i64, to_ms: i64) -> Vec<(i64, u64, &'static str, f64)> {
    let mut rows = parquet_history(root, from_ms, to_ms).unwrap_or_else(|e| {
        eprintln!("window history: {e:#}");
        Vec::new()
    });
    rows.extend(raw_history(root, from_ms, to_ms));
    rows.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(b.2)));
    rows.dedup_by(|a, b| (a.0, a.1, a.2) == (b.0, b.1, b.2));
    rows
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.total_cmp(b));
    v[v.len() / 2]
}

fn slope_per_h(points: &[(i64, f64)]) -> f64 {
    let n = points.len() as f64;
    let (mx, my) = (points.iter().map(|p| p.0 as f64).sum::<f64>() / n, points.iter().map(|p| p.1).sum::<f64>() / n);
    let var: f64 = points.iter().map(|p| (p.0 as f64 - mx).powi(2)).sum();
    if var <= 0.0 {
        return 0.0;
    }
    points.iter().map(|p| (p.0 as f64 - mx) * (p.1 - my)).sum::<f64>() / var * 3_600_000.0
}

impl RoomWin {
    fn samples(&self) -> Vec<(i64, f64)> {
        self.series.iter().copied().filter(|s| s.0 > self.floor_ms).collect()
    }

    fn at(&self, ms: i64, max_age: i64) -> Option<(i64, f64)> {
        self.series.iter().rev().find(|s| s.0 <= ms && s.0 > self.floor_ms && ms - s.0 <= max_age).copied()
    }

    fn within(&self, from_ms: i64, now: i64, max_age: i64) -> Vec<(i64, f64)> {
        let base = self.at(from_ms, max_age);
        let mut real: Vec<(i64, f64)> = base.into_iter().collect();
        real.extend(self.samples().into_iter().filter(|s| s.0 >= from_ms && s.0 <= now));
        let start = (1..real.len()).rev().find(|&i| real[i].0 - real[i - 1].0 > max_age).unwrap_or(0);
        let mut out = real[start..].to_vec();
        if start == 0 && base.is_some() {
            out[0].0 = from_ms;
        }
        out
    }

    fn trend(&self, from: i64, now: i64) -> Option<f64> {
        let mut points = self.within(from, now, KEEP_MS);
        points.push((now, self.samples().last()?.1));
        (points[0].0 <= from + 5 * MIN_MS).then(|| slope_per_h(&points))
    }
}

impl NodeWin {
    fn invalidate_valve(&mut self) {
        self.valve = None;
        self.high_since = None;
        self.over_since = None;
    }

    fn set_valve(&mut self, high_pct: f64, ts_ms: i64, value: f64) {
        if !valve_valid(value) {
            self.invalidate_valve();
            return;
        }
        self.high_since = if value >= high_pct { self.high_since.or(Some(ts_ms)) } else { None };
        self.valve = Some(value);
    }
}

impl Windows {
    pub fn touch(&mut self, config: &Config, node: u64, ts_ms: i64) {
        let n = self.nodes.entry(node).or_default();
        let gap = n.seen_ms.is_some_and(|s| ts_ms - s > config.stale.after_ms());
        n.seen_ms = Some(n.seen_ms.map_or(ts_ms, |s| s.max(ts_ms)));
        if !gap {
            return;
        }
        n.gap_ms = Some(ts_ms);
        n.over_since = None;
        n.high_since = None;
        if let Some(room) = config.rooms.iter().find(|r| r.nodes.contains(&node)) {
            self.rooms.entry(room.name.clone()).or_default().floor_ms = ts_ms - 1;
        }
    }

    pub fn invalidate_valve(&mut self, node: u64) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.invalidate_valve();
        }
    }

    pub fn reconnected(&self, node: u64, now: i64, within_ms: i64) -> bool {
        self.nodes.get(&node).and_then(|n| n.gap_ms).is_some_and(|g| now - g <= within_ms)
    }

    fn fresh(&self, node: u64, now: i64, stale_ms: i64) -> bool {
        self.nodes.get(&node).and_then(|n| n.seen_ms).is_some_and(|s| now - s <= stale_ms)
    }

    pub fn set_model(&mut self, bundle: crate::window_model::Bundle) {
        self.det.set_bundle(std::sync::Arc::new(bundle));
    }

    pub fn model_version(&self) -> Option<String> {
        self.det.version().map(Into::into)
    }

    pub fn observe(&mut self, config: &Config, node: u64, attribute: &str, value: f64, ts_ms: i64) {
        let Some(room) = config.rooms.iter().find(|r| r.nodes.contains(&node)) else { return };
        self.touch(config, node, ts_ms);
        self.det.push(node, attribute, ts_ms, value);
        let entry = self.rooms.entry(room.name.clone()).or_default();
        let n = self.nodes.entry(node).or_default();
        match attribute {
            LOCAL_TEMPERATURE => {
                n.temp = Some(value);
                let stale_ms = config.stale.after_ms();
                let temps: Vec<f64> = room.nodes.iter().filter_map(|id| self.nodes.get(id)).filter(|n| n.seen_ms.is_some_and(|s| ts_ms - s <= stale_ms)).filter_map(|n| n.temp).collect();
                if entry.nodes_seen != temps.len() {
                    entry.nodes_seen = temps.len();
                    entry.series.clear();
                    entry.floor_ms = ts_ms - 1;
                }
                entry.series.push_back((ts_ms, temps.iter().sum::<f64>() / temps.len() as f64));
                while entry.series.front().is_some_and(|s| s.0 < ts_ms - KEEP_MS) {
                    entry.series.pop_front();
                }
            }
            PI_HEATING_DEMAND => n.set_valve(config.supply.valve_pct, ts_ms, value),
            _ => {}
        }
    }

    pub fn set_context(&mut self, ctx: impl IntoIterator<Item = (String, RoomCtx)>) {
        self.ctx = ctx.into_iter().collect();
    }

    fn raise(&mut self, cfg: &WindowSection, room: &str, question: &'static str, reason: Option<String>, now: i64) {
        if self.prompt_at.get(room).is_some_and(|t| now - t < mins(cfg.prompt_gap_min)) {
            return;
        }
        let day = 24 * 60 * MIN_MS;
        while self.prompt_times.front().is_some_and(|t| now - t >= day) {
            self.prompt_times.pop_front();
        }
        if self.prompt_times.len() >= cfg.prompt_max_per_day || self.prompt_times.back().is_some_and(|t| *t != now && now - t < mins(cfg.prompt_global_gap_min)) {
            return;
        }
        self.prompt_times.push_back(now);
        self.prompt_at.insert(room.into(), now);
        self.prompt_seq += 1;
        let prompt = Prompt { id: format!("w{now}-{}", self.prompt_seq), room: room.into(), question, reason, created_ms: now };
        self.prompts.push_back(prompt.clone());
        while self.prompts.len() > 20 {
            self.prompts.pop_front();
        }
        self.prompt = Some(prompt);
    }

    #[cfg(test)]
    pub fn test_prompt(&mut self, cfg: &WindowSection, room: &str, question: &'static str, now: i64) {
        self.raise(cfg, room, question, None, now);
    }

    #[cfg(test)]
    pub fn test_forget_prompt_gap(&mut self) {
        self.prompt_at.clear();
        self.prompt_times.clear();
    }

    #[cfg(test)]
    pub fn test_label_count(&self) -> usize {
        self.labels.len()
    }

    pub fn prompt(&self, cfg: &WindowSection, now: i64) -> Option<Value> {
        self.prompt.as_ref().filter(|p| now - p.created_ms < mins(cfg.prompt_expire_min)).map(|p| json!({"id": p.id, "room": p.room, "question": p.question, "reason": p.reason}))
    }

    pub fn label(&mut self, room: &str, ts: i64, open: bool, prompt_id: Option<&str>, label_id: Option<&str>, now: i64) -> Option<WinEvent> {
        let question = prompt_id.and_then(|id| self.prompts.iter().find(|p| p.id == id)).map(|p| p.question);
        if prompt_id.is_some_and(|id| self.prompt.as_ref().is_some_and(|p| p.id == id)) {
            self.prompt = None;
        }
        self.labels.push_back(LabelRec { label_id: label_id.map(Into::into), prompt_id: prompt_id.map(Into::into), room: room.into(), ts, open, manual: prompt_id.is_none(), question });
        while self.labels.front().is_some_and(|l| l.ts < now - 24 * 3_600_000) || self.labels.len() > 500 {
            self.labels.pop_front();
        }
        if now - ts > LATE_LABEL_MS {
            return None;
        }
        if prompt_id.is_some() {
            let auto = self.rooms.get(room).and_then(|r| r.active.as_ref()).is_some_and(|a| matches!(a.source, "auto" | "fusion"));
            let held = self.rooms.get(room).is_some_and(|r| r.active.is_some());
            if open && question == Some("open") && held {
                self.hard(room, true);
            }
            return if auto && !open { self.close(room, "label", now) } else { None };
        }
        let event = self.manual(room, open, now);
        if event.is_some() && open {
            if let Some(r) = self.rooms.get_mut(room) {
                r.manual_label = label_id.map(Into::into);
            }
        }
        event
    }

    pub fn dismiss_prompt(&mut self, prompt_id: &str) {
        if self.prompt.as_ref().is_some_and(|p| p.id == prompt_id) {
            self.prompt = None;
        }
    }

    pub fn void_prompt(&mut self, prompt_id: &str) -> Vec<String> {
        self.dismiss_prompt(prompt_id);
        let (voided, kept): (VecDeque<LabelRec>, VecDeque<LabelRec>) = std::mem::take(&mut self.labels).into_iter().partition(|l| l.prompt_id.as_deref() == Some(prompt_id));
        self.labels = kept;
        voided.into_iter().filter_map(|l| l.label_id).collect()
    }

    pub fn void_label(&mut self, label_id: &str, now: i64) -> Option<WinEvent> {
        let (voided, kept): (VecDeque<LabelRec>, VecDeque<LabelRec>) = std::mem::take(&mut self.labels).into_iter().partition(|l| l.label_id.as_deref() == Some(label_id));
        self.labels = kept;
        let rec = voided.into_iter().find(|l| l.manual && l.open)?;
        let manual_open = self.rooms.get(&rec.room).is_some_and(|r| r.manual_label.as_deref() == Some(label_id) && r.active.as_ref().is_some_and(|a| a.source == "manual"));
        if manual_open { self.manual(&rec.room, false, now) } else { None }
    }

    fn emit_finished(&mut self, cfg: &WindowSection, now: i64) -> Vec<WinEvent> {
        let grace = mins(cfg.label_grace_min);
        let (ready, waiting): (Vec<Episode>, Vec<Episode>) = std::mem::take(&mut self.finished).into_iter().partition(|e| now.saturating_sub(e.end_ms) >= grace);
        self.finished = waiting;
        let labels: Vec<LabelRec> = self.labels.iter().cloned().collect();
        ready.into_iter().map(|e| WinEvent { kind: lake::kind::WINDOW_EPISODE, room: e.room.clone(), detail: e.detail(&labels, grace) }).collect()
    }

    pub fn rebuild(&mut self, config: &Config, root: &Path, now_ms: i64) -> usize {
        let from = now_ms - (config.supply.learn_days * 86_400_000.0) as i64;
        let rows = lake_history(root, from, now_ms);
        for (ts, node, attribute, v) in &rows {
            self.observe(config, *node, attribute, *v, *ts);
            if *attribute == LOCAL_TEMPERATURE {
                if let Some(room) = config.rooms.iter().find(|r| r.nodes.contains(node)) {
                    self.supply_tick(config, &room.name, *ts);
                }
            }
            if config.window.enabled {
                self.det.advance(config, *ts, [f64::NAN; 3], self.rooms.values().any(|r| r.supply.is_some()));
            }
        }
        self.finished.clear();
        self.last = None;
        rows.len()
    }

    pub fn supply_tick(&mut self, config: &Config, room: &str, now: i64) -> Vec<WinEvent> {
        let cfg = &config.supply;
        let Some(nodes) = config.rooms.iter().find(|r| r.name == room).map(|r| r.nodes.clone()).filter(|n| cfg.enabled && !n.is_empty()) else { return Vec::new() };
        if !nodes.iter().all(|id| self.fresh(*id, now, config.stale.after_ms())) {
            return Vec::new();
        }
        let Some(mut w) = self.rooms.remove(room) else { return Vec::new() };
        let event = |state: &str, since: i64, extra: Value| {
            let mut detail = json!({"room": room, "state": state, "since_ms": since});
            detail.as_object_mut().unwrap().extend(extra.as_object().cloned().unwrap_or_default());
            WinEvent { kind: lake::kind::SUPPLY, room: room.into(), detail }
        };
        let mut out = Vec::new();
        match w.supply {
            Some(since) if w.trend(now - mins(cfg.recover_window_min), now).is_some_and(|s| s >= cfg.recover_k_per_h) => {
                w.supply = None;
                self.episodes.push((room.into(), since, now));
                nodes.iter().for_each(|id| self.nodes.entry(*id).or_default().high_since = Some(now));
                out.push(event("end", since, json!({"duration_min": (now - since) as f64 / 60_000.0})));
            }
            Some(_) => {}
            None => {
                let highs: Option<Vec<i64>> = nodes.iter().map(|id| self.nodes.get(id).and_then(|n| n.high_since)).collect();
                if let Some(since) = highs.and_then(|h| h.into_iter().max()).filter(|s| now - s >= mins(cfg.min_min)) {
                    if w.trend(now - mins(cfg.min_min), now).is_some_and(|s| s <= cfg.flat_k_per_h) {
                        w.supply = Some(since);
                        out.push(event("start", since, json!({})));
                    }
                }
            }
        }
        self.rooms.insert(room.into(), w);
        out
    }

    pub fn no_supply_rooms(&self) -> HashSet<String> {
        self.rooms.iter().filter(|(_, r)| r.supply.is_some()).map(|(n, _)| n.clone()).collect()
    }

    pub fn local_temp(&self, node: u64, now: i64, stale_ms: i64) -> Option<f64> {
        self.nodes.get(&node).filter(|_| self.fresh(node, now, stale_ms)).and_then(|n| n.temp)
    }

    pub fn overshoot_due(&mut self, cfg: &SupplySection, node: u64, setpoint: f64, now: i64, stale_ms: i64) -> Option<(f64, f64)> {
        let fresh = self.fresh(node, now, stale_ms);
        let n = self.nodes.get_mut(&node)?;
        if !fresh {
            n.over_since = None;
            return None;
        }
        let hit = n.temp.zip(n.valve).filter(|(t, v)| *t >= setpoint + cfg.overshoot_k && *v >= cfg.overshoot_valve_pct);
        if hit.is_none() {
            n.over_since = None;
            return None;
        }
        let since = *n.over_since.get_or_insert(now);
        hit.filter(|_| now - since >= mins(cfg.overshoot_min))
    }

    pub fn clear_overshoot(&mut self, node: u64) {
        if let Some(n) = self.nodes.get_mut(&node) {
            n.over_since = None;
        }
    }

    pub fn supply_view(&self, config: &Config, now: i64) -> Value {
        let horizon = now - (config.supply.learn_days * 86_400_000.0) as i64;
        let episodes: Vec<(i64, i64)> = self.episodes.iter().filter(|e| e.2 >= horizon).map(|e| (e.1, e.2)).collect();
        json!({"active": self.rooms.iter().filter_map(|(n, r)| r.supply.map(|s| json!({"room": n, "since_ms": s}))).collect::<Vec<_>>(), "learned": supply_window(&episodes)})
    }

    pub fn note_decrease(&mut self, room: &str, ts_ms: i64) {
        self.rooms.entry(room.into()).or_default().decrease_ms = Some(ts_ms);
    }

    pub fn note_open(&mut self, room: &str, ts_ms: i64) {
        let r = self.rooms.entry(room.into()).or_default();
        r.last_open_ms = r.last_open_ms.max(Some(ts_ms));
    }

    pub fn open_ago_min(&self, room: &str, now: i64) -> Option<f64> {
        let r = self.rooms.get(room)?;
        let last = if r.active.is_some() { Some(now) } else { r.last_open_ms };
        last.map(|t| ((now - t).max(0)) as f64 / MIN_MS as f64)
    }

    pub fn live_residual_k(&self, room: &str) -> Option<f64> {
        let z = self.rooms.get(room)?.z?;
        Some(z * self.det.bundle()?.rooms.get(room)?.sigma)
    }

    pub fn open_rooms(&self) -> HashSet<String> {
        self.rooms.iter().filter(|(_, r)| r.active.is_some()).map(|(n, _)| n.clone()).collect()
    }

    fn adopt(&mut self, config: &Config) {
        if !self.fcfg_set || self.fcfg != config.window.fusion {
            self.fcfg = config.window.fusion.clone();
            self.tables = Arc::new(Tables::for_config(&self.fcfg));
            self.fcfg_set = true;
        }
    }

    fn hard(&mut self, room: &str, open: bool) {
        let cfg = self.fcfg.clone();
        let r = self.rooms.entry(room.into()).or_default();
        r.fusion.hard(&cfg, open);
        r.pulse = None;
    }

    #[cfg(test)]
    pub fn set_trace(&mut self, on: bool) {
        self.trace = on.then(Vec::new);
    }

    #[cfg(test)]
    pub fn take_trace(&mut self) -> Vec<TraceRow> {
        self.trace.as_mut().map(std::mem::take).unwrap_or_default()
    }

    pub fn observe_air(&mut self, config: &Config, node: u64, cluster: u32, value: f64, ts_ms: i64) {
        self.adopt(config);
        let Some(dev) = config.devices.iter().find(|d| d.node == node) else { return };
        let (Some(room), Some((signal, v))) = (dev.room.as_ref(), Signal::of_cluster(cluster, value)) else { return };
        let r = self.rooms.entry(room.clone()).or_default();
        r.air.skip_humidity(config.window.fusion.skip_humidity.contains(&dev.role));
        r.air.push(node, signal, ts_ms, v);
    }

    fn close(&mut self, room: &str, reason: &'static str, now: i64) -> Option<WinEvent> {
        let cfg = self.fcfg.clone();
        let live = cfg.enabled;
        let r = self.rooms.get_mut(room)?;
        let a = r.active.take()?;
        let detail = json!({"p": r.fusion.p(), "channels": r.fusion.breakdown(), "text": r.fusion.reason(false)});
        match reason {
            "label" | "manual" => {
                r.fusion.hard(&cfg, false);
                r.air.reset(now);
            }
            "fusion" => {}
            _ if live => r.fusion.calm(&cfg),
            _ => {}
        }
        r.pulse = None;
        r.manual_label = None;
        r.last_close = Some((reason, now));
        r.last_open_ms = Some(now);
        self.finished.push(Episode { room: room.into(), start_ms: a.first_ms, end_ms: now, reason, source: a.source, score: a.score });
        Some(WinEvent { kind: lake::kind::WINDOW_CLOSE, room: room.into(), detail: json!({"room": room, "detector": DETECTOR, "reason": reason, "source": a.source, "open_minutes": (now - a.first_ms) as f64 / 60_000.0, "fusion": detail}) })
    }

    pub fn manual(&mut self, room: &str, open: bool, now: i64) -> Option<WinEvent> {
        if !open {
            let event = self.close(room, "manual", now);
            if event.is_none() {
                self.hard(room, false);
                if let Some(r) = self.rooms.get_mut(room) {
                    r.air.reset(now);
                }
            }
            return event;
        }
        let r = self.rooms.entry(room.into()).or_default();
        match r.active.as_mut() {
            Some(a) if a.source == "manual" => return None,
            Some(a) => {
                a.source = "manual";
                a.since_ms = now;
            }
            None => r.active = Some(Active { source: "manual", first_ms: now, since_ms: now, score: None }),
        }
        r.manual_label = None;
        self.hard(room, true);
        Some(WinEvent { kind: lake::kind::WINDOW_OPEN, room: room.into(), detail: json!({"room": room, "source": "manual"}) })
    }

    fn gate(&self, cfg: &WindowSection, room: &str, now: i64, fresh: bool) -> Option<&'static str> {
        self.gate_after(cfg, room, now, fresh, self.rooms.get(room).and_then(|w| w.last_close).map(|c| c.1))
    }

    fn gate_after(&self, cfg: &WindowSection, room: &str, now: i64, fresh: bool, closed: Option<i64>) -> Option<&'static str> {
        let w = self.rooms.get(room);
        if closed.is_some_and(|at| now - at < mins(cfg.rearm_min)) {
            Some("rearm")
        } else if w.and_then(|w| w.decrease_ms).is_some_and(|d| now - d <= mins(cfg.setpoint_guard_min)) {
            Some("setpoint")
        } else {
            self.hold_away(room, fresh)
        }
    }

    fn hold_away(&self, room: &str, fresh: bool) -> Option<&'static str> {
        let ctx = self.ctx.get(room).cloned().unwrap_or_default();
        if ctx.hold {
            Some("manual_hold")
        } else if if fresh { ctx.away_fresh } else { ctx.away } {
            Some("away")
        } else {
            None
        }
    }

    pub fn step(&mut self, config: &Config, now: i64, weather: impl Fn(f64) -> [f64; 3]) -> Vec<WinEvent> {
        self.adopt(config);
        let cfg = &config.window;
        let mut events: Vec<WinEvent> = config.rooms.iter().flat_map(|r| self.supply_tick(config, &r.name, now)).collect();
        let due: Vec<(String, &'static str)> = self
            .rooms
            .iter()
            .filter_map(|(n, r)| {
                let a = r.active.as_ref()?;
                if a.source == "manual" {
                    (now - a.since_ms >= mins(cfg.manual_max_min)).then_some((n.clone(), "manual_timeout"))
                } else {
                    (now - a.since_ms.max(r.indep_ms.unwrap_or(i64::MIN)) >= mins(cfg.hold_min)).then_some((n.clone(), "timeout"))
                }
            })
            .collect();
        events.extend(due.into_iter().filter_map(|(room, reason)| self.close(&room, reason, now)));
        if !cfg.enabled {
            return events;
        }
        let age = self.det.bundle().map_or(180.0, |b| b.weather_max_age_min);
        let supply = self.rooms.values().any(|r| r.supply.is_some());
        let wx = weather(age);
        let scored = self.det.advance(config, now, wx, supply);
        events.extend(self.drop1k_step(config, now, wx[0]));
        if cfg.shadow.enabled {
            events.extend(self.alt_close(cfg, now));
        }
        let running = cfg.fusion.enabled || cfg.fusion.shadow;
        let mut ran = false;
        for minute in &scored {
            for (name, z) in &minute.z {
                self.rooms.entry(name.clone()).or_default().z = Some(*z).filter(|z| z.is_finite());
            }
            let channels = self.det.bundle().map(|b| minute.alarms(b)).unwrap_or_default();
            if !channels.is_empty() {
                events.extend(self.alarm(config, minute, &channels, now));
            }
            if cfg.shadow.enabled {
                events.extend(self.alt_open(config, minute, now));
            }
            let idx = minute.ts_ms.div_euclid(MIN_MS);
            if running && self.fusion_min.is_none_or(|c| idx > c) {
                events.extend(self.fusion_minute(config, minute.ts_ms, Some(minute), wx[0]));
                ran = true;
            }
            self.fusion_min = self.fusion_min.max(Some(idx));
            self.last = Some(minute.clone());
        }
        let target = now.div_euclid(MIN_MS);
        if running && !ran && self.fusion_min.is_none_or(|c| target > c) {
            self.fusion_min = Some(target);
            events.extend(self.fusion_minute(config, target * MIN_MS, None, wx[0]));
        }
        events.extend(self.emit_finished(cfg, now));
        events
    }

    fn alarm(&mut self, config: &Config, m: &Scored, channels: &[Channel], now: i64) -> Vec<WinEvent> {
        let cfg = &config.window;
        let Some(bundle) = self.det.bundle().cloned() else { return Vec::new() };
        let targets = Self::targets(config, m, channels, cfg.room_z);
        let (mut free, mut events, mut shadow_only) = (Vec::new(), Vec::new(), Vec::new());
        let shadow = cfg.fusion.shadow && !cfg.fusion.enabled;
        for (room, channel) in targets {
            if self.rooms.get(&room.name).is_some_and(|w| w.active.is_some()) {
                continue;
            }
            let why = self.gate(cfg, &room.name, now, cfg.fusion.enabled);
            let threshold = bundle.threshold(match channel { Channel::House => "house", Channel::Room(name) => name });
            let Some(why) = why else {
                free.push((room.name.clone(), channel, threshold));
                continue;
            };
            if shadow && self.gate(cfg, &room.name, now, true).is_none() {
                shadow_only.push((room.name.clone(), channel, threshold));
            }
            let w = self.rooms.entry(room.name.clone()).or_default();
            w.last_open_ms = w.last_open_ms.max(Some(now));
            if w.logged.get(why).is_some_and(|t| now - t < SUPPRESS_LOG_MS) {
                continue;
            }
            w.suppressed += 1;
            w.logged.insert(why, now);
            events.push(WinEvent { kind: lake::kind::WINDOW_SUPPRESSED, room: room.name.clone(), detail: json!({"room": room.name, "detector": DETECTOR, "reason": why, "house": m.house, "threshold": threshold}) });
        }
        let zs: BTreeMap<String, Option<f64>> = m.z.iter().map(|(k, v)| (k.clone(), v.is_finite().then_some(*v))).collect();
        let names: Vec<String> = free.iter().map(|f| f.0.clone()).collect();
        for (name, channel, threshold) in free.iter().chain(shadow_only.iter()) {
            let (chan, channel_name) = match channel { Channel::House => (Chan::House, "house".to_string()), Channel::Room(room) => (Chan::Trv, room.clone()) };
            let pulse = Pulse { chan, channel: channel_name, reason: m.reason(&bundle, name, channel), rooms: names.clone(), z: zs.clone(), house: m.house, threshold: *threshold, bundle: bundle.version.clone(), scored_ms: m.ts_ms };
            let w = self.rooms.entry(name.clone()).or_default();
                if shadow {
                w.shadow_pulse = Some(pulse.clone());
            }
            if free.iter().any(|f| &f.0 == name) {
                w.pulse = Some(pulse);
            }
        }
        if !cfg.fusion.enabled {
            events.extend(self.legacy_open(config, now));
        }
        events
    }

    fn targets<'a>(config: &'a Config, m: &Scored, channels: &'a [Channel], room_z: f64) -> Vec<(&'a crate::config::Room, &'a Channel)> {
        let thermostat = |r: &&crate::config::Room| !r.nodes.is_empty();
        let ground: Vec<&crate::config::Room> = config.rooms.iter().filter(thermostat).filter(|r| !config.building.roof_rooms.contains(&r.name)).collect();
        let z = |r: &crate::config::Room| m.z.get(&r.name).copied().filter(|v| v.is_finite());
        let mut targets: Vec<(&crate::config::Room, &Channel)> = Vec::new();
        for channel in channels {
            let rooms: Vec<&crate::config::Room> = match channel {
                Channel::Room(name) => config.rooms.iter().filter(thermostat).filter(|r| &r.name == name).collect(),
                Channel::House => {
                    let hot: Vec<&crate::config::Room> = ground.iter().copied().filter(|r| z(r).is_some_and(|v| v >= room_z)).collect();
                    if hot.is_empty() { ground.clone() } else { hot }
                }
            };
            for r in rooms {
                if !targets.iter().any(|t| t.0.name == r.name) {
                    targets.push((r, channel));
                }
            }
        }
        targets
    }

    fn drop1k_step(&mut self, config: &Config, now: i64, out_c: f64) -> Vec<WinEvent> {
        let cfg = &config.window.drop1k;
        if !cfg.enabled || !out_c.is_finite() {
            return Vec::new();
        }
        let mut events = Vec::new();
        for room in config.rooms.iter().filter(|r| !r.nodes.is_empty()) {
            let Some(w) = self.rooms.get_mut(&room.name) else { continue };
            let scored = config.devices.iter().any(|d| matches!(d.kind, DeviceKind::Air | DeviceKind::Climate) && d.room.as_deref() == Some(room.name.as_str()));
            let close_after = cfg.close_after_min(&room.name);
            w.drop1k.close_after_min = Some(close_after);
            w.drop1k.scored = scored;
            let event = |detail: Value| WinEvent { kind: lake::kind::WINDOW_SHADOW_DROP1K, room: room.name.clone(), detail };
            if let Some(since) = w.drop1k.since {
                if now - since >= mins(close_after) {
                    w.drop1k.since = None;
                    events.push(event(json!({"room": room.name, "state": "close", "detector": DROP1K_DETECTOR, "scored": scored, "close_after_min": close_after, "open_minutes": (now - since) as f64 / MIN_MS as f64})));
                }
                continue;
            }
            if w.drop1k.last_open.is_some_and(|t| now - t <= mins(cfg.refractory_min)) {
                continue;
            }
            let recent: Vec<f64> = w.within(now - mins(cfg.lookback_min), now, mins(DROP1K_CARRY_MIN)).into_iter().map(|s| s.1).collect();
            let (Some(&last), Some(top)) = (recent.last(), recent.iter().copied().reduce(f64::max)) else { continue };
            if w.at(now, mins(cfg.fresh_min)).is_none() {
                continue;
            }
            let decay = cfg.decay_per_h_k * (top - out_c).max(0.0) * cfg.lookback_min / 60.0;
            let drop = top - last - decay;
            if drop >= cfg.drop_k {
                w.drop1k.since = Some(now);
                w.drop1k.last_open = Some(now);
                w.drop1k.opens += 1;
                events.push(event(json!({"room": room.name, "state": "open", "detector": DROP1K_DETECTOR, "scored": scored, "close_after_min": close_after, "drop_k": drop, "lookback_min": cfg.lookback_min})));
            }
        }
        events
    }

    fn alt_close(&mut self, cfg: &WindowSection, now: i64) -> Vec<WinEvent> {
        let bundle = self.det.version().unwrap_or("").to_string();
        self.rooms
            .iter_mut()
            .filter(|(_, r)| r.alt.since.is_some_and(|s| now - s >= mins(cfg.hold_min)))
            .map(|(name, r)| {
                let since = r.alt.since.take().unwrap_or(now);
                r.alt.closed = Some(now);
                WinEvent { kind: lake::kind::WINDOW_SHADOW, room: name.clone(), detail: json!({"room": name, "state": "close", "detector": ALT_DETECTOR, "bundle": bundle, "open_minutes": (now - since) as f64 / MIN_MS as f64}) }
            })
            .collect()
    }

    fn alt_open(&mut self, config: &Config, m: &Scored, now: i64) -> Vec<WinEvent> {
        let cfg = &config.window;
        let Some(bundle) = self.det.bundle().cloned() else { return Vec::new() };
        let channels = m.alarms_by(|c| bundle.threshold_alt(c));
        let mut events = Vec::new();
        for (room, channel) in Self::targets(config, m, &channels, cfg.shadow.room_z.unwrap_or(cfg.room_z)) {
            let w = self.rooms.get(&room.name);
            if w.is_some_and(|w| w.alt.since.is_some()) || self.gate_after(cfg, &room.name, now, cfg.fusion.enabled, w.and_then(|w| w.alt.closed)).is_some() {
                continue;
            }
            let name = match channel { Channel::House => "house", Channel::Room(n) => n };
            let r = self.rooms.entry(room.name.clone()).or_default();
            r.alt.since = Some(now);
            r.alt.opens += 1;
            let z = m.z.get(&room.name).copied().filter(|v| v.is_finite());
            events.push(WinEvent { kind: lake::kind::WINDOW_SHADOW, room: room.name.clone(), detail: json!({"room": room.name, "state": "open", "detector": ALT_DETECTOR, "channel": name, "z": z, "house": m.house, "threshold": bundle.threshold_alt(name), "live_threshold": bundle.threshold(name), "bundle": bundle.version, "reason": m.reason(&bundle, &room.name, channel)}) });
        }
        events
    }

    fn legacy_open(&mut self, config: &Config, now: i64) -> Vec<WinEvent> {
        let pending: Vec<(String, Pulse)> = self.rooms.iter_mut().filter_map(|(n, r)| r.pulse.take().map(|p| (n.clone(), p))).collect();
        pending.into_iter().filter_map(|(name, p)| self.open_event(config, &name, &p, "auto", now)).collect()
    }

    fn open_event(&mut self, config: &Config, room: &str, p: &Pulse, source: &'static str, now: i64) -> Option<WinEvent> {
        let own = p.z.get(room).copied().flatten().unwrap_or(f64::NAN);
        let w = self.rooms.entry(room.into()).or_default();
        if config.window.setback_off.iter().any(|r| r == room) {
            if w.logged.get("setback_off").is_some_and(|t| now - t < SUPPRESS_LOG_MS) {
                return None;
            }
            w.suppressed += 1;
            w.logged.insert("setback_off", now);
            return Some(WinEvent { kind: lake::kind::WINDOW_SUPPRESSED, room: room.into(), detail: json!({"room": room, "detector": DETECTOR, "reason": "setback_off", "source": source, "channel": p.channel, "z": p.z, "house": p.house, "bundle": p.bundle}) });
        }
        w.active = Some(Active { source, first_ms: now, since_ms: now, score: Some((p.house, own)) });
        w.reference = w.air.reference(now);
        w.auto_opens += 1;
        let text = if source == "fusion" || p.reason.is_empty() { w.fusion.reason(true) } else { p.reason.clone() };
        let fusion = json!({"p": w.fusion.p(), "own_p": w.fusion.own_p(), "channels": w.fusion.breakdown(), "text": w.fusion.reason(true)});
        self.raise(&config.window, room, "open", Some(text.clone()), now);
        Some(WinEvent { kind: lake::kind::WINDOW_OPEN, room: room.into(), detail: json!({"room": room, "source": source, "detector": DETECTOR, "channel": p.channel, "reason": text, "rooms": p.rooms, "z": p.z, "house": p.house, "threshold": p.threshold, "bundle": p.bundle, "scored_ms": p.scored_ms, "fusion": fusion}) })
    }

    fn neighbours(config: &Config, room: &str) -> Vec<String> {
        let has_thermostat = |name: &str| config.rooms.iter().any(|r| r.name == name && !r.nodes.is_empty());
        let linked = |from: &str, kinds: &[&str]| -> Vec<String> { config.neighbours.iter().filter(|n| kinds.contains(&n.kind.as_str())).filter_map(|n| if n.a == from { Some(n.b.clone()) } else if n.b == from { Some(n.a.clone()) } else { None }).collect() };
        let mut out = Vec::new();
        for direct in linked(room, &["wall", "open"]) {
            if has_thermostat(&direct) {
                out.push(direct);
            } else if config.neighbours.iter().any(|n| n.kind == "wall" && ((n.a == room && n.b == direct) || (n.b == room && n.a == direct))) {
                out.extend(linked(&direct, &["wall"]).into_iter().filter(|r| r != room && has_thermostat(r)));
            }
        }
        out.sort();
        out.dedup();
        out
    }

    fn fusion_minute(&mut self, config: &Config, ts_ms: i64, scored: Option<&Scored>, out_c: f64) -> Vec<WinEvent> {
        let (cfg, fcfg) = (&config.window, &config.window.fusion);
        let live = fcfg.enabled;
        let tables = self.tables.clone();
        let (on, off) = thresholds(fcfg, config.room_model.raise_cost_min, config.room_model.cold_cost_min);
        let rooms: Vec<String> = config.rooms.iter().filter(|r| !r.nodes.is_empty()).map(|r| r.name.clone()).collect();
        let bundle = self.det.bundle().map(|b| (b.open_valve_pct, b.rooms.iter().map(|(n, m)| (n.clone(), m.sigma)).collect::<BTreeMap<String, f64>>()));
        for room in &rooms {
            let gate = self.gate(cfg, room, ts_ms, true);
            let w = self.rooms.entry(room.clone()).or_default();
            let z = scored.and_then(|m| m.z.get(room)).copied().filter(|v| v.is_finite());
            let valve = scored.and_then(|m| m.valve.get(room)).copied().unwrap_or(f64::NAN);
            let veto = scored.is_some_and(|m| m.veto);
            let sigma = bundle.as_ref().and_then(|b| b.1.get(room)).copied();
            let open_valve = bundle.as_ref().is_some_and(|b| valve.is_finite() && valve > b.0);
            let usable = gate.is_none() && !veto;
            let trv = match (z, sigma) {
                (Some(z), Some(sigma)) if usable => Some(tables.trv.llr(z, sigma, open_valve)),
                _ => None,
            };
            let trv_obs = match (z, sigma) {
                (Some(z), Some(sigma)) if usable => Some((z, sigma, open_valve)),
                _ => None,
            };
            let rates = w.air.rates(fcfg, ts_ms, out_c);
            let inside = w.air.latest_temp(ts_ms).or_else(|| w.series.back().map(|s| s.1));
            let gain = inside.filter(|_| out_c.is_finite()).map_or(1.0, |t| ((t - out_c) / fcfg.dt_ref_k).clamp(0.25, 1.0));
            let pulse = if live { w.pulse.take() } else { w.shadow_pulse.take() };
            let holding = if live { w.active.is_some() } else { w.shadow.is_some() };
            let depressed = holding && w.air.depressed(fcfg, ts_ms, &w.reference);
            let physics = fcfg.engine == "physics";
            let inputs = Inputs { trv, pulse: pulse.as_ref().map(|p| (p.chan, if physics { fcfg.physics.pulse_llr } else { tables.alarm_llr })), rates, gain, holding, depressed, phys: physics.then(|| tables.phys_room(&fcfg.physics, room)), balance: if physics { w.air.balance(fcfg, ts_ms) } else { Default::default() }, out_c, valve: if valve.is_finite() { valve / 100.0 } else { f64::NAN }, trv_obs, ts_ms };
            w.fusion.update(fcfg, &tables, &inputs);
            w.fusion.strength = w.fusion.own;
            if pulse.is_some() && !w.fusion.independent && w.fusion.own < on + 0.5 {
                w.fusion.set_own(fcfg, (on + 0.5).min(fcfg.logit_max));
            }
            if live {
                if rates.any() {
                    w.indep_ms = Some(ts_ms);
                }
                w.pulse = pulse;
            } else {
                w.shadow_pulse = pulse;
                if rates.any() {
                    w.shadow_indep = Some(ts_ms);
                }
            }
            #[cfg(test)]
            if let Some(trace) = self.trace.as_mut() {
                trace.push(TraceRow { ts_ms, room: room.clone(), z: z.unwrap_or(f64::NAN), valve, co2: rates.co2.unwrap_or(f64::NAN), rh: rates.rh.unwrap_or(f64::NAN), temp: rates.temp.unwrap_or(f64::NAN), gate: gate.unwrap_or(""), own: w.fusion.own, total: w.fusion.total(), ch: w.fusion.added, raw: w.fusion.raw, obs: inputs.balance.flat() });
            }
        }
        let owns: HashMap<String, f64> = rooms.iter().map(|r| (r.clone(), self.rooms.get(r).map_or(0.0, |w| w.fusion.own_p()))).collect();
        let solo: HashMap<String, bool> = rooms.iter().map(|r| (r.clone(), self.rooms.get(r).is_some_and(|w| !w.fusion.independent))).collect();
        let strength: HashMap<String, f64> = rooms.iter().map(|r| (r.clone(), self.rooms.get(r).map_or(f64::NEG_INFINITY, |w| w.fusion.strength))).collect();
        let flur: Vec<(f64, Vec<String>)> = config.rooms.iter().filter(|r| r.nodes.is_empty()).map(|l| {
            let group: Vec<String> = config.neighbours.iter().filter(|n| n.kind == "wall" || n.kind == "open").filter_map(|n| if n.a == l.name { Some(n.b.clone()) } else if n.b == l.name { Some(n.a.clone()) } else { None }).filter(|g| owns.contains_key(g)).collect();
            let hits = group.iter().filter(|g| (solo[*g] || fcfg.explain_exempt < 0.5) && (1.0 / (1.0 + (-strength[*g]).exp())) >= fcfg.flur_thr).count();
            (if hits >= fcfg.flur_need { 1.0 } else { 0.0 }, group)
        }).collect();
        for room in &rooms {
            let near = Self::neighbours(config, room);
            let mut shift = near.iter().filter_map(|n| owns.get(n)).fold(0.0_f64, |a, b| a.max(*b)) * fcfg.couple_llr;
            if solo[room] || fcfg.explain_exempt < 0.5 {
                let gap = near.iter().filter_map(|n| strength.get(n)).fold(0.0_f64, |a, b| a.max(*b - strength[room]));
                shift -= (gap / fcfg.explain_margin.max(1e-6)).clamp(0.0, 1.0) * fcfg.explain_llr;
                shift -= flur.iter().filter(|(_, g)| g.contains(room)).fold(0.0_f64, |a, (p, _)| a.max(*p)) * fcfg.flur_llr;
            }
            self.rooms.entry(room.clone()).or_default().fusion.set_couple(shift);
        }
        let mut events = Vec::new();
        for room in &rooms {
            let w = self.rooms.get(room);
            let total = w.map_or(f64::NEG_INFINITY, |w| w.fusion.total());
            let active = if live { w.and_then(|w| w.active.as_ref()).map(|a| a.source) } else { w.and_then(|w| w.shadow).map(|_| "shadow") };
            let independent = w.is_some_and(|w| w.fusion.independent);
            let supported = independent || w.is_some_and(|w| w.pulse.is_some() || w.shadow_pulse.is_some() || w.fusion.couple >= COUPLE_SUPPORT);
            if !live {
                let blocked = self.hold_away(room, true).is_some_and(|why| why == "manual_hold" || !independent);
                events.extend(self.shadow_step(room, total, on, off, supported && !blocked, independent, active.is_some(), ts_ms, mins(cfg.hold_min)));
                if let Some(w) = self.rooms.get_mut(room) {
                    w.shadow_pulse = None;
                }
                continue;
            }
            match active {
                None if total >= on && supported => events.extend(self.fusion_open(config, room, ts_ms)),
                Some(source) if source != "manual" && total <= off && independent => events.extend(self.close(room, "fusion", ts_ms)),
                _ => {}
            }
            if let Some(w) = self.rooms.get_mut(room) {
                w.pulse = None;
                w.shadow_pulse = None;
            }
        }
        events
    }

    #[allow(clippy::too_many_arguments)]
    fn shadow_step(&mut self, room: &str, total: f64, on: f64, off: f64, supported: bool, independent: bool, open: bool, ts_ms: i64, hold_ms: i64) -> Option<WinEvent> {
        let w = self.rooms.get_mut(room)?;
        let timed_out = w.shadow.is_some_and(|since| ts_ms - since.max(w.shadow_indep.unwrap_or(i64::MIN)) >= hold_ms);
        let state = match (open, total >= on && supported, total <= off && independent || timed_out && !independent) {
            (false, true, _) => "open",
            (true, _, true) => "close",
            _ => return None,
        };
        w.shadow = (state == "open").then_some(ts_ms);
        w.reference = w.air.reference(ts_ms);
        w.shadow_opens += u64::from(state == "open");
        let detail = json!({"room": room, "state": state, "p": w.fusion.p(), "channels": w.fusion.breakdown(), "text": w.fusion.reason(state == "open")});
        Some(WinEvent { kind: lake::kind::WINDOW_SHADOW, room: room.into(), detail })
    }

    fn fusion_open(&mut self, config: &Config, room: &str, ts_ms: i64) -> Option<WinEvent> {
        let w = self.rooms.get(room)?;
        let pulse = w.pulse.clone();
        let independent = w.fusion.independent;
        let veto = self.hold_away(room, true).filter(|why| *why == "manual_hold" || !independent);
        if let Some(why) = veto {
            let w = self.rooms.get_mut(room)?;
            w.last_open_ms = w.last_open_ms.max(Some(ts_ms));
            if w.logged.get(why).is_some_and(|t| ts_ms - t < SUPPRESS_LOG_MS) {
                return None;
            }
            w.suppressed += 1;
            w.logged.insert(why, ts_ms);
            return Some(WinEvent { kind: lake::kind::WINDOW_SUPPRESSED, room: room.into(), detail: json!({"room": room, "detector": DETECTOR, "reason": why, "fusion": {"p": w.fusion.p(), "channels": w.fusion.breakdown()}}) });
        }
        let coupled = self.rooms.get(room).is_some_and(|w| w.fusion.couple >= COUPLE_SUPPORT);
        let source = if independent || coupled || pulse.is_none() { "fusion" } else { "auto" };
        let pulse = pulse.unwrap_or_else(|| Pulse { chan: Chan::Trv, channel: "fusion".into(), reason: String::new(), rooms: vec![room.into()], z: BTreeMap::new(), house: f64::NAN, threshold: f64::NAN, bundle: self.det.version().unwrap_or("").into(), scored_ms: ts_ms });
        self.open_event(config, room, &pulse, source, ts_ms)
    }

    pub fn view(&self, room: &str, now: i64) -> Value {
        let Some(r) = self.rooms.get(room) else { return json!({"state": "closed", "reason": null}) };
        let a = r.active.as_ref();
        json!({
            "state": if a.is_some() { "open" } else { "closed" },
            "reason": if a.is_some() { a.map(|a| a.source) } else { r.last_close.map(|c| c.0) },
            "source": a.map(|a| a.source),
            "since_ts": a.map(|a| a.first_ms),
            "open_minutes": a.map(|a| (now - a.first_ms) as f64 / 60_000.0),
            "last_close": r.last_close.map(|c| json!({"reason": c.0, "ts": c.1})),
            "auto_opens": r.auto_opens,
            "suppressed": r.suppressed,
            "no_supply_since": r.supply,
            "z": r.z,
            "model": self.det.version(),
            "p": r.fusion.p(),
            "tables": self.tables.version,
            "text": r.fusion.reason(a.is_some()),
            "fusion": r.fusion.view(a.is_some() || r.shadow.is_some()),
            "shadow": json!({"open": r.shadow.is_some(), "since_ts": r.shadow, "opens": r.shadow_opens}),
            "shadow_v3": json!({"open": r.alt.since.is_some(), "since_ts": r.alt.since, "opens": r.alt.opens}),
            "shadow_drop1k": json!({"open": r.drop1k.since.is_some(), "since_ts": r.drop1k.since, "opens": r.drop1k.opens, "close_after_min": r.drop1k.close_after_min, "scored": r.drop1k.scored}),
        })
    }

    pub fn metrics(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        for (name, help, kind) in [("heatd_window_state", "window detection state per room (0 closed, 1 open)", "gauge"), ("heatd_window_auto_opens_total", "automatic window openings per room since start", "counter"), ("heatd_window_suppressed_total", "vetoed window alarms per room since start", "counter"), ("heatd_window_z", "latest window evidence z per room (absent while unscorable)", "gauge"), ("heatd_window_p", "window fusion posterior P(open) per room", "gauge")] {
            let _ = writeln!(out, "# HELP {name} {help}\n# TYPE {name} {kind}");
            for (room, r) in &self.rooms {
                let v = match name {
                    "heatd_window_state" => f64::from(u8::from(r.active.is_some())),
                    "heatd_window_auto_opens_total" => r.auto_opens as f64,
                    "heatd_window_suppressed_total" => r.suppressed as f64,
                    "heatd_window_p" => r.fusion.p(),
                    _ => match r.z {
                        Some(z) => z,
                        None => continue,
                    },
                };
                let _ = writeln!(out, "{name}{{room=\"{room}\"}} {v}");
            }
        }
        if let Some(house) = self.last.as_ref().map(|m| m.house).filter(|h| h.is_finite()) {
            let _ = writeln!(out, "# HELP heatd_window_house_score latest window house score\n# TYPE heatd_window_house_score gauge\nheatd_window_house_score {house}");
        }
        out
    }
}

fn local_minute(ms: i64) -> Option<i64> {
    Local.timestamp_millis_opt(ms).single().map(|d| i64::from(d.hour() * 60 + d.minute()))
}

pub fn supply_window(episodes: &[(i64, i64)]) -> Value {
    let long: Vec<(i64, i64)> = episodes.iter().filter_map(|(a, b)| (b - a >= 30 * MIN_MS).then_some(local_minute(*a)?).zip(local_minute(*b))).collect();
    if long.len() < 2 {
        return Value::Null;
    }
    let mid = |pick: fn(&(i64, i64)) -> i64| (median(long.iter().map(|e| ((pick(e) + 720) % 1440) as f64).collect()) as i64 + 720) % 1440;
    let (from, to) = (mid(|e| e.0), mid(|e| e.1));
    let clock = |m: i64| format!("{:02}:{:02}", m / 60, m % 60);
    json!({"from": clock(from), "to": clock(to), "episodes": long.len(), "label": format!("Kessel liefert nicht: ~{}-{}", clock(from), clock(to))})
}
