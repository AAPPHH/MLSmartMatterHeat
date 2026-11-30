use crate::config::FilterSection;
use crate::http::AppState;
use crate::lake::{self, kind};
use crate::rules::{Occupancy, Presence};
use crate::storage::{Motion, Power, StateRow};
use anyhow::{anyhow, Result};
use chrono::{Datelike, Timelike};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};

pub const MIN: i64 = 60_000;
const HOME_AWAKE: usize = 0;
const HOME_ASLEEP: usize = 1;
const AWAY: usize = 2;
const FEATURES: usize = 6;

#[derive(Debug, Clone, Deserialize)]
struct Silence {
    edges: Vec<f64>,
    p: Vec<[f64; 3]>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PhoneEvidence {
    pub eps_seen: f64,
    pub stall_min: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Cost {
    pub false_away: f64,
    pub miss_away: f64,
    pub false_sleep: f64,
    pub miss_sleep: f64,
    #[serde(default)]
    pub sleep_margin: f64,
}

#[derive(Debug, Clone, Deserialize)]
struct Raw {
    lookback_h: f64,
    temper: f64,
    exit_logit: f64,
    trans: HashMap<String, HashMap<String, Vec<f64>>>,
    prior: Vec<Vec<[f64; 3]>>,
    emit: HashMap<String, HashMap<String, [f64; 3]>>,
    silence: Silence,
    silence_phone: Silence,
    phone: PhoneEvidence,
    cost: Cost,
    log_every_min: f64,
}

#[derive(Debug, Clone)]
pub struct Model {
    lookback_min: i64,
    temper: f64,
    exit_logit: f64,
    trans: [[Option<[f64; FEATURES]>; 3]; 3],
    prior: Vec<Vec<[f64; 3]>>,
    emit: HashMap<String, HashMap<String, [f64; 3]>>,
    silence: Silence,
    silence_phone: Silence,
    phone: PhoneEvidence,
    pub cost: Cost,
    pub log_every_min: f64,
}

impl Model {
    pub fn parse(text: &str) -> Result<Self> {
        let raw: Raw = serde_json::from_str(text)?;
        let mut trans = [[None; 3]; 3];
        for (from, row) in &raw.trans {
            for (to, coef) in row {
                let coef: [f64; FEATURES] = coef.as_slice().try_into().map_err(|_| anyhow!("presfilter: {FEATURES} coefficients expected"))?;
                let (from, to) = (from.parse::<usize>()?, to.parse::<usize>()?);
                if from > 2 || to > 2 || from == to {
                    return Err(anyhow!("presfilter: bad transition {from}->{to}"));
                }
                trans[from][to] = Some(coef);
            }
        }
        if raw.prior.len() != 2 || raw.prior.iter().any(|d| d.len() != 24) || [&raw.silence, &raw.silence_phone].iter().any(|t| t.p.len() != t.edges.len()) {
            return Err(anyhow!("presfilter: bad prior or silence table"));
        }
        for (name, cats) in [("away", &["0", "1"][..]), ("bedtime", &["0", "1", "n"]), ("motion", &["still", "moving", "mixed", "n"]), ("power", &["normal", "doze", "offbody", "n"])] {
            if raw.emit.get(name).is_none_or(|t| cats.iter().any(|c| !t.contains_key(*c))) {
                return Err(anyhow!("presfilter: emission table {name} incomplete"));
            }
        }
        if raw.silence.p.is_empty() || raw.silence_phone.p.is_empty() {
            return Err(anyhow!("presfilter: empty silence table"));
        }
        Ok(Self { lookback_min: (raw.lookback_h * 60.0) as i64, temper: raw.temper, exit_logit: raw.exit_logit, trans, prior: raw.prior, emit: raw.emit, silence: raw.silence, silence_phone: raw.silence_phone, phone: raw.phone, cost: raw.cost, log_every_min: raw.log_every_min })
    }

    fn step_matrix(&self, features: &[f64; FEATURES], phone_active: bool) -> [[f64; 3]; 3] {
        let mut out = [[0.0; 3]; 3];
        for (from, row) in out.iter_mut().enumerate() {
            let logits: Vec<f64> = (0..3).map(|to| if to == from { 0.0 } else { self.trans[from][to].map_or(f64::NEG_INFINITY, |c| c.iter().zip(features).map(|(a, b)| a * b).sum::<f64>() + if from == AWAY && phone_active { self.exit_logit } else { 0.0 }) }).collect();
            let top = logits.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let weights: Vec<f64> = logits.iter().map(|z| (z - top).exp()).collect();
            let total: f64 = weights.iter().sum();
            for (to, w) in weights.iter().enumerate() {
                row[to] = w / total;
            }
        }
        out
    }

    fn emission(&self, bin: &Bin) -> [f64; 3] {
        let tables = [("away", bin.away()), ("bedtime", bin.bedtime()), ("motion", bin.motion()), ("power", bin.power())];
        let mut out = [1.0; 3];
        for (name, cat) in tables {
            let row = self.emit[name][cat];
            out.iter_mut().zip(row).for_each(|(o, r)| *o *= r);
        }
        out.map(|v| v.powf(self.temper))
    }

    fn silence_row(&self, table: &Silence, gap_min: f64) -> [f64; 3] {
        table.p[table.edges.iter().rposition(|e| *e <= gap_min).unwrap_or(0)]
    }
}

#[derive(Debug, Clone, Default)]
struct Bin {
    away: bool,
    bed_true: bool,
    bed_false: bool,
    still: bool,
    moving: bool,
    offbody: bool,
    normal: bool,
    doze: bool,
}

impl Bin {
    fn add(&mut self, away: bool, bedtime: Option<bool>, motion: Option<Motion>, power: Option<Power>) {
        self.away |= away;
        match bedtime {
            Some(true) => self.bed_true = true,
            Some(false) => self.bed_false = true,
            None => {}
        }
        match motion {
            Some(Motion::Still) => self.still = true,
            Some(Motion::Moving) => self.moving = true,
            _ => {}
        }
        match power {
            Some(Power::Offbody) => self.offbody = true,
            Some(Power::Normal) => self.normal = true,
            Some(Power::Doze) => self.doze = true,
            _ => {}
        }
    }

    fn away(&self) -> &'static str {
        if self.away { "1" } else { "0" }
    }

    fn bedtime(&self) -> &'static str {
        match (self.bed_true, self.bed_false) {
            (true, _) => "1",
            (false, true) => "0",
            _ => "n",
        }
    }

