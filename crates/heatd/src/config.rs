use anyhow::{anyhow, Context, Result};
use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike, Weekday};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
pub enum ControllerKind {
    #[serde(rename = "chip-tool")]
    ChipTool,
    #[serde(rename = "mock")]
    Mock,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ChipToolSection {
    pub binary: String,
    pub storage_dir: Option<String>,
    pub paa_trust_store: Option<String>,
    pub bypass_attestation: bool,
    pub endpoint: u16,
    pub subscribe_min_s: u32,
    pub subscribe_max_s: u32,
    pub timeout_s: u64,
    pub commission_timeout_s: u64,
}

impl Default for ChipToolSection {
    fn default() -> Self {
        let base = matter_controller::ChipToolConfig::default();
        Self {
            binary: base.binary,
            storage_dir: base.storage_dir,
            paa_trust_store: base.paa_trust_store,
            bypass_attestation: base.bypass_attestation,
            endpoint: base.endpoint,
            subscribe_min_s: base.subscribe_min_s,
            subscribe_max_s: base.subscribe_max_s,
            timeout_s: base.timeout_s,
            commission_timeout_s: base.commission_timeout_s,
        }
    }
}

impl ChipToolSection {
    pub fn to_controller_config(&self) -> matter_controller::ChipToolConfig {
        matter_controller::ChipToolConfig {
            binary: self.binary.clone(),
            storage_dir: self.storage_dir.clone().filter(|s| !s.is_empty()),
            paa_trust_store: self.paa_trust_store.clone().filter(|s| !s.is_empty()),
            bypass_attestation: self.bypass_attestation,
            endpoint: self.endpoint,
            subscribe_min_s: self.subscribe_min_s,
            subscribe_max_s: self.subscribe_max_s,
            timeout_s: self.timeout_s,
            commission_timeout_s: self.commission_timeout_s,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Schedule {
    pub days: Vec<String>,
    pub from: String,
    pub to: String,
    pub setpoint: f64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Exploration {
    pub enabled: bool,
    pub p_per_day: f64,
    pub comfort_min: f64,
    pub comfort_max: f64,
    pub blackout: Vec<Blackout>,
}

impl Default for Exploration {
    fn default() -> Self {
        Self { enabled: false, p_per_day: 1.0, comfort_min: 16.0, comfort_max: 23.0, blackout: Vec::new() }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(default)]
pub struct ComfortSection {
    pub weather: WeatherComfort,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WeatherComfort {
    pub enabled: bool,
    pub warm_c: f64,
    pub cold_c: f64,
    pub max_k: f64,
    pub step_k: f64,
    pub max_age_min: f64,
}

impl Default for WeatherComfort {
    fn default() -> Self {
        Self { enabled: false, warm_c: 10.0, cold_c: 0.0, max_k: 1.0, step_k: 0.5, max_age_min: 180.0 }
    }
}

impl WeatherComfort {
    pub fn offset(&self, outdoor_c: Option<f64>) -> f64 {
        let Some(t) = outdoor_c.filter(|t| self.enabled && t.is_finite()) else { return 0.0 };
        let share = ((self.warm_c - t) / (self.warm_c - self.cold_c)).clamp(0.0, 1.0);
        (share * self.max_k / self.step_k + 1e-9).floor() * self.step_k
    }

    pub fn max_age_us(&self) -> i64 {
        (self.max_age_min * 60_000_000.0) as i64
    }

    fn validate(&self) -> Result<()> {
        let finite = [self.warm_c, self.cold_c, self.max_k, self.step_k, self.max_age_min].iter().all(|v| v.is_finite());
        if !finite || self.cold_c >= self.warm_c || !(0.0..=3.0).contains(&self.max_k) || self.step_k <= 0.0 || self.max_age_min < 0.0 {
            return Err(anyhow!("comfort.weather: need cold_c < warm_c, max_k in 0..=3, step_k > 0, max_age_min >= 0"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Blackout {
    pub from: String,
    pub to: String,
}

impl Blackout {
    pub fn minutes(&self) -> Result<(u32, u32)> {
        Ok((parse_minutes(&self.from)?, parse_minutes(&self.to)?))
    }

    pub fn contains(&self, minute: u32) -> bool {
        self.minutes().is_ok_and(|(from, to)| if from == to { false } else if from < to { (from..to).contains(&minute) } else { minute >= from || minute < to })
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Room {
    pub name: String,
    #[serde(default)]
    pub nodes: Vec<u64>,
    #[serde(default)]
    pub schedules: Vec<Schedule>,
    #[serde(default)]
    pub exploration: Exploration,
    #[serde(default)]
    pub exterior: Vec<String>,
    #[serde(default)]
    pub home_setpoint: Option<f64>,
}

pub const NEIGHBOUR_KINDS: [&str; 4] = ["unknown", "wall", "ceiling", "open"];

#[derive(Deserialize)]
#[serde(untagged)]
enum RawNeighbour {
    Pair([String; 2]),
    Link {
        a: String,
        b: String,
        #[serde(default = "unknown_kind")]
        kind: String,
        #[serde(default)]
        partial: bool,
    },
}

fn unknown_kind() -> String {
    "unknown".into()
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(from = "RawNeighbour")]
pub struct Neighbour {
    pub a: String,
    pub b: String,
    pub kind: String,
    pub partial: bool,
}

impl From<RawNeighbour> for Neighbour {
    fn from(raw: RawNeighbour) -> Self {
        match raw {
            RawNeighbour::Pair([a, b]) => Self { a, b, kind: unknown_kind(), partial: false },
            RawNeighbour::Link { a, b, kind, partial } => Self { a, b, kind, partial },
        }
    }
}

impl Neighbour {
    #[cfg(test)]
    pub fn pair(a: &str, b: &str) -> Self {
        Self { a: a.into(), b: b.into(), kind: unknown_kind(), partial: false }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct Building {
    pub floor: Option<i32>,
    pub roof_rooms: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HeatSource {
    pub kind: String,
    pub operating_hours: Option<String>,
    pub night_shutdown: Option<String>,
    pub scope: Option<String>,
    pub efficiency_class: Option<String>,
    pub flow_temp_controllable: Option<bool>,
    pub night_setback_controllable: Option<bool>,
}

impl Default for HeatSource {
    fn default() -> Self {
        Self { kind: "unknown".into(), operating_hours: None, night_shutdown: None, scope: None, efficiency_class: None, flow_temp_controllable: None, night_setback_controllable: None }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WatchState {
    pub hr_rest_max: f64,
    pub hr_active_min: f64,
    pub motion_active_min: f64,
    pub sleep_hours: String,
}

impl Default for WatchState {
    fn default() -> Self {
        Self { hr_rest_max: 70.0, hr_active_min: 90.0, motion_active_min: 0.5, sleep_hours: "23-7".into() }
    }
}

impl WatchState {
    pub fn sleep_minutes(&self) -> Result<(u32, u32)> {
        let (from, to) = self.sleep_hours.split_once('-').ok_or_else(|| anyhow!("bad sleep_hours {}", self.sleep_hours))?;
        let minutes = |t: &str| if t.contains(':') { parse_minutes(t) } else { parse_minutes(&format!("{}:00", t.trim())) };
        Ok((minutes(from)?, minutes(to)?))
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WatchMatchSection {
    pub enabled: bool,
    pub model_dir: String,
    pub model_version: String,
    pub scan_fresh_s: i64,
    pub hold_floor_min: i64,
    pub labels_since: Option<String>,
    pub label_target: usize,
    pub label_tolerance_s: i64,
    pub anchor_devices: Vec<String>,
    pub state: WatchState,
}

impl Default for WatchMatchSection {
    fn default() -> Self {
        Self { enabled: false, model_dir: "/models/watchroom".into(), model_version: "latest".into(), scan_fresh_s: 2100, hold_floor_min: 45, labels_since: None, label_target: 10, label_tolerance_s: 30, anchor_devices: Vec::new(), state: WatchState::default() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BoostSection {
    pub enabled: bool,
    pub model_dir: String,
    pub reload_min: f64,
    pub morning_hours: [f64; 2],
    pub min_rise_k: f64,
    pub trigger_window_min: f64,
    pub measure_min: f64,
    pub arm_timeout_min: f64,
    pub wind_default: f64,
    pub resume_cap_min: f64,
    pub after_window_min: f64,
    pub homecoming_min_away_min: f64,
    pub seed: Option<u64>,
}

impl Default for BoostSection {
    fn default() -> Self {
        Self { enabled: true, model_dir: "/models/boost".into(), reload_min: 5.0, morning_hours: [5.0, 11.0], min_rise_k: 1.0, trigger_window_min: 3.0, measure_min: 60.0, arm_timeout_min: 3.0, wind_default: 2.0, resume_cap_min: 180.0, after_window_min: 180.0, homecoming_min_away_min: 60.0, seed: None }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct FailsafeSection {
    pub setpoint: f64,
    pub max_c: f64,
    pub boost_max_c: f64,
    pub shutdown_timeout_s: u64,
    pub attempts: usize,
    pub reconcile_s: u64,
    pub retry_min: f64,
    pub reassert_h: f64,
}

impl Default for FailsafeSection {
    fn default() -> Self {
        Self { setpoint: 18.0, max_c: 22.0, boost_max_c: 28.5, shutdown_timeout_s: 30, attempts: 3, reconcile_s: 60, retry_min: 10.0, reassert_h: 6.0 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PresenceSection {
    pub restore: bool,
    pub tracker_lookback_h: f64,
    pub heartbeat_silence_minutes: f64,
    pub phone: Option<PhoneSection>,
    pub filter: FilterSection,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FilterSection {
    pub enabled: bool,
    pub model_path: String,
}

impl Default for PresenceSection {
    fn default() -> Self {
        Self { restore: true, tracker_lookback_h: 72.0, heartbeat_silence_minutes: 75.0, phone: None, filter: FilterSection::default() }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct PhoneSection {
    pub mac: String,
    pub subnet: String,
    pub probe_s: u64,
    pub sweep_min: f64,
    pub absent_grace_min: f64,
}

impl Default for PhoneSection {
    fn default() -> Self {
        Self { mac: String::new(), subnet: String::new(), probe_s: 60, sweep_min: 10.0, absent_grace_min: 20.0 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WindowSection {
    pub enabled: bool,
    pub model_dir: String,
    pub reload_min: f64,
    pub hold_min: f64,
    pub rearm_min: f64,
    pub room_z: f64,
    pub setpoint_guard_min: f64,
    pub manual_max_min: f64,
    pub label_grace_min: f64,
    pub prompt_expire_min: f64,
    pub prompt_gap_min: f64,
    pub prompt_global_gap_min: f64,
    pub prompt_max_per_day: usize,
    pub setback_off: Vec<String>,
    pub fusion: WindowFusion,
    pub shadow: WindowShadow,
    pub drop1k: WindowDrop1k,
}

#[derive(Debug, Clone, PartialEq, Default, Deserialize)]
#[serde(default)]
pub struct WindowShadow {
    pub enabled: bool,
    pub room_z: Option<f64>,
}

const DROP1K_ROOM_CLOSE_MIN: [(&str, f64); 2] = [("kueche", 12.0), ("schlafzimmer", 30.0)];

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct WindowDrop1k {
    pub enabled: bool,
    pub drop_k: f64,
    pub lookback_min: f64,
    pub decay_per_h_k: f64,
    pub refractory_min: f64,
    pub fresh_min: f64,
    pub close_default_min: f64,
    pub close_min: BTreeMap<String, f64>,
}

impl Default for WindowDrop1k {
    fn default() -> Self {
        Self { enabled: true, drop_k: 1.0, lookback_min: 20.0, decay_per_h_k: 0.03, refractory_min: 60.0, fresh_min: 5.0, close_default_min: 20.0, close_min: BTreeMap::new() }
    }
}

impl WindowDrop1k {
    pub fn close_after_min(&self, room: &str) -> f64 {
        self.close_min.get(room).copied().or_else(|| DROP1K_ROOM_CLOSE_MIN.iter().find(|d| d.0 == room).map(|d| d.1)).unwrap_or(self.close_default_min)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct WindowFusion {
    pub enabled: bool,
    pub shadow: bool,
    pub tables: String,
    pub skip_humidity: Vec<String>,
    pub window_min: f64,
    pub min_samples: usize,
    pub max_window_min: f64,
    pub fresh_min: f64,
    pub outdoor_co2_ppm: f64,
    pub co2_floor_ppm: f64,
    pub dt_floor_k: f64,
    pub dt_ref_k: f64,
    pub open_every_min: f64,
    pub stay_min: f64,
    pub logit_max: f64,
    pub floor_margin: f64,
    pub temper_scale: f64,
    pub couple_llr: f64,
    pub explain_llr: f64,
    pub explain_margin: f64,
    pub flur_llr: f64,
    pub flur_thr: f64,
    pub flur_need: usize,
    pub explain_exempt: f64,
    pub horizon_min: f64,
    pub cool_k_per_h: f64,
    pub level_llr: f64,
    pub level_max_min: f64,
    pub engine: String,
    pub physics: Physics,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct Physics {
    pub lambda_h: [f64; 3],
    pub kipp_share: f64,
    pub stay_kipp_min: f64,
    pub stay_open_min: f64,
    pub co2_sigma_ppm: f64,
    pub co2_source_ppm_min: f64,
    pub rh_sigma_pct: f64,
    pub ah_source_g_min: f64,
    pub ah_gate_g: f64,
    pub outdoor_rh_pct: f64,
    pub temp_sigma_k: f64,
    pub temp_window_min: f64,
    pub temp_kappa: f64,
    pub temp_base_loss_h: f64,
    pub temp_source_k_min: f64,
    pub temp_valve_k_min: f64,
    pub temp_model_k_min: f64,
    pub valve_gain_k_min: f64,
    pub door_share: f64,
    pub door_lambda_h: [f64; 3],
    pub door_ah_frac: f64,
    pub model_floor: f64,
    pub trv_sd: f64,
    pub trv_open_z: f64,
    pub trv_kipp_frac: f64,
    pub trv_beta: f64,
    pub trv_censor_k: f64,
    pub trv_cap: f64,
    pub weight: [f64; 4],
    pub pulse_llr: f64,
    pub pulse_air_llr: f64,
    pub outlier_share: f64,
    pub outlier_scale: f64,
    pub refractory_min: f64,
}

impl Default for Physics {
    fn default() -> Self {
        Self {
            lambda_h: [0.4, 1.5, 8.0],
            kipp_share: 0.4,
            stay_kipp_min: 60.0,
            stay_open_min: 15.0,
            co2_sigma_ppm: 32.0,
            co2_source_ppm_min: 4.09,
            rh_sigma_pct: 0.316,
            ah_source_g_min: 0.0063,
            ah_gate_g: 1.0,
            outdoor_rh_pct: 80.0,
            temp_sigma_k: 0.0218,
            temp_window_min: 8.0,
            temp_kappa: 0.03,
            temp_base_loss_h: 0.03,
            temp_source_k_min: 0.003,
            temp_valve_k_min: 0.02,
            temp_model_k_min: 0.003,
            valve_gain_k_min: 0.008,
            door_share: 0.1,
            door_lambda_h: [1.0, 2.5, 5.0],
            door_ah_frac: 0.3,
            model_floor: 0.1,
            trv_sd: 1.0,
            trv_open_z: 2.0,
            trv_kipp_frac: 0.5,
            trv_beta: 0.5,
            trv_censor_k: 0.25,
            trv_cap: 3.0,
            weight: [0.14, 0.086, 0.06, 0.05],
            pulse_llr: 2.0,
            pulse_air_llr: 0.0,
            outlier_share: 0.0,
            outlier_scale: 4.0,
            refractory_min: 10.0,
        }
    }
}

impl Default for WindowFusion {
    fn default() -> Self {
        Self { enabled: false, shadow: true, tables: String::new(), skip_humidity: Vec::new(), window_min: 4.0, min_samples: 3, max_window_min: 20.0, fresh_min: 10.0, outdoor_co2_ppm: 420.0, co2_floor_ppm: 80.0, dt_floor_k: 3.0, dt_ref_k: 8.0, open_every_min: 1440.0, stay_min: 30.0, logit_max: 9.0, floor_margin: 1.0, temper_scale: 1.5, couple_llr: 1.5, explain_llr: 0.0, explain_margin: 0.2, flur_llr: 0.0, flur_thr: 0.5, flur_need: 2, explain_exempt: 1.0, horizon_min: 20.0, cool_k_per_h: 0.5, level_llr: 0.3, level_max_min: 60.0, engine: "learned".into(), physics: Physics::default() }
    }
}

impl Default for WindowSection {
    fn default() -> Self {
        Self {
            enabled: true,
            model_dir: "/models/window".into(),
            reload_min: 10.0,
            hold_min: 20.0,
            rearm_min: 30.0,
            room_z: 1.0,
            setpoint_guard_min: 20.0,
            manual_max_min: 720.0,
            label_grace_min: 25.0,
            prompt_expire_min: 20.0,
            prompt_gap_min: 10.0,
            prompt_global_gap_min: 30.0,
            prompt_max_per_day: 6,
            setback_off: Vec::new(),
            fusion: WindowFusion::default(),
            shadow: WindowShadow::default(),
            drop1k: WindowDrop1k::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SupplySection {
    pub enabled: bool,
    pub valve_pct: f64,
    pub min_min: f64,
    pub flat_k_per_h: f64,
    pub recover_k_per_h: f64,
    pub recover_window_min: f64,
    pub cap_k: f64,
    pub learn_days: f64,
    pub overshoot_k: f64,
    pub overshoot_valve_pct: f64,
    pub overshoot_min: f64,
    pub reset_min: f64,
    pub reset_gap_min: f64,
}

impl Default for SupplySection {
    fn default() -> Self {
        Self { enabled: true, valve_pct: 90.0, min_min: 45.0, flat_k_per_h: 0.2, recover_k_per_h: 1.0, recover_window_min: 15.0, cap_k: 0.5, learn_days: 14.0, overshoot_k: 1.0, overshoot_valve_pct: 50.0, overshoot_min: 15.0, reset_min: 10.0, reset_gap_min: 120.0 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct StaleSection {
    pub after_s: u64,
    pub resubscribe_after_s: u64,
    pub resubscribe_gap_s: u64,
}

impl Default for StaleSection {
    fn default() -> Self {
        Self { after_s: 900, resubscribe_after_s: 600, resubscribe_gap_s: 900 }
    }
}

impl StaleSection {
    pub fn after_ms(&self) -> i64 {
        self.after_s as i64 * 1000
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct WatchSection {
    pub update_dir: String,
}

impl Default for WatchSection {
    fn default() -> Self {
        Self { update_dir: "/data/watch_update".into() }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    Off,
    Log,
    Enforce,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct AuthSection {
    pub admin_token_file: String,
    pub watch_token_file: String,
    pub admin_mode: AuthMode,
    pub watch_mode: AuthMode,
    pub metrics_require_admin: bool,
}

impl Default for AuthSection {
    fn default() -> Self {
        Self { admin_token_file: String::new(), watch_token_file: String::new(), admin_mode: AuthMode::Off, watch_mode: AuthMode::Off, metrics_require_admin: false }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct HttpSection {
    pub trusted_subnets: Vec<String>,
    pub max_body_bytes: usize,
    pub request_timeout_s: u64,
    pub auth: AuthSection,
}

impl Default for HttpSection {
    fn default() -> Self {
        Self {
            trusted_subnets: crate::http::DEFAULT_TRUSTED.iter().map(|s| s.to_string()).collect(),
            max_body_bytes: 4 * 1024 * 1024,
            request_timeout_s: 30,
            auth: AuthSection::default(),
        }
    }
}

impl HttpSection {
    pub fn validate(&self) -> Result<()> {
        for net in &self.trusted_subnets {
            crate::http::Net::parse(net).with_context(|| format!("http.trusted_subnets: {net}"))?;
        }
        if self.max_body_bytes == 0 || self.request_timeout_s == 0 {
            return Err(anyhow!("http: max_body_bytes and request_timeout_s must be > 0"));
        }
        for (role, mode, file) in [("admin", self.auth.admin_mode, &self.auth.admin_token_file), ("watch", self.auth.watch_mode, &self.auth.watch_token_file)] {
            if mode != AuthMode::Off && file.trim().is_empty() {
                return Err(anyhow!("http.auth: {role}_mode is {mode:?} but {role}_token_file is empty"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub listen: String,
    pub db_path: String,
    pub data_dir: String,
    pub inventory_dir: String,
    pub snapshot_path: String,
    pub dataset_path: String,
    pub model_path: String,
    pub controller: ControllerKind,
    pub chip_tool: ChipToolSection,
    pub thread_cli_prefix: String,
    pub default_setpoint: f64,
    pub away_setpoint: f64,
    pub away_guard_minutes: f64,
    pub exploration_seed: Option<u64>,
    pub occupied_setpoint: f64,
    pub occupancy_enter_min: f64,
    pub occupancy_exit_min: f64,
    pub min_write_interval_min: f64,
    pub raise_budget_per_hour: u32,
    pub setpoint_deadband: f64,
    pub sleep_room: Option<String>,
    pub presence_timeout_minutes: f64,
    pub still_contact_timeout_minutes: f64,
    pub frost_setpoint: f64,
    pub rooms: Vec<Room>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    pub weather_url: String,
    pub ntp_server: String,
    pub neighbours: Vec<Neighbour>,
    pub heat_source: HeatSource,
    pub building: Building,
    pub manual_hold_minutes: f64,
    pub poll_silence_s: u64,
    pub watchmatch: WatchMatchSection,
    pub window: WindowSection,
    pub presence: PresenceSection,
    pub supply: SupplySection,
    pub boost: BoostSection,
    pub comfort: ComfortSection,
    pub room_model: crate::room_shadow::RoomModelSection,
    pub failsafe: FailsafeSection,
    pub stale: StaleSection,
    pub watch: WatchSection,
    pub http: HttpSection,
    pub br_watchdog: crate::br_watchdog::BrWatchdogSection,
    pub node_health: crate::node_health::NodeHealthSection,
    pub devices: Vec<crate::devices::DeviceConfig>,
    pub assistant: crate::assistant::AssistantSection,
    pub evidence: crate::evidence::EvidenceSection,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            listen: "0.0.0.0:8080".into(),
            db_path: "data/heatd.duckdb".into(),
            data_dir: "data".into(),
            inventory_dir: "inventory".into(),
            snapshot_path: "data/snapshot.duckdb".into(),
            dataset_path: "secrets/thread_dataset.hex".into(),
            model_path: "models/room_model.onnx".into(),
            controller: ControllerKind::ChipTool,
            chip_tool: ChipToolSection::default(),
            thread_cli_prefix: "ot ".to_string(),
            default_setpoint: 18.0,
            away_setpoint: 18.0,
            away_guard_minutes: 20.0,
            exploration_seed: None,
            occupied_setpoint: 21.0,
            occupancy_enter_min: 10.0,
            occupancy_exit_min: 45.0,
            min_write_interval_min: 15.0,
            raise_budget_per_hour: 1,
            setpoint_deadband: 0.3,
            sleep_room: None,
            presence_timeout_minutes: 45.0,
            still_contact_timeout_minutes: 180.0,
            frost_setpoint: 7.0,
            rooms: Vec::new(),
            latitude: None,
            longitude: None,
            weather_url: "https://api.open-meteo.com/v1/forecast".into(),
            ntp_server: "pool.ntp.org".into(),
            neighbours: Vec::new(),
            heat_source: HeatSource::default(),
            building: Building::default(),
            manual_hold_minutes: 60.0,
            poll_silence_s: 60,
            watchmatch: WatchMatchSection::default(),
            window: WindowSection::default(),
            presence: PresenceSection::default(),
            supply: SupplySection::default(),
            boost: BoostSection::default(),
            comfort: ComfortSection::default(),
            room_model: Default::default(),
            failsafe: FailsafeSection::default(),
            stale: StaleSection::default(),
            watch: WatchSection::default(),
            http: HttpSection::default(),
            br_watchdog: Default::default(),
            node_health: Default::default(),
            devices: Vec::new(),
            assistant: Default::default(),
            evidence: Default::default(),
        }
    }
}

impl Config {
    pub fn occupied_for(&self, room: &Room) -> f64 {
        self.occupied_setpoint.max(room.home_setpoint.unwrap_or(self.default_setpoint))
    }

    pub fn occupied_ceiling(&self) -> f64 {
        self.rooms.iter().fold(self.occupied_setpoint.max(self.default_setpoint), |m, r| r.schedules.iter().fold(m.max(self.occupied_for(r)), |m, s| m.max(s.setpoint)))
    }

    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        Self::parse(&text)
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        for room in &config.rooms {
            for schedule in &room.schedules {
                schedule.minutes()?;
                schedule.weekdays()?;
            }
            for blackout in &room.exploration.blackout {
                blackout.minutes()?;
            }
        }
        if !["learned", "physics"].contains(&config.window.fusion.engine.as_str()) {
            return Err(anyhow!("window.fusion: unknown engine {} (expected learned or physics)", config.window.fusion.engine));
        }
        if config.br_watchdog.enabled && config.br_watchdog.url.trim().is_empty() {
            return Err(anyhow!("br_watchdog: enabled but url is empty (set [br_watchdog] url)"));
        }
        let known = |name: &String| config.rooms.iter().any(|room| &room.name == name);
        for link in &config.neighbours {
            if let Some(unknown) = [&link.a, &link.b].into_iter().find(|r| !known(r)) {
                return Err(anyhow!("neighbours: unknown room {unknown}"));
            }
            if !NEIGHBOUR_KINDS.contains(&link.kind.as_str()) {
                return Err(anyhow!("neighbours: unknown kind {} (expected {})", link.kind, NEIGHBOUR_KINDS.join(", ")));
            }
        }
        config.watchmatch.state.sleep_minutes()?;
        if let Some(since) = &config.watchmatch.labels_since {
            chrono::DateTime::parse_from_rfc3339(since).map_err(|e| anyhow!("watchmatch.labels_since: {e}"))?;
        }
        if let Some(unknown) = config.sleep_room.as_ref().filter(|r| !known(r)) {
            return Err(anyhow!("sleep_room: unknown room {unknown}"));
        }
        if let Some(unknown) = config.building.roof_rooms.iter().find(|r| !known(r)) {
            return Err(anyhow!("building.roof_rooms: unknown room {unknown}"));
        }
        config.http.validate()?;
        config.comfort.weather.validate()?;
        crate::devices::validate(&config.devices, &config.rooms)?;
        if let Some(phone) = &config.presence.phone {
            crate::phone::parse_mac(&phone.mac)?;
            if [phone.sweep_min, phone.absent_grace_min].iter().any(|v| !v.is_finite() || *v < 0.0) {
                return Err(anyhow!("presence.phone: sweep_min and absent_grace_min must be finite and >= 0"));
            }
            if !phone.subnet.trim().is_empty() {
                crate::phone::Subnet::parse(&phone.subnet)?;
            }
        }
        Ok(config)
    }

    pub fn coordinates(&self) -> Option<(f64, f64)> {
        self.latitude.zip(self.longitude).filter(|(la, lo)| la.abs() <= 90.0 && lo.abs() <= 180.0)
    }

    #[cfg(test)]
    pub fn room_of_node(&self, node: u64) -> Option<&Room> {
        self.rooms.iter().find(|r| r.nodes.contains(&node))
    }

    pub fn all_nodes(&self) -> Vec<u64> {
        self.rooms.iter().flat_map(|r| r.nodes.iter().copied()).collect()
    }
}

pub(crate) fn parse_minutes(text: &str) -> Result<u32> {
    let (h, m) = text.split_once(':').ok_or_else(|| anyhow!("bad time {text}"))?;
    let (h, m): (u32, u32) = (h.trim().parse()?, m.trim().parse()?);
    if h > 24 || m > 59 || (h == 24 && m > 0) {
        return Err(anyhow!("bad time {text}"));
    }
    Ok(h * 60 + m)
}

impl Schedule {
    pub fn minutes(&self) -> Result<(u32, u32)> {
        Ok((parse_minutes(&self.from)?, parse_minutes(&self.to)?))
    }

    pub fn weekdays(&self) -> Result<Vec<Weekday>> {
        parse_weekdays(&self.days)
    }
}

pub(crate) fn parse_weekdays(days: &[String]) -> Result<Vec<Weekday>> {
    let mut out = Vec::new();
    for day in days {
        match day.trim().to_ascii_lowercase().as_str() {
            "weekdays" => out.extend([Weekday::Mon, Weekday::Tue, Weekday::Wed, Weekday::Thu, Weekday::Fri]),
            "weekend" => out.extend([Weekday::Sat, Weekday::Sun]),
            other => out.push(other.parse::<Weekday>().map_err(|_| anyhow!("bad day {day}"))?),
        }
    }
    Ok(out)
}

pub(crate) fn window_start(days: &[Weekday], from: u32, to: u32, now: NaiveDateTime) -> Option<NaiveDate> {
    let minute = now.hour() * 60 + now.minute();
    let (today, yesterday) = (now.date(), now.date().pred_opt()?);
    let on = |d: NaiveDate| days.contains(&d.weekday());
    if from <= to {
        return (on(today) && (from == to || (from..to).contains(&minute))).then_some(today);
    }
    if on(today) && minute >= from {
        Some(today)
    } else {
        (on(yesterday) && minute < to).then_some(yesterday)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn weather_comfort_offset_edges_and_validation() {
        let w = WeatherComfort { enabled: true, ..Default::default() };
        let got = [Some(15.0), Some(10.0), Some(5.0), Some(3.0), Some(0.0), Some(-8.0), None, Some(f64::NAN)].map(|t| w.offset(t));
        assert_eq!(got, [0.0, 0.0, 0.5, 0.5, 1.0, 1.0, 0.0, 0.0]);
        assert_eq!(WeatherComfort::default().offset(Some(-5.0)), 0.0);
        assert_eq!(WeatherComfort { max_k: 2.0, ..w.clone() }.offset(Some(4.0)), 1.0);
        let parse = |t: &str| Config::parse(&format!("[comfort.weather]
{t}
"));
        assert!(parse("enabled = true").is_ok());
        assert!(parse("cold_c = 12.0").is_err() && parse("max_k = 3.5").is_err() && parse("step_k = 0.0").is_err());
    }

    #[test]
    fn parses_example_config() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../heatd.example.toml")).unwrap();
        let config = Config::parse(&text).unwrap();
        assert_eq!(config.listen, "0.0.0.0:8080");
        assert!(!config.rooms.is_empty());
        assert_eq!(config.room_of_node(config.rooms[0].nodes[0]).unwrap().name, config.rooms[0].name);
    }

    #[test]
    fn drop1k_close_durations_merge_over_the_room_defaults() {
        let example = Config::parse(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../heatd.example.toml")).unwrap()).unwrap();
        let sets = [Config::parse("").unwrap(), example, Config::parse("[window.drop1k.close_min]
bad = 7.0").unwrap()];
        let got: Vec<[f64; 4]> = sets.iter().map(|c| ["kueche", "schlafzimmer", "wohnzimmer", "bad"].map(|r| c.window.drop1k.close_after_min(r))).collect();
        assert_eq!(got, vec![[12.0, 30.0, 20.0, 20.0], [12.0, 30.0, 20.0, 20.0], [12.0, 30.0, 20.0, 7.0]]);
    }

    #[test]
    fn docker_config_describes_the_home() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../deploy/docker/heatd.docker.toml")).unwrap();
        for config in [Config::parse(&text).unwrap(), Config::parse(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../heatd.example.toml")).unwrap()).unwrap()] {
            let nodes: Vec<(&str, Vec<u64>)> = config.rooms.iter().map(|r| (r.name.as_str(), r.nodes.clone())).collect();
            assert_eq!(nodes, vec![("wohnzimmer", vec![5]), ("schlafzimmer", vec![6]), ("bad", vec![7]), ("kueche", vec![8]), ("flur", vec![])]);
            assert_eq!(config.all_nodes(), vec![5, 6, 7, 8]);
            assert_eq!((config.latitude, config.longitude, config.away_setpoint), (Some(52.52), Some(13.40), 18.0));
            assert_eq!(config.sleep_room.as_deref(), Some("schlafzimmer"));
            assert_eq!((config.chip_tool.subscribe_min_s, config.poll_silence_s, config.manual_hold_minutes), (30, 60, 60.0));
            assert_eq!(config.neighbours.iter().filter(|n| n.kind == "wall").count(), 5);
            assert_eq!(config.neighbours.iter().filter(|n| n.kind == "ceiling").count(), 4);
            assert!(config.neighbours.iter().any(|n| n.kind == "ceiling" && n.partial) && config.neighbours.iter().any(|n| n.kind == "open"));
            assert_eq!((config.heat_source.kind.as_str(), config.heat_source.efficiency_class.as_deref(), config.heat_source.flow_temp_controllable), ("oil", Some("E"), Some(false)));
            assert!(config.rooms.iter().all(|r| !r.exploration.enabled));
        }
        let docker = Config::parse(&text).unwrap();
        assert_eq!((docker.window.enabled, docker.window.model_dir.as_str(), docker.window.hold_min, docker.window.rearm_min, docker.window.room_z), (true, "/models/window", 20.0, 30.0, 1.0));
        assert_eq!((docker.occupied_setpoint, docker.frost_setpoint, docker.watchmatch.label_target), (20.0, 8.0, 10));
        assert_eq!(docker.watchmatch.labels_since.as_deref(), Some("2026-10-29T20:28:00+01:00"));
        assert_eq!((docker.br_watchdog.enabled, docker.br_watchdog.token_file.as_str(), docker.br_watchdog.interval_s, docker.br_watchdog.timeout_s), (false, "/secrets/br_watchdog_token", 30, 600));
        assert!(!Config::default().br_watchdog.enabled);
        assert!(docker.rooms.iter().all(|r| r.schedules.is_empty()));
        let example = Config::parse(&std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../heatd.example.toml")).unwrap()).unwrap();
        assert_eq!(example.occupied_setpoint, 21.0);
        let kitchen = example.rooms.iter().find(|r| r.name == "kueche").unwrap();
        assert_eq!(kitchen.schedules.len(), 2);
        assert!(kitchen.schedules.iter().all(|s| s.setpoint == 21.0));
    }

    #[test]
    fn the_previous_window_sections_still_parse_and_the_new_keys_default() {
        let old = "[window]
enabled = true
window_slope_min = 6.0
open_drop_k = 1.0
min_open_hold_min = 15.0
rearm_min = 20.0
probe_cooldown_min = 30.0
manual_max_min = 720.0
prompt_max_per_day = 6
[window.v2]
enabled = true
open_h_k = 1.0
";
        let config = Config::parse(old).unwrap();
        assert_eq!((config.window.enabled, config.window.rearm_min, config.window.hold_min, config.window.model_dir.as_str(), config.window.room_z), (true, 20.0, 20.0, "/models/window", 1.0));
        assert_eq!((Config::parse("").unwrap().window.rearm_min, Config::parse("[window]
enabled = false").unwrap().window.enabled), (30.0, false));
    }

    #[test]
    fn rooms_without_nodes_and_bad_kinds() {
        let config = Config::parse("[[rooms]]
name = 'flur'").unwrap();
        assert!(config.rooms[0].nodes.is_empty() && config.all_nodes().is_empty());
        assert!(Config::parse("neighbours = [{ a = 'a', b = 'a', kind = 'door' }]
[[rooms]]
name = 'a'").is_err());
    }

    #[test]
    fn defaults_and_validation() {
        let config = Config::parse("").unwrap();
        assert_eq!(config.db_path, "data/heatd.duckdb");
        assert_eq!((config.occupied_setpoint, config.sleep_room.clone()), (21.0, None));
        assert!(Config::parse("presence_boost = 1.0
sleep_room = 'x'").is_err());
        assert_eq!(Config::parse("presence_boost = 1.0").unwrap().occupied_setpoint, 21.0);
        assert_eq!(config.controller, ControllerKind::ChipTool);
        assert_eq!((config.watchmatch.enabled, config.watchmatch.model_dir.as_str(), config.watchmatch.model_version.as_str(), config.watchmatch.state.sleep_minutes().unwrap()), (false, "/models/watchroom", "latest", (1380, 420)));
        let tuned = Config::parse("[watchmatch]
enabled = true
[watchmatch.state]
hr_rest_max = 70
sleep_hours = '22-6'").unwrap();
        assert_eq!((tuned.watchmatch.enabled, tuned.watchmatch.state.hr_rest_max, tuned.watchmatch.state.hr_active_min, tuned.watchmatch.state.sleep_minutes().unwrap()), (true, 70.0, 90.0, (1320, 360)));
        assert!(Config::parse("[watchmatch.state]
sleep_hours = 'never'").is_err());
        let chip = config.chip_tool.to_controller_config();
        assert_eq!((chip.storage_dir, chip.bypass_attestation, chip.commission_timeout_s), (None, false, 180));
        assert_eq!(chip.paa_trust_store.as_deref(), None);
        let custom = Config::parse("[chip_tool]
storage_dir = ''
paa_trust_store = ''
bypass_attestation = true").unwrap().chip_tool.to_controller_config();
        assert_eq!((custom.storage_dir, custom.paa_trust_store, custom.bypass_attestation), (None, None, true));
        assert!(Config::parse("[[rooms]]\nname='a'\nnodes=[1]\n[[rooms.schedules]]\ndays=['Funday']\nfrom='06:00'\nto='07:00'\nsetpoint=20").is_err());
        assert!(Config::parse("[[rooms]]\nname='a'\nnodes=[1]\n[[rooms.schedules]]\ndays=['weekend']\nfrom='6am'\nto='07:00'\nsetpoint=20").is_err());
    }
}
