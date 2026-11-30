use crate::config::FilterSection;
use crate::http::AppState;
use crate::lake::{self, kind};
use crate::rules::{Occupancy, Presence};
use crate::storage::{Motion, Power, StateRow};
use anyhow::{anyhow, Result};
use chrono::{Datelike, Timelike};
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashMap};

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
struct Contact {
    edges: Vec<f64>,
    lr: Vec<f64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PhoneEvidence {
    pub eps_seen: f64,
    pub hold_min: f64,
    pub damp_min: f64,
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
    contact: Contact,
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
    contact: Contact,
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
        let c = &raw.contact;
        let finite = |v: &[f64]| v.iter().all(|x| x.is_finite());
        let sorted = |v: &[f64]| v.windows(2).all(|w| w[0] < w[1]);
        if raw.prior.len() != 2 || raw.prior.iter().any(|d| d.len() != 24) || raw.silence.p.len() != raw.silence.edges.len() || c.lr.len() != c.edges.len() {
            return Err(anyhow!("presfilter: bad prior or silence table"));
        }
        if !finite(&raw.silence.edges) || !finite(&c.edges) || !finite(&c.lr) || !sorted(&raw.silence.edges) || !sorted(&c.edges) || c.lr.iter().any(|v| *v <= 0.0) || raw.silence.p.iter().flatten().any(|v| !v.is_finite() || *v <= 0.0) {
            return Err(anyhow!("presfilter: silence or contact table out of range"));
        }
        let (ph, k) = (&raw.phone, &raw.cost);
        if !(1.0..=168.0).contains(&raw.lookback_h) || !(raw.temper > 0.0 && raw.temper <= 4.0) || !raw.exit_logit.is_finite() || !(ph.eps_seen > 0.0 && ph.eps_seen < 1.0) || !(0.0..=240.0).contains(&ph.hold_min) || !(ph.damp_min > 0.0 && ph.damp_min.is_finite()) || !(raw.log_every_min > 0.0 && raw.log_every_min.is_finite()) {
            return Err(anyhow!("presfilter: parameter out of range"));
        }
        if [k.false_away, k.miss_away, k.false_sleep, k.miss_sleep].iter().any(|v| !v.is_finite() || *v <= 0.0) || !k.sleep_margin.is_finite() || k.sleep_margin < 0.0 {
            return Err(anyhow!("presfilter: cost out of range"));
        }
        for (name, cats) in [("away", &["0", "1"][..]), ("bedtime", &["0", "1", "n"]), ("motion", &["still", "moving", "mixed", "n"]), ("power", &["normal", "doze", "offbody", "n"])] {
            if raw.emit.get(name).is_none_or(|t| cats.iter().any(|c| !t.contains_key(*c))) {
                return Err(anyhow!("presfilter: emission table {name} incomplete"));
            }
        }
        if raw.silence.p.is_empty() || raw.contact.lr.is_empty() {
            return Err(anyhow!("presfilter: empty silence table"));
        }
        Ok(Self { lookback_min: (raw.lookback_h * 60.0) as i64, temper: raw.temper, exit_logit: raw.exit_logit, trans, prior: raw.prior, emit: raw.emit, silence: raw.silence, contact: raw.contact, phone: raw.phone, cost: raw.cost, log_every_min: raw.log_every_min })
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

    fn silence_row(&self, gap_min: f64) -> [f64; 3] {
        self.silence.p[self.silence.edges.iter().rposition(|e| *e <= gap_min).unwrap_or(0)]
    }

    fn contact_lr(&self, gap_min: f64) -> f64 {
        self.contact.lr[self.contact.edges.iter().rposition(|e| *e <= gap_min).unwrap_or(0)]
    }

    pub fn set_hold_min(&mut self, minutes: f64) {
        if minutes.is_finite() && (0.0..=240.0).contains(&minutes) {
            self.phone.hold_min = minutes;
        }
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
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Decision {
    pub away: bool,
    pub asleep: bool,
}

impl Posterior {
    pub fn decide(&self, cost: &Cost, prev: Option<Decision>) -> Decision {
        let [awake, asleep, away] = self.p;
        let is_away = away * cost.miss_away > (awake + asleep) * cost.false_away;
        let gain = asleep * cost.miss_sleep - awake * cost.false_sleep;
        let bar = if prev.is_some_and(|d| d.asleep) { -cost.sleep_margin } else { cost.sleep_margin };
        Decision { away: is_away, asleep: !is_away && gain > bar }
    }
}

pub struct Filter {
    model: Model,
    bins: BTreeMap<i64, Bin>,
    sightings: BTreeSet<i64>,
    phone_ever: bool,
    last_sight_ms: Option<i64>,
    last_recv_ms: Option<i64>,
    ckpt: Option<(i64, [f64; 3])>,
    fixed_offset_min: Option<i64>,
}

impl Filter {
    pub fn new(model: Model) -> Self {
        Self { model, bins: BTreeMap::new(), sightings: BTreeSet::new(), phone_ever: false, last_sight_ms: None, last_recv_ms: None, ckpt: None, fixed_offset_min: None }
    }

    #[cfg(test)]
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

    fn prior_at(&self, minute: i64) -> [f64; 3] {
        let (mod_day, weekend) = self.local(minute);
        self.model.prior[usize::from(weekend)][(mod_day / 60) as usize]
    }

    pub fn watch(&mut self, ts_ms: i64, received_ms: i64, away: bool, bedtime: Option<bool>, motion: Option<Motion>, power: Option<Power>) {
        let minute = ts_ms.div_euclid(MIN);
        self.last_recv_ms = self.last_recv_ms.max(Some(received_ms));
        if self.ckpt.is_some_and(|(c, _)| minute <= c) {
            return;
        }
        self.bins.entry(minute).or_default().add(away, bedtime, motion, power);
    }

    pub fn warm(&mut self, history: &[StateRow], now_ms: i64) {
        for r in history {
            self.watch(r.ts, r.received_ms.min(now_ms), r.away, r.bedtime, r.motion, r.power);
        }
    }

    pub fn phone(&mut self, now_ms: i64) {
        self.phone_ever = true;
        self.last_sight_ms = self.last_sight_ms.max(Some(now_ms));
        let minute = now_ms.div_euclid(MIN);
        if self.ckpt.is_none_or(|(c, _)| minute > c) {
            self.sightings.insert(minute);
        }
    }

    pub fn phone_events(&mut self, events: &[(i64, bool)], now_ms: i64) {
        let hold = (self.model.phone.hold_min * MIN as f64) as i64;
        let mut open: Option<i64> = None;
        for (ts, present) in events {
            if *present {
                open.get_or_insert(*ts);
            } else {
                let start = open.take().unwrap_or(ts - hold);
                self.phone_span(start, (ts - hold).max(start));
            }
        }
        if let Some(start) = open {
            self.phone_span(start, now_ms.max(start));
        }
    }

    fn phone_span(&mut self, from_ms: i64, to_ms: i64) {
        let step = ((self.model.phone.hold_min * MIN as f64 / 2.0) as i64).max(MIN);
        let mut t = from_ms;
        while t < to_ms {
            self.phone(t);
            t += step;
        }
        self.phone(to_ms);
    }

    fn held(&self, minute: i64, hold: i64) -> bool {
        match (self.sightings.range(..=minute).next_back(), self.sightings.range(minute..).next()) {
            (Some(a), Some(b)) => b - a <= hold,
            _ => false,
        }
    }

    fn pass(&self, from: i64, mut alpha: [f64; 3], to: i64) -> [f64; 3] {
        let m = &self.model;
        let hold = m.phone.hold_min.ceil() as i64;
        for minute in from + 1..=to {
            let step = m.step_matrix(&self.features(minute), self.phone_ever);
            let mut next = [0.0; 3];
            for (to, slot) in next.iter_mut().enumerate() {
                *slot = (0..3).map(|from| alpha[from] * step[from][to]).sum();
            }
            if let Some(bin) = self.bins.get(&minute) {
                let e = m.emission(bin);
                next.iter_mut().zip(e).for_each(|(a, e)| *a *= e);
            }
            alpha = normalize(next);
            if self.sightings.contains(&minute) || self.held(minute, hold) {
                alpha = cap_away(alpha, m.phone.eps_seen);
            }
        }
        alpha
    }

    pub fn posterior(&mut self, now_ms: i64) -> Posterior {
        let now = now_ms.div_euclid(MIN);
        let lo = now - self.model.lookback_min;
        if self.ckpt.is_none() {
            let first = self.bins.keys().next().copied().into_iter().chain(self.sightings.iter().next().copied()).min();
            let start = first.map_or(lo, |e| (e - 1).max(lo));
            self.ckpt = Some((start, self.prior_at(start)));
        }
        let (cm, ca) = self.ckpt.unwrap();
        if lo > cm {
            let folded = self.pass(cm, ca, lo);
            self.ckpt = Some((lo, folded));
            self.bins = self.bins.split_off(&(lo + 1));
            let keep = self.sightings.range(..=lo).next_back().copied().unwrap_or(lo + 1);
            self.sightings = self.sightings.split_off(&keep);
        }
        let (cm, ca) = self.ckpt.unwrap();
        let mut alpha = self.pass(cm, ca, now);
        let m = &self.model;
        let phone_age_min = self.last_sight_ms.map(|t| (now_ms - t).max(0) as f64 / MIN as f64);
        let silence_min = self.last_recv_ms.map(|t| (now_ms - t).max(0) as f64 / MIN as f64);
        if phone_age_min.is_some_and(|a| a <= m.phone.hold_min) {
            alpha = cap_away(alpha, m.phone.eps_seen);
        }
        if let Some(gap) = silence_min {
            let row = m.silence_row(gap);
            alpha = match phone_age_min {
                Some(age) => {
                    let excess = self.last_sight_ms.zip(self.last_recv_ms).map_or(0.0, |(s, r)| (s - r).max(0) as f64 / MIN as f64);
                    let weight = 1.0 / (1.0 + (excess / m.phone.damp_min).powi(2));
                    [alpha[0] * row[0], alpha[1] * row[1], alpha[2] * row[0] * m.contact_lr(gap.min(age)).powf(weight)]
                }
                None => [alpha[0] * row[0], alpha[1] * row[1], alpha[2] * row[2]],
            };
        }
        Posterior { p: normalize(alpha), silence_min, phone_age_min }
    }
}

fn cap_away(alpha: [f64; 3], eps: f64) -> [f64; 3] {
    let a = normalize(alpha);
    normalize([a[0], a[1], a[2].min(eps)])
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
    pub fn load(cfg: &FilterSection, hold_min: Option<f64>) -> Self {
        if !cfg.enabled {
            return Self::default();
        }
        match std::fs::read_to_string(&cfg.model_path).map_err(anyhow::Error::from).and_then(|t| Model::parse(&t)) {
            Ok(mut model) => {
                if let Some(h) = hold_min {
                    model.set_hold_min(h);
                }
                Self { filter: Some(Filter::new(model)), ..Self::default() }
            }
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

    pub fn phone_events(&mut self, events: &[(i64, bool)], now_ms: i64) {
        if let Some(f) = self.filter.as_mut() {
            f.phone_events(events, now_ms);
        }
    }

    pub fn enabled(&self) -> bool {
        self.filter.is_some()
    }

    pub fn step(&mut self, now_ms: i64, live: Option<(bool, bool)>) -> Option<lake::Event> {
        let filter = self.filter.as_mut()?;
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