    fn motion(&self) -> &'static str {
        match (self.still, self.moving) {
            (true, true) => "mixed",
            (true, false) => "still",
            (false, true) => "moving",
            _ => "n",
        }
    }

    fn power(&self) -> &'static str {
        match (self.offbody, self.normal, self.doze) {
            (true, _, _) => "offbody",
            (_, true, _) => "normal",
            (_, _, true) => "doze",
            _ => "n",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Posterior {
    pub p: [f64; 3],
    pub silence_min: Option<f64>,
    pub phone_age_min: Option<f64>,
    pub contact_ok: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    pub away: bool,
    pub asleep: bool,
}

impl Posterior {
    pub fn decide(&self, cost: &Cost, prev: Option<Decision>) -> Decision {
        let [awake, asleep, away] = self.p;
        let is_away = self.contact_ok && away * cost.miss_away > (awake + asleep) * cost.false_away;
        let gain = asleep * cost.miss_sleep - awake * cost.false_sleep;
        let bar = if prev.is_some_and(|d| d.asleep) { -cost.sleep_margin } else { cost.sleep_margin };
        Decision { away: is_away, asleep: !is_away && gain > bar }
    }
}

pub struct Filter {
    model: Model,
    bins: BTreeMap<i64, Bin>,
    sightings: BTreeMap<i64, ()>,
    last_sight_ms: Option<i64>,
    last_recv_ms: Option<i64>,
    fixed_offset_min: Option<i64>,
}

impl Filter {
    pub fn new(model: Model) -> Self {
        Self { model, bins: BTreeMap::new(), sightings: BTreeMap::new(), last_sight_ms: None, last_recv_ms: None, fixed_offset_min: None }
    }

    pub fn with_fixed_offset(mut self, minutes: i64) -> Self {
        self.fixed_offset_min = Some(minutes);
        self
    }

    pub fn model(&self) -> &Model {
        &self.model
    }

    fn local(&self, minute: i64) -> (u32, bool) {
        let utc = chrono::DateTime::from_timestamp(minute * 60, 0).unwrap_or_default();
        let t = match self.fixed_offset_min {
            Some(off) => (utc + chrono::Duration::minutes(off)).naive_utc(),
            None => utc.with_timezone(&chrono::Local).naive_local(),
        };
        (t.hour() * 60 + t.minute(), t.weekday().number_from_monday() >= 6)
    }

    fn features(&self, minute: i64) -> [f64; FEATURES] {
        let (mod_day, weekend) = self.local(minute);
        let x = 2.0 * std::f64::consts::PI * f64::from(mod_day) / 1440.0;
        [1.0, x.sin(), x.cos(), (2.0 * x).sin(), (2.0 * x).cos(), f64::from(u8::from(weekend))]
    }

    pub fn watch(&mut self, ts_ms: i64, received_ms: i64, away: bool, bedtime: Option<bool>, motion: Option<Motion>, power: Option<Power>) {
        self.bins.entry(ts_ms.div_euclid(MIN)).or_default().add(away, bedtime, motion, power);
        self.last_recv_ms = self.last_recv_ms.max(Some(received_ms));
        let floor = received_ms.div_euclid(MIN) - self.model.lookback_min - 60;
        self.bins = self.bins.split_off(&floor);
    }

    pub fn warm(&mut self, history: &[StateRow], now_ms: i64) {
        for r in history {
            self.watch(r.ts, r.received_ms.min(now_ms), r.away, r.bedtime, r.motion, r.power);
        }
    }

    pub fn phone(&mut self, now_ms: i64) {
        self.sightings.insert(now_ms.div_euclid(MIN), ());
        self.last_sight_ms = self.last_sight_ms.max(Some(now_ms));
        let floor = now_ms.div_euclid(MIN) - self.model.lookback_min - 60;
        self.sightings = self.sightings.split_off(&floor);
    }

    pub fn posterior(&self, now_ms: i64) -> Posterior {
        let m = &self.model;
        let now = now_ms.div_euclid(MIN);
        let lo = now - m.lookback_min;
        let (mod_day, weekend) = self.local(lo);
        let mut alpha = m.prior[usize::from(weekend)][(mod_day / 60) as usize];
        let seen = [1.0, 1.0, m.phone.eps_seen];
        let stalled = self.last_recv_ms.zip(self.last_sight_ms).is_some_and(|(r, s)| (s - r) as f64 > m.phone.stall_min * MIN as f64);
        let phone_active = !stalled && self.last_sight_ms.is_some_and(|t| (now_ms - t) as f64 <= (m.lookback_min * MIN) as f64);
        for minute in lo + 1..=now {
            let step = m.step_matrix(&self.features(minute), phone_active);
            let mut next = [0.0; 3];
            for (to, slot) in next.iter_mut().enumerate() {
                *slot = (0..3).map(|from| alpha[from] * step[from][to]).sum();
            }
            if let Some(bin) = self.bins.get(&minute) {
                let e = m.emission(bin);
                next.iter_mut().zip(e).for_each(|(a, e)| *a *= e);
            }
            if self.sightings.contains_key(&minute) {
                next.iter_mut().zip(seen).for_each(|(a, e)| *a *= e);
            }
            alpha = normalize(next);
        }
        let phone_age_min = self.last_sight_ms.map(|t| (now_ms - t).max(0) as f64 / MIN as f64);
        let silence_min = self.last_recv_ms.map(|t| (now_ms - t).max(0) as f64 / MIN as f64);
        if let Some(gap) = silence_min.filter(|_| !stalled) {
            let row = match phone_age_min.filter(|a| *a <= m.lookback_min as f64) {
                Some(age) => m.silence_row(&m.silence_phone, gap.min(age)),
                None => m.silence_row(&m.silence, gap),
            };
            alpha.iter_mut().zip(row).for_each(|(a, r)| *a *= r);
        }
        Posterior { p: normalize(alpha), silence_min, phone_age_min, contact_ok: silence_min.is_some() && !stalled }
    }
}

fn normalize(v: [f64; 3]) -> [f64; 3] {
    let total: f64 = v.iter().sum();
    if total > 0.0 { v.map(|x| x / total) } else { [1.0 / 3.0; 3] }
}

#[derive(Default)]
pub struct Shadow {
    filter: Option<Filter>,
    last: Option<Decision>,
    last_log_ms: i64,
    last_calc_ms: i64,
}

impl Shadow {
    pub fn load(cfg: &FilterSection) -> Self {
        if !cfg.enabled {
            return Self::default();
        }
        match std::fs::read_to_string(&cfg.model_path).map_err(anyhow::Error::from).and_then(|t| Model::parse(&t)) {
            Ok(model) => Self { filter: Some(Filter::new(model)), ..Self::default() },
            Err(e) => {
                eprintln!("presfilter: disabled, {e:#}");
                Self::default()
            }
        }
    }

    #[cfg(test)]
    pub fn logged(&self) -> bool {
        self.last.is_some()
    }

    #[cfg(test)]
    pub fn with_model(model: Model) -> Self {
        Self { filter: Some(Filter::new(model)), ..Self::default() }
    }

    pub fn watch(&mut self, ts_ms: i64, received_ms: i64, away: bool, bedtime: Option<bool>, motion: Option<Motion>, power: Option<Power>) {
        if let Some(f) = self.filter.as_mut() {
            f.watch(ts_ms, received_ms, away, bedtime, motion, power);
        }
    }

    pub fn phone(&mut self, now_ms: i64) {
        if let Some(f) = self.filter.as_mut() {
            f.phone(now_ms);
        }
    }

    pub fn warm(&mut self, history: &[StateRow], now_ms: i64) {
        if let Some(f) = self.filter.as_mut() {
            f.warm(history, now_ms);
        }
    }

    pub fn step(&mut self, now_ms: i64, live: Option<(bool, bool)>) -> Option<lake::Event> {
        let filter = self.filter.as_ref()?;
        if now_ms - self.last_calc_ms < MIN {
            return None;
        }
        self.last_calc_ms = now_ms;
        let post = filter.posterior(now_ms);
        let decision = post.decide(&filter.model().cost, self.last);
        let due = now_ms - self.last_log_ms >= (filter.model().log_every_min * MIN as f64) as i64;
        if self.last == Some(decision) && !due {
            return None;
        }
        self.last = Some(decision);
        self.last_log_ms = now_ms;
        let detail = json!({
            "p_home_awake": post.p[HOME_AWAKE], "p_home_asleep": post.p[HOME_ASLEEP], "p_away": post.p[AWAY],
            "would_occupancy": if decision.away { "away" } else { "home" }, "would_sleep": decision.asleep,
            "silence_min": post.silence_min, "phone_age_min": post.phone_age_min,
            "live_away": live.map(|l| l.0), "live_sleep": live.map(|l| l.1),
        });
        Some(lake::Event::now(kind::PRESENCE_POSTERIOR, "heatd").with_detail(detail))
    }
}

pub fn shadow_step(state: &AppState, now_ms: i64, presence: Option<&Presence>) {
    let live = presence.map(|p| (p.occupancy(&state.config) == Occupancy::Away, p.sleep));
    let event = state.presfilter.lock().unwrap().step(now_ms, live);
    if let Some(event) = event {
        if let Err(e) = state.sink.append(event) {
            eprintln!("presence posterior: {e}");
        }
    }
}
